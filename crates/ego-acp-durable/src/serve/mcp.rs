//! Session-scoped MCP server validation and admission.

use super::*;

pub(crate) fn validate_http_mcp_server<'a>(
    url: &str,
    headers: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<(), McpSessionAdmissionError> {
    let url = url
        .parse::<ego_core::config::McpHttpUrl>()
        .map_err(|error| McpSessionAdmissionError::new(error.to_string()))?;
    let allow_insecure_loopback = url.is_exact_plaintext_loopback();
    ego_core::config::McpServerConfig::http(
        url.as_url().clone(),
        ego_core::config::McpHttpAuth::None,
        allow_insecure_loopback,
    )
    .map_err(|error| McpSessionAdmissionError::new(error.to_string()))?;
    let mut names = BTreeSet::new();
    for (name, value) in headers {
        ego_core::permit::HttpHeader::secret(
            name,
            ego_core::credentials::SecretMaterial::new(value.as_bytes().to_vec()),
        )
        .map_err(|error| McpSessionAdmissionError::new(error.to_string()))?;
        let normalized = name.to_ascii_lowercase();
        if matches!(
            normalized.as_str(),
            "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "accept"
                | "content-type"
                | "mcp-session-id"
        ) {
            return Err(McpSessionAdmissionError::new(
                "an ACP HTTP MCP server contains a wire-owned header",
            ));
        }
        if !names.insert(normalized) {
            return Err(McpSessionAdmissionError::new(
                "an ACP HTTP MCP server contains duplicate header names",
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_mcp_servers(
    servers: &[v1::McpServer],
) -> Result<(), McpSessionAdmissionError> {
    let mut names = BTreeSet::new();
    for server in servers {
        let name = match server {
            v1::McpServer::Stdio(server) => {
                if !server.command.is_absolute() {
                    return Err(McpSessionAdmissionError::new(
                        "an ACP stdio MCP command must be an absolute path",
                    ));
                }
                let mut names = BTreeSet::new();
                for binding in &server.env {
                    binding
                        .name
                        .parse::<ego_core::config::McpEnvironmentName>()
                        .map_err(|error| McpSessionAdmissionError::new(error.to_string()))?;
                    if !names.insert(binding.name.to_ascii_lowercase()) {
                        return Err(McpSessionAdmissionError::new(
                            "an ACP stdio MCP server contains duplicate environment names",
                        ));
                    }
                }
                &server.name
            }
            v1::McpServer::Http(server) => {
                validate_http_mcp_server(
                    &server.url,
                    server
                        .headers
                        .iter()
                        .map(|header| (header.name.as_str(), header.value.as_str())),
                )?;
                &server.name
            }
            v1::McpServer::Sse(server) => {
                validate_http_mcp_server(
                    &server.url,
                    server
                        .headers
                        .iter()
                        .map(|header| (header.name.as_str(), header.value.as_str())),
                )?;
                &server.name
            }
            v1::McpServer::Acp(server) => {
                if server.server_id.0.is_empty() {
                    return Err(McpSessionAdmissionError::new(
                        "an ACP MCP server id must not be empty",
                    ));
                }
                &server.name
            }
            _ => {
                return Err(McpSessionAdmissionError::new(
                    "this build does not support the supplied MCP transport",
                ));
            }
        };
        name.parse::<ego_core::config::McpServerName>()
            .map_err(|error| McpSessionAdmissionError::new(error.to_string()))?;
        if !names.insert(name.to_ascii_lowercase()) {
            return Err(McpSessionAdmissionError::new(
                "an ACP session contains duplicate MCP server names",
            ));
        }
    }
    Ok(())
}

pub(crate) async fn admit_mcp(
    admitter: &dyn McpSessionAdmitter,
    servers: Vec<v1::McpServer>,
    connection: Option<ConnectionTo<Client>>,
    context: McpAdmissionContext,
) -> Result<Option<Arc<dyn SessionMcpAdmission>>, McpSessionAdmissionError> {
    validate_mcp_servers(&servers)?;
    let supplied = !servers.is_empty();
    match admitter.admit(servers, connection, context).await {
        Ok(Some(admission)) if supplied => Ok(Some(admission)),
        Ok(Some(_)) => Err(McpSessionAdmissionError::new(
            "MCP servers were connected even though none were selected",
        )),
        Ok(None) if !supplied => Ok(None),
        Ok(None) => Err(McpSessionAdmissionError::new(
            "the selected MCP servers could not be connected to this session",
        )),
        Err(error) => Err(error),
    }
}

/// Whether admitting these servers starts a local process.
pub(crate) fn spawns_process(servers: &[v1::McpServer]) -> bool {
    servers
        .iter()
        .any(|server| matches!(server, v1::McpServer::Stdio(_)))
}

/// Admit the MCP servers a session request supplied.
///
/// The caller has already measured the session's confinement: admission starts
/// the servers' processes, and they start under the pick this reads.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn admit_session_mcp(
    admitter: &dyn McpSessionAdmitter,
    servers: Vec<v1::McpServer>,
    connection: ConnectionTo<Client>,
    controls: Option<&Arc<dyn SessionControls>>,
    admission: Option<&Arc<dyn SessionConfinementAdmission>>,
    session: SessionId,
    root: &RunRoot,
    meta: Option<&v1::Meta>,
) -> Result<Option<Arc<dyn SessionMcpAdmission>>, Error> {
    let explicit_retry = match ego_acp::ns::get(meta, "mcpRetry") {
        None => false,
        Some(serde_json::Value::Bool(value)) => *value,
        Some(_) => {
            return Err(Error::invalid_params().data(format!(
                "{} must be a boolean",
                ego_acp::ns::field("mcpRetry")
            )));
        }
    };
    validate_mcp_servers(&servers).map_err(refused_params)?;
    if servers.is_empty() {
        return Ok(None);
    }
    let confinement = match controls.filter(|_| spawns_process(&servers)) {
        Some(controls) => {
            let state = controls
                .state(session)
                .map_err(|error| control_error(&error))?;
            let level = state.sandbox.current.ok_or_else(|| {
                control_error(&ControlError::Internal(
                    "the ACP sandbox control has no current confinement".to_owned(),
                ))
            })?;
            let observation = admission
                .map(|admission| admission.observation(session, level))
                .transpose()
                .map_err(|error| control_error(&error))?;
            Some(McpConfinement { level, observation })
        }
        None => None,
    };
    let context = McpAdmissionContext {
        explicit_retry,
        session,
        root: root.clone(),
        confinement,
    };
    admit_mcp(admitter, servers, Some(connection), context)
        .await
        .map_err(refused_params)
}

/// The option ids the trust form offers. They are ego's, not the host's: the
/// host renders labels and returns one of these two strings, so a host that
/// invents a third answer is refused rather than guessed at.
pub(crate) const TRUST_GRANT: &str = "trusted";
pub(crate) const TRUST_REFUSE: &str = "untrusted";

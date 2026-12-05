//! ACP v2 `session/new` inputs mapped onto ego's session model: the session
//! roots, the MCP servers and the client system prompt.
//!
//! Parsing is separate from the handler so that every refusal happens before a
//! session exists, and so the mapping can be checked without a connection.
//! Each refusal is `-32602` with a `data` text that names the field, the cause
//! and the corrected shape.

use std::path::PathBuf;

use agent_client_protocol::Error;
use agent_client_protocol_schema::{v1, v2};
use ego_acp::errors::refused_params;
use ego_core::config::{SessionPromptOptions, SessionSystemPrompt, SystemPromptMode};

use super::validate_mcp_servers;

/// What a v2 `session/new` asks for, validated.
#[derive(Debug, Clone)]
pub struct V2SessionInputs {
    /// `[cwd, ...additionalDirectories]`, in request order, without duplicates.
    pub roots: Vec<PathBuf>,
    /// The supplied MCP servers in the internal admission form: `http`,
    /// `stdio` and the unstable `acp` transport. v2 has no `sse`.
    pub mcp_servers: Vec<v1::McpServer>,
    /// The client system prompt, always [`SystemPromptMode::Append`].
    pub prompt: Option<SessionPromptOptions>,
}

impl V2SessionInputs {
    /// The session working directory, the first root.
    pub fn cwd(&self) -> &std::path::Path {
        &self.roots[0]
    }

    /// The roots after `cwd`.
    pub fn additional_roots(&self) -> &[PathBuf] {
        &self.roots[1..]
    }
}

/// Validate every v2 `session/new` input before a session is created.
pub fn session_inputs_v2(request: &v2::NewSessionRequest) -> Result<V2SessionInputs, Error> {
    Ok(V2SessionInputs {
        roots: session_roots_v2(&request.cwd, &request.additional_directories)?,
        mcp_servers: mcp_servers_v2(&request.mcp_servers)?,
        prompt: system_prompt_v2(request.system_prompt.as_ref())?,
    })
}

/// The session roots `[cwd, ...additionalDirectories]`.
///
/// Both fields are required to be absolute by the standard, and the schema
/// type does not check it. A directory equal to `cwd` or repeated is dropped:
/// a root is a set member, and repeating one grants nothing more.
pub fn session_roots_v2(
    cwd: &v2::AbsolutePath,
    additional: &[v2::AbsolutePath],
) -> Result<Vec<PathBuf>, Error> {
    if !cwd.0.is_absolute() {
        return Err(Error::invalid_params().data(format!(
            "cwd must be an absolute path, got {:?}; send the absolute working directory",
            cwd.0
        )));
    }
    let mut roots = vec![cwd.0.clone()];
    for directory in additional {
        if !directory.0.is_absolute() {
            return Err(Error::invalid_params().data(format!(
                "additionalDirectories entries must be absolute paths, got {:?}; \
                 send absolute directories or omit the field",
                directory.0
            )));
        }
        if !roots.contains(&directory.0) {
            roots.push(directory.0.clone());
        }
    }
    Ok(roots)
}

/// The v2 MCP servers in the internal admission form.
///
/// `http` and `stdio` are the v2 baseline. `sse` was removed in v2 and arrives
/// as an unknown type; `acp` (MCP-over-ACP) is an unstable extension that a v2
/// client has not negotiated. Both are refused rather than reinterpreted.
pub fn mcp_servers_v2(servers: &[v2::McpServer]) -> Result<Vec<v1::McpServer>, Error> {
    let mapped = servers
        .iter()
        .map(map_mcp_server_v2)
        .collect::<Result<Vec<_>, _>>()?;
    validate_mcp_servers(&mapped).map_err(refused_params)?;
    Ok(mapped)
}

fn map_mcp_server_v2(server: &v2::McpServer) -> Result<v1::McpServer, Error> {
    match server {
        v2::McpServer::Http(server) => Ok(v1::McpServer::Http(
            v1::McpServerHttp::new(server.name.clone(), server.url.clone()).headers(
                server
                    .headers
                    .iter()
                    .map(|header| v1::HttpHeader::new(header.name.clone(), header.value.clone()))
                    .collect::<Vec<_>>(),
            ),
        )),
        v2::McpServer::Stdio(server) => {
            if !server.command.0.is_absolute() {
                return Err(Error::invalid_params().data(format!(
                    "mcpServers[{:?}].command must be an absolute path, got {:?}",
                    server.name, server.command.0
                )));
            }
            Ok(v1::McpServer::Stdio(
                v1::McpServerStdio::new(server.name.clone(), server.command.0.clone())
                    .args(server.args.clone())
                    .env(
                        server
                            .env
                            .iter()
                            .map(|env| v1::EnvVariable::new(env.name.clone(), env.value.clone()))
                            .collect::<Vec<_>>(),
                    ),
            ))
        }
        // Stateless MCP-over-ACP (`mcp/message`), a Draft RFD negotiated with
        // `capabilities.session.mcp.acp`. Its wire shape equals v1's.
        v2::McpServer::Acp(server) => Ok(v1::McpServer::Acp(v1::McpServerAcp::new(
            server.name.clone(),
            server.server_id.0.clone(),
        ))),
        v2::McpServer::Other(server) => Err(Error::invalid_params().data(format!(
            "mcpServers entry has type {:?}, which ACP v2 does not include; use \"http\" \
             {{type,name,url,headers}} or \"stdio\" {{type,name,command,args,env}}",
            server.type_
        ))),
        _ => Err(Error::invalid_params().data(
            "mcpServers contains a transport this agent does not serve; use \"http\" or \"stdio\"",
        )),
    }
}

/// The client system prompt as an ego prompt selection.
///
/// ego advertises `append` only. `override` would drop the tool guidance and
/// safety instructions ego's own prompt carries, so it is refused, as the
/// standard requires for a mode the agent did not advertise. The content is
/// literal text: ego reads prompt text that begins with `@` as a file
/// reference, so such text is refused rather than silently read as a path.
pub fn system_prompt_v2(
    prompt: Option<&v2::SystemPrompt>,
) -> Result<Option<SessionPromptOptions>, Error> {
    let Some(prompt) = prompt else {
        return Ok(None);
    };
    match &prompt.mode {
        v2::SystemPromptMode::Append => {}
        other => {
            return Err(Error::invalid_params().data(format!(
                "systemPrompt.mode {:?} is not supported: this agent advertises only \"append\"",
                serde_json::to_value(other).unwrap_or_default()
            )));
        }
    }
    let mut parts = Vec::with_capacity(prompt.content.len());
    for block in &prompt.content {
        let v2::ContentBlock::Text(text) = block else {
            return Err(Error::invalid_params().data(
                "systemPrompt.content accepts only text blocks {\"type\":\"text\",\"text\":...}",
            ));
        };
        parts.push(text.text.as_str());
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return Err(Error::invalid_params().data(
            "systemPrompt.content is empty; send at least one non-empty text block or omit \
             systemPrompt",
        ));
    }
    if text.starts_with('@') {
        return Err(Error::invalid_params().data(
            "systemPrompt text must not begin with '@', which ego reads as a file reference; \
             start the text with another character",
        ));
    }
    Ok(Some(SessionPromptOptions {
        system_prompt: Some(SessionSystemPrompt {
            mode: SystemPromptMode::Append,
            text,
        }),
        bare: None,
    }))
}

/// The session capabilities these inputs back on v2: `http`, `stdio` and the
/// unstable `acp` MCP transport, additional roots, and an `append` system
/// prompt.
pub fn session_input_capabilities_v2() -> v2::SessionCapabilities {
    v2::SessionCapabilities::new()
        .mcp(
            v2::McpCapabilities::new()
                .http(v2::McpHttpCapabilities::new())
                .stdio(v2::McpStdioCapabilities::new())
                .acp(v2::McpAcpCapabilities::new()),
        )
        .additional_directories(v2::SessionAdditionalDirectoriesCapabilities::new())
        .system_prompt(v2::SessionSystemPromptCapabilities::new())
}

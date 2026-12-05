//! Local and network ACP transports over the shared listener.

use super::*;

use crate::auth::{Credential, TOKEN_VAR};

pub(crate) const ACP_PATH: &str = "/acp";

/// Serve ACP on one endpoint already opened by the shared listener.
///
/// Local endpoints use the SDK's newline-delimited [`ByteStreams`] directly
/// after operating-system peer authentication. TCP endpoints use the official
/// HTTP/WebSocket adapter, with bearer and WebSocket admission outside its
/// router so no protocol component exists for a refused request.
pub async fn serve_on<F, C, Shutdown>(
    bound: Bound,
    admitted: &Admitted,
    credential: Option<Credential>,
    gate: ConnectionGate,
    factory: F,
    shutdown: Shutdown,
) -> io::Result<()>
where
    F: Fn() -> C + Send + Sync + 'static,
    C: ConnectTo<Client>,
    Shutdown: Future<Output = ()> + Send,
{
    match admitted.authentication() {
        Authentication::PeerIdentity => serve_local(bound, gate, factory, shutdown).await,
        Authentication::BearerCredential => {
            let credential = credential.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{admitted} requires an ACP bearer credential before serving: set {TOKEN_VAR}"
                    ),
                )
            })?;
            serve_network(bound, gate, credential, factory, shutdown).await
        }
    }
}

pub(crate) async fn serve_local<F, C, Shutdown>(
    bound: Bound,
    gate: ConnectionGate,
    factory: F,
    shutdown: Shutdown,
) -> io::Result<()>
where
    F: Fn() -> C + Send + Sync + 'static,
    C: ConnectTo<Client>,
    Shutdown: Future<Output = ()> + Send,
{
    let factory = Arc::new(factory);
    serve_connections(
        bound,
        gate,
        move |accepted: GuardedAccepted| {
            let factory = Arc::clone(&factory);
            async move {
                if accepted.peer != Peer::CurrentUser {
                    tracing::warn!(
                        target: "ego::acp",
                        "an ACP local connection lacked operating-system peer authentication"
                    );
                    return;
                }
                let (incoming, outgoing) = tokio::io::split(accepted.stream);
                let transport = ByteStreams::new(outgoing.compat_write(), incoming.compat());
                if let Err(error) = factory().connect_to(transport).await {
                    tracing::debug!(%error, "an ACP local connection ended badly");
                }
            }
        },
        shutdown,
    )
    .await
}

#[derive(Clone)]
pub(crate) struct NetworkAdmission {
    pub(crate) credential: Arc<Credential>,
}

pub(crate) async fn admit_network_request(
    State(admission): State<NetworkAdmission>,
    request: AxumRequest,
    next: Next,
) -> AxumResponse {
    if !presents_exactly_one_credential(request.headers(), &admission.credential) {
        return unauthorized();
    }
    if request.uri().path() != ACP_PATH {
        return StatusCode::NOT_FOUND.into_response();
    }
    if request.method() != Method::GET
        || !header_contains_token(request.headers(), CONNECTION, b"upgrade")
        || !header_contains_token(request.headers(), UPGRADE, b"websocket")
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    next.run(request).await
}

pub(crate) fn presents_exactly_one_credential(
    headers: &HeaderMap,
    credential: &Credential,
) -> bool {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return false;
    };
    values.next().is_none() && credential.admits(value.as_bytes())
}

pub(crate) fn header_contains_token(
    headers: &HeaderMap,
    name: HeaderName,
    expected: &[u8],
) -> bool {
    headers.get_all(name).iter().any(|value| {
        value
            .as_bytes()
            .split(|byte| *byte == b',')
            .map(trim_ascii_whitespace)
            .any(|token| token.eq_ignore_ascii_case(expected))
    })
}

pub(crate) fn trim_ascii_whitespace(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

pub(crate) fn unauthorized() -> AxumResponse {
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    response
        .headers_mut()
        .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

pub(crate) async fn serve_network<F, C, Shutdown>(
    bound: Bound,
    gate: ConnectionGate,
    credential: Credential,
    factory: F,
    shutdown: Shutdown,
) -> io::Result<()>
where
    F: Fn() -> C + Send + Sync + 'static,
    C: ConnectTo<Client>,
    Shutdown: Future<Output = ()> + Send,
{
    let router = AcpHttpServer::new(factory)
        .with_options(
            ServerOptions::default()
                .with_path(ACP_PATH)
                .with_cors(CorsOptions::disabled())
                .with_health_endpoint(false),
        )
        .into_router()
        .layer(middleware::from_fn_with_state(
            NetworkAdmission {
                credential: Arc::new(credential),
            },
            admit_network_request,
        ));

    serve_connections(
        bound,
        gate,
        move |accepted: GuardedAccepted| {
            let service = TowerToHyperService::new(router.clone());
            async move {
                if let Err(error) = http1::Builder::new()
                    .serve_connection(TokioIo::new(accepted.stream), service)
                    .with_upgrades()
                    .await
                {
                    tracing::debug!(%error, "an ACP WebSocket connection ended badly");
                }
            }
        },
        shutdown,
    )
    .await
}

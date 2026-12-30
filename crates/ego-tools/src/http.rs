//! Run-owned DNS and exactly-one-hop HTTP adapters.

use ego_core::generator::exchange::{
    ExchangeError, ExchangeErrorClass, ExchangePhase, ExchangeTransport, TransportDiagnostic,
};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

const STREAM_IDLE_LIMIT: Duration = Duration::from_secs(300);

use ego_core::permit::{
    DnsResolution, HttpHeader, HttpRequest, HttpScheme, NetworkTarget, OneHop, OneHopResponse,
    ResolvedConnect, Resolver, RunConfinement, TransportError, TransportFailure,
};
use ego_core::turn::CancelToken;
use futures::future::BoxFuture;
use futures::{SinkExt as _, Stream, StreamExt as _};

use crate::exec::{HttpCallTimeout, runtime_handle};

/// The host resolver used by production composition.
#[derive(Default)]
pub struct SystemResolver;

impl SystemResolver {
    pub const fn new() -> Self {
        Self
    }
}

impl Resolver for SystemResolver {
    fn resolve(
        &self,
        target: NetworkTarget,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<DnsResolution, TransportError>> {
        let mut task = AbortOnDrop(runtime_handle().spawn(async move {
            let addresses = tokio::net::lookup_host((target.host().to_owned(), target.port()))
                .await
                .map_err(|error| {
                    TransportError::definitely_unsent(TransportFailure::Resolution(
                        error.to_string(),
                    ))
                })?
                .map(|address| address.ip())
                .collect::<Vec<_>>();
            DnsResolution::new(target, addresses).map_err(|error| {
                TransportError::definitely_unsent(TransportFailure::Resolution(error.to_string()))
            })
        }));
        Box::pin(async move {
            tokio::select! {
                result = &mut task.0 => result.map_err(|error| {
                    TransportError::definitely_unsent(TransportFailure::Resolution(format!(
                        "resolver task failed: {error}"
                    )))
                })?,
                _ = deadline_elapsed(deadline) => {
                    Err(definitely_unsent(TransportFailure::TimedOut))
                }
            }
        })
    }
}

/// In-memory, HTTP-only authority for explicitly selected setup inference.
/// Construction neither measures a process backend nor opens an evidence store.
/// This exposes no process, filesystem, MCP, or session-storage handle.
pub struct InferenceHttpPorts {
    transport: Arc<OneShotHttpTransport>,
}

impl InferenceHttpPorts {
    pub fn new(confinement: RunConfinement, cancel: CancelToken, timeout: HttpCallTimeout) -> Self {
        Self::new_scoped(confinement, cancel, timeout, None)
    }

    pub fn new_scoped(
        confinement: RunConfinement,
        cancel: CancelToken,
        timeout: HttpCallTimeout,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            transport: Arc::new(OneShotHttpTransport::new(
                Arc::new(SystemResolver::new()),
                cancel,
                timeout,
                deadline,
                confinement,
            )),
        }
    }

    pub fn resolver_handle(&self) -> Arc<dyn Resolver> {
        self.transport.clone()
    }
    pub fn one_hop_handle(&self) -> Arc<dyn OneHop> {
        self.transport.clone()
    }
    pub fn provider_proxy_handle(&self, proxy: ProviderProxy) -> Arc<dyn OneHop> {
        Arc::new(self.transport.with_proxy(proxy))
    }

    pub fn begin_call(&self) -> Instant {
        self.transport.begin_call()
    }
}

/// One run's HTTP effect boundary. Construction is restricted to
/// [`crate::exec::RunEffectPorts`] or [`InferenceHttpPorts`].
#[derive(Clone)]
pub(crate) struct OneShotHttpTransport {
    resolver: Arc<dyn Resolver>,
    cancel: CancelToken,
    timeout: HttpCallTimeout,
    run_deadline: Option<Instant>,
    confinement: RunConfinement,
    proxy: Option<ProviderProxy>,
    #[cfg(test)]
    idle_limit: std::time::Duration,
}

impl OneShotHttpTransport {
    pub(crate) fn new(
        resolver: Arc<dyn Resolver>,
        cancel: CancelToken,
        timeout: HttpCallTimeout,
        run_deadline: Option<Instant>,
        confinement: RunConfinement,
    ) -> Self {
        Self {
            resolver,
            cancel,
            timeout,
            run_deadline,
            confinement,
            proxy: None,
            #[cfg(test)]
            idle_limit: STREAM_IDLE_LIMIT,
        }
    }

    fn idle_limit(&self) -> Duration {
        #[cfg(test)]
        {
            self.idle_limit
        }
        #[cfg(not(test))]
        {
            STREAM_IDLE_LIMIT
        }
    }

    pub(crate) fn with_proxy(&self, proxy: ProviderProxy) -> Self {
        let mut transport = self.clone();
        transport.proxy = Some(proxy);
        transport
    }
}

impl Resolver for OneShotHttpTransport {
    fn resolve(
        &self,
        target: NetworkTarget,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<DnsResolution, TransportError>> {
        if self.confinement.offline() {
            return Box::pin(futures::future::ready(offline_resolution(target)));
        }
        if self.cancel.is_cancelled() {
            return Box::pin(futures::future::ready(Err(definitely_unsent(
                cancellation_failure(&self.cancel),
            ))));
        }
        if deadline <= Instant::now() {
            return Box::pin(futures::future::ready(Err(definitely_unsent(
                TransportFailure::TimedOut,
            ))));
        }
        let resolver = Arc::clone(&self.resolver);
        let cancel = self.cancel.clone();
        let task = runtime_handle().spawn(async move {
            let mut resolution = Box::pin(resolver.resolve(target, deadline));
            loop {
                tokio::select! {
                    result = &mut resolution => return result,
                    _ = deadline_elapsed(deadline) => {
                        return Err(definitely_unsent(TransportFailure::TimedOut));
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(2)) => {
                        if cancel.is_cancelled() {
                            return Err(definitely_unsent(cancellation_failure(&cancel)));
                        }
                    }
                }
            }
        });
        Box::pin(async move {
            task.await.map_err(|error| {
                definitely_unsent(TransportFailure::Resolution(format!(
                    "resolver task failed: {error}"
                )))
            })?
        })
    }
}

mod browser;
mod probe;
mod proxy;
mod websocket;
pub use probe::{Layer as ProbeLayer, Reached, Unreached, probe as probe_reachability};
pub use proxy::ProviderProxy;

impl OneHop for OneShotHttpTransport {
    fn open_websocket(
        &self,
        connect: ResolvedConnect,
        request: HttpRequest,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<Box<dyn ego_core::permit::WebSocketSession>, TransportError>>
    {
        if self.proxy.is_some() {
            return Box::pin(futures::future::ready(Err(definitely_unsent(
                TransportFailure::InvalidRequest(
                    "--proxy supports provider HTTPS, not WebSocket inference".to_owned(),
                ),
            ))));
        }
        websocket::open(self, connect, request, deadline)
    }

    fn admit_mcp(&self) -> Result<(), TransportError> {
        if self.confinement.admits_mcp() {
            return Ok(());
        }
        Err(definitely_unsent(TransportFailure::Offline))
    }

    fn begin_call(&self) -> Instant {
        let now = Instant::now();
        let configured = now.checked_add(self.timeout.duration()).unwrap_or(now);
        self.run_deadline.map_or(configured, |run_deadline| {
            std::cmp::min(configured, run_deadline)
        })
    }

    fn execute(
        &self,
        connect: ResolvedConnect,
        request: HttpRequest,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<OneHopResponse, TransportError>> {
        if self.proxy.is_some()
            && (self.confinement.offline() || connect.route().scheme() != HttpScheme::Https)
        {
            let failure = if self.confinement.offline() {
                TransportFailure::Offline
            } else {
                TransportFailure::InvalidRequest(
                    "--proxy supports HTTPS provider requests only".to_owned(),
                )
            };
            return Box::pin(futures::future::ready(Err(definitely_unsent(failure))));
        }
        if self.confinement.offline() && !offline_connect_allowed(&connect) {
            return Box::pin(futures::future::ready(Err(definitely_unsent(
                TransportFailure::Offline,
            ))));
        }
        if self.cancel.is_cancelled() {
            return Box::pin(futures::future::ready(Err(definitely_unsent(
                cancellation_failure(&self.cancel),
            ))));
        }
        if &ego_core::permit::HttpRequestDigest::of(&request) != connect.request_digest() {
            return Box::pin(futures::future::ready(Err(definitely_unsent(
                TransportFailure::AuthorityMismatch,
            ))));
        }
        if deadline <= Instant::now() {
            return Box::pin(futures::future::ready(Err(definitely_unsent(
                TransportFailure::TimedOut,
            ))));
        }

        let cancel = self.cancel.clone();
        let transport = self.clone();
        let mut task = AbortOnDrop(runtime_handle().spawn(async move {
            let proxy = match &transport.proxy {
                Some(proxy) => {
                    let resolution = transport.resolve(proxy.target().clone(), deadline).await?;
                    if resolution.target() != proxy.target() {
                        return Err(definitely_unsent(TransportFailure::AuthorityMismatch));
                    }
                    let selected = resolution.addresses().first().copied().ok_or_else(|| {
                        definitely_unsent(TransportFailure::Resolution(
                            "proxy returned no addresses".to_owned(),
                        ))
                    })?;
                    Some((
                        proxy.clone(),
                        SocketAddr::new(selected, proxy.target().port()),
                    ))
                }
                None => None,
            };
            execute_one_hop(
                connect,
                request,
                cancel,
                deadline,
                proxy,
                transport.idle_limit(),
            )
            .await
        }));
        Box::pin(async move {
            (&mut task.0).await.map_err(|error| {
                possibly_sent(TransportFailure::Exchange(format!(
                    "HTTP task failed: {error}"
                )))
            })?
        })
    }
}

fn offline_resolution(target: NetworkTarget) -> Result<DnsResolution, TransportError> {
    if target.host() != "localhost" {
        return Err(definitely_unsent(TransportFailure::Offline));
    }
    DnsResolution::new(target, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
        .map_err(|error| definitely_unsent(TransportFailure::Resolution(error.to_string())))
}

fn offline_connect_allowed(connect: &ResolvedConnect) -> bool {
    let target = connect.target();
    let logical_loopback =
        target.host() == "localhost" || target.ip().is_some_and(canonical_is_loopback);
    logical_loopback && canonical_is_loopback(connect.selected())
}

fn canonical_is_loopback(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_loopback(),
        IpAddr::V6(address) => address.to_canonical().is_loopback(),
    }
}

async fn execute_one_hop(
    connect: ResolvedConnect,
    request: HttpRequest,
    cancel: CancelToken,
    deadline: Instant,
    proxy: Option<(ProviderProxy, SocketAddr)>,
    idle_limit: Duration,
) -> Result<OneHopResponse, TransportError> {
    // Resolution can consume the entire call budget; do not open a socket then.
    if cancel.is_cancelled() {
        return Err(definitely_unsent(cancellation_failure(&cancel)));
    }
    if deadline <= Instant::now() {
        return Err(definitely_unsent(TransportFailure::TimedOut));
    }
    let route = connect.route();
    let scheme = match route.scheme() {
        HttpScheme::Http => "http",
        HttpScheme::Https => "https",
    };
    let target = route.target();
    let authority = if target.host().contains(':') {
        format!("[{}]:{}", target.host(), target.port())
    } else {
        format!("{}:{}", target.host(), target.port())
    };
    let url = format!("{scheme}://{authority}{}", request.path());
    let selected = SocketAddr::new(connect.selected(), target.port());
    // The socket the OS dials: the proxy when one is configured, else the provider address.
    let dialled = DialledRoute {
        address: proxy.as_ref().map_or(selected, |(_, socket)| *socket),
        proxied: proxy.is_some(),
    };
    let builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .dns_resolver(DenyFallbackResolver)
        .resolve_to_addrs(target.host(), &[selected]);
    let builder = match proxy {
        Some((proxy, socket)) => proxy.configure(builder, socket)?,
        None => builder,
    };
    let client = builder
        .build()
        .map_err(|error| definitely_unsent(TransportFailure::InvalidRequest(error.to_string())))?;
    let outgoing = outgoing_request(&client, &request, url, connect.browser_profile())?;

    let response = wait_for_headers(
        async {
            outgoing
                .send()
                .await
                .map_err(|error| exchange_error(error, dialled))
        },
        &cancel,
        deadline,
    )
    .await?;
    let status = response.status().as_u16();
    let headers = response_headers(response.headers())?;
    if response.status().is_redirection()
        && let Some(location) = response.headers().get(reqwest::header::LOCATION)
    {
        return Ok(OneHopResponse::redirect(
            status,
            headers,
            location.as_bytes().to_vec(),
        ));
    }
    let body = response.bytes_stream().map(|item| {
        item.map(|bytes| bytes.to_vec()).map_err(|error| {
            let diagnostic = http_diagnostic(&error, ExchangePhase::Receive);
            possibly_sent(TransportFailure::ResponseBody(error_chain(
                error.without_url(),
            )))
            .with_diagnostic(diagnostic)
        })
    });
    Ok(stream_response(
        status, headers, body, cancel, deadline, idle_limit,
    ))
}

fn outgoing_request(
    client: &reqwest::Client,
    request: &HttpRequest,
    url: String,
    browser_profile: bool,
) -> Result<reqwest::RequestBuilder, TransportError> {
    if browser_profile {
        browser::admit(request)?;
    }
    let method = reqwest::Method::from_bytes(request.method().as_bytes())
        .map_err(|error| definitely_unsent(TransportFailure::InvalidRequest(error.to_string())))?;
    let mut outgoing = client.request(method, url);
    if browser_profile {
        for (name, value) in browser::navigation_headers() {
            outgoing = outgoing.header(name, value);
        }
    }
    for header in request.headers() {
        let name =
            reqwest::header::HeaderName::from_bytes(header.name().as_bytes()).map_err(|error| {
                definitely_unsent(TransportFailure::InvalidRequest(error.to_string()))
            })?;
        let value = reqwest::header::HeaderValue::from_bytes(header.value()).map_err(|error| {
            definitely_unsent(TransportFailure::InvalidRequest(error.to_string()))
        })?;
        outgoing = outgoing.header(name, value);
    }
    Ok(outgoing.body(request.body().to_vec()))
}

async fn wait_for_headers<T>(
    send: impl Future<Output = Result<T, TransportError>>,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<T, TransportError> {
    tokio::pin!(send);
    loop {
        tokio::select! {
            result = &mut send => return result,
            _ = deadline_elapsed(deadline) => {
                return Err(possibly_sent(TransportFailure::TimedOut));
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(2)) => {
                if cancel.is_cancelled() {
                    return Err(possibly_sent(cancellation_failure(cancel)));
                }
            }
        }
    }
}

fn stream_response(
    status: u16,
    headers: Vec<HttpHeader>,
    body: impl Stream<Item = Result<Vec<u8>, TransportError>> + Send + 'static,
    cancel: CancelToken,
    deadline: Instant,
    idle_limit: Duration,
) -> OneHopResponse {
    let (mut sender, receiver) = futures::channel::mpsc::channel(1);
    let task = AbortOnDrop(runtime_handle().spawn(async move {
        tokio::pin!(body);
        let idle = tokio::time::sleep(idle_limit);
        tokio::pin!(idle);
        loop {
            let next = tokio::select! {
                biased;
                item = body.next() => item,
                _ = &mut idle => {
                    let _ = sender.send(Err(possibly_sent(TransportFailure::IdleTimeout))).await;
                    return;
                }
                _ = deadline_elapsed(deadline) => {
                    let _ = sender.send(Err(possibly_sent(TransportFailure::TimedOut))).await;
                    return;
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(2)) => {
                    if cancel.is_cancelled() {
                        let _ = sender
                            .send(Err(possibly_sent(cancellation_failure(&cancel))))
                            .await;
                        return;
                    }
                    continue;
                }
            };
            match next {
                Some(Ok(chunk)) => {
                    if sender.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                    // Backpressure prevents observing incoming bytes, so do not
                    // count time blocked on the consumer as provider silence.
                    idle.as_mut()
                        .reset(tokio::time::Instant::now() + idle_limit);
                }
                Some(Err(detail)) => {
                    let _ = sender.send(Err(detail)).await;
                    return;
                }
                None => return,
            }
        }
    }));
    OneHopResponse::streaming_response(
        status,
        headers,
        Box::pin(OwnedResponseBody {
            receiver,
            _task: task,
        }),
    )
}

struct OwnedResponseBody {
    receiver: futures::channel::mpsc::Receiver<Result<Vec<u8>, TransportError>>,
    _task: AbortOnDrop<()>,
}

impl Stream for OwnedResponseBody {
    type Item = Result<Vec<u8>, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.receiver).poll_next(context)
    }
}

fn response_headers(
    headers: &reqwest::header::HeaderMap,
) -> Result<Vec<HttpHeader>, TransportError> {
    headers
        .iter()
        .map(|(name, value)| {
            HttpHeader::new(name.as_str(), value.as_bytes().to_vec()).map_err(|error| {
                possibly_sent(TransportFailure::Exchange(format!(
                    "invalid response header: {error}"
                )))
            })
        })
        .collect()
}

/// The endpoint a connect attempt dials, kept so a connect failure can be attributed.
#[derive(Clone, Copy)]
struct DialledRoute {
    address: SocketAddr,
    proxied: bool,
}

impl std::fmt::Display for DialledRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let family = if self.address.is_ipv6() {
            "IPv6"
        } else {
            "IPv4"
        };
        let proxied = if self.proxied { "yes" } else { "no" };
        write!(f, "{} ({family}, proxy: {proxied})", self.address)
    }
}

fn exchange_error(error: reqwest::Error, dialled: DialledRoute) -> TransportError {
    let builder = error.is_builder();
    let connect = error.is_connect();
    let diagnostic = http_diagnostic(
        &error,
        if connect {
            ExchangePhase::Connect
        } else {
            ExchangePhase::Send
        },
    );
    exchange_failure(error_chain(error.without_url()), connect, builder, dialled)
        .with_diagnostic(diagnostic)
}

fn http_diagnostic(error: &reqwest::Error, phase: ExchangePhase) -> TransportDiagnostic {
    let mut detail = ExchangeError::new(if error.is_timeout() {
        ExchangeErrorClass::Timeout
    } else {
        ExchangeErrorClass::Http
    });
    detail.http_status = error.status().map(|status| status.as_u16());
    let mut source: &(dyn std::error::Error + 'static) = error;
    loop {
        if let Some(io) = source.downcast_ref::<io::Error>() {
            detail.io_kind = Some(io.kind().into());
            detail.os_code = io.raw_os_error();
            detail.class = ExchangeErrorClass::Io;
        }
        if source.downcast_ref::<rustls::Error>().is_some() {
            detail.class = ExchangeErrorClass::Tls;
        }
        if let Some(next) = source.source() {
            source = next;
        } else {
            break;
        }
    }
    TransportDiagnostic {
        transport: ExchangeTransport::Http,
        phase,
        error: detail,
    }
}

fn exchange_failure(
    detail: String,
    connect: bool,
    builder: bool,
    dialled: DialledRoute,
) -> TransportError {
    let failure = if connect {
        TransportFailure::Connect(format!("dialling {dialled}: {detail}"))
    } else {
        TransportFailure::Exchange(detail)
    };
    if builder || connect {
        definitely_unsent(failure)
    } else {
        possibly_sent(failure)
    }
}

/// Request URLs can contain query secrets. Only the admitted host is added
/// by the protocol layer; retain the URL-free TCP/TLS source chain here.
fn error_chain(error: impl std::error::Error) -> String {
    let mut detail = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        use std::fmt::Write as _;
        let _ = write!(detail, ": {cause}");
        source = cause.source();
    }
    detail
}

fn definitely_unsent(failure: TransportFailure) -> TransportError {
    TransportError::definitely_unsent(failure)
}

fn possibly_sent(failure: TransportFailure) -> TransportError {
    TransportError::possibly_sent(failure)
}

fn cancellation_failure(cancel: &CancelToken) -> TransportFailure {
    match cancel.cause() {
        Some(ego_core::event::domain::CancelCause::Timeout) => TransportFailure::TimedOut,
        _ => TransportFailure::Cancelled,
    }
}

async fn deadline_elapsed(deadline: Instant) {
    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
struct DenyFallbackResolver;

const DNS_FALLBACK_REFUSAL: &str = "DNS fallback is outside one-shot connect authority";

impl reqwest::dns::Resolve for DenyFallbackResolver {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            Err(Box::new(io::Error::other(DNS_FALLBACK_REFUSAL))
                as Box<dyn std::error::Error + Send + Sync>)
        })
    }
}

#[cfg(test)]
mod tests;

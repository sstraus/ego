//! Codex continuation, pinned to Pi 4954d760504c11df9b2cbdc040346107b6a8153d,
//! packages/ai/src/api/openai-codex-responses.ts:1426-1478.
//! Retain only successful connection-local state; durable reasoning uses core history.
use std::{collections::BTreeSet, sync::Arc, time::Duration};

use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::generator::exchange::{ExchangePhase, ExchangeTransport};
use ego_core::permit::{TransportError, TransportFailure};
use ego_core::usage::CacheTransport;
use futures::{
    StreamExt,
    future::{Either, select},
    lock::{Mutex, OwnedMutexGuard},
    stream,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::{self, Instant};

use crate::http::{
    AdmittedHttpProfile, ByteStream, Http, HttpError, HttpRequest, HttpResponse, HttpWebSocket,
};

const GENERATION_PROGRESS_TIMEOUT: Duration = Duration::from_secs(120);
// Retire completed connections before the observed one-minute stale-socket failures.
const CONNECTION_REUSE_IDLE_LIMIT: Duration = Duration::from_secs(45);

#[derive(Default)]
pub(crate) struct Session {
    socket: Option<(Box<dyn HttpWebSocket>, Instant)>,
    continuation: Option<Continuation>,
    // Provider-rejected sealed state stays in the transcript, not subsequent requests.
    rejected_reasoning: BTreeSet<String>,
    session_id: Option<ego_core::event::id::SessionId>,
    /// Headers of the handshake that opened `socket`; the transport refuses any other.
    handshake: Vec<ego_core::permit::HttpHeader>,
}

impl Session {
    pub(crate) fn release_idle_connection(&mut self, session: ego_core::event::id::SessionId) {
        if self.session_id == Some(session) {
            self.socket = None;
            self.continuation = None;
        }
    }

    fn bind_session(&mut self, session_id: Option<ego_core::event::id::SessionId>) {
        if session_id.is_none() || self.session_id != session_id {
            self.socket = None;
            self.continuation = None;
            self.rejected_reasoning.clear();
        }
        self.session_id = session_id;
    }
}

/// Where in-stream quota is published: the provider row and credential fingerprint.
pub(crate) struct Quota {
    pub(crate) provider: String,
    pub(crate) credential: String,
}

struct Continuation {
    body: Value,
    baseline: Vec<Value>,
    response_id: String,
    // One full request re-establishes the prefix; the next response decides again.
    force_full: bool,
}

fn without_input(mut body: Value) -> Value {
    body.as_object_mut()
        .expect("Codex body object")
        .remove("input");
    body.as_object_mut().unwrap().remove("previous_response_id");
    body
}

impl Continuation {
    fn request(&self, body: &Value) -> Value {
        let mut next = body.clone();
        if !self.force_full
            && without_input(body.clone()) == without_input(self.body.clone())
            && let Some(input) = body["input"].as_array()
            && input.starts_with(&self.baseline)
        {
            next["input"] = json!(input[self.baseline.len()..]);
            next["previous_response_id"] = json!(self.response_id);
        }
        next
    }
}

fn normalize_output(output: &[Value]) -> Option<Vec<Value>> {
    let mut items = Vec::new();
    for item in output {
        match item["type"].as_str()? {
            "reasoning" => {
                if item["encrypted_content"].is_string() {
                    items.push(json!({"type":"reasoning", "id":item["id"], "encrypted_content":item["encrypted_content"], "summary":item.get("summary").cloned().unwrap_or(json!([]))}));
                }
            }
            // The form the next request replays, so the baseline is its prefix.
            "message" | "web_search_call" => {
                items.extend(crate::wire::responses_search::output_item(item));
            }
            "function_call" => items.push(json!({"type":"function_call","call_id":item["call_id"],"name":item["name"],"arguments":item["arguments"]})),
            _ => return None,
        }
    }
    Some(items)
}

fn input_prefix_digests(body: &Value) -> Vec<String> {
    input_prefix_digests_with_update(body, |prefix, bytes| prefix.update(bytes))
}

fn input_prefix_digests_with_update(
    body: &Value,
    mut update: impl FnMut(&mut Sha256, &[u8]),
) -> Vec<String> {
    let mut prefix = Sha256::new();
    body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            update(
                &mut prefix,
                &serde_json::to_vec(item).expect("Codex JSON serializes"),
            );
            ego_core::digest::lower_hex(&prefix.clone().finalize())
        })
        .collect()
}

// Allowlist routing metadata only: never hash or log authorization/account headers.
fn fingerprint(request: &HttpRequest, body: &Value, transport: &str) {
    if !tracing::enabled!(target: "ego_ai::codex_session", tracing::Level::DEBUG) {
        return;
    }
    let mut settings = without_input(body.clone());
    settings
        .as_object_mut()
        .expect("Codex body object")
        .remove("type");
    let prefix_digests = input_prefix_digests(body);
    let routing: Vec<_> = request
        .headers
        .iter()
        .filter(|header| {
            matches!(
                header.name(),
                "session-id"
                    | "session_id"
                    | "thread-id"
                    | "x-client-request-id"
                    | "openai-beta"
                    | "x-codex-routing-hint"
                    | "x-codex-turn-state"
            )
        })
        .map(|header| (header.name(), ego_core::digest::sha256_hex(header.value())))
        .collect();
    tracing::debug!(
        target: "ego_ai::codex_session",
        transport,
        request_digest = %ego_core::digest::sha256_hex(&serde_json::to_vec(body).expect("Codex JSON serializes")),
        settings_digest = %ego_core::digest::sha256_hex(&serde_json::to_vec(&settings).expect("Codex JSON serializes")),
        prompt_cache_key_digest = ?body["prompt_cache_key"].as_str().map(|key| ego_core::digest::sha256_hex(key.as_bytes())),
        routing_header_digests = ?routing,
        input_prefix_digests = ?prefix_digests,
        "Codex transport fingerprint"
    );
}

fn invalid() -> HttpError {
    HttpError::transport(
        TransportError::definitely_unsent(TransportFailure::AuthorityMismatch),
        None,
        None,
    )
}

pub(crate) async fn execute(
    session: Arc<Mutex<Session>>,
    http: Arc<dyn Http>,
    profile: AdmittedHttpProfile,
    mut request: HttpRequest,
    session_id: Option<ego_core::event::id::SessionId>,
    quota: Quota,
    failure_events: futures::channel::mpsc::UnboundedSender<ego_core::generator::port::AiEvent>,
) -> Result<(HttpResponse, CacheTransport), HttpError> {
    let mut owner = session.lock_owned().await;
    owner.bind_session(session_id);
    let mut body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or_default())
        .map_err(|_| invalid())?;
    if let Some(input) = body["input"].as_array_mut() {
        input.retain(|item| {
            item["type"] != "reasoning"
                || !item["id"]
                    .as_str()
                    .is_some_and(|id| owner.rejected_reasoning.contains(id))
        });
    }
    if !owner.rejected_reasoning.is_empty() {
        request.body = Some(serde_json::to_vec(&body).expect("Codex JSON serializes"));
    }
    fingerprint(&request, &body, "websocket_attempt");
    let host = request.url.host_str().unwrap_or_default().to_owned();
    let fallback = HttpRequest {
        url: request.url.clone(),
        method: request.method,
        headers: request.headers.clone(),
        body: request.body.clone(),
    };
    request
        .headers
        .retain(|header| !matches!(header.name(), "content-type" | "accept" | "openai-beta"));
    request.headers.push(crate::http::public_header(
        "openai-beta",
        b"responses_websockets=2026-02-06".to_vec(),
    ));
    // The routing headers follow the prefix cache key, which changes with the system
    // text, model or tools. A socket opened with other headers cannot carry this request.
    if owner.handshake != request.headers {
        owner.socket = None;
    }
    // Taking the connection makes cancellation/drop fail closed: no partial response can be reused.
    let reusable = owner
        .socket
        .take()
        .filter(|(_, completed_at)| completed_at.elapsed() < CONNECTION_REUSE_IDLE_LIMIT);
    let socket_reused = reusable.is_some();
    let mut socket = match reusable {
        Some((socket, _)) => socket,
        None => {
            owner.continuation = None;
            owner.handshake = request.headers.clone();
            let prepared = profile
                .prepare(
                    request.url.clone(),
                    request.to_core().map_err(|_| invalid())?,
                )
                .map_err(|_| invalid())?;
            match http.open_websocket(prepared).await {
                Ok(socket) => socket,
                Err(error)
                    if error.delivery() == DeliveryCertainty::DefinitelyUnsent
                        && matches!(error.failure(), TransportFailure::Connect(_)) =>
                {
                    fingerprint(&fallback, &body, "http");
                    drop(owner);
                    return profile
                        .execute(http.as_ref(), fallback)
                        .await
                        .map(|response| (response, CacheTransport::HttpFull));
                }
                Err(error) => {
                    return Err(
                        HttpError::transport(error, Some(&host), None).with_exchange(
                            ExchangeTransport::WebSocket,
                            ExchangePhase::Handshake,
                            crate::http::diagnostics::parsed_request(
                                request.body.as_deref().unwrap_or_default().len(),
                                Some(&body),
                            ),
                        ),
                    );
                }
            }
        }
    };
    let mut outgoing = owner
        .continuation
        .take()
        .map_or_else(|| body.clone(), |prior| prior.request(&body));
    // Diagnostic evidence contains hashes only, never prompt text or transport headers.
    if tracing::enabled!(target: "ego_ai::codex_session", tracing::Level::DEBUG) {
        let prefix_digests = input_prefix_digests(&body);
        let mut settings = body.clone();
        settings
            .as_object_mut()
            .expect("Codex request object")
            .remove("input");
        tracing::debug!(
            target: "ego_ai::codex_session",
            socket_reused,
            settings_digest = %ego_core::digest::sha256_hex(
                &serde_json::to_vec(&settings).expect("Codex JSON serializes")
            ),
            input_prefix_digests = ?prefix_digests,
            outgoing_digest = %ego_core::digest::sha256_hex(
                &serde_json::to_vec(&outgoing).expect("Codex JSON serializes")
            ),
            "Codex request fingerprint evidence"
        );
    }
    tracing::debug!(
        target: "ego_ai::codex_session",
        incremental = outgoing.get("previous_response_id").is_some(),
        full_input_items = body["input"].as_array().map_or(0, Vec::len),
        sent_input_items = outgoing["input"].as_array().map_or(0, Vec::len),
        "sending Codex WebSocket generation"
    );
    outgoing["type"] = json!("response.create");
    request.body = Some(serde_json::to_vec(&outgoing).expect("Codex JSON serializes"));
    let prepared = profile
        .prepare(
            request.url.clone(),
            request.to_core().map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
    fingerprint(&request, &outgoing, "websocket");
    let metrics = crate::http::diagnostics::parsed_request(
        request.body.as_deref().unwrap_or_default().len(),
        Some(&outgoing),
    );
    socket.send(prepared).await.map_err(|error| {
        HttpError::transport(error, Some(&host), None).with_exchange(
            ExchangeTransport::WebSocket,
            ExchangePhase::Send,
            metrics,
        )
    })?;
    // The send succeeded with this exact rewritten body on the selected socket.
    let transport = if outgoing.get("previous_response_id").is_some() {
        CacheTransport::WebSocketContinuation
    } else if socket_reused {
        CacheTransport::WebSocketReusedFull
    } else {
        CacheTransport::WebSocketFresh
    };
    let chunks = response_chunks(
        owner,
        socket,
        body,
        host,
        move |event| http.observe_rate_limit_event(&quota.provider, &quota.credential, event),
        GENERATION_PROGRESS_TIMEOUT,
        Some(Box::new(move |close_code| {
            use ego_core::generator::exchange::{
                ExchangeError, ExchangeErrorClass, ExchangeFailure, TransportDiagnostic,
            };
            let mut error = ExchangeError::new(ExchangeErrorClass::Closed);
            error.close_code = close_code;
            let _ = failure_events.unbounded_send(
                ego_core::generator::port::AiEvent::ExchangeFailed(ExchangeFailure {
                    transport: TransportDiagnostic {
                        transport: ExchangeTransport::WebSocket,
                        phase: ExchangePhase::Receive,
                        error,
                    },
                    request: metrics,
                }),
            );
        })),
    )
    .map(move |chunk| {
        chunk.map_err(|error| {
            error.with_exchange(
                ExchangeTransport::WebSocket,
                ExchangePhase::Receive,
                metrics,
            )
        })
    });
    Ok((
        HttpResponse {
            status: 200,
            headers: vec![],
            body: chunks.boxed(),
        },
        transport,
    ))
}

fn generation_progress(event: &Value) -> bool {
    match event["type"].as_str() {
        Some(
            "response.output_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.function_call_arguments.delta"
            | "response.refusal.delta",
        ) => event["delta"]
            .as_str()
            .is_some_and(|delta| !delta.is_empty()),
        Some("response.output_text.done") => {
            event["text"].as_str().is_some_and(|text| !text.is_empty())
        }
        // Per-search milestones, not the response-level in_progress control.
        Some(
            "response.web_search_call.in_progress"
            | "response.web_search_call.searching"
            | "response.web_search_call.completed",
        ) => event["item_id"].as_str().is_some_and(|id| !id.is_empty()),
        Some("response.output_item.added" | "response.output_item.done") => {
            event["item"]["type"].is_string()
        }
        Some(
            "response.content_part.added"
            | "response.content_part.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done",
        ) => event["part"]["type"].is_string(),
        _ => false,
    }
}

fn response_chunks(
    owner: OwnedMutexGuard<Session>,
    socket: Box<dyn HttpWebSocket>,
    body: Value,
    host: String,
    observe_quota: impl Fn(&Value) + Send + 'static,
    progress_timeout: Duration,
    on_close: Option<Box<dyn FnOnce(Option<u16>) + Send>>,
) -> ByteStream {
    let progress = Box::pin(time::sleep(progress_timeout));
    stream::unfold(
        Some((
            owner,
            socket,
            body,
            host,
            progress,
            observe_quota,
            on_close,
            Vec::new(),
        )),
        move |state| async move {
            let (
                mut owner,
                mut socket,
                body,
                host,
                mut progress,
                observe_quota,
                on_close,
                mut output,
            ) = state?;
            // Poll progress first: even a constantly ready stream of metadata must not starve it.
            let received = match select(progress.as_mut(), socket.receive()).await {
                Either::Left(_) => {
                    return Some((
                        Err(HttpError::codex_generation_stall(host, progress_timeout)),
                        None,
                    ));
                }
                Either::Right((received, _)) => received,
            };
            match received {
                Ok(Some(bytes)) => {
                    let event: Value = match serde_json::from_slice(&bytes) {
                        Ok(value) => value,
                        Err(_) => {
                            return Some((
                                Err(HttpError::transport(
                                    TransportError::possibly_sent(TransportFailure::ResponseBody(
                                        "invalid Codex WebSocket JSON".into(),
                                    )),
                                    Some(&host),
                                    None,
                                )),
                                None,
                            ));
                        }
                    };
                    if generation_progress(&event) {
                        progress.as_mut().reset(Instant::now() + progress_timeout);
                    }
                    if event["type"] == "codex.rate_limits" {
                        observe_quota(&event);
                    }
                    if event["type"] == "response.output_item.done" {
                        output.push(event["item"].clone());
                    }
                    let mut sse = b"data: ".to_vec();
                    sse.extend_from_slice(&bytes);
                    sse.extend_from_slice(b"\n\n");
                    let terminal = matches!(
                        event["type"].as_str(),
                        Some(
                            "response.completed"
                                | "response.incomplete"
                                | "response.failed"
                                | "error"
                        )
                    );
                    if terminal {
                        let mut force_full = false;
                        if event["type"] == "response.completed"
                            && let Some(items) =
                                event["response"]["input_transformations"].as_array()
                        {
                            for item in items {
                                if item["type"] == "reasoning"
                                    && item["action"] == "removed"
                                    && item["reason"] == "prefix_mismatch"
                                {
                                    force_full = true;
                                    if let Some(id) = item["id"].as_str() {
                                        owner.rejected_reasoning.insert(id.to_owned());
                                    }
                                }
                            }
                        }
                        if event["type"] == "response.completed"
                            && event["response"]["status"] == "completed"
                            && let Some(id) = event["response"]["id"].as_str()
                            // ChatGPT sends `output: []` here; its items arrive only in the
                            // `output_item.done` events. A baseline without them sends the
                            // items again beside the response ID that already holds them.
                            && let Some(output) = normalize_output(
                                event["response"]["output"]
                                    .as_array()
                                    .filter(|items| !items.is_empty())
                                    .unwrap_or(&output),
                            )
                        {
                            // Fresh annotated search output needs one explicit replay before
                            // continuation. Old citations in the prefix do not disable it.
                            // The provider's nested-field cause remains unknown (#1581-fcae).
                            force_full |=
                                output.iter().any(|item| item["type"] == "web_search_call")
                                    && output.iter().any(|item| {
                                        item["type"] == "message"
                                            && item["content"].as_array().is_some_and(|parts| {
                                                parts.iter().any(|part| {
                                                    part["annotations"].as_array().is_some_and(
                                                        |annotations| !annotations.is_empty(),
                                                    )
                                                })
                                            })
                                    });
                            let mut baseline =
                                body["input"].as_array().cloned().unwrap_or_default();
                            baseline.extend(output);
                            owner.continuation = Some(Continuation {
                                body,
                                baseline,
                                response_id: id.into(),
                                force_full,
                            });
                            owner.socket = Some((socket, Instant::now()));
                        }
                        Some((Ok(bytes::Bytes::from(sse)), None))
                    } else {
                        Some((
                            Ok(bytes::Bytes::from(sse)),
                            Some((
                                owner,
                                socket,
                                body,
                                host,
                                progress,
                                observe_quota,
                                on_close,
                                output,
                            )),
                        ))
                    }
                }
                Ok(None) => {
                    if let Some(observe) = on_close {
                        observe(socket.close_code());
                    }
                    None
                }
                Err(error) => Some((Err(HttpError::transport(error, Some(&host), None)), None)),
            }
        },
    )
    .boxed()
}

#[cfg(test)]
mod idle_tests;
#[cfg(test)]
mod reasoning_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_prefix_hashing_scales_with_input_bytes() {
        let fixture = |count| json!({"input":vec![json!({"role":"tool","content":"x"}); count]});
        let mut measured = Vec::new();
        for (count, expected_bytes) in [(32, 928), (256, 7424)] {
            let body = fixture(count);
            let mut hashed_bytes = 0;
            let digests = input_prefix_digests_with_update(&body, |prefix, bytes| {
                hashed_bytes += bytes.len();
                prefix.update(bytes);
            });
            // Rehashing every accumulated prefix preserves these digests but
            // feeds quadratic bytes into the hasher instead of one item each.
            assert_eq!(digests, input_prefix_digests(&body));
            assert_eq!(digests.len(), count);
            for prefix in [1, 17, count] {
                assert_eq!(
                    digests[prefix - 1],
                    ego_core::digest::sha256_hex(
                        &br#"{"role":"tool","content":"x"}"#.repeat(prefix)
                    )
                );
            }
            assert_eq!(hashed_bytes, expected_bytes);
            measured.push(hashed_bytes);
        }
        assert_eq!(measured, vec![928, 7424]);
    }

    fn body() -> Value {
        json!({"model":"codex", "prompt_cache_key":"lineage-a", "input":[{"role":"user","content":"read"}], "store":false, "reasoning":{"effort":"none"}})
    }
    fn prior() -> Continuation {
        let body = body();
        let mut baseline = body["input"].as_array().unwrap().clone();
        baseline
            .push(json!({"type":"function_call","call_id":"c1","name":"read","arguments":"{}"}));
        Continuation {
            body,
            baseline,
            response_id: "resp_1".into(),
            force_full: false,
        }
    }

    // The adapter's receive port has already removed Ping/Pong. This owned test port
    // never closes and emits only the control event types from the recorded trace.
    struct ControlOnlySocket {
        dropped: Arc<std::sync::atomic::AtomicBool>,
        next: usize,
        frames: Vec<Vec<u8>>,
    }

    impl HttpWebSocket for ControlOnlySocket {
        fn send(
            &mut self,
            _: crate::http::PreparedHttpCall,
        ) -> futures::future::BoxFuture<'_, Result<(), TransportError>> {
            panic!("an active response stream must not resend")
        }

        fn receive(
            &mut self,
        ) -> futures::future::BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
            let bytes = self.frames[self.next % self.frames.len()].clone();
            self.next += 1;
            let yield_now = self.next.is_multiple_of(128);
            Box::pin(async move {
                // Let the outer harness run if a regression keeps receiving forever.
                if yield_now {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Ok(Some(bytes))
            })
        }
    }

    impl Drop for ControlOnlySocket {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn control_only_progress_deadline_closes_socket_and_reports_retryable_idle() {
        use crate::wire::{WireFormat, openai_codex_responses::OpenAiCodexResponses};
        use ego_core::generator::{
            port::AiEvent,
            types::{ErrorKind, StopReason},
        };
        use std::sync::atomic::{AtomicBool, Ordering};

        let capture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/subscription_quota/openai-codex-websocket.json"
        ))
        .unwrap();
        let frames = capture["event_types_in_order"]
            .as_array()
            .unwrap()
            .iter()
            .take_while(|kind| kind.as_str() != Some("response.output_item.added"))
            .map(|kind| serde_json::to_vec(&json!({"type":kind})).unwrap())
            .collect();
        let dropped = Arc::new(AtomicBool::new(false));
        let socket = ControlOnlySocket {
            dropped: dropped.clone(),
            next: 0,
            frames,
        };
        let session = Arc::new(Mutex::new(Session::default()));
        let started = tokio::time::Instant::now();
        let chunks = response_chunks(
            session.clone().lock_owned().await,
            Box::new(socket),
            body(),
            "example.invalid".into(),
            |_| {},
            Duration::from_millis(25),
            None,
        );
        let response = HttpResponse {
            status: 200,
            headers: vec![],
            body: chunks,
        };
        let decoded = OpenAiCodexResponses.decode(Ok(response), None).fuse();
        // Bound a regression that otherwise reads an infinite control stream.
        let events = futures::future::select(
            Box::pin(tokio::time::sleep(Duration::from_millis(100))),
            decoded.take(8).collect::<Vec<_>>(),
        )
        .await;
        let Either::Right((events, _)) = events else {
            panic!("control events renewed or starved the generation deadline");
        };
        assert!(started.elapsed() >= Duration::from_millis(25));
        assert!(events.iter().any(|event| matches!(
            event,
            AiEvent::DeliveryObserved(DeliveryCertainty::PossiblySent)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AiEvent::Error {
                kind: ErrorKind::IdleTimeout,
                message,
            } if message.contains("no generation progress")
        )));
        assert!(events.iter().all(|event| !matches!(event,
            AiEvent::LocalFailure { cause } if cause.contains("Retry manually")
        )));
        assert!(matches!(
            events.last(),
            Some(AiEvent::Stop(StopReason::Error))
        ));
        assert!(dropped.load(Ordering::Relaxed));
        assert!(session.lock().await.socket.is_none());
    }

    struct PacedOutputSocket {
        next: std::vec::IntoIter<Value>,
    }

    impl HttpWebSocket for PacedOutputSocket {
        fn send(
            &mut self,
            _: crate::http::PreparedHttpCall,
        ) -> futures::future::BoxFuture<'_, Result<(), TransportError>> {
            panic!("an active response stream must not resend")
        }

        fn receive(
            &mut self,
        ) -> futures::future::BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
            let bytes = self
                .next
                .next()
                .map(|event| serde_json::to_vec(&event).unwrap());
            Box::pin(async move {
                time::sleep(Duration::from_millis(150)).await;
                Ok(bytes)
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reasoning_output_and_search_progress_renew_websocket_deadline_until_completion() {
        use crate::wire::{WireFormat, openai_codex_responses::OpenAiCodexResponses};
        use ego_core::generator::{port::AiEvent, types::StopReason};

        // The owned receive port paces supported decoder event shapes. Each gap is
        // below the deadline, but two consecutive gaps without renewal exceed it.
        let socket = PacedOutputSocket {
            next: vec![
                json!({"type":"response.reasoning_summary_text.delta", "delta":"thinking"}),
                json!({"type":"response.output_text.delta", "delta":"done"}),
                json!({"type":"response.output_text.done", "text":"done", "item_id":"msg_1", "output_index":0, "content_index":0, "sequence_number":2}),
                json!({"type":"response.web_search_call.in_progress", "item_id":"ws_1", "output_index":1, "sequence_number":3}),
                json!({"type":"response.web_search_call.searching", "item_id":"ws_1", "output_index":1, "sequence_number":4}),
                json!({"type":"response.web_search_call.completed", "item_id":"ws_1", "output_index":1, "sequence_number":5}),
                json!({"type":"response.completed", "response":{"id":"resp_progress", "status":"completed", "output":[]}}),
            ]
            .into_iter(),
        };
        let session = Arc::new(Mutex::new(Session::default()));
        let chunks = response_chunks(
            session.clone().lock_owned().await,
            Box::new(socket),
            body(),
            "example.invalid".into(),
            |_| {},
            Duration::from_millis(270),
            None,
        );
        let response = HttpResponse {
            status: 200,
            headers: vec![],
            body: chunks,
        };
        let events: Vec<_> = OpenAiCodexResponses
            .decode(Ok(response), None)
            .collect()
            .await;
        assert!(
            events.iter().any(
                |event| matches!(event, AiEvent::ReasoningDelta { text } if text == "thinking")
            )
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AiEvent::TextDelta { text } if text == "done"))
        );
        assert!(matches!(
            events.last(),
            Some(AiEvent::Stop(StopReason::Stop))
        ));
        assert!(session.lock().await.socket.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_terminal_frame_stops_without_another_socket_read() {
        use crate::wire::{WireFormat, openai_codex_responses::OpenAiCodexResponses};
        use ego_core::generator::{port::AiEvent, types::StopReason};

        let socket = PacedOutputSocket {
            next: vec![json!({"type":"response.incomplete", "response":{"status":"incomplete"}})]
                .into_iter(),
        };
        let session = Arc::new(Mutex::new(Session::default()));
        let start = Instant::now();
        let body = response_chunks(
            session.clone().lock_owned().await,
            Box::new(socket),
            body(),
            "example.invalid".into(),
            |_| {},
            Duration::from_secs(2),
            None,
        );
        let events: Vec<_> = OpenAiCodexResponses
            .decode(
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![],
                    body,
                }),
                None,
            )
            .collect()
            .await;
        assert!(start.elapsed() < Duration::from_millis(250));
        assert!(matches!(
            events.last(),
            Some(AiEvent::Stop(StopReason::Length))
        ));
        assert!(session.lock().await.socket.is_none());
    }

    #[test]
    fn meaningful_output_and_reasoning_count_but_empty_deltas_do_not() {
        for kind in [
            "response.output_text.delta",
            "response.reasoning_summary_text.delta",
            "response.reasoning_text.delta",
            "response.function_call_arguments.delta",
        ] {
            assert!(
                generation_progress(&json!({"type":kind,"delta":"x"})),
                "{kind}"
            );
            assert!(
                !generation_progress(&json!({"type":kind,"delta":""})),
                "{kind}"
            );
        }
    }

    #[test]
    fn second_tool_result_sends_suffix_instead_of_full_history() {
        let prior = prior();
        let result = json!({"type":"function_call_output","call_id":"c1","output":"ok"});
        let mut next = body();
        next["input"] = json!([prior.baseline.clone(), vec![result.clone()]].concat());
        let sent = prior.request(&next);
        assert_eq!(sent["previous_response_id"], "resp_1");
        assert_eq!(sent["input"], json!([result]));
    }

    #[test]
    fn fork_compaction_model_and_settings_changes_never_reuse_continuation() {
        let prior = prior();
        let mut next = body();
        next["input"] = json!(prior.baseline);
        for (key, value) in [
            ("prompt_cache_key", json!("fork")),
            ("model", json!("other")),
            ("store", json!(true)),
            ("input", json!([{"role":"user","content":"checkpoint"}])),
        ] {
            let mut changed = next.clone();
            changed[key] = value;
            assert_eq!(
                prior.request(&changed),
                changed,
                "must send full request after {key} changes"
            );
        }
    }
    #[test]
    fn fork_identity_invalidates_continuation_even_with_identical_cache_root_and_history() {
        let parent = ego_core::event::id::SessionId::new();
        let fork = ego_core::event::id::SessionId::new();
        let mut session = Session {
            session_id: Some(parent),
            continuation: Some(prior()),
            rejected_reasoning: BTreeSet::new(),
            socket: None,
            handshake: Vec::new(),
        };
        session.bind_session(Some(parent));
        assert!(session.continuation.is_some());
        session.bind_session(Some(fork));
        assert!(
            session.continuation.is_none(),
            "fork must not inherit the parent's response ID"
        );
        session.continuation = Some(prior());
        session.bind_session(None);
        assert!(
            session.continuation.is_none(),
            "unidentified requests must not reuse state"
        );
        assert!(
            Session::default().continuation.is_none(),
            "resume starts without connection-scoped state"
        );
    }
}

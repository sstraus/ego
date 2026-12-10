use std::sync::Arc;
use std::time::Duration;

use ego_core::config::{
    ConfigLayer, McpConfigProvenance, McpServerConfig, McpServerName, ResolvedMcpEntry, Source,
    Trust, resolve,
};
use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::permit::SpawnSpec;
use ego_mcp::{
    McpAcpEffects, McpDuplexEffects, McpDuplexEffectsFactory, McpError, McpFailure, McpFuture,
    McpHttpEffects, McpHttpEnd, McpHttpResponse, McpHttpSettlement, McpRegistryCandidate,
    McpRegistryRefresh, McpRegistryRuntime, McpRequestId, McpServerAdmission, McpTransportMaterial,
    PreparedMcpHttpCall, RegistryScope, RegistryTrigger,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{CaptureStore, FixedClock, FixedResumeKey, Journal, RegistryJournal};

#[derive(Default)]
struct DiscoveryHttp {
    started: Arc<Notify>,
    cancel: CancellationToken,
}

impl McpHttpEffects for DiscoveryHttp {
    fn execute(
        &self,
        call: PreparedMcpHttpCall,
    ) -> McpFuture<'static, Result<McpHttpResponse, McpError>> {
        assert_eq!(call.request().method(), "GET", "legacy SSE discovery");
        let started = Arc::clone(&self.started);
        let cancel = self.cancel.clone();
        Box::pin(async move {
            started.notify_one();
            cancel.cancelled().await;
            Err(McpError::with_delivery(
                McpFailure::Cancelled,
                "fixture HTTP discovery interrupted",
                DeliveryCertainty::PossiblySent,
            ))
        })
    }

    fn cancel(&self, id: McpRequestId) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        Box::pin(async move {
            McpHttpSettlement::new(id, McpHttpEnd::Cancelled, DeliveryCertainty::PossiblySent)
        })
    }

    fn timeout(
        &self,
        _id: McpRequestId,
    ) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        panic!("discovery must be cancelled before the deadline")
    }

    fn settle(&self, _id: McpRequestId) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        panic!("cancelled discovery must not complete")
    }
}

struct NoStdio;

impl McpDuplexEffectsFactory for NoStdio {
    fn create(
        &self,
        _server: McpServerName,
        _spec: SpawnSpec,
    ) -> Result<Box<dyn McpDuplexEffects>, McpError> {
        panic!("HTTP discovery must not spawn a process")
    }
}

fn refresh(config: &str, material: McpTransportMaterial) -> McpRegistryRefresh {
    let layer = ConfigLayer::parse(Source::User, config).expect("MCP configuration");
    let config = resolve(&[layer], Trust::Trusted, None).expect("resolved configuration");
    let (name, entry) = config.mcp.entries().iter().next().expect("MCP entry");
    let ResolvedMcpEntry::Configured {
        server, provenance, ..
    } = entry
    else {
        panic!("expected configured MCP server");
    };
    let admission =
        McpServerAdmission::new(name.clone(), server.clone(), material).expect("server admission");
    McpRegistryRefresh::new(
        vec![McpRegistryCandidate::ready(
            Arc::new(admission),
            provenance.clone(),
        )],
        RegistryTrigger::Reload,
        RegistryScope::All,
    )
    .expect("registry refresh")
}

// Catches: the registry reports a cancelled discovery as an invalid configuration
// in the context notes supplied to the model.
#[tokio::test]
async fn cancelled_mcp_admission_reaches_the_model_with_retry_guidance() {
    let refresh = refresh(
        "[mcp.servers.alpha]\ntransport='http'\nurl='https://alpha.example.test/sse'\nprofile='legacy-sse'\n",
        McpTransportMaterial::http(Vec::new()),
    );
    let http = Arc::new(DiscoveryHttp::default());
    let runtime = McpRegistryRuntime::new(
        Arc::new(RegistryJournal::default()),
        Arc::new(Journal::default()),
        Arc::new(CaptureStore::default()),
        http.clone(),
        Arc::new(NoStdio),
        Arc::new(FixedResumeKey),
        Arc::new(FixedClock),
        4096,
        Duration::from_secs(5),
        false,
    )
    .expect("MCP runtime");
    let registry = runtime.controller();
    let cancel_discovery = async {
        tokio::time::timeout(Duration::from_secs(5), http.started.notified())
            .await
            .expect("discovery reached HTTP transport");
        http.cancel.cancel();
    };

    let (result, ()) = tokio::join!(registry.reconcile(refresh), cancel_discovery);
    let publication = result.expect("publish admission outcome");
    let notes = registry.admitted_tools().context_notes();
    assert_eq!(
        notes,
        [
            "MCP server 'alpha' could not complete connection and discovery: connecting to the server was cancelled; inspect with 'ego mcp ls' before retrying discovery. No tool call was attempted by this check. Do not use tools from this server until it connects successfully."
        ]
    );
    assert!(publication.admitted_servers().is_empty());
}

struct DeniedStdio;

impl McpDuplexEffectsFactory for DeniedStdio {
    fn create(
        &self,
        _server: McpServerName,
        _spec: SpawnSpec,
    ) -> Result<Box<dyn McpDuplexEffects>, McpError> {
        Err(McpError::new(
            McpFailure::Authority,
            "private transport authority detail",
        ))
    }
}

// Catches: a stdio transport authority refusal becomes invalid configuration.
#[tokio::test]
async fn stdio_admission_authority_refusal_reaches_the_model() {
    let refresh = refresh(
        "[mcp.servers.alpha]\ntransport='stdio'\ncommand='fixture-server'\n",
        McpTransportMaterial::stdio(Vec::new()),
    );
    let runtime = McpRegistryRuntime::new(
        Arc::new(RegistryJournal::default()),
        Arc::new(Journal::default()),
        Arc::new(CaptureStore::default()),
        Arc::new(DiscoveryHttp::default()),
        Arc::new(DeniedStdio),
        Arc::new(FixedResumeKey),
        Arc::new(FixedClock),
        4096,
        Duration::from_secs(5),
        false,
    )
    .expect("MCP runtime");
    let registry = runtime.controller();
    registry
        .reconcile(refresh)
        .await
        .expect("admission outcome");
    let status = registry.status();
    let diagnostic = status.servers()[0].diagnostic().expect("authority refusal");
    assert_eq!(diagnostic.failure(), McpFailure::Authority);
    let note = registry.admitted_tools().context_notes().join("\n");
    assert!(
        note.contains("MCP server 'alpha' could not complete connection and discovery"),
        "{note}"
    );
    assert!(note.contains("blocked by the current policy"), "{note}");
    assert!(note.contains("before retrying"), "{note}");
    assert!(
        !note.contains("private transport authority detail"),
        "{note}"
    );
}

struct RefusedAcpDiscovery;

impl McpAcpEffects for RefusedAcpDiscovery {
    fn connect(&self, server_id: String) -> McpFuture<'static, Result<String, McpError>> {
        assert_eq!(server_id, "fixture");
        Box::pin(async { Ok("host-connection".to_owned()) })
    }

    fn request(
        &self,
        connection_id: String,
        method: String,
        _params: Option<serde_json::Map<String, serde_json::Value>>,
        _tool_call: Option<String>,
    ) -> McpFuture<'static, Result<serde_json::Value, McpError>> {
        assert_eq!(connection_id, "host-connection");
        assert_eq!(method, "server/discover");
        Box::pin(async {
            Err(McpError::new(
                McpFailure::Protocol,
                "private detail from the ACP host",
            ))
        })
    }

    fn notify(
        &self,
        _connection_id: String,
        _method: String,
        _params: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), McpError> {
        unreachable!("refused discovery cannot notify the host")
    }

    fn disconnect(&self, connection_id: &str) {
        assert_eq!(connection_id, "host-connection");
    }

    fn commit(&self, _id: &str, _resources: Vec<(&'static str, String)>) {
        unreachable!("refused discovery cannot publish resources")
    }
}

// Catches: the model receives raw ACP host data or loses the cause and retry
// guidance when the host refuses the MCP discovery request.
#[tokio::test]
async fn acp_discovery_refusal_reaches_the_model_without_host_detail() {
    let admission = McpServerAdmission::new(
        "alpha".parse().expect("server name"),
        McpServerConfig::Acp {
            server_id: "fixture".to_owned(),
        },
        McpTransportMaterial::acp(),
    )
    .expect("server admission");
    let refresh = McpRegistryRefresh::new(
        vec![McpRegistryCandidate::ready(
            Arc::new(admission),
            McpConfigProvenance::Layer {
                source: Source::Flags,
            },
        )],
        RegistryTrigger::Reload,
        RegistryScope::All,
    )
    .expect("registry refresh");
    let runtime = McpRegistryRuntime::new_with_acp(
        Arc::new(RegistryJournal::default()),
        Arc::new(Journal::default()),
        Arc::new(CaptureStore::default()),
        Arc::new(DiscoveryHttp::default()),
        Arc::new(NoStdio),
        Arc::new(FixedResumeKey),
        Arc::new(FixedClock),
        4096,
        Duration::from_secs(5),
        Some(Arc::new(RefusedAcpDiscovery)),
        false,
    )
    .expect("MCP runtime");
    let registry = runtime.controller();
    registry
        .reconcile(refresh)
        .await
        .expect("admission outcome");
    let note = registry.admitted_tools().context_notes().join("\n");
    assert!(
        note.contains("MCP server 'alpha' could not complete connection and discovery"),
        "{note}"
    );
    assert!(
        note.contains("communication with the server failed"),
        "{note}"
    );
    assert!(
        note.contains("Investigate the server response before retrying discovery"),
        "{note}"
    );
    assert!(!note.contains("private detail from the ACP host"), "{note}");
}

#[derive(Default)]
struct PausedAcpResources {
    reading_inbox: Arc<Notify>,
    published: std::sync::Mutex<Vec<(&'static str, String)>>,
    disconnected: std::sync::atomic::AtomicBool,
}

impl McpAcpEffects for PausedAcpResources {
    fn connect(&self, _: String) -> McpFuture<'static, Result<String, McpError>> {
        Box::pin(async { Ok("host-connection".into()) })
    }

    fn request(
        &self,
        _: String,
        method: String,
        params: Option<serde_json::Map<String, serde_json::Value>>,
        _: Option<String>,
    ) -> McpFuture<'static, Result<serde_json::Value, McpError>> {
        let reading_inbox = Arc::clone(&self.reading_inbox);
        Box::pin(async move {
            use serde_json::json;
            Ok(match method.as_str() {
                "server/discover" => json!({
                    "resultType":"complete", "supportedVersions":["2026-07-28"],
                    "capabilities":{"resources":{"subscribe":true}}, "ttlMs":0, "cacheScope":"private"
                }),
                "resources/list" => json!({
                    "resultType":"complete", "ttlMs":0, "cacheScope":"private",
                    "resources":[{"uri":"tuic://workspace","name":"workspace"},{"uri":"tuic://inbox","name":"inbox"}]
                }),
                "resources/subscribe" => json!({}),
                "resources/read"
                    if params
                        .as_ref()
                        .and_then(|params| params.get("uri"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        == "tuic://workspace" =>
                {
                    json!({"contents":[{"uri":"tuic://workspace","text":"uncommitted"}]})
                }
                "resources/read" => {
                    reading_inbox.notify_one();
                    std::future::pending().await
                }
                _ => panic!("unexpected method {method}"),
            })
        })
    }

    fn notify(
        &self,
        _: String,
        _: String,
        _: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), McpError> {
        Ok(())
    }

    fn disconnect(&self, _: &str) {
        self.disconnected
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn commit(&self, _: &str, resources: Vec<(&'static str, String)>) {
        self.published.lock().unwrap().extend(resources);
    }
}

// Catches: the workspace read becomes visible before the inbox read finishes,
// or a cancelled discovery keeps its ACP connection registered.
#[tokio::test]
async fn cancelled_acp_candidate_does_not_publish_partial_context_or_keep_connection() {
    let admission = McpServerAdmission::new(
        "alpha".parse().unwrap(),
        McpServerConfig::Acp {
            server_id: "fixture".into(),
        },
        McpTransportMaterial::acp(),
    )
    .unwrap();
    let refresh = McpRegistryRefresh::new(
        vec![McpRegistryCandidate::ready(
            Arc::new(admission),
            McpConfigProvenance::Layer {
                source: Source::Flags,
            },
        )],
        RegistryTrigger::Reload,
        RegistryScope::All,
    )
    .unwrap();
    let effects = Arc::new(PausedAcpResources::default());
    let runtime = McpRegistryRuntime::new_with_acp(
        Arc::new(RegistryJournal::default()),
        Arc::new(Journal::default()),
        Arc::new(CaptureStore::default()),
        Arc::new(DiscoveryHttp::default()),
        Arc::new(NoStdio),
        Arc::new(FixedResumeKey),
        Arc::new(FixedClock),
        4096,
        Duration::from_secs(5),
        Some(effects.clone()),
        false,
    )
    .unwrap();
    let registry = runtime.controller();
    {
        let admission = registry.reconcile(refresh);
        tokio::pin!(admission);
        tokio::select! {
            result = &mut admission => panic!("admission ended before cancellation: {:?}", result.err()),
            result = tokio::time::timeout(Duration::from_secs(5), effects.reading_inbox.notified()) => result.expect("inbox read reached"),
        }
        assert!(effects.published.lock().unwrap().is_empty());
    }
    assert!(
        effects
            .disconnected
            .load(std::sync::atomic::Ordering::SeqCst)
    );
    assert!(registry.publication().admitted_servers().is_empty());
}

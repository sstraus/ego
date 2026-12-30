//! contracts for session-scoped confinement admission at the real router.
//!
//! These tests deliberately exercise the protocol handlers. A fake admission
//! is acceptable here because it records the external admission boundary and
//! supplies deterministic observations; it must never be called directly by
//! a test as a substitute for router behaviour.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ego_core::config::{Mode, ModelRef};
use ego_core::control::{
    ControlError, ControlSelect, SessionControlChange, SessionControlState, SessionControls,
};
use ego_core::event::id::SessionId;
use ego_core::generator::types::ThinkingLevel;
use ego_core::permit::{
    BackendIdentity, Confinement, ExecCaps, ExecObservation, ExecRequirements, PolicyDigest,
};
use ego_core::run::RunRoot;
use tokio::sync::Notify;

use crate::support;

mod notices;

#[cfg(not(windows))]
const MCP_COMMAND: &str = "/bin/true";
#[cfg(windows)]
const MCP_COMMAND: &str = r"C:\Windows\System32\cmd.exe";

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/story103-admission");

#[derive(Debug, Default)]
struct Admission {
    initialized: Mutex<Vec<(SessionId, PathBuf)>>,
    reused: Mutex<Vec<SessionId>>,
    observed: Mutex<Vec<(SessionId, Confinement)>>,
    unsupported: Mutex<Vec<Confinement>>,
    entered: Arc<Notify>,
    completed: Arc<Notify>,
    release: Arc<Notify>,
    released: Arc<AtomicBool>,
    blocked: AtomicBool,
    fail: AtomicBool,
}

impl Admission {
    fn failing() -> Self {
        Self {
            fail: AtomicBool::new(true),
            ..Self::default()
        }
    }

    fn blocks(&self) {
        self.blocked.store(true, Ordering::SeqCst);
    }

    async fn entered(&self) {
        self.entered.notified().await;
    }

    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }

    fn refuses(&self, confinement: Confinement) {
        self.unsupported
            .lock()
            .expect("unsupported confinement lock")
            .push(confinement);
    }

    fn initialized(&self) -> Vec<(SessionId, PathBuf)> {
        self.initialized
            .lock()
            .expect("initialized admission lock")
            .clone()
    }

    fn reused(&self) -> Vec<SessionId> {
        self.reused.lock().expect("reused admission lock").clone()
    }

    fn observed(&self) -> Vec<(SessionId, Confinement)> {
        self.observed.lock().expect("observation lock").clone()
    }
}

impl ego_acp_durable::serve::SessionConfinementAdmission for Admission {
    fn initialize(
        &self,
        session: SessionId,
        root: RunRoot,
    ) -> ego_acp_durable::serve::SessionConfinementFuture {
        let root_path = root.as_path().to_path_buf();
        let mut initialized = self.initialized.lock().expect("initialized admission lock");
        if initialized
            .iter()
            .any(|(existing, existing_root)| *existing == session && *existing_root == root_path)
        {
            self.reused
                .lock()
                .expect("reused admission lock")
                .push(session);
        } else {
            initialized.push((session, root_path));
        }
        self.entered.notify_one();

        let blocked = self.blocked.load(Ordering::SeqCst);
        let fail = self.fail.load(Ordering::SeqCst);
        let release = Arc::clone(&self.release);
        let released = Arc::clone(&self.released);
        let completed = Arc::clone(&self.completed);
        Box::pin(async move {
            if blocked {
                while !released.load(Ordering::SeqCst) {
                    let notified = release.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if !released.load(Ordering::SeqCst) {
                        notified.await;
                    }
                }
            }
            completed.notify_one();
            if fail {
                Err(ControlError::Refused {
                    control: "sandbox",
                    why: "the confinement measurement failed".to_owned(),
                })
            } else {
                Ok(())
            }
        })
    }

    fn observation(
        &self,
        session: SessionId,
        confinement: Confinement,
    ) -> Result<ExecObservation, ControlError> {
        self.observed
            .lock()
            .expect("observation lock")
            .push((session, confinement));
        if self
            .unsupported
            .lock()
            .expect("unsupported confinement lock")
            .contains(&confinement)
        {
            let missing = ExecRequirements::new(confinement.required_caps())
                .check(ExecCaps::empty())
                .expect_err("the fixture deliberately has no required capability");
            return Err(ControlError::MissingCapabilities {
                control: "sandbox",
                value: confinement.as_str().to_owned(),
                missing: Box::new(missing.from_backend(BackendIdentity::new("fixture", "103"))),
            });
        }
        Ok(observation(confinement))
    }
}

fn observation(confinement: Confinement) -> ExecObservation {
    let capabilities = match confinement {
        Confinement::Ro => ExecCaps::READ_SCOPED.union(ExecCaps::WRITE_DENIED),
        Confinement::Workspace => ExecCaps::READ_SCOPED.union(ExecCaps::WRITE_SCOPED),
        Confinement::Adaptive => ExecCaps::ADAPTIVE,
        Confinement::Off => ExecCaps::empty(),
    };
    ExecObservation::new(
        BackendIdentity::new("fixture", "103"),
        capabilities,
        PolicyDigest::try_from("0000000000000000000000000000000000000000000000000000000000000000")
            .expect("a valid fixture policy digest"),
    )
}

#[derive(Debug)]
struct Seat {
    current: Confinement,
    available: Vec<Confinement>,
    chosen: Mutex<Option<Confinement>>,
}

impl Seat {
    fn new(current: Confinement) -> Self {
        Self {
            current,
            available: vec![Confinement::Ro, Confinement::Workspace],
            chosen: Mutex::new(None),
        }
    }
}

impl SessionControls for Seat {
    fn state(&self, _session: SessionId) -> Result<SessionControlState, ControlError> {
        let chosen = *self.chosen.lock().expect("seat choice lock");
        Ok(SessionControlState {
            auto_unavailable_reason: None,
            model_labels: Default::default(),
            model: ControlSelect {
                current: Some(ModelRef("model/test".to_owned())),
                chosen: None,
                available: vec![ModelRef("model/test".to_owned())],
            },
            effort: ControlSelect {
                current: Some(ThinkingLevel::Off),
                chosen: None,
                available: vec![ThinkingLevel::Off],
            },
            mode: ControlSelect {
                current: Some(Mode::Default),
                chosen: None,
                available: vec![Mode::Default],
            },
            sandbox: ControlSelect {
                current: Some(chosen.unwrap_or(self.current)),
                chosen,
                available: self.available.clone(),
            },
        })
    }

    fn stage(
        &self,
        session: SessionId,
        change: SessionControlChange,
    ) -> Result<SessionControlState, ControlError> {
        let SessionControlChange::Sandbox(confinement) = change else {
            return Err(ControlError::Refused {
                control: "sandbox",
                why: "this fixture only stages sandbox".to_owned(),
            });
        };
        if !self.available.contains(&confinement) {
            return Err(ControlError::Unavailable {
                control: "sandbox",
                value: confinement.as_str().to_owned(),
            });
        }
        *self.chosen.lock().expect("seat choice lock") = Some(confinement);
        self.state(session)
    }
}

fn router(
    fixture: &support::DurableAcpFixture,
    controls: Option<Arc<dyn SessionControls>>,
    admission: Arc<Admission>,
) -> ego_acp_durable::serve::AcpRouter {
    fixture.router_with_confinement_and_controls(controls, Some(admission))
}

async fn open(connection: &mut support::Connected, root: &str) -> String {
    connection.initialize().await;
    let response = connection.new_session(root).await;
    response["result"]["sessionId"]
        .as_str()
        .expect("session/new returns a durable session id")
        .to_owned()
}

// Catches: a stalled initial measurement leaves a v1 seat permanently pending.
#[tokio::test(start_paused = true)]
async fn v1_new_session_reports_stalled_measurement_as_failed() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(router(
        &fixture,
        Some(Arc::new(Seat::new(Confinement::Ro))),
        admission,
    ));
    let session = open(&mut connection, ROOT).await;
    let update = tokio::time::timeout(Duration::from_secs(121), async {
        loop {
            let frame = connection.frame().await;
            if frame["params"]["sessionId"] == session
                && frame["params"]["update"]["sessionUpdate"] == "config_option_update"
            {
                break frame;
            }
        }
    })
    .await
    .expect("a stalled measurement must report terminal configuration");
    let readiness = &update["params"]["update"]["_meta"]["it.straus.ego/configOptions"];
    assert_eq!(readiness["state"], "failed", "{update}");
    assert!(
        update
            .to_string()
            .contains("the initial sandbox measurement timed out"),
        "{update}"
    );
    connection.abort().await;
}

#[tokio::test]
async fn every_durable_session_entry_path_initializes_admission_with_its_id_and_root() {
    let fixture = support::DurableAcpFixture::new();

    let new_admission = Arc::new(Admission::default());
    let new_controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    let mut new_connection = support::Connected::new(router(
        &fixture,
        Some(new_controls),
        Arc::clone(&new_admission),
    ));
    let source = open(&mut new_connection, ROOT).await;
    assert_eq!(
        new_admission.initialized(),
        vec![(source.parse().unwrap(), PathBuf::from(ROOT))]
    );
    new_connection.abort().await;

    for method in ["session/load", "session/resume"] {
        let admission = Arc::new(Admission::default());
        let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
        let mut connection =
            support::Connected::new(router(&fixture, Some(controls), Arc::clone(&admission)));
        connection.initialize().await;
        let (response, _) = connection
            .request(
                method,
                serde_json::json!({
                    "sessionId": source,
                    "cwd": ROOT,
                    "mcpServers": [],
                }),
            )
            .await;
        assert!(
            response["result"]["configOptions"].is_array(),
            "{method} failed: {response}"
        );
        assert_eq!(
            admission.initialized(),
            vec![(source.parse().unwrap(), PathBuf::from(ROOT))],
            "{method} used the wrong durable identity or root"
        );
        connection.abort().await;
    }

    let admission = Arc::new(Admission::default());
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    let mut connection =
        support::Connected::new(router(&fixture, Some(controls), Arc::clone(&admission)));
    connection.initialize().await;
    let (response, _) = connection
        .request(
            "session/fork",
            serde_json::json!({
                "sessionId": source,
                "cwd": ROOT,
                "mcpServers": [],
            }),
        )
        .await;
    let child = response["result"]["sessionId"]
        .as_str()
        .expect("session/fork returns a child id")
        .to_owned();
    assert!(
        response["result"]["configOptions"].is_array(),
        "fork failed: {response}"
    );
    assert_eq!(
        admission.initialized(),
        vec![(child.parse().unwrap(), PathBuf::from(ROOT))],
        "fork admission must bind the child, not an unrelated request id"
    );
    connection.abort().await;
}

#[tokio::test]
async fn reconnecting_the_same_session_reuses_its_admitted_snapshot() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    let mut opener = support::Connected::new(router(&fixture, None, Arc::clone(&admission)));
    let session = open(&mut opener, ROOT).await;
    opener.abort().await;

    let mut loader = support::Connected::new(router(&fixture, None, Arc::clone(&admission)));
    loader.initialize().await;
    let (response, _) = loader
        .request(
            "session/load",
            serde_json::json!({
                "sessionId": session,
                "cwd": ROOT,
                "mcpServers": [],
            }),
        )
        .await;
    assert!(
        response["result"].is_object(),
        "session/load failed: {response}"
    );
    assert_eq!(
        admission.initialized(),
        vec![(session.parse().unwrap(), PathBuf::from(ROOT))]
    );
    assert_eq!(admission.reused(), vec![session.parse().unwrap()]);
    loader.abort().await;
}

#[tokio::test]
async fn session_new_settles_before_measurement_and_first_prompt_waits_for_it() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    let mut connection =
        support::Connected::new(router(&fixture, Some(controls), Arc::clone(&admission)));
    connection.initialize().await;
    let request = connection
        .send_request(
            "session/new",
            serde_json::json!({"cwd": ROOT, "mcpServers": []}),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(1), admission.entered())
        .await
        .expect("session/new reached confinement admission");

    let early =
        tokio::time::timeout(Duration::from_millis(100), connection.response(request)).await;
    assert!(
        early.is_ok(),
        "session/new waited for the deliberately held measurement"
    );
    let (created, _) = early.expect("early session/new response");
    assert!(created["result"]["sessionId"].is_string(), "{created}");
    assert!(
        created["result"].get("configOptions").is_none(),
        "{created}"
    );
    let session = created["result"]["sessionId"].as_str().unwrap();
    let prompt = connection
        .send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    let before = fixture.executor_effect_counts();
    let pending =
        tokio::time::timeout(Duration::from_millis(100), connection.response(prompt)).await;
    assert!(
        pending.is_err(),
        "the first prompt crossed the probe barrier"
    );
    assert_eq!(fixture.executor_effect_counts(), before);

    admission.release();
    let (response, notifications) =
        tokio::time::timeout(Duration::from_secs(1), connection.response(prompt))
            .await
            .expect("first prompt answered after admission release");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let mut updates = notifications;
    updates.extend(connection.announced(ROOT).await);
    assert!(
        updates
            .iter()
            .any(
                |frame| frame["params"]["update"]["sessionUpdate"] == "config_option_update"
                    && frame["params"]["update"]["configOptions"].is_array()
            ),
        "measured offer was not announced: {updates:?}"
    );
    connection.abort().await;
}

#[tokio::test]
async fn closing_during_pending_measurement_cancels_the_first_prompt_without_a_run() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    let mut connection =
        support::Connected::new(router(&fixture, Some(controls), Arc::clone(&admission)));
    let session = open(&mut connection, ROOT).await;
    tokio::time::timeout(Duration::from_secs(1), admission.entered())
        .await
        .expect("session/new started the held measurement");

    let prompt = connection
        .send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "should never run"}],
            }),
        )
        .await;
    let (busy, _) = connection
        .request(
            "session/set_config_option",
            serde_json::json!({
                "sessionId": session,
                "configId": "sandbox",
                "value": "workspace",
            }),
        )
        .await;
    assert!(
        busy["error"]["data"]
            .as_str()
            .is_some_and(|message| message.contains("already started")),
        "the first prompt was not admitted before close: {busy}"
    );
    let close = connection
        .send_request("session/close", serde_json::json!({"sessionId": session}))
        .await;
    let (answer, intervening) =
        tokio::time::timeout(Duration::from_secs(1), connection.response(prompt))
            .await
            .expect("close must settle the prompt without waiting for the probe");
    assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
    let closed = if let Some(frame) = intervening
        .iter()
        .find(|frame| frame["id"].as_u64() == Some(close))
    {
        frame.clone()
    } else {
        connection.response(close).await.0
    };
    assert!(closed["result"].is_object(), "{closed}");
    assert_eq!(fixture.executor_effect_counts(), (0, 0, 0));
    assert!(!fixture.has_run(&session));
    admission.release();
    connection.abort().await;
}

#[tokio::test]
async fn failed_initialization_leaves_a_session_but_refuses_its_first_prompt() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::failing());
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    let mut connection =
        support::Connected::new(router(&fixture, Some(controls), Arc::clone(&admission)));
    connection.initialize().await;
    let response = connection.new_session(ROOT).await;
    assert!(
        response["result"]["sessionId"].is_string(),
        "session/new did not settle: {response}"
    );
    assert!(
        response["result"].get("configOptions").is_none(),
        "failed admission exposed controls: {response}"
    );
    let session = response["result"]["sessionId"].as_str().unwrap();
    let (prompt, _) = connection
        .request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    assert!(
        prompt["error"].is_object(),
        "unmeasured prompt ran: {prompt}"
    );
    assert!(fixture.prepared_selections().is_none());
    connection.abort().await;
}

#[tokio::test]
async fn unsupported_default_confinement_refuses_before_executor_admission() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.refuses(Confinement::Workspace);
    let before = fixture.executor_effect_counts();
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Workspace));
    let mut connection =
        support::Connected::new(router(&fixture, Some(controls), Arc::clone(&admission)));
    let session = open(&mut connection, ROOT).await;
    let (response, _) = connection
        .request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(
        response["error"].is_object(),
        "unsupported default was accepted: {response}"
    );
    assert!(
        message.contains("sandbox") && message.contains("workspace"),
        "{response}"
    );
    assert!(
        message.contains("write only") || message.contains("missing"),
        "{response}"
    );
    assert_eq!(
        fixture.executor_effect_counts(),
        before,
        "executor effects crossed a refusal"
    );
    assert!(
        fixture.prepared_selections().is_none(),
        "executor.prepare crossed a refusal"
    );
    assert!(
        !fixture.has_run(&session),
        "a refused prompt was durably admitted"
    );
    assert_eq!(
        admission.observed(),
        vec![(session.parse().unwrap(), Confinement::Workspace)]
    );
    connection.abort().await;
}

#[tokio::test]
async fn supported_confinement_observation_is_carried_into_preparation() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    let mut connection =
        support::Connected::new(router(&fixture, Some(controls), Arc::clone(&admission)));
    let session = open(&mut connection, ROOT).await;
    let (response, _) = connection
        .request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(
        fixture
            .prepared_selections()
            .expect("supported prompt reached preparation")
            .sandbox(),
        Some(Confinement::Ro)
    );
    assert_eq!(
        fixture
            .prepared_selections()
            .expect("supported prompt retained its selections")
            .sandbox_observation(),
        Some(&observation(Confinement::Ro)),
        "the measured observation admitted by the router was not carried into preparation"
    );
    assert_eq!(
        admission.observed(),
        vec![(session.parse().unwrap(), Confinement::Ro)]
    );
    connection.abort().await;
}

#[tokio::test]
async fn unsupported_selected_confinement_refuses_before_executor_admission() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.refuses(Confinement::Workspace);
    let before = fixture.executor_effect_counts();
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    let mut connection = support::Connected::new(router(
        &fixture,
        Some(Arc::clone(&controls)),
        Arc::clone(&admission),
    ));
    let session = open(&mut connection, ROOT).await;
    let (staged, _) = connection
        .request(
            "session/set_config_option",
            serde_json::json!({
                "sessionId": session,
                "configId": "sandbox",
                "value": "workspace",
            }),
        )
        .await;
    assert!(
        staged["result"].is_object(),
        "sandbox selection was not staged: {staged}"
    );

    let (response, _) = connection
        .request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(
        response["error"].is_object(),
        "unsupported selection was accepted: {response}"
    );
    assert!(
        message.contains("sandbox") && message.contains("workspace"),
        "{response}"
    );
    assert!(
        message.contains("write only") || message.contains("missing"),
        "{response}"
    );
    assert_eq!(
        fixture.executor_effect_counts(),
        before,
        "executor effects crossed a refusal"
    );
    assert!(
        fixture.prepared_selections().is_none(),
        "executor.prepare crossed a refusal"
    );
    assert!(
        !fixture.has_run(&session),
        "a refused prompt was durably admitted"
    );
    assert_eq!(
        admission.observed(),
        vec![(session.parse().unwrap(), Confinement::Workspace)]
    );
    connection.abort().await;
}

/// What one MCP admission was told, and whether the session's confinement had
/// been measured by the time it was asked.
struct Seen {
    session: SessionId,
    root: PathBuf,
    measured_first: bool,
    level: Option<Confinement>,
    observation: Option<ExecObservation>,
}

/// Records every admission and refuses it, so a test sees the context without
/// building a live MCP runtime.
struct RefusingMcpAdmitter {
    admission: Arc<Admission>,
    seen: Mutex<Vec<Seen>>,
}

impl RefusingMcpAdmitter {
    fn new(admission: Arc<Admission>) -> Arc<Self> {
        Arc::new(Self {
            admission,
            seen: Mutex::new(Vec::new()),
        })
    }
}

impl ego_acp_durable::serve::McpSessionAdmitter for RefusingMcpAdmitter {
    fn admit(
        &self,
        _servers: Vec<agent_client_protocol_schema::v1::McpServer>,
        _connection: Option<agent_client_protocol::ConnectionTo<agent_client_protocol::Client>>,
        context: ego_acp_durable::serve::McpAdmissionContext,
    ) -> ego_acp_durable::serve::McpSessionAdmissionFuture {
        let measured_first = self
            .admission
            .initialized()
            .iter()
            .any(|(session, _)| *session == context.session);
        self.seen.lock().expect("seen admissions").push(Seen {
            session: context.session,
            root: context.root.as_path().to_path_buf(),
            measured_first,
            level: context.confinement.as_ref().map(|pick| pick.level),
            observation: context.confinement.and_then(|pick| pick.observation),
        });
        Box::pin(std::future::ready(Err(
            ego_acp_durable::serve::McpSessionAdmissionError::new("refused by the fixture"),
        )))
    }
}

fn mcp_server() -> serde_json::Value {
    serde_json::json!([{
        "name": "files",
        "command": MCP_COMMAND,
        "args": [],
        "env": [],
    }])
}

fn mcp_router(
    fixture: &support::DurableAcpFixture,
    admitter: &Arc<RefusingMcpAdmitter>,
    admission: &Arc<Admission>,
) -> ego_acp_durable::serve::AcpRouter {
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    fixture.router_with_mcp_admitter(
        Arc::clone(admitter) as Arc<dyn ego_acp_durable::serve::McpSessionAdmitter>,
        Some(controls),
        Some(Arc::clone(admission)
            as Arc<
                dyn ego_acp_durable::serve::SessionConfinementAdmission,
            >),
    )
}

async fn listed(connection: &mut support::Connected) -> Vec<String> {
    let (listed, _) = connection
        .request("session/list", serde_json::json!({"cwd": ROOT}))
        .await;
    listed["result"]["sessions"]
        .as_array()
        .expect("session/list rows")
        .iter()
        .map(|row| row["sessionId"].as_str().expect("row id").to_owned())
        .collect()
}

/// Catches: servers admitted (their processes started) before the session's
/// confinement was measured, or without the sandbox the session picked.
#[tokio::test]
async fn every_entry_path_admits_mcp_after_measurement_under_the_picked_sandbox() {
    let fixture = support::DurableAcpFixture::new();
    let mut opener =
        support::Connected::new(router(&fixture, None, Arc::new(Admission::default())));
    let source = open(&mut opener, ROOT).await;
    opener.abort().await;

    for method in [
        "session/new",
        "session/load",
        "session/resume",
        "session/fork",
    ] {
        let admission = Arc::new(Admission::default());
        let admitter = RefusingMcpAdmitter::new(Arc::clone(&admission));
        let mut connection = support::Connected::new(mcp_router(&fixture, &admitter, &admission));
        connection.initialize().await;
        let params = if method == "session/new" {
            serde_json::json!({"cwd": ROOT, "mcpServers": mcp_server()})
        } else {
            serde_json::json!({"sessionId": source, "cwd": ROOT, "mcpServers": mcp_server()})
        };
        let (response, _) = connection.request(method, params).await;
        assert!(response["error"].is_object(), "{method}: {response}");
        {
            let seen = admitter.seen.lock().expect("seen admissions");
            assert_eq!(seen.len(), 1, "{method} admission count");
            let seen = &seen[0];
            assert!(seen.measured_first, "{method} admitted before measurement");
            assert_eq!(seen.level, Some(Confinement::Ro), "{method} sandbox pick");
            assert_eq!(
                seen.observation,
                Some(observation(Confinement::Ro)),
                "{method} observation"
            );
            assert_eq!(seen.root, PathBuf::from(ROOT), "{method} root");
            if method == "session/load" || method == "session/resume" {
                assert_eq!(seen.session, source.parse().unwrap(), "{method} session");
            } else {
                assert_ne!(
                    seen.session,
                    source.parse().unwrap(),
                    "{method} reused the source id"
                );
            }
        }
        connection.abort().await;
    }
}

/// Catches: a refused `session/new` leaving an empty published session the
/// host can list.
#[tokio::test]
async fn refused_mcp_admission_on_session_new_leaves_no_listed_session() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    let admitter = RefusingMcpAdmitter::new(Arc::clone(&admission));
    let mut connection = support::Connected::new(mcp_router(&fixture, &admitter, &admission));
    connection.initialize().await;
    let (response, _) = connection
        .request(
            "session/new",
            serde_json::json!({"cwd": ROOT, "mcpServers": mcp_server()}),
        )
        .await;
    assert!(response["error"].is_object(), "{response}");
    assert_eq!(listed(&mut connection).await, Vec::<String>::new());
    connection.abort().await;
}

/// Catches: a refused `session/fork` leaving its child listed next to the
/// source.
#[tokio::test]
async fn refused_mcp_admission_on_session_fork_lists_only_the_source() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    let admitter = RefusingMcpAdmitter::new(Arc::clone(&admission));
    let mut connection = support::Connected::new(mcp_router(&fixture, &admitter, &admission));
    let source = open(&mut connection, ROOT).await;
    let (response, _) = connection
        .request(
            "session/fork",
            serde_json::json!({"sessionId": source, "cwd": ROOT, "mcpServers": mcp_server()}),
        )
        .await;
    assert!(response["error"].is_object(), "{response}");
    assert_eq!(listed(&mut connection).await, vec![source]);
    connection.abort().await;
}

/// Catches: `session/new` waiting for the sandbox measurement before it
/// admits servers that start no process (an ACP-channel server is what a host
/// chat sends), so every new chat pays the probe for nothing.
#[tokio::test]
async fn a_session_with_no_process_server_is_admitted_without_waiting_for_measurement() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let admitter = RefusingMcpAdmitter::new(Arc::clone(&admission));
    let mut connection = support::Connected::new(mcp_router(&fixture, &admitter, &admission));
    connection.initialize().await;
    let (response, _) = tokio::time::timeout(
        Duration::from_secs(5),
        connection.request(
            "session/new",
            serde_json::json!({
                "cwd": ROOT,
                "mcpServers": [{"type": "acp", "name": "tuic", "serverId": "tuic"}],
            }),
        ),
    )
    .await
    .expect("session/new waited for a measurement an ACP-channel server does not need");
    assert!(response["error"].is_object(), "{response}");
    {
        let seen = admitter.seen.lock().expect("seen admissions");
        assert_eq!(seen.len(), 1);
        assert!(
            !seen[0].measured_first,
            "the ACP server waited for the probe"
        );
        assert!(
            seen[0].level.is_none(),
            "an ACP server was given a sandbox pick"
        );
    }
    admission.release();
    connection.abort().await;
}

async fn initialize_v2(connection: &mut support::Connected) {
    connection
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 2,
                "info": {"name": "v2-test", "version": "0"},
                "capabilities": {},
            }),
        )
        .await;
}

/// A v2 connection with one fresh session on the held-measurement fixture.
async fn open_v2(connection: &mut support::Connected) -> String {
    initialize_v2(connection).await;
    let (created, _) = connection
        .request("session/new", serde_json::json!({"cwd": ROOT}))
        .await;
    created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("v2 session/new opens a session: {created}"))
        .to_owned()
}

fn v2_state(frame: &serde_json::Value) -> Option<&str> {
    let update = &frame["params"]["update"];
    (frame["method"] == "session/update" && update["sessionUpdate"] == "state_update")
        .then(|| update["state"].as_str())
        .flatten()
}

/// Read frames until one satisfies `done`, failing after `within`.
async fn frames_until(
    connection: &mut support::Connected,
    within: Duration,
    what: &str,
    done: impl Fn(&serde_json::Value) -> bool,
) -> Vec<serde_json::Value> {
    let mut frames = Vec::new();
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let frame = tokio::time::timeout_at(deadline, connection.frame())
            .await
            .unwrap_or_else(|_| panic!("{what} did not arrive within {within:?}; saw {frames:#?}"));
        let stop = done(&frame);
        frames.push(frame);
        if stop {
            return frames;
        }
    }
}

fn v2_seat_router(
    fixture: &support::DurableAcpFixture,
    admission: &Arc<Admission>,
) -> ego_acp_durable::serve::AcpRouter {
    let controls: Arc<dyn SessionControls> = Arc::new(Seat::new(Confinement::Ro));
    router(fixture, Some(controls), Arc::clone(admission))
}

/// Catches: a v2 first prompt reporting `running` only once the sandbox
/// measurement finished (acp-tck CANCEL-214, PROMPT-215 and CLOSE-203 then
/// skip), and an early `running` that lets the turn execute before the
/// measurement, i.e. unconfined.
#[tokio::test]
async fn v2_first_prompt_reports_running_before_the_measurement_and_executes_only_after_it() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    let session = open_v2(&mut connection).await;
    let before = fixture.executor_effect_counts();

    let prompt = connection
        .send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    let early = frames_until(
        &mut connection,
        Duration::from_secs(1),
        "`running` for a prompt whose measurement is held",
        |frame| v2_state(frame) == Some("running"),
    )
    .await;
    assert!(
        !early.iter().any(|frame| frame["id"] == prompt),
        "the prompt was answered before its turn could start: {early:#?}"
    );
    // Running reports the accepted prompt, not execution authority.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.executor_effect_counts(),
        before,
        "the turn executed before the sandbox was measured"
    );
    assert!(fixture.prepared_selections().is_none());
    assert!(!fixture.has_run(&session));

    admission.release();
    let rest = frames_until(
        &mut connection,
        Duration::from_secs(5),
        "the idle that ends the measured turn",
        |frame| v2_state(frame) == Some("idle"),
    )
    .await;
    let answer = rest
        .iter()
        .find(|frame| frame["id"] == prompt)
        .unwrap_or_else(|| panic!("the prompt was never answered: {rest:#?}"));
    assert!(answer["result"]["messageId"].is_string(), "{answer}");
    let idle = rest.last().expect("the idle frame");
    assert_eq!(idle["params"]["update"]["stopReason"], "end_turn", "{idle}");
    assert!(
        !rest.iter().any(|frame| v2_state(frame) == Some("running")),
        "admission reported `running` a second time: {rest:#?}"
    );
    let selections = fixture
        .prepared_selections()
        .expect("the measured prompt reached preparation");
    assert_eq!(selections.sandbox(), Some(Confinement::Ro));
    assert_eq!(
        selections.sandbox_observation(),
        Some(&observation(Confinement::Ro)),
        "the turn did not execute under the measured confinement"
    );
    connection.abort().await;
}

/// Catches: a v2 `session/new` that leaves the measurement to the first
/// prompt, so the first turn always waits for the whole probe.
#[tokio::test]
async fn v2_session_new_starts_the_measurement_before_any_prompt() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    let session = open_v2(&mut connection).await;
    tokio::time::timeout(Duration::from_secs(1), admission.entered())
        .await
        .expect("v2 session/new did not start the sandbox measurement");
    assert_eq!(
        admission.initialized(),
        vec![(session.parse().unwrap(), PathBuf::from(ROOT))]
    );
    admission.release();
    connection.abort().await;
}

/// Catches: a cancel during the measurement leaving the early `running`
/// without its `idle`, or still starting the turn.
#[tokio::test]
async fn v2_cancel_during_the_measurement_ends_the_turn_idle_cancelled_without_a_run() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    let session = open_v2(&mut connection).await;
    let prompt = connection
        .send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "never runs"}],
            }),
        )
        .await;
    frames_until(
        &mut connection,
        Duration::from_secs(1),
        "`running`",
        |frame| v2_state(frame) == Some("running"),
    )
    .await;
    connection
        .notify("session/cancel", serde_json::json!({"sessionId": session}))
        .await;
    let mut frames = frames_until(
        &mut connection,
        Duration::from_secs(1),
        "the idle of the cancelled turn",
        |frame| v2_state(frame) == Some("idle"),
    )
    .await;
    let idle = frames.last().expect("the idle frame").clone();
    assert_eq!(
        idle["params"]["update"]["stopReason"], "cancelled",
        "{idle}"
    );
    if !frames.iter().any(|frame| frame["id"] == prompt) {
        let (answer, between) =
            tokio::time::timeout(Duration::from_secs(1), connection.response(prompt))
                .await
                .expect("the cancelled prompt is answered");
        frames.extend(between);
        frames.push(answer);
    }
    let answer = frames
        .iter()
        .find(|frame| frame["id"] == prompt)
        .expect("the prompt answer");
    assert_eq!(answer["error"]["code"], -32800, "{answer}");
    assert_eq!(fixture.executor_effect_counts(), (0, 0, 0));
    assert!(!fixture.has_run(&session));
    admission.release();
    connection.abort().await;
}

/// Catches: a v2 `session/set_config_option` sent right after `session/new`
/// reading the sandbox offer before the measurement settled (the CLI seat
/// then refuses `-32603` and the host has no signal for when to retry).
#[tokio::test]
async fn v2_set_config_option_waits_for_the_measurement_in_flight() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    let session = open_v2(&mut connection).await;
    let set = connection
        .send_request(
            "session/set_config_option",
            serde_json::json!({
                "sessionId": session,
                "configId": "sandbox",
                "type": "id",
                "value": "workspace",
            }),
        )
        .await;
    let early = tokio::time::timeout(Duration::from_millis(200), connection.response(set)).await;
    assert!(
        early.is_err(),
        "set_config_option answered before the measurement settled: {early:?}"
    );
    admission.release();
    let (answer, _) = tokio::time::timeout(Duration::from_secs(2), connection.response(set))
        .await
        .expect("set_config_option is answered once the measurement settles");
    assert!(answer["result"]["configOptions"].is_array(), "{answer}");
    connection.abort().await;
}

/// Catches: a v2 `session/new` whose measurement settles after the response
/// and never publishes the offer, so the host's pickers stay empty until its
/// own first `session/set_config_option`.
#[tokio::test]
async fn v2_session_new_publishes_the_offer_once_the_measurement_settles() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    connection
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 2,
                "info": {"name": "v2-test", "version": "0"},
                "capabilities": {},
            }),
        )
        .await;
    let (created, _) = tokio::time::timeout(
        Duration::from_secs(1),
        connection.request("session/new", serde_json::json!({"cwd": ROOT})),
    )
    .await
    .expect("v2 session/new waited for the held measurement");
    assert!(
        created["result"].get("configOptions").is_none(),
        "an unmeasured offer was advertised: {created}"
    );
    assert_eq!(
        created["result"]["_meta"]["it.straus.ego/configOptions"]["state"], "pending",
        "{created}"
    );
    admission.release();
    let frames = frames_until(
        &mut connection,
        Duration::from_secs(2),
        "the measured config_option_update",
        |frame| frame["params"]["update"]["sessionUpdate"] == "config_option_update",
    )
    .await;
    let update = &frames.last().unwrap()["params"]["update"];
    let sandbox = update["configOptions"]
        .as_array()
        .and_then(|options| {
            options
                .iter()
                .find(|option| option["configId"] == "sandbox")
        })
        .unwrap_or_else(|| panic!("the update has no v2 sandbox option: {update}"));
    assert_eq!(sandbox["category"], "_it.straus.ego/sandbox", "{update}");
    assert_eq!(
        update["_meta"]["it.straus.ego/configOptions"]["state"], "ready",
        "{update}"
    );
    connection.abort().await;
}

/// Catches (acp-tck CLOSE-203): `session/close` during the measurement
/// answering before the `idle` (`cancelled`) of the turn it ended.
#[tokio::test]
async fn v2_close_during_the_measurement_sends_idle_cancelled_before_its_response() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    let session = open_v2(&mut connection).await;
    connection
        .send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "never runs"}],
            }),
        )
        .await;
    frames_until(
        &mut connection,
        Duration::from_secs(1),
        "`running`",
        |frame| v2_state(frame) == Some("running"),
    )
    .await;
    let close = connection
        .send_request("session/close", serde_json::json!({"sessionId": session}))
        .await;
    let frames = frames_until(
        &mut connection,
        Duration::from_secs(1),
        "the session/close response",
        |frame| frame["id"] == close && frame.get("method").is_none(),
    )
    .await;
    assert!(frames.last().unwrap()["result"].is_object(), "{frames:#?}");
    let idle = frames
        .iter()
        .find(|frame| v2_state(frame) == Some("idle"))
        .unwrap_or_else(|| panic!("no idle preceded the close response: {frames:#?}"));
    assert_eq!(
        idle["params"]["update"]["stopReason"], "cancelled",
        "{idle}"
    );
    assert_eq!(fixture.executor_effect_counts(), (0, 0, 0));
    admission.release();
    connection.abort().await;
}

/// Catches (acp-tck ACP-CLOSE-206): the deferred `config_option_update` of a
/// v2 `session/new` reaching the wire after a mid-turn `session/close` was
/// answered, because the measurement settled once the session was closed.
#[tokio::test]
async fn v2_mid_turn_close_is_followed_by_no_session_messages() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::default());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    let session = open_v2(&mut connection).await;
    connection
        .send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "never runs"}],
            }),
        )
        .await;
    frames_until(
        &mut connection,
        Duration::from_secs(1),
        "`running`",
        |frame| v2_state(frame) == Some("running"),
    )
    .await;
    let close = connection
        .send_request("session/close", serde_json::json!({"sessionId": session}))
        .await;
    let frames = frames_until(
        &mut connection,
        Duration::from_secs(1),
        "the session/close response",
        |frame| frame["id"] == close && frame.get("method").is_none(),
    )
    .await;
    assert!(frames.last().unwrap()["result"].is_object(), "{frames:#?}");
    // The measurement settles after the close was answered.
    admission.release();
    let mut late = Vec::new();
    while let Ok(frame) = tokio::time::timeout(Duration::from_millis(500), connection.frame()).await
    {
        if frame.get("method").is_some() && frame["params"]["sessionId"] == session.as_str() {
            late.push(frame);
        }
    }
    assert!(
        late.is_empty(),
        "messages for the closed session followed its close response: {late:#?}"
    );
    connection.abort().await;
}

#[path = "config_readiness/cases.rs"]
mod config_readiness;

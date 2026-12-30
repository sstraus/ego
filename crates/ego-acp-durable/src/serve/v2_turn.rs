//! The ACP v2 turn model over the shared prompt admission.
//!
//! v2 splits what v1 answers in one response:
//!
//! - `session/prompt` answers `messageId` once the prompt is inserted in the
//!   session, and never an error after that;
//! - the turn reports its state on `state_update` (`running`,
//!   `requires_action` while a permission waits, `idle` with the stop reason);
//! - a prompt that arrives while a turn runs is held for the next turn;
//! - an `idempotencyKey` names one submission for as long as the session keeps
//!   it, so a retry answers the original `messageId`.
//!
//! The `messageId` is the id of the journaled user message, the same id
//! [`project_v2`](crate::project::project_v2) and the replay give it. The
//! turn loop mints it when it journals the prompt, so the live sink
//! acknowledges its own prompt when it publishes a user message. A
//! command that settles without a journaled prompt is replayed with the item
//! id derived from its request id, and acknowledges with that id.

use super::*;
use agent_client_protocol_schema::v2;
use ego_core::permit::{HumanApprover, PermissionDecision, PermissionRequest};
use ego_core::public::{ItemKind, PublicEvent};
use tokio::sync::watch;

use crate::project::{V2Live, idle_v2, item_id_string, requires_action_v2, running_v2};

/// How many idempotency keys one session remembers live, beyond the run's
/// retained receipts that cover a restart.
const REMEMBERED_KEYS: usize = 1024;

/// Live v2 turn state and the idempotency keys already answered.
#[derive(Clone, Default)]
pub(crate) struct V2Turns(Arc<Mutex<HashMap<v1::SessionId, V2Session>>>);

#[derive(Default)]
struct V2Session {
    keys: HashMap<String, String>,
    order: VecDeque<String>,
    /// The live projection state: running tools, execs and children.
    live: V2Live,
    /// The latest turn, completed when its final `idle` has been sent.
    completion: Option<watch::Receiver<bool>>,
}

impl V2Turns {
    /// Run `apply` on the session's live projection state.
    pub(crate) fn live<T>(
        &self,
        session: &v1::SessionId,
        apply: impl FnOnce(&mut V2Live) -> T,
    ) -> T {
        apply(&mut self.lock().entry(session.clone()).or_default().live)
    }

    /// The complete background snapshot every v2 `state_update` carries.
    pub(crate) fn background(&self, session: &v1::SessionId) -> Vec<v2::BackgroundWork> {
        self.live(session, |live| live.background())
    }

    /// The item of `tool_call` while it is a running exec of the session.
    pub(crate) fn running_exec(
        &self,
        session: &v1::SessionId,
        tool_call: &str,
    ) -> Option<ego_core::event::id::ItemId> {
        self.live(session, |live| live.running_exec(tool_call))
    }

    /// Report a running exec as cancelled; `None` when `tool_call` names no
    /// running exec of the session.
    pub(crate) fn cancel_exec(
        &self,
        session: &v1::SessionId,
        tool_call: &str,
    ) -> Option<Vec<v2::SessionUpdate>> {
        self.live(session, |live| live.cancel_exec(tool_call))
    }

    /// Send `state` with the session's background snapshot.
    pub(crate) fn send_state(
        &self,
        connection: &ConnectionTo<Client>,
        session: &v1::SessionId,
        state: v2::StateUpdate,
    ) {
        let background = self.background(session);
        let state = match state {
            v2::StateUpdate::Running(state) => {
                v2::StateUpdate::Running(state.background(background))
            }
            v2::StateUpdate::RequiresAction(state) => {
                v2::StateUpdate::RequiresAction(state.background(background))
            }
            v2::StateUpdate::Idle(state) => v2::StateUpdate::Idle(state.background(background)),
            other => other,
        };
        send_update(connection, session, v2::SessionUpdate::StateUpdate(state));
    }

    /// Keep a receiver for the running turn. Its completion remains visible
    /// to this caller even if another teardown forgets the session.
    pub(crate) fn pending_completion(
        &self,
        session: &v1::SessionId,
    ) -> Option<watch::Receiver<bool>> {
        self.lock()
            .get(session)?
            .completion
            .as_ref()
            .filter(|completion| !*completion.borrow())
            .cloned()
    }

    pub(crate) fn open_turn(&self, session: &v1::SessionId) -> watch::Sender<bool> {
        let (sender, receiver) = watch::channel(false);
        self.lock().entry(session.clone()).or_default().completion = Some(receiver);
        sender
    }

    /// Drop what this connection remembers of `session` once it closed it.
    pub(crate) fn forget(&self, session: &v1::SessionId) {
        self.lock().remove(session);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<v1::SessionId, V2Session>> {
        self.0
            .lock()
            .expect("a poisoned lock means a v2 turn handler panicked")
    }

    fn known(&self, session: &v1::SessionId, key: &str) -> Option<String> {
        self.lock()
            .get(session)
            .and_then(|state| state.keys.get(key).cloned())
    }

    fn remember(&self, session: &v1::SessionId, key: &str, message: &str) {
        let mut sessions = self.lock();
        let state = sessions.entry(session.clone()).or_default();
        if state
            .keys
            .insert(key.to_owned(), message.to_owned())
            .is_none()
        {
            state.order.push_back(key.to_owned());
            while state.order.len() > REMEMBERED_KEYS {
                if let Some(oldest) = state.order.pop_front() {
                    state.keys.remove(&oldest);
                }
            }
        }
    }
}

/// The pending `session/prompt` response of one v2 prompt.
pub(crate) struct V2Ack {
    responder: Mutex<Option<Responder<v2::PromptResponse>>>,
    key: Option<String>,
    session: v1::SessionId,
    turns: V2Turns,
}

impl V2Ack {
    /// Answer the prompt with the `messageId` it was inserted as. Only the
    /// first answer reaches the wire.
    fn inserted(&self, message: &str) -> Result<(), Error> {
        let Some(responder) = self
            .responder
            .lock()
            .expect("v2 prompt responder lock poisoned")
            .take()
        else {
            return Ok(());
        };
        if let Some(key) = &self.key {
            self.turns.remember(&self.session, key, message);
        }
        responder.respond(v2::PromptResponse::new(message.to_owned()))
    }

    /// Refuse the prompt before it was inserted.
    fn refuse(&self, error: Error) -> Result<(), Error> {
        match self
            .responder
            .lock()
            .expect("v2 prompt responder lock poisoned")
            .take()
        {
            Some(responder) => responder.respond_with_error(error),
            None => Ok(()),
        }
    }
}

/// The reply a v2 prompt travels the shared admission with.
pub(crate) struct V2Reply {
    ack: Arc<V2Ack>,
    connection: ConnectionTo<Client>,
    exit: Arc<Mutex<crate::project::TurnExit>>,
    usage: Arc<Mutex<crate::project::ForegroundUsage>>,
    /// The command an unkeyed prompt names: fresh, so it never replays.
    fresh: String,
    background: bool,
    ticket: super::sessions::QueuedV2Prompt,
    /// Held until this prompt has sent the `idle` it owes for `running`.
    completion: Mutex<Option<watch::Sender<bool>>>,
}

impl V2Reply {
    /// Internal completion work has no wire prompt or human message to acknowledge.
    pub(crate) fn background(
        session: v1::SessionId,
        turns: V2Turns,
        connection: ConnectionTo<Client>,
        ticket: super::sessions::QueuedV2Prompt,
        fresh: String,
    ) -> Self {
        Self {
            ack: Arc::new(V2Ack {
                responder: Mutex::new(None),
                key: None,
                session,
                turns,
            }),
            connection,
            exit: Arc::default(),
            usage: Arc::default(),
            fresh,
            background: true,
            ticket,
            completion: Mutex::new(None),
        }
    }

    pub(crate) fn is_background(&self) -> bool {
        self.background
    }

    pub(crate) fn new(
        responder: Responder<v2::PromptResponse>,
        key: Option<String>,
        session: v1::SessionId,
        turns: V2Turns,
        connection: ConnectionTo<Client>,
        ticket: super::sessions::QueuedV2Prompt,
        fresh: String,
    ) -> Self {
        Self {
            ack: Arc::new(V2Ack {
                responder: Mutex::new(Some(responder)),
                key,
                session,
                turns,
            }),
            connection,
            exit: Arc::default(),
            usage: Arc::default(),
            fresh,
            background: false,
            ticket,
            completion: Mutex::new(None),
        }
    }

    /// Report `running` once per turn.
    fn report_running(&self) {
        let mut completion = self.completion.lock().expect("v2 completion lock poisoned");
        if completion.is_some() {
            return;
        }
        *completion = Some(self.turns().open_turn(self.session()));
        self.turns()
            .send_state(&self.connection, self.session(), running_v2());
    }

    /// End a turn that reported `running` but never reached a run: its one
    /// `idle`, with the stop reason the prompt's refusal names.
    fn end_unadmitted(&self, stop_reason: v2::StopReason) {
        let Some(completion) = self.take_completion() else {
            return;
        };
        self.turns().live(self.session(), V2Live::end_turn);
        self.turns().send_state(
            &self.connection,
            self.session(),
            v2::StateUpdate::Idle(v2::IdleStateUpdate::new().stop_reason(stop_reason)),
        );
        completion.send_replace(true);
    }

    fn take_completion(&self) -> Option<watch::Sender<bool>> {
        self.completion
            .lock()
            .expect("v2 completion lock poisoned")
            .take()
    }

    fn session(&self) -> &v1::SessionId {
        &self.ack.session
    }

    fn turns(&self) -> &V2Turns {
        &self.ack.turns
    }

    pub(crate) fn key(&self) -> Option<&str> {
        self.ack.key.as_deref()
    }

    /// The command this prompt names in the session's answered window.
    pub(crate) fn command(&self) -> String {
        match self.key() {
            Some(key) => format!("v2-key:{key}"),
            None => self.fresh.clone(),
        }
    }

    /// The digest the run's receipt keeps. A keyed prompt is identified by
    /// its key alone, so a retry after a restart finds the receipt by it.
    pub(crate) fn digest(&self, request: &v1::PromptRequest) -> Result<RequestDigest, RunError> {
        match self.key() {
            Some(key) => RequestDigest::of(&serde_json::json!({ "idempotencyKey": key })),
            None => RequestDigest::of(request),
        }
    }

    pub(crate) fn ticket(&self) -> &super::sessions::QueuedV2Prompt {
        &self.ticket
    }

    /// The `messageId` this connection already answered for the key.
    pub(crate) fn known(&self) -> Option<String> {
        self.key()
            .and_then(|key| self.turns().known(self.session(), key))
    }

    pub(crate) fn inserted(&self, message: &str) -> Result<(), Error> {
        self.ack.inserted(message)
    }

    pub(crate) fn refuse(&self, error: Error) -> Result<(), Error> {
        let stop_reason = if error.code == Error::request_cancelled().code {
            v2::StopReason::Cancelled
        } else {
            let mut wire = v2::Error::new(i32::from(error.code), error.message.clone());
            wire.data = error.data.clone();
            v2::StopReason::Error(v2::ErrorStopReason::new().error(wire))
        };
        let refused = self.ack.refuse(error);
        self.end_unadmitted(stop_reason);
        refused
    }

    /// The turn is accepted and reports `running` while it still waits for
    /// the session's sandbox measurement. Execution authority still waits:
    /// the run is admitted only once the measurement settled.
    pub(crate) fn accepted(&self) {
        self.report_running();
    }

    /// Live updates in v2, and `requires_action` around every permission.
    pub(crate) fn bind(
        &self,
        bindings: RunExecutionBindings,
        root: &RunRoot,
        rate_limits: Option<Arc<dyn ego_core::quota::RateLimitsReader>>,
        lifecycle: Option<Arc<dyn LifecycleOperations>>,
    ) -> RunExecutionBindings {
        bind_v2(
            bindings,
            &self.connection,
            self.session(),
            self.turns(),
            &self.exit,
            &self.usage,
            root,
            rate_limits,
            Some(Arc::clone(&self.ack)),
            lifecycle,
        )
    }

    /// The run was admitted: the turn is running.
    pub(crate) fn admitted(&self) {
        self.report_running();
    }

    /// The prompt repeated a command that already ended. A client that lost the
    /// first answer opened a turn for it, and only an `idle` ends that turn. It
    /// names a stop reason because v2 gives no order between the answer and the
    /// updates: a client that reads this `idle` first must not take it for a
    /// snapshot from before the prompt. Another prompt that runs or waits reports
    /// its own `idle`, and an earlier one would end its turn at the client.
    pub(crate) fn end_repeat(&self, sessions: &super::sessions::Sessions) {
        let running = self
            .completion
            .lock()
            .expect("v2 completion lock poisoned")
            .is_some();
        // `running` was reported before the repeat was known: it gets its `idle`.
        if running {
            return self.end_unadmitted(v2::StopReason::EndTurn);
        }
        sessions.while_v2_idle(self.session(), Some(self.ticket()), || {
            self.turns().send_state(
                &self.connection,
                self.session(),
                v2::StateUpdate::Idle(
                    v2::IdleStateUpdate::new().stop_reason(v2::StopReason::EndTurn),
                ),
            );
        });
    }

    /// End the turn: the response first, if nothing journaled answered it,
    /// then the one `idle`.
    pub(crate) fn settle(
        &self,
        snapshot: &RunSnapshot,
        fallback: &str,
        cancel_requested: bool,
        message: &str,
    ) -> Result<(), Error> {
        self.ack.inserted(fallback)?;
        let exit = self
            .exit
            .lock()
            .expect("v2 exit reason lock poisoned")
            .clone();
        self.turns().live(self.session(), V2Live::end_turn);
        if matches!(snapshot.settlement(), Some(RunSettlement::Paused)) {
            send_update(
                &self.connection,
                self.session(),
                hold_info_v2(HoldState::Paused),
            );
        }
        let mut idle = idle_v2(snapshot.settlement(), exit, cancel_requested, message);
        if !self.background
            && let v2::StateUpdate::Idle(state) = &mut idle
        {
            state.usage = self
                .usage
                .lock()
                .expect("foreground usage lock poisoned")
                .completed()
                .map(Box::new);
        }
        self.turns()
            .send_state(&self.connection, self.session(), idle);
        if let Some(completion) = self.take_completion() {
            completion.send_replace(true);
        }
        Ok(())
    }
}

/// Bind a run's live updates to a v2 connection: v2 projection, prompt
/// insertion on each journaled user message, the last exit reason in `exit`,
/// and `requires_action` around every permission.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_v2(
    mut bindings: RunExecutionBindings,
    connection: &ConnectionTo<Client>,
    session: &v1::SessionId,
    turns: &V2Turns,
    exit: &Arc<Mutex<crate::project::TurnExit>>,
    usage: &Arc<Mutex<crate::project::ForegroundUsage>>,
    root: &RunRoot,
    rate_limits: Option<Arc<dyn ego_core::quota::RateLimitsReader>>,
    ack: Option<Arc<V2Ack>>,
    lifecycle: Option<Arc<dyn LifecycleOperations>>,
) -> RunExecutionBindings {
    turns.live(session, |live| live.set_root(root.as_path().to_path_buf()));
    bindings.sink_factory = Arc::new(V2SinkFactory {
        connection: connection.clone(),
        session: session.clone(),
        turns: turns.clone(),
        exit: Arc::clone(exit),
        usage: Arc::clone(usage),
        ack,
        rate_limits,
        lifecycle,
    });
    match bindings.human() {
        Some(human) => bindings.with_human(Arc::new(RequiresAction {
            inner: human,
            connection: connection.clone(),
            session: session.clone(),
            turns: turns.clone(),
        })),
        None => bindings,
    }
}

/// The `messageId` returned at insertion, or the request ID for a command
/// that settled without a journaled prompt.
pub(crate) fn replayed_message(
    lifecycle: Option<&dyn LifecycleOperations>,
    session: SessionId,
    request: RequestId,
) -> String {
    if let Some(lifecycle) = lifecycle {
        match lifecycle.admitted_prompt_item(session, request) {
            Ok(Some(item)) => return item_id_string(item),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "the replayed v2 prompt's message could not be read back");
            }
        }
    }
    request.uuid().to_string()
}

/// The hold state of a session, as `_meta["it.straus.ego/hold"]` on a v2
/// `session_info_update`: the key and value v1 lists and loads carry.
pub(crate) fn hold_info_v2(state: HoldState) -> v2::SessionUpdate {
    crate::project::session_info_v2(ego_acp::ns::one(
        "hold",
        serde_json::json!({ "state": state }),
    ))
}

pub(crate) fn send_update(
    connection: &ConnectionTo<Client>,
    session: &v1::SessionId,
    update: v2::SessionUpdate,
) {
    if let Err(error) = connection.send_notification(v2::UpdateSessionNotification::new(
        v2::SessionId::new(session.0.clone()),
        update,
    )) {
        tracing::warn!(%session, %error, "a v2 session update could not be delivered");
    }
}

/// Reports `requires_action` while the host decides a permission.
struct RequiresAction {
    inner: Arc<dyn HumanApprover>,
    connection: ConnectionTo<Client>,
    session: v1::SessionId,
    turns: V2Turns,
}

impl fmt::Debug for RequiresAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequiresAction")
            .field("inner", &self.inner)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl HumanApprover for RequiresAction {
    fn decide<'a>(
        &'a self,
        item: ItemId,
        request: &'a PermissionRequest,
    ) -> futures::future::BoxFuture<'a, PermissionDecision> {
        Box::pin(async move {
            self.turns
                .send_state(&self.connection, &self.session, requires_action_v2());
            let decision = self.inner.decide(item, request).await;
            self.turns
                .send_state(&self.connection, &self.session, running_v2());
            decision
        })
    }
}

/// Builds the v2 live sink for one run.
struct V2SinkFactory {
    connection: ConnectionTo<Client>,
    session: v1::SessionId,
    turns: V2Turns,
    exit: Arc<Mutex<crate::project::TurnExit>>,
    usage: Arc<Mutex<crate::project::ForegroundUsage>>,
    ack: Option<Arc<V2Ack>>,
    rate_limits: Option<Arc<dyn ego_core::quota::RateLimitsReader>>,
    lifecycle: Option<Arc<dyn LifecycleOperations>>,
}

impl EventSinkFactory for V2SinkFactory {
    fn create(&self, capabilities: &ModelCapabilities) -> Arc<dyn EventSink> {
        Arc::new(V2Sink {
            connection: self.connection.clone(),
            session: self.session.clone(),
            turns: self.turns.clone(),
            exit: Arc::clone(&self.exit),
            usage: Arc::clone(&self.usage),
            ack: self.ack.clone(),
            caps: capabilities.clone(),
            rate_limits: self.rate_limits.clone(),
            last_rate_limits: Mutex::new(Vec::new()),
            lifecycle: self.lifecycle.clone(),
        })
    }

    fn execution_policy_notice(&self, message: &str) -> Result<(), String> {
        self.connection
            .send_notification(v2::UpdateSessionNotification::new(
                v2::SessionId::new(self.session.0.clone()),
                crate::project::notice_v2(None, message, v2::NoticeSeverity::Warning),
            ))
            .map_err(|error| error.to_string())
    }
}

/// Publishes a run's public events to a v2 client, and inserts the waiting
/// prompt each journaled user message belongs to.
struct V2Sink {
    connection: ConnectionTo<Client>,
    session: v1::SessionId,
    turns: V2Turns,
    exit: Arc<Mutex<crate::project::TurnExit>>,
    usage: Arc<Mutex<crate::project::ForegroundUsage>>,
    ack: Option<Arc<V2Ack>>,
    caps: ModelCapabilities,
    rate_limits: Option<Arc<dyn ego_core::quota::RateLimitsReader>>,
    last_rate_limits: Mutex<Vec<ego_core::quota::RateLimits>>,
    /// Reads a user message's prompt images back from the session's blobs.
    lifecycle: Option<Arc<dyn LifecycleOperations>>,
}

impl V2Sink {
    /// The prompt images of a journaled user message, with their bytes.
    fn prompt_images(
        &self,
        event: &PublicEvent,
        state: &ego_core::state::SessionState,
    ) -> Vec<ego_core::generator::types::Image> {
        let PublicEvent::ItemCompleted {
            item,
            kind: ItemKind::UserMessage,
            ..
        } = event
        else {
            return Vec::new();
        };
        let (Some(lifecycle), Some(prompt)) = (&self.lifecycle, state.items.get(item)) else {
            return Vec::new();
        };
        if prompt.images.is_empty() {
            return Vec::new();
        }
        match self.session.0.parse::<SessionId>() {
            Ok(session) => lifecycle.prompt_images(session, &prompt.images),
            Err(error) => {
                tracing::warn!(session = %self.session, %error, "prompt images not echoed");
                Vec::new()
            }
        }
    }
}

impl EventSink for V2Sink {
    fn compaction_progress(
        &self,
        target: ego_core::event::id::SessionId,
        phase: ego_core::sink::CompactionProgress,
    ) {
        use ego_core::sink::CompactionProgress;
        let status = match phase {
            CompactionProgress::Started => v2::CompactionStatus::InProgress,
            CompactionProgress::Failed => v2::CompactionStatus::Failed,
            CompactionProgress::Cancelled => v2::CompactionStatus::Cancelled,
        };
        send_update(
            &self.connection,
            &self.session,
            v2::SessionUpdate::CompactionUpdate(
                v2::CompactionUpdate::new(target.to_string()).status(status),
            ),
        );
    }

    fn publish(&self, event: &PublicEvent, state: &ego_core::state::SessionState) {
        self.usage
            .lock()
            .expect("foreground usage lock poisoned")
            .observe(event, state);
        match event {
            PublicEvent::ItemCompleted {
                item,
                kind: ItemKind::UserMessage,
                ..
            } => {
                if let Some(ack) = &self.ack
                    && let Err(error) = ack.inserted(&item_id_string(*item))
                {
                    tracing::warn!(%error, "a v2 prompt's messageId could not be delivered");
                }
            }
            _ => self
                .exit
                .lock()
                .expect("v2 exit reason lock poisoned")
                .observe(event),
        }
        let images = self.prompt_images(event, state);
        let projected = self.turns.live(&self.session, |live| {
            live.project(event, state, &self.caps, &images)
        });
        for update in projected.updates {
            send_update(&self.connection, &self.session, update);
        }
        if let Some(reader) = &self.rate_limits {
            let limits = reader.rate_limits();
            let mut previous = self.last_rate_limits.lock().expect("quota projection lock");
            if *previous != limits {
                send_update(
                    &self.connection,
                    &self.session,
                    crate::project::rate_limits_v2(&limits),
                );
                *previous = limits;
            }
        }
        if projected.background_changed && !matches!(event, PublicEvent::TurnCompleted { .. }) {
            self.turns
                .send_state(&self.connection, &self.session, running_v2());
        }
    }
}

/// Convert a v2 value to the v1 value of the same wire shape.
///
/// The shared admission reads v1 types; for the shapes both versions spell
/// alike (content blocks, stdio and http MCP servers) the JSON is the same,
/// and a value that does not convert is a parameter the shared path cannot
/// serve.
pub(crate) fn same_shape<T: Serialize, U: serde::de::DeserializeOwned>(
    value: &T,
    what: &str,
) -> Result<U, Error> {
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| Error::invalid_params().data(format!("unsupported {what}: {error}")))
}

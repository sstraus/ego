//! Per-connection session registrations: admission, cancellation and steering.

use super::*;

pub(crate) struct Registered {
    pub(crate) generation: RegistrationGeneration,
    pub(crate) root: RunRoot,
    pub(crate) start_request: Option<RequestId>,
    pub(crate) answered: VecDeque<AnsweredCommand>,
    pub(crate) run: Option<(ego_core::run::RunId, ego_core::run::RunRevision)>,
    pub(crate) busy: bool,
    pub(crate) tasks: Arc<ego_core::subagent::SessionBackgroundTasks>,
    background_scheduler: bool,
    background_wake: Arc<tokio::sync::Notify>,
    v2_queue: VecDeque<RegistrationGeneration>,
    /// Wakes only this session's queued prompts and idle waiters.
    wake: Arc<tokio::sync::Notify>,
    /// A v2 turn keeps its place through its final wire update, even after
    /// `finish` releases the durable run registration.
    v2_active: Option<RegistrationGeneration>,
    v2_closing: bool,
    pub(crate) steering: Option<ego_core::turn::InteractiveIngress>,
    pub(crate) withdrawal: Option<Withdrawal>,
    pub(crate) active_cancel: Option<CancelKey>,
    pub(crate) cancel_requested: bool,
    pub(crate) mcp: Option<Arc<dyn SessionMcpAdmission>>,
    pub(crate) session_approval: Arc<AtomicBool>,
    /// The durable session this wire id drives after an in-process
    /// compaction; `None` while it drives the session it names.
    pub(crate) durable: Option<SessionId>,
    /// The successor the in-flight prompt compacted into, applied when it settles.
    pub(crate) compacted: Option<SessionId>,
}

impl Registered {
    fn remember(&mut self, command: &str, digest: &str, id: RequestId, limit: NonZeroUsize) {
        if self
            .answered
            .iter()
            .any(|entry| entry.request == command && entry.digest == digest)
        {
            return;
        }
        self.answered.push_back(AnsweredCommand {
            request: command.to_owned(),
            digest: digest.to_owned(),
            id,
        });
        while self.answered.len() > limit.get() {
            self.answered.pop_front();
        }
    }

    fn adopt_successor(&mut self, source: SessionId, target: SessionId) {
        if source == target {
            return;
        }
        // A different journal cannot reuse the source run and request IDs.
        self.durable = Some(target);
        self.run = None;
        self.start_request = None;
        self.answered.clear();
    }

    fn settle(&mut self) {
        self.withdrawal = None;
        self.active_cancel = None;
        self.busy = false;
        self.steering = None;
        self.wake.notify_waiters();
    }
}

/// A `session/cancel` that arrives while a prompt is accepted but the run it
/// names has not been admitted yet.
///
/// There is no [`CancelKey`] in that window and there cannot be one: the key is
/// minted by admission. The flag is the whole point — a cancellation must be
/// remembered even when nobody is waiting on it yet, because the task that
/// will admit the run may not have reached the question, or may be inside
/// `start` and past the point where it could have declined to begin. The
/// channel only *wakes* a waiter; it is the flag, read under the registration
/// lock, that decides.
pub(crate) struct Withdrawal {
    pub(crate) raised: bool,
    pub(crate) wake: Option<oneshot::Sender<()>>,
}

/// What one `session/cancel` found in flight under a session id.
pub(crate) enum Cancellation {
    /// A run is admitted, so the controller owns the cancellation and the key
    /// names it.
    Admitted(CancelKey, Option<Arc<dyn SessionMcpAdmission>>),
    /// A prompt is accepted and not yet admitted: the withdrawal is recorded
    /// against the registration and the prompt task answers it.
    Withdrawn,
    /// Nothing is in flight under this id.
    Nothing,
}

/// A prompt one session accepted, and the command that prompt named.
/// Re-delivering the same protocol request with the same body names that
/// command again, so the run replays its retained receipt instead of admitting
/// a second turn. Both halves matter: JSON-RPC lets a client reuse a request
/// identity it has already been answered on, and a reused identity carrying a
/// different body is new work, not a re-delivery.
pub(crate) struct AnsweredCommand {
    pub(crate) request: String,
    pub(crate) digest: String,
    pub(crate) id: RequestId,
}

pub(crate) struct PromptCorrelation {
    pub(crate) generation: RegistrationGeneration,
    pub(crate) root: RunRoot,
    pub(crate) request_id: RequestId,
    pub(crate) run: Option<(ego_core::run::RunId, ego_core::run::RunRevision)>,
    /// Resolves when this prompt is withdrawn before its run is admitted, and
    /// also when the registration holding the other half is dropped: a session
    /// that closed mid-question is not one to start a run for either.
    pub(crate) withdrawn: oneshot::Receiver<()>,
    pub(crate) mcp: Option<Arc<dyn SessionMcpAdmission>>,
    pub(crate) session_approval: Arc<AtomicBool>,
}

pub(crate) enum BeginPrompt {
    Ready(PromptCorrelation),
    Busy,
    Unknown,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RegistrationGeneration(pub(crate) u64);

pub(crate) struct SessionRegistrations {
    pub(crate) next_generation: u64,
    pub(crate) sessions: HashMap<v1::SessionId, Registered>,
    resuming: HashSet<v1::SessionId>,
    /// How many answered commands one session remembers. Read from the
    /// controller's retention so this window never outruns it: remembering a
    /// command whose receipt the run has already pruned would turn a
    /// re-delivery into a refusal, which is worse than admitting it as new.
    pub(crate) remembered: NonZeroUsize,
}

impl SessionRegistrations {
    pub(crate) fn mint_generation(&mut self) -> RegistrationGeneration {
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .expect("an ACP connection exhausted its registration generations");
        RegistrationGeneration(self.next_generation)
    }
}

#[derive(Clone)]
pub(crate) struct Sessions(pub(crate) Arc<Mutex<SessionRegistrations>>);

/// One resume owns this wire identity until its response or refusal.
pub(crate) struct ResumeReservation {
    sessions: Sessions,
    wire: v1::SessionId,
}

impl Drop for ResumeReservation {
    fn drop(&mut self) {
        self.sessions.lock().resuming.remove(&self.wire);
    }
}

/// Most v2 prompts one session may hold queued, the running one included.
pub(crate) const MAX_QUEUED_V2_PER_SESSION: usize = 16;
/// Most v2 prompts one connection may hold queued across its sessions.
pub(crate) const MAX_QUEUED_V2_PER_CONNECTION: usize = 64;

/// Why a v2 prompt was not queued.
pub(crate) enum QueueRefusal {
    NoSession,
    Full,
}

/// A connection-local reservation, not a durable submission. Dropping it
/// cannot leave a prompt that a later turn could independently consume.
pub(crate) struct QueuedV2Prompt {
    sessions: Sessions,
    id: v1::SessionId,
    ticket: RegistrationGeneration,
    wake: Arc<tokio::sync::Notify>,
}

impl QueuedV2Prompt {
    pub(crate) async fn ready(&self) -> bool {
        loop {
            let changed = self.wake.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let registrations = self.sessions.lock();
                let Some(session) = registrations.sessions.get(&self.id) else {
                    return false;
                };
                if !session.v2_queue.contains(&self.ticket) {
                    return false;
                }
                if !session.busy && session.v2_queue.front() == Some(&self.ticket) {
                    return true;
                }
            }
            changed.await;
        }
    }
}

impl Drop for QueuedV2Prompt {
    fn drop(&mut self) {
        if let Some(session) = self.sessions.lock().sessions.get_mut(&self.id) {
            if session.v2_active == Some(self.ticket) {
                session.v2_active = None;
            }
            session.v2_queue.retain(|ticket| *ticket != self.ticket);
        }
        self.wake.notify_waiters();
    }
}

impl Sessions {
    pub(crate) fn tasks(
        &self,
        id: &v1::SessionId,
    ) -> Option<Arc<ego_core::subagent::SessionBackgroundTasks>> {
        self.lock()
            .sessions
            .get(id)
            .map(|session| Arc::clone(&session.tasks))
    }

    pub(crate) fn install_tasks(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        tasks: Arc<ego_core::subagent::SessionBackgroundTasks>,
    ) {
        self.with_current(id, generation, |session| {
            let wake = Arc::clone(&session.background_wake);
            tasks.set_waker(Arc::new(move || wake.notify_one()));
            session.tasks = tasks;
        });
    }

    pub(crate) fn start_background_scheduler(
        &self,
        id: &v1::SessionId,
    ) -> Option<(
        Arc<ego_core::subagent::SessionBackgroundTasks>,
        Arc<tokio::sync::Notify>,
    )> {
        let mut registrations = self.lock();
        let session = registrations.sessions.get_mut(id)?;
        if session.background_scheduler {
            return None;
        }
        session.background_scheduler = true;
        Some((
            Arc::clone(&session.tasks),
            Arc::clone(&session.background_wake),
        ))
    }

    pub(crate) fn owns_tasks(&self, id: &v1::SessionId, wake: &Arc<tokio::sync::Notify>) -> bool {
        self.lock().sessions.get(id).is_some_and(|session| {
            !session.v2_closing && Arc::ptr_eq(&session.background_wake, wake)
        })
    }

    pub(crate) fn new(remembered: NonZeroUsize) -> Self {
        Self(Arc::new(Mutex::new(SessionRegistrations {
            next_generation: 0,
            sessions: HashMap::new(),
            resuming: HashSet::new(),
            remembered,
        })))
    }

    pub(crate) fn reserve_resume(&self, wire: &v1::SessionId) -> Option<ResumeReservation> {
        let mut registrations = self.lock();
        if registrations.resuming.contains(wire)
            || registrations.sessions.get(wire).is_some_and(|session| {
                session.busy || !session.v2_queue.is_empty() || session.v2_closing
            })
        {
            return None;
        }
        registrations.resuming.insert(wire.clone());
        Some(ResumeReservation {
            sessions: self.clone(),
            wire: wire.clone(),
        })
    }

    pub(crate) fn open(
        &self,
        id: v1::SessionId,
        root: RunRoot,
        start_request: Option<RequestId>,
        run: Option<(ego_core::run::RunId, ego_core::run::RunRevision)>,
        mcp: Option<Arc<dyn SessionMcpAdmission>>,
        session_approval: Arc<AtomicBool>,
    ) -> Option<RegistrationGeneration> {
        let mut sessions = self.lock();
        if sessions
            .sessions
            .get(&id)
            .is_some_and(|session| session.busy)
        {
            return None;
        }
        let tasks = sessions
            .sessions
            .get(&id)
            .filter(|session| !session.tasks.is_closed())
            .map(|session| Arc::clone(&session.tasks))
            .unwrap_or_default();
        if let Some(previous) = sessions.sessions.get(&id) {
            previous.wake.notify_waiters();
            previous.background_wake.notify_one();
        }
        let wake = Arc::new(tokio::sync::Notify::new());
        let background_wake = Arc::new(tokio::sync::Notify::new());
        let task_wake = Arc::clone(&background_wake);
        tasks.set_waker(Arc::new(move || task_wake.notify_one()));
        let generation = sessions.mint_generation();
        sessions.sessions.insert(
            id,
            Registered {
                generation,
                root,
                start_request,
                answered: VecDeque::new(),
                run,
                busy: false,
                tasks,
                background_scheduler: false,
                background_wake,
                v2_queue: VecDeque::new(),
                wake,
                v2_active: None,
                v2_closing: false,
                steering: None,
                withdrawal: None,
                active_cancel: None,
                cancel_requested: false,
                mcp,
                session_approval,
                durable: None,
                compacted: None,
            },
        );
        Some(generation)
    }

    /// Serialize the confinement pick with first-prompt admission.
    pub(crate) fn stage_confinement(
        &self,
        id: &v1::SessionId,
        session: SessionId,
        controls: &dyn SessionControls,
        change: SessionControlChange,
    ) -> Result<SessionControlState, Error> {
        let registrations = self.lock();
        let registered = registrations
            .sessions
            .get(id)
            .ok_or_else(|| ego_acp::errors::session_not_open(id))?;
        if registered.busy || registered.run.is_some() {
            return Err(refused_params(
                "this session has already started preparing a run; start a new \
                 session to choose a different sandbox",
            ));
        }
        if let (Some(pinned), SessionControlChange::Sandbox(pick)) = (
            registered
                .mcp
                .as_ref()
                .and_then(|mcp| mcp.pinned_confinement()),
            &change,
        ) && pinned != *pick
        {
            return Err(refused_params(format!(
                "this session's MCP servers already use the '{pinned}' sandbox; \
                 start a new session to choose a different sandbox"
            )));
        }
        // Keep the registration lock until the synchronous pick has landed.
        // `begin` cannot publish busy and read a different selection between
        // the eligibility check and this write.
        controls
            .stage(session, change)
            .map_err(|error| control_error(&error))
    }

    pub(crate) async fn wait_idle(&self, id: &v1::SessionId) {
        let Some(wake) = self
            .lock()
            .sessions
            .get(id)
            .map(|session| Arc::clone(&session.wake))
        else {
            return;
        };
        loop {
            let idle = wake.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if !self.is_busy(id) {
                return;
            }
            idle.await;
        }
    }
    /// Enqueue on the dispatch path, before spawning, to preserve wire order.
    pub(crate) fn queue_v2_prompt(
        &self,
        id: &v1::SessionId,
    ) -> Result<QueuedV2Prompt, QueueRefusal> {
        let mut registrations = self.lock();
        if registrations.resuming.contains(id) {
            return Err(QueueRefusal::NoSession);
        }
        let queued: usize = registrations
            .sessions
            .values()
            .map(|session| session.v2_queue.len())
            .sum();
        let ticket = registrations.mint_generation();
        let session = registrations
            .sessions
            .get_mut(id)
            .ok_or(QueueRefusal::NoSession)?;
        if session.v2_closing {
            return Err(QueueRefusal::NoSession);
        }
        if session.v2_queue.len() >= MAX_QUEUED_V2_PER_SESSION
            || queued >= MAX_QUEUED_V2_PER_CONNECTION
        {
            return Err(QueueRefusal::Full);
        }
        session.v2_queue.push_back(ticket);
        Ok(QueuedV2Prompt {
            sessions: self.clone(),
            id: id.clone(),
            ticket,
            wake: Arc::clone(&session.wake),
        })
    }

    /// Run `report` if the session runs no prompt and holds none but `own`. The
    /// lock is held meanwhile, so no prompt can begin, and report `running`,
    /// before the report.
    pub(crate) fn while_v2_idle(
        &self,
        id: &v1::SessionId,
        own: Option<&QueuedV2Prompt>,
        report: impl FnOnce(),
    ) {
        let own = own.map(|queued| queued.ticket);
        let registrations = self.lock();
        if !registrations.resuming.contains(id)
            && registrations.sessions.get(id).is_some_and(|session| {
                !session.busy && session.v2_queue.iter().all(|held| Some(*held) == own)
            })
        {
            report();
        }
    }

    pub(crate) fn cancel_queued_v2(&self, id: &v1::SessionId, closing: bool) {
        if let Some(session) = self.lock().sessions.get_mut(id) {
            let active = session.v2_active;
            session.v2_queue.retain(|ticket| Some(*ticket) == active);
            session.v2_closing |= closing;
            session.wake.notify_waiters();
        }
    }

    pub(crate) fn reopen_v2_admission(&self, id: &v1::SessionId) {
        if let Some(session) = self.lock().sessions.get_mut(id) {
            session.v2_closing = false;
        }
    }

    pub(crate) async fn begin_prompt(
        &self,
        id: &v1::SessionId,
        ids: &dyn IdSource,
        command: &str,
        digest: &str,
        ticket: Option<&QueuedV2Prompt>,
    ) -> BeginPrompt {
        loop {
            if let Some(ticket) = ticket
                && !ticket.ready().await
            {
                return BeginPrompt::Cancelled;
            }
            let begun = self.begin(id, ids, command, digest, ticket);
            if ticket.is_some() && matches!(begun, BeginPrompt::Busy) {
                continue;
            }
            return begun;
        }
    }
    pub(crate) fn begin(
        &self,
        id: &v1::SessionId,
        ids: &dyn IdSource,
        command: &str,
        digest: &str,
        ticket: Option<&QueuedV2Prompt>,
    ) -> BeginPrompt {
        let mut sessions = self.lock();
        if sessions.resuming.contains(id) {
            return BeginPrompt::Unknown;
        }
        if let Some(ticket) = ticket
            && !sessions.sessions.get(id).is_some_and(|session| {
                !session.v2_closing && session.v2_queue.front() == Some(&ticket.ticket)
            })
        {
            return BeginPrompt::Cancelled;
        }
        let Some(session) = sessions.sessions.get(id) else {
            return BeginPrompt::Unknown;
        };
        if session.v2_closing {
            return BeginPrompt::Unknown;
        }
        if session.busy {
            return BeginPrompt::Busy;
        }
        let generation = sessions.mint_generation();
        let remembered = sessions.remembered;
        let session = sessions
            .sessions
            .get_mut(id)
            .expect("the checked ACP session remains registered");
        session.generation = generation;
        session.busy = true;
        session.v2_active = ticket.map(|queued| queued.ticket);
        session.cancel_requested = false;
        // Minted here, under the lock that publishes `busy`, so there is no
        // instant in which this session is accepting a prompt and a
        // `session/cancel` has nowhere to land.
        let (wake, withdrawn) = oneshot::channel();
        session.withdrawal = Some(Withdrawal {
            raised: false,
            wake: Some(wake),
        });
        let replayed = session
            .answered
            .iter()
            .find(|answered| answered.request == command && answered.digest == digest)
            .map(|answered| answered.id);
        let request_id = match replayed {
            Some(id) => id,
            None if session.run.is_none() => session
                .start_request
                .unwrap_or_else(|| RequestId::from_uuid(ids.next_uuid())),
            None => RequestId::from_uuid(ids.next_uuid()),
        };
        // V2 learns keys from insertion replies or retained receipts. A
        // refused prompt must not reserve the request ID for a new session's
        // first turn: another prompt may use that ID after release.
        if replayed.is_none() && ticket.is_none() {
            // A re-delivery keeps its place in the queue rather than moving to
            // the back: it produces no new admission, so the run's own pruning
            // order — oldest admission first — is unchanged, and this window
            // has to age the same way or it will outlive the receipt it names.
            session.remember(command, digest, request_id, remembered);
        }
        BeginPrompt::Ready(PromptCorrelation {
            generation,
            root: session.root.clone(),
            request_id,
            run: session.run,
            withdrawn,
            mcp: session.mcp.as_ref().map(Arc::clone),
            session_approval: Arc::clone(&session.session_approval),
        })
    }

    /// Whether the in-memory window already names this command and digest.
    pub(crate) fn has_answered(&self, id: &v1::SessionId, command: &str, digest: &str) -> bool {
        self.lock().sessions.get(id).is_some_and(|session| {
            session
                .answered
                .iter()
                .any(|answered| answered.request == command && answered.digest == digest)
        })
    }

    /// Remember that `command` with `digest` names the retained `request`, so
    /// the next `begin` replays it. A v2 idempotency key outlives the
    /// connection, and after a restart the run's receipt is where it is found.
    pub(crate) fn remember(
        &self,
        id: &v1::SessionId,
        command: &str,
        digest: &str,
        request: RequestId,
    ) {
        let mut sessions = self.lock();
        let remembered = sessions.remembered;
        let Some(session) = sessions.sessions.get_mut(id) else {
            return;
        };
        session.remember(command, digest, request, remembered);
    }

    /// Install the admitted run's cancel key, and say whether this prompt was
    /// already withdrawn.
    ///
    /// Both halves happen under one lock, and that is the contract: a
    /// `session/cancel` that arrives while `start` is writing its transaction
    /// finds no key to name, so it leaves the flag instead, and this is the
    /// only place that can read the flag and publish the key in the same
    /// instant. Split in two, the window between them would swallow exactly
    /// that cancellation.
    pub(crate) fn install_admission(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        run_id: ego_core::run::RunId,
        revision: ego_core::run::RunRevision,
        key: CancelKey,
    ) -> bool {
        self.with_current(id, generation, |session| {
            session.run = Some((run_id, revision));
            session.active_cancel = Some(key);
            session.busy = true;
            let withdrawn = session
                .withdrawal
                .as_ref()
                .is_some_and(|withdrawal| withdrawal.raised);
            // The key answers every later cancellation, so the flag has served its
            // purpose and staying set would make a second prompt read this one's.
            session.withdrawal = None;
            withdrawn
        })
        .unwrap_or(false)
    }

    /// Record a cancellation against whatever this session has in flight.
    pub(crate) fn cancel(&self, id: &v1::SessionId) -> Cancellation {
        let mut sessions = self.lock();
        let Some(session) = sessions.sessions.get_mut(id) else {
            return Cancellation::Nothing;
        };
        if let Some(key) = session.active_cancel.clone() {
            session.cancel_requested = true;
            return Cancellation::Admitted(key, session.mcp.as_ref().map(Arc::clone));
        }
        let Some(withdrawal) = session.withdrawal.as_mut() else {
            return Cancellation::Nothing;
        };
        withdrawal.raised = true;
        if let Some(wake) = withdrawal.wake.take() {
            // A closed receiver means the prompt task is past the point where
            // it waits; the flag above is what it reads then.
            let _ = wake.send(());
        }
        Cancellation::Withdrawn
    }

    pub(crate) fn finish(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        snapshot: &RunSnapshot,
        successor: Option<SessionId>,
    ) -> bool {
        self.with_current(id, generation, |session| {
            let cancel_requested = session.cancel_requested;
            session.run = Some((snapshot.run_id(), snapshot.revision()));
            if let Some(target) = successor {
                session.adopt_successor(snapshot.session_id(), target);
            }
            session.settle();
            session.cancel_requested = false;
            cancel_requested
        })
        .unwrap_or(false)
    }

    pub(crate) fn refuse(&self, id: &v1::SessionId, generation: RegistrationGeneration) {
        let _ = self.with_current(id, generation, |session| {
            session.settle();
        });
    }

    /// Record that the in-flight prompt continued in `target`.
    pub(crate) fn compacted(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        target: SessionId,
    ) {
        let _ = self.with_current(id, generation, |session| {
            session.compacted = Some(target);
        });
    }

    /// The successor the settled prompt compacted into, if any.
    pub(crate) fn take_compaction(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
    ) -> Option<SessionId> {
        self.with_current(id, generation, |session| session.compacted.take())
            .flatten()
    }

    /// Drive `durable` under `id`: the successor a compaction recorded in its
    /// durable lineage, found again when the session is reopened.
    pub(crate) fn bind_durable(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        durable: SessionId,
    ) {
        let _ = self.with_current(id, generation, |session| {
            session.durable = Some(durable);
        });
    }

    /// Continue the registered v2 session in the explicit compaction's successor.
    /// A retry of an older transition must not rewind the binding.
    pub(crate) fn rebind(
        &self,
        id: &v1::SessionId,
        named: SessionId,
        source: SessionId,
        target: SessionId,
    ) {
        if let Some(session) = self.lock().sessions.get_mut(id)
            && session.durable.unwrap_or(named) == source
        {
            session.adopt_successor(source, target);
        }
    }

    /// The durable session that requests naming `id` reach.
    pub(crate) fn durable(&self, id: &v1::SessionId, named: SessionId) -> SessionId {
        self.lock()
            .sessions
            .get(id)
            .and_then(|session| session.durable)
            .unwrap_or(named)
    }

    pub(crate) fn steering(
        &self,
        id: &v1::SessionId,
    ) -> Result<Option<ego_core::turn::InteractiveIngress>, Error> {
        let registrations = self.lock();
        let session = registrations
            .sessions
            .get(id)
            .ok_or_else(|| refused_params("unknown steering sessionId"))?;
        Ok(session.steering.clone())
    }

    pub(crate) fn install_steering(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        ingress: ego_core::turn::InteractiveIngress,
    ) {
        let _ = self.with_current(id, generation, |session| {
            if session.busy {
                session.steering = Some(ingress);
            }
        });
    }

    pub(crate) fn is_busy(&self, id: &v1::SessionId) -> bool {
        self.lock()
            .sessions
            .get(id)
            .is_some_and(|session| session.busy)
    }

    pub(crate) fn mcp(&self, id: &v1::SessionId) -> Option<Arc<dyn SessionMcpAdmission>> {
        self.lock().sessions.get(id)?.mcp.clone()
    }

    pub(crate) fn close(&self, id: &v1::SessionId) -> Option<Arc<dyn SessionMcpAdmission>> {
        let removed = self.lock().sessions.remove(id)?;
        removed.wake.notify_waiters();
        removed.mcp
    }

    fn with_current<T>(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        apply: impl FnOnce(&mut Registered) -> T,
    ) -> Option<T> {
        self.lock()
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation)
            .map(apply)
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, SessionRegistrations> {
        self.0
            .lock()
            .expect("a poisoned lock means an ACP handler panicked mid-session")
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn open(sessions: &Sessions, name: &str) -> v1::SessionId {
        let id = v1::SessionId::new(name.to_owned());
        let root = RunRoot::new(std::env::current_dir().unwrap()).unwrap();
        sessions
            .open(
                id.clone(),
                root,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        id
    }

    // Catches: a completion from the old registration settling or rebinding
    // a session opened again under the same wire id.
    #[test]
    fn a_stale_generation_cannot_settle_or_rebind_a_reopened_session() {
        let sessions = Sessions::new(NonZeroUsize::new(4).unwrap());
        let wire = open(&sessions, "reopened");
        let stale = sessions.lock().sessions[&wire].generation;
        open(&sessions, "reopened");
        let current = sessions.lock().sessions[&wire].generation;
        sessions.lock().sessions.get_mut(&wire).unwrap().busy = true;
        let named = SessionId::new();
        let successor = SessionId::new();
        sessions.refuse(&wire, stale);
        sessions.bind_durable(&wire, stale, successor);
        sessions.compacted(&wire, stale, successor);
        assert!(sessions.is_busy(&wire));
        assert_eq!(sessions.durable(&wire, named), named);
        assert!(sessions.take_compaction(&wire, current).is_none());
        sessions.bind_durable(&wire, current, successor);
        assert_eq!(sessions.durable(&wire, named), successor);
        sessions.refuse(&wire, current);
        assert!(!sessions.is_busy(&wire));
    }

    // Catches: an unbounded v2 queue, or one session's backlog starving another.
    #[test]
    fn a_full_session_queue_refuses_and_leaves_other_sessions_open() {
        let sessions = Sessions::new(NonZeroUsize::new(4).unwrap());
        let busy = open(&sessions, "busy");
        let other = open(&sessions, "other");
        let held: Vec<_> = (0..MAX_QUEUED_V2_PER_SESSION)
            .map(|_| sessions.queue_v2_prompt(&busy).ok().unwrap())
            .collect();
        assert!(matches!(
            sessions.queue_v2_prompt(&busy),
            Err(QueueRefusal::Full)
        ));
        assert!(sessions.queue_v2_prompt(&other).is_ok());
        drop(held);
        assert!(sessions.queue_v2_prompt(&busy).is_ok());
    }

    // Catches: a ticket drop in one session waking the waiters of every session.
    #[test]
    fn a_ticket_drop_wakes_only_its_own_session() {
        let sessions = Sessions::new(NonZeroUsize::new(4).unwrap());
        let a = open(&sessions, "a");
        let b = open(&sessions, "b");
        let ticket_a = sessions.queue_v2_prompt(&a).ok().unwrap();
        let ticket_b = sessions.queue_v2_prompt(&b).ok().unwrap();
        let mut woken = std::pin::pin!(ticket_b.wake.notified());
        woken.as_mut().enable();
        drop(ticket_a);
        assert!(futures::FutureExt::now_or_never(woken.as_mut()).is_none());
    }
}

//! Per-connection session registrations: admission, cancellation and steering.

use super::*;

pub(crate) struct Registered {
    pub(crate) generation: RegistrationGeneration,
    pub(crate) root: RunRoot,
    pub(crate) start_request: Option<RequestId>,
    pub(crate) answered: VecDeque<AnsweredCommand>,
    pub(crate) run: Option<(ego_core::run::RunId, ego_core::run::RunRevision)>,
    pub(crate) busy: bool,
    v2_queue: VecDeque<RegistrationGeneration>,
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
pub(crate) struct Sessions(
    pub(crate) Arc<Mutex<SessionRegistrations>>,
    pub(crate) Arc<tokio::sync::Notify>,
);

/// A connection-local reservation, not a durable submission. Dropping it
/// cannot leave a prompt that a later turn could independently consume.
pub(crate) struct QueuedV2Prompt {
    sessions: Sessions,
    id: v1::SessionId,
    ticket: RegistrationGeneration,
}

impl QueuedV2Prompt {
    pub(crate) async fn ready(&self) -> bool {
        loop {
            let changed = self.sessions.1.notified();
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
        self.sessions.1.notify_waiters();
    }
}

impl Sessions {
    pub(crate) fn new(remembered: NonZeroUsize) -> Self {
        Self(
            Arc::new(Mutex::new(SessionRegistrations {
                next_generation: 0,
                sessions: HashMap::new(),
                remembered,
            })),
            Arc::default(),
        )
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
                v2_queue: VecDeque::new(),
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
        loop {
            let idle = self.1.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if !self.is_busy(id) {
                return;
            }
            idle.await;
        }
    }
    /// Enqueue on the dispatch path, before spawning, to preserve wire order.
    pub(crate) fn queue_v2_prompt(&self, id: &v1::SessionId) -> Option<QueuedV2Prompt> {
        let mut registrations = self.lock();
        let ticket = registrations.mint_generation();
        let session = registrations.sessions.get_mut(id)?;
        if session.v2_closing {
            return None;
        }
        session.v2_queue.push_back(ticket);
        Some(QueuedV2Prompt {
            sessions: self.clone(),
            id: id.clone(),
            ticket,
        })
    }

    pub(crate) fn cancel_queued_v2(&self, id: &v1::SessionId, closing: bool) {
        if let Some(session) = self.lock().sessions.get_mut(id) {
            let active = session.v2_active;
            session.v2_queue.retain(|ticket| Some(*ticket) == active);
            session.v2_closing |= closing;
        }
        self.1.notify_waiters();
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
        resume: bool,
        ticket: Option<&QueuedV2Prompt>,
    ) -> BeginPrompt {
        loop {
            if let Some(ticket) = ticket {
                if !ticket.ready().await {
                    return BeginPrompt::Cancelled;
                }
            } else if resume {
                self.wait_idle(id).await;
            }
            let begun = self.begin(id, ids, command, digest, ticket);
            if (resume || ticket.is_some()) && matches!(begun, BeginPrompt::Busy) {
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
            session.answered.push_back(AnsweredCommand {
                request: command.to_owned(),
                digest: digest.to_owned(),
                id: request_id,
            });
            while session.answered.len() > remembered.get() {
                session.answered.pop_front();
            }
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
        if session
            .answered
            .iter()
            .any(|answered| answered.request == command && answered.digest == digest)
        {
            return;
        }
        session.answered.push_back(AnsweredCommand {
            request: command.to_owned(),
            digest: digest.to_owned(),
            id: request,
        });
        while session.answered.len() > remembered.get() {
            session.answered.pop_front();
        }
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
        let mut sessions = self.lock();
        let Some(session) = sessions
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation)
        else {
            return false;
        };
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
        if let Some(session) = self
            .lock()
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation)
        {
            let cancel_requested = session.cancel_requested;
            session.run = Some((snapshot.run_id(), snapshot.revision()));
            if let Some(target) = successor {
                // The run belongs to the source; the next prompt starts one in
                // the successor, so no earlier command can replay into it.
                session.durable = Some(target);
                session.run = None;
                session.start_request = None;
                session.answered.clear();
            }
            session.withdrawal = None;
            session.active_cancel = None;
            session.busy = false;
            session.steering = None;
            self.1.notify_waiters();
            session.cancel_requested = false;
            return cancel_requested;
        }
        false
    }

    pub(crate) fn refuse(&self, id: &v1::SessionId, generation: RegistrationGeneration) {
        if let Some(session) = self
            .lock()
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation)
        {
            session.withdrawal = None;
            session.active_cancel = None;
            session.busy = false;
            session.steering = None;
            self.1.notify_waiters();
        }
    }

    /// Record that the in-flight prompt continued in `target`.
    pub(crate) fn compacted(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        target: SessionId,
    ) {
        if let Some(session) = self
            .lock()
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation)
        {
            session.compacted = Some(target);
        }
    }

    /// The successor the settled prompt compacted into, if any.
    pub(crate) fn take_compaction(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
    ) -> Option<SessionId> {
        self.lock()
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation)
            .and_then(|session| session.compacted.take())
    }

    /// Drive `durable` under `id`: the successor a compaction recorded in its
    /// durable lineage, found again when the session is reopened.
    pub(crate) fn bind_durable(
        &self,
        id: &v1::SessionId,
        generation: RegistrationGeneration,
        durable: SessionId,
    ) {
        if let Some(session) = self
            .lock()
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation)
        {
            session.durable = Some(durable);
        }
    }

    /// Drive `durable` under `id` from now on, whichever registration holds
    /// it: an explicit v2 compaction continues the session in its successor.
    pub(crate) fn rebind(&self, id: &v1::SessionId, durable: SessionId) {
        if let Some(session) = self.lock().sessions.get_mut(id) {
            session.durable = Some(durable);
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
        if let Some(session) = self
            .lock()
            .sessions
            .get_mut(id)
            .filter(|session| session.generation == generation && session.busy)
        {
            session.steering = Some(ingress);
        }
    }

    pub(crate) fn is_busy(&self, id: &v1::SessionId) -> bool {
        self.lock()
            .sessions
            .get(id)
            .is_some_and(|session| session.busy)
    }

    pub(crate) fn close(&self, id: &v1::SessionId) -> Option<Arc<dyn SessionMcpAdmission>> {
        let removed = self
            .lock()
            .sessions
            .remove(id)
            .and_then(|session| session.mcp);
        self.1.notify_waiters();
        removed
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, SessionRegistrations> {
        self.0
            .lock()
            .expect("a poisoned lock means an ACP handler panicked mid-session")
    }
}

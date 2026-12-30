//! Common process lifecycle: pipes, bounds, cancellation and tree cleanup.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use ego_core::event::domain::CancelCause;
use ego_core::event::id::DetachedExecId;
use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::hook::EffectScope;
use ego_core::permit::residual::{ResidualDecision, ResidualWriteDesk};
use ego_core::permit::{
    CanonPath, CleanupCertainty, DetachedExecLines, DetachedExecMonitor, DetachedExecOutcome,
    DetachedExecSnapshot, DuplexEnd, DuplexSession, DuplexSettlement, ExecCaps, ProcessError,
    RunConfinement, SandboxAccess, SandboxGrant, SandboxGrantPort, SpawnSpec, StreamProvenance,
    ToolContentBlock, ToolResult, TransportError, TransportFailure,
};
use ego_core::store::evidence::{EvidenceError, EvidenceStore as _, EvidenceWriter};
use ego_core::turn::CancelToken;
use futures::future::BoxFuture;
use futures::io::{AsyncRead as FuturesAsyncRead, AsyncWrite as FuturesAsyncWrite};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::store::SessionEvidenceStore;
use crate::suspension::ActiveClock;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use super::ExecLimits;
use super::backend::{Backend, executable, prefixed_command};
use super::denial;
use super::monitor::{self, LineMonitor};
use super::process_tree::ManagedChild;

const PIPE_CHUNK_BYTES: usize = 16 * 1024;
const PIPE_CHANNEL_CHUNKS: usize = 4;

type TrackedExec<'a> = (
    &'a Arc<Mutex<BTreeMap<DetachedExecId, BackgroundEntry>>>,
    DetachedExecId,
);

type BackgroundWake = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
type ForegroundReleaseHook = fn(&RunProcessContext, DetachedExecId);

type WidenedBackend = (Vec<SandboxGrant>, Vec<CanonPath>, Arc<dyn Backend>);

/// Process state captured once and shared by the run's normal and duplex
/// process adapters.
pub(crate) struct RunProcessContext {
    backend: Arc<dyn Backend>,
    evidence: SessionEvidenceStore,
    cancel: CancelToken,
    limits: ExecLimits,
    confinement: RunConfinement,
    capabilities: ExecCaps,
    background: Arc<Mutex<BTreeMap<DetachedExecId, BackgroundEntry>>>,
    background_changed: Arc<Condvar>,
    background_closed: std::sync::atomic::AtomicBool,
    background_waker: Arc<Mutex<Option<BackgroundWake>>>,
    foreground: Mutex<Option<DetachedExecId>>,
    /// The per-call cancellation of the untracked foreground exec running
    /// now; it also observes the turn's cancellation.
    foreground_call: Mutex<Option<CancelToken>>,
    #[cfg(test)]
    before_foreground_release: Mutex<Option<ForegroundReleaseHook>>,
    sandbox_grants: Option<Arc<dyn SandboxGrantPort>>,
    /// The session desk that puts Adaptive write refusals to the judge.
    residual: Option<Arc<ResidualWriteDesk>>,
    /// The last profile rendered for a grant list, so a run of commands under
    /// the same grants shares one private profile file.
    widened: Mutex<Option<WidenedBackend>>,
}

struct BackgroundEntry {
    promoted: bool,
    cancel: CancelToken,
    cancelled: bool,
    outcome: Option<DetachedExecOutcome>,
    output: Arc<Mutex<LiveOutput>>,
}

struct ExecutionContext {
    backend: Arc<dyn Backend>,
    evidence: SessionEvidenceStore,
    cancel: CancelToken,
    limits: ExecLimits,
}

#[derive(Default)]
struct LiveOutput {
    stdout: TailBytes,
    stderr: TailBytes,
    latest: TailBytes,
    /// The model's subscription and the waker it notifies.
    monitor: Option<(LineMonitor, Arc<Mutex<Option<BackgroundWake>>>)>,
}

#[derive(Default)]
struct TailBytes {
    bytes: Vec<u8>,
    omitted: u64,
}

impl TailBytes {
    fn append(&mut self, chunk: &[u8], limit: usize) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > limit {
            let excess = self.bytes.len() - limit;
            self.bytes.drain(..excess);
            self.omitted = self.omitted.saturating_add(excess as u64);
        }
    }
}

impl RunProcessContext {
    pub(crate) fn confinement(&self) -> ego_core::permit::Confinement {
        self.confinement.level()
    }

    pub(crate) fn residual_desk(&self) -> Option<Arc<ResidualWriteDesk>> {
        self.residual.clone()
    }

    pub(crate) fn new(
        backend: Arc<dyn Backend>,
        evidence: SessionEvidenceStore,
        cancel: CancelToken,
        limits: ExecLimits,
        confinement: RunConfinement,
        capabilities: ExecCaps,
        sandbox_grants: Option<Arc<dyn SandboxGrantPort>>,
    ) -> Self {
        Self {
            backend,
            evidence,
            cancel,
            limits,
            confinement,
            capabilities,
            background: Arc::new(Mutex::new(BTreeMap::new())),
            background_changed: Arc::new(Condvar::new()),
            background_closed: std::sync::atomic::AtomicBool::new(false),
            background_waker: Arc::new(Mutex::new(None)),
            foreground: Mutex::new(None),
            foreground_call: Mutex::new(None),
            #[cfg(test)]
            before_foreground_release: Mutex::new(None),
            sandbox_grants,
            residual: None,
            widened: Mutex::new(None),
        }
    }

    /// Put Adaptive write refusals to the session's judge desk.
    pub(crate) fn with_residual_desk(mut self, desk: Option<Arc<ResidualWriteDesk>>) -> Self {
        self.residual = desk;
        self
    }

    pub(crate) fn set_background_waker(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *self.background_waker.lock().expect("background waker lock") = Some(wake);
    }

    pub(crate) async fn execute(&self, spec: &SpawnSpec) -> Result<ToolResult, ProcessError> {
        let call = CancelToken::new();
        let turn = self.cancel.clone();
        let forwarded = call.clone();
        let forward = super::runtime_handle().spawn(async move {
            let cause = turn.cancelled().await;
            forwarded.cancel(cause);
        });
        *self.foreground_call.lock().expect("foreground call lock") = Some(call);
        let result = self.execute_inner(spec, None, None, None, None).await;
        *self.foreground_call.lock().expect("foreground call lock") = None;
        forward.abort();
        result
    }

    /// Stop the untracked foreground exec running now, and only it.
    pub(crate) fn cancel_foreground(&self) -> Result<(), ProcessError> {
        let slot = self.foreground_call.lock().expect("foreground call lock");
        let call = slot
            .as_ref()
            .ok_or_else(|| ProcessError::Invariant("no foreground exec is running".into()))?;
        call.cancel(CancelCause::User);
        Ok(())
    }

    /// The cancellation an untracked foreground spawn obeys: its call token
    /// while one is registered, otherwise the turn's.
    fn foreground_cancel(&self) -> CancelToken {
        self.foreground_call
            .lock()
            .expect("foreground call lock")
            .clone()
            .unwrap_or_else(|| self.cancel.clone())
    }

    pub(crate) fn start_background(
        self: &Arc<Self>,
        id: DetachedExecId,
        spec: &SpawnSpec,
        execution: &Arc<Self>,
    ) -> Result<(), ProcessError> {
        self.start_tracked(id, spec, execution, true, None)
    }

    fn start_tracked(
        self: &Arc<Self>,
        id: DetachedExecId,
        spec: &SpawnSpec,
        execution: &Arc<Self>,
        promoted: bool,
        reply: Option<oneshot::Sender<Result<ToolResult, ProcessError>>>,
    ) -> Result<(), ProcessError> {
        execution
            .confinement
            .requirements()
            .check(execution.capabilities)
            .map_err(ProcessError::MissingCapabilities)?;
        let cancel = CancelToken::new();
        let output = Arc::new(Mutex::new(LiveOutput::default()));
        {
            let mut entries = self.background.lock().map_err(|_| {
                ProcessError::Backend("background process registry lock poisoned".into())
            })?;
            if self
                .background_closed
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(ProcessError::Invariant(
                    "session process owner is closed".into(),
                ));
            }
            if entries.contains_key(&id) {
                return Err(ProcessError::Invariant(
                    "duplicate background process ID".into(),
                ));
            }
            entries.insert(
                id,
                BackgroundEntry {
                    promoted,
                    cancel: cancel.clone(),
                    cancelled: false,
                    outcome: None,
                    output: Arc::clone(&output),
                },
            );
        }
        let context = Arc::clone(execution);
        let spec = spec.clone();
        let registry = Arc::clone(&self.background);
        let changed = Arc::clone(&self.background_changed);
        let waker = Arc::clone(&self.background_waker);
        super::runtime_handle().spawn(async move {
            let result = context
                .execute_inner(
                    &spec,
                    None,
                    Some(cancel),
                    Some(output),
                    Some((&registry, id)),
                )
                .await;
            let mut promoted = false;
            if let Ok(mut entries) = registry.lock()
                && let Some(entry) = entries.get_mut(&id)
            {
                if let Ok(mut output) = entry.output.lock()
                    && let Some((monitor, _)) = output.monitor.as_mut()
                {
                    monitor.arm_deadline(None);
                }
                entry.outcome = Some(if entry.cancelled {
                    DetachedExecOutcome::Cancelled
                } else {
                    detached_outcome(result.clone())
                });
                promoted = entry.promoted;
                changed.notify_all();
            }
            // Publish only after the outcome and output are observable, and
            // never call host code under the registry lock.
            if promoted {
                wake_background(&waker);
            }
            if let Some(reply) = reply {
                let _ = reply.send(result);
            }
        });
        Ok(())
    }

    pub(crate) fn foreground_exec(&self) -> Option<DetachedExecId> {
        *self.foreground.lock().expect("foreground exec lock")
    }

    pub(crate) fn tracked_output(&self, id: DetachedExecId) -> Option<Vec<u8>> {
        let entries = self.background.lock().ok()?;
        let entry = entries.get(&id)?;
        if entry.promoted || entry.outcome.is_some() {
            return None;
        }
        let output = entry.output.lock().ok()?;
        Some(output.latest.bytes.clone())
    }

    pub(crate) fn detach_foreground(&self, id: DetachedExecId) -> Result<(), ProcessError> {
        let mut entries = self.background.lock().map_err(|_| {
            ProcessError::Backend("background process registry lock poisoned".into())
        })?;
        let entry = entries
            .get_mut(&id)
            .ok_or(ProcessError::UnknownBackground { id })?;
        entry.promoted = true;
        let settled = entry.outcome.is_some();
        drop(entries);
        if settled {
            wake_background(&self.background_waker);
        }
        Ok(())
    }

    pub(crate) async fn execute_promotable(
        self: &Arc<Self>,
        owner: &Arc<Self>,
        spec: &SpawnSpec,
    ) -> Result<ToolResult, ProcessError> {
        let id = DetachedExecId::new();
        let (reply, mut answer) = oneshot::channel();
        owner.start_tracked(id, spec, self, false, Some(reply))?;
        *self.foreground.lock().expect("foreground exec lock") = Some(id);
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        let result = loop {
            // Promotion wins over completion: the admitted handle must have
            // one journal settlement even when the child exits at Ctrl+B.
            let promoted = owner
                .background
                .lock()
                .expect("background exec lock")
                .get(&id)
                .is_some_and(|entry| entry.promoted);
            if promoted {
                break None;
            }
            if self.cancel.is_cancelled() {
                owner.cancel_background(id)?;
            }
            tokio::select! {
                result = &mut answer => break Some(result.map_err(|error| {
                    ProcessError::Backend(format!("process task failed: {error}"))
                })?),
                _ = tick.tick() => {},
            }
        };
        // Let tests admit promotion after the completion reply wins, without
        // depending on thread timing or changing the real child outcome.
        #[cfg(test)]
        if let Some(hook) = self
            .before_foreground_release
            .lock()
            .expect("foreground release hook lock")
            .take()
        {
            hook(owner, id);
        }
        *self.foreground.lock().expect("foreground exec lock") = None;
        let mut entries = owner.background.lock().expect("background exec lock");
        // Decide ownership and release the foreground entry under the same
        // lock as detach_foreground: an admitted promotion must return its ID,
        // even when the completion reply won the select above. Once removed,
        // a late promotion is rejected instead of admitting an orphan handle.
        if entries.get(&id).is_some_and(|entry| entry.promoted) {
            Ok(ToolResult::builtin(format!("background exec id: {id}")))
        } else {
            entries.remove(&id);
            result.expect("foreground completion reply")
        }
    }

    pub(crate) fn background_status(
        &self,
        id: DetachedExecId,
    ) -> Result<DetachedExecSnapshot, ProcessError> {
        let entries = self.background.lock().map_err(|_| {
            ProcessError::Backend("background process registry lock poisoned".into())
        })?;
        let entry = entries
            .get(&id)
            .ok_or(ProcessError::UnknownBackground { id })?;
        let output = entry
            .output
            .lock()
            .map_err(|_| ProcessError::Backend("background output lock poisoned".into()))?;
        Ok(DetachedExecSnapshot {
            id,
            outcome: entry.outcome.clone(),
            stdout_tail: output.stdout.bytes.clone(),
            stderr_tail: output.stderr.bytes.clone(),
            stdout_omitted: output.stdout.omitted,
            stderr_omitted: output.stderr.omitted,
        })
    }

    pub(crate) fn monitor_background(
        &self,
        id: DetachedExecId,
        request: DetachedExecMonitor,
    ) -> Result<(), ProcessError> {
        let compiled = monitor::compile(&request)?;
        let started = Instant::now();
        let deadline = request
            .until_ms
            .map(|ms| {
                started
                    .checked_add(Duration::from_millis(ms))
                    .ok_or_else(|| ProcessError::Invariant("monitor until_ms is too large".into()))
            })
            .transpose()?;
        let entries = self.background.lock().map_err(|_| {
            ProcessError::Backend("background process registry lock poisoned".into())
        })?;
        let entry = entries
            .get(&id)
            .filter(|entry| entry.promoted)
            .ok_or(ProcessError::UnknownBackground { id })?;
        // The settlement is published under the registry lock, so no line
        // can arrive for a monitor installed after this check.
        if entry.outcome.is_some() {
            return Ok(());
        }
        let mut output = entry
            .output
            .lock()
            .map_err(|_| ProcessError::Backend("background output lock poisoned".into()))?;
        let output = &mut *output;
        match &mut output.monitor {
            Some((existing, _)) => existing.retarget(compiled),
            None => {
                output.monitor = Some((
                    LineMonitor::new(compiled, &output.stdout.bytes, &output.stderr.bytes),
                    Arc::clone(&self.background_waker),
                ));
            }
        }
        let token = deadline.map(|_| (Arc::new(()), tokio_util::sync::CancellationToken::new()));
        output
            .monitor
            .as_mut()
            .expect("monitor installed")
            .0
            .arm_deadline(token.clone());
        if let (Some(deadline), Some((token, cancel))) = (deadline, token) {
            let registry = Arc::clone(&self.background);
            let waker = Arc::clone(&self.background_waker);
            super::runtime_handle().spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                    _ = cancel.cancelled() => return,
                }
                let wake = registry
                    .lock()
                    .ok()
                    .and_then(|entries| {
                        let entry = entries.get(&id)?;
                        if entry.outcome.is_some() || entry.cancelled {
                            return None;
                        }
                        let mut output = entry.output.lock().ok()?;
                        Some(
                            output
                                .monitor
                                .as_mut()?
                                .0
                                .expire_deadline(&token, started.elapsed().as_millis()),
                        )
                    })
                    .unwrap_or(false);
                if wake {
                    wake_background(&waker);
                }
            });
        }
        Ok(())
    }

    /// Keep unconfirmed output queued even after the process settles.
    pub(crate) fn deliver_background_output(
        &self,
        id: DetachedExecId,
        commit: &mut dyn FnMut(&DetachedExecLines) -> bool,
    ) -> Result<bool, ProcessError> {
        let (output, settled) = {
            let entries = self.background.lock().map_err(|_| {
                ProcessError::Backend("background process registry lock poisoned".into())
            })?;
            let Some(entry) = entries.get(&id) else {
                return Ok(false);
            };
            (Arc::clone(&entry.output), entry.outcome.is_some())
        };
        let mut output = output
            .lock()
            .map_err(|_| ProcessError::Backend("background output lock poisoned".into()))?;
        let delivered = output
            .monitor
            .as_mut()
            .is_some_and(|(monitor, _)| monitor.deliver(id, commit));
        if settled
            && !output
                .monitor
                .as_ref()
                .is_some_and(|(monitor, _)| monitor.ready())
        {
            output.monitor = None;
        }
        Ok(delivered)
    }

    pub(crate) fn background_output_ready(&self, id: DetachedExecId) -> bool {
        let Ok(entries) = self.background.lock() else {
            return false;
        };
        entries.get(&id).is_some_and(|entry| {
            entry.output.lock().is_ok_and(|output| {
                output
                    .monitor
                    .as_ref()
                    .is_some_and(|(monitor, _)| monitor.ready())
            })
        })
    }

    pub(crate) fn cancel_background(&self, id: DetachedExecId) -> Result<(), ProcessError> {
        let mut entries = self.background.lock().map_err(|_| {
            ProcessError::Backend("background process registry lock poisoned".into())
        })?;
        let entry = entries
            .get_mut(&id)
            .ok_or(ProcessError::UnknownBackground { id })?;
        if entry.outcome.is_none() {
            entry.cancelled = true;
            entry.cancel.cancel(CancelCause::User);
        }
        Ok(())
    }

    pub(crate) fn close_background(&self) {
        // Serialize revocation with insertion: a turn still unwinding after a
        // disconnected host cannot insert a process behind shutdown's join.
        if let Ok(_entries) = self.background.lock() {
            self.background_closed
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.cancel_all_background();
        self.wait_background_shutdown();
    }

    pub(crate) fn cancel_all_background(&self) {
        if let Ok(entries) = self.background.lock() {
            for entry in entries.values() {
                entry.cancel.cancel(CancelCause::Host);
            }
        }
    }

    pub(crate) fn wait_background_shutdown(&self) {
        let deadline = Instant::now()
            + self.limits.termination_grace().saturating_mul(3)
            + Duration::from_secs(1);
        let Ok(mut entries) = self.background.lock() else {
            return;
        };
        while entries.values().any(|entry| entry.outcome.is_none()) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::error!(
                    "background process cleanup did not settle before shutdown deadline"
                );
                break;
            }
            let Ok((next, _)) = self.background_changed.wait_timeout(entries, remaining) else {
                return;
            };
            entries = next;
        }
    }

    pub(crate) async fn execute_handler(
        &self,
        spec: &SpawnSpec,
        input: &[u8],
        scope: EffectScope,
    ) -> Result<ToolResult, ProcessError> {
        if scope.is_cancelled() {
            return Err(ProcessError::Cancelled);
        }
        if Instant::now() >= scope.deadline() {
            return Err(ProcessError::Timeout {
                timeout: scope.timeout(),
            });
        }
        self.execute_inner(spec, Some((input.to_vec(), scope)), None, None, None)
            .await
    }

    async fn execute_inner(
        &self,
        spec: &SpawnSpec,
        handler: Option<(Vec<u8>, EffectScope)>,
        background_cancel: Option<CancelToken>,
        live_output: Option<Arc<Mutex<LiveOutput>>>,
        tracked: Option<TrackedExec<'_>>,
    ) -> Result<ToolResult, ProcessError> {
        self.confinement
            .requirements()
            .check(self.capabilities)
            .map_err(ProcessError::MissingCapabilities)?;
        // A confined child that exits on a refusal always gets the sandbox
        // note, with nobody to ask when no seat is attached.
        let confined = self.confinement.level() != ego_core::permit::Confinement::Off;
        match (&self.sandbox_grants, &self.residual, &handler) {
            (Some(_), _, None) | (_, Some(_), None) => {
                self.execute_asking(spec, background_cancel, live_output, tracked)
                    .await
            }
            (None, None, None) if confined => {
                self.execute_asking(spec, background_cancel, live_output, tracked)
                    .await
            }
            _ => {
                let backend = self.backend_under(&self.repository_grants(), &[])?;
                self.spawn_once(backend, spec, handler, background_cancel, live_output)
                    .await
            }
        }
    }

    async fn spawn_once(
        &self,
        backend: Arc<dyn Backend>,
        spec: &SpawnSpec,
        handler: Option<(Vec<u8>, EffectScope)>,
        background_cancel: Option<CancelToken>,
        live_output: Option<Arc<Mutex<LiveOutput>>>,
    ) -> Result<ToolResult, ProcessError> {
        let context = ExecutionContext {
            backend,
            evidence: self.evidence.clone(),
            cancel: match (&background_cancel, &handler) {
                (Some(cancel), _) => cancel.clone(),
                (None, Some(_)) => self.cancel.clone(),
                (None, None) => self.foreground_cancel(),
            },
            limits: self.limits,
        };
        let spec = spec.clone();
        super::runtime_handle()
            .spawn(async move {
                execute(context, &spec, handler, background_cancel, live_output).await
            })
            .await
            .map_err(|error| ProcessError::Backend(format!("process task failed: {error}")))?
    }

    /// Serve one refusal after the child exits. A grant affects only a later
    /// explicit call: a partially executed command is never replayed here.
    async fn execute_asking(
        &self,
        spec: &SpawnSpec,
        background_cancel: Option<CancelToken>,
        live_output: Option<Arc<Mutex<LiveOutput>>>,
        tracked: Option<TrackedExec<'_>>,
    ) -> Result<ToolResult, ProcessError> {
        let grants = self
            .sandbox_grants
            .as_deref()
            .filter(|_| !is_promoted(tracked));
        let judged = self
            .residual
            .as_ref()
            .map_or_else(Vec::new, |desk| desk.grants());
        let mut granted = grants.map_or_else(Vec::new, SandboxGrantPort::granted);
        if let Some(desk) = &self.residual {
            for grant in desk.owner_grants() {
                if !granted.contains(&grant) {
                    granted.push(grant);
                }
            }
        }
        // Saved authority is optional. A changed path loses its capability,
        // not the session's ability to run unrelated work under base confinement.
        // Never substitute the replacement canonical target; it needs approval.
        granted.retain(
            |grant| match super::denial::readmit(grant, &self.confinement) {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(%error, "omitting stale owner sandbox grant");
                    false
                }
            },
        );
        for grant in self.repository_grants() {
            if !granted.contains(&grant) {
                granted.push(grant);
            }
        }
        granted.extend(
            judged
                .iter()
                .map(|path| SandboxGrant::new(path.clone(), SandboxAccess::Write)),
        );
        let backend = self.backend_under(&granted, &judged)?;
        let (code, mut result) = match self
            .spawn_once(backend, spec, None, background_cancel.clone(), live_output)
            .await
        {
            Err(ProcessError::Exit { code, result }) => (code, result),
            other => return other,
        };
        for note in denial::hint_notes(&result, &self.confinement) {
            result.content.push(ToolContentBlock::builtin(note));
        }
        let Some(found) = denial::analyze(spec, &result, &self.confinement, &granted) else {
            return Err(ProcessError::Exit { code, result });
        };
        let outcome = match &found.request {
            Some(_) if !self.backend.can_widen() => denial::Outcome::CannotWiden,
            Some(request) => {
                let desk = self.residual.as_ref().filter(|_| {
                    request.access == SandboxAccess::Write
                        && !super::maintenance::request(request, &self.confinement)
                        && self.confinement.adaptive_perimeter().is_some()
                        && background_cancel.is_none()
                });
                let judged_grant = match desk {
                    Some(desk) => {
                        let evidence = super::residual::evidence(
                            &found,
                            request,
                            &denial::stderr(&result),
                            &self.confinement,
                            &judged,
                        );
                        let decided = desk.decide(
                            spec.clone(),
                            evidence,
                            super::residual::admissible(self.confinement.clone()),
                        );
                        matches!(
                            tokio::time::timeout(
                                desk.limits().deadline().saturating_mul(2),
                                decided
                            )
                            .await,
                            Ok(ResidualDecision::Granted { .. })
                        )
                    }
                    None => false,
                };
                match grants.filter(|_| !is_promoted(tracked)) {
                    _ if judged_grant => denial::Outcome::JudgeGranted,
                    Some(grants) => match self
                        .ask_until_cancelled(
                            grants,
                            request,
                            spec,
                            background_cancel.as_ref(),
                            tracked,
                        )
                        .await
                    {
                        Some(answer) if answer.allows() => {
                            super::denial::readmit(request, &self.confinement)?;
                            if let Some(desk) = &self.residual {
                                if !desk
                                    .record_owner_answer(
                                        request.clone(),
                                        answer == ego_core::permit::RefusalAnswer::Always,
                                    )
                                    .await
                                {
                                    return Err(ProcessError::Backend(
                                        "owner grant could not be journaled".into(),
                                    ));
                                }
                            } else if answer == ego_core::permit::RefusalAnswer::Always {
                                return Err(ProcessError::Backend(
                                    "permanent root approval is unavailable".into(),
                                ));
                            }
                            denial::Outcome::OwnerGranted
                        }
                        Some(_) if is_promoted(tracked) => denial::Outcome::NobodyToAsk,
                        Some(_) => denial::Outcome::Declined,
                        None => return Err(ProcessError::Cancelled),
                    },
                    None => denial::Outcome::NobodyToAsk,
                }
            }
            None => denial::Outcome::NobodyToAsk,
        };
        result.content.push(ToolContentBlock::builtin(denial::note(
            &found,
            &self.confinement,
            outcome,
        )));
        Err(ProcessError::Exit { code, result })
    }

    /// The person's answer, or `None` when the run was cancelled first: a
    /// question nobody answers must not hold a cancelled run open.
    async fn ask_until_cancelled(
        &self,
        grants: &dyn SandboxGrantPort,
        request: &SandboxGrant,
        spec: &SpawnSpec,
        background_cancel: Option<&CancelToken>,
        tracked: Option<TrackedExec<'_>>,
    ) -> Option<ego_core::permit::RefusalAnswer> {
        let command = denial::command_line(spec);
        let question = async { grants.ask(request, &command).await };
        tokio::pin!(question);
        // Serialize polling the grant port with promotion. The port may record
        // an Allow while it is polled; after detach returns it must not be
        // polled again, even if an answer was already queued by the terminal.
        let foreground_question = futures::future::poll_fn(|cx| {
            let entry =
                tracked.map(|(registry, id)| (registry.lock().expect("background exec lock"), id));
            if entry
                .as_ref()
                .is_some_and(|(entries, id)| entries.get(id).is_none_or(|entry| entry.promoted))
            {
                return Poll::Ready(ego_core::permit::RefusalAnswer::Deny);
            }
            question.as_mut().poll(cx)
        });
        tokio::pin!(foreground_question);
        loop {
            tokio::select! {
                answer = &mut foreground_question => return Some(answer),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {
                    if self.cancel.is_cancelled()
                        || background_cancel.is_some_and(CancelToken::is_cancelled)
                    {
                        return None;
                    }
                    if is_promoted(tracked) {
                        return Some(ego_core::permit::RefusalAnswer::Deny);
                    }
                }
            }
        }
    }

    /// Checkouts of the workspace repository that the profile admitted at start
    /// does not hold: a worktree made mid-session. Derived from validated git
    /// metadata on every spawn, with the access the workspace itself has.
    pub(super) fn repository_grants(&self) -> Vec<SandboxGrant> {
        let access = match self.confinement.level() {
            ego_core::permit::Confinement::Workspace | ego_core::permit::Confinement::Adaptive => {
                SandboxAccess::Write
            }
            ego_core::permit::Confinement::Ro => SandboxAccess::Read,
            _ => return Vec::new(),
        };
        let workspace = self.confinement.workspace();
        super::same_repository_roots(workspace.as_path())
            .into_iter()
            .filter(|path| !path.is_or_under(workspace))
            .filter(|path| {
                !self
                    .confinement
                    .roots()
                    .iter()
                    .any(|root| root.path() == path)
            })
            .map(|path| {
                let access = if self.confinement.allows_source_write(&path) {
                    access
                } else {
                    SandboxAccess::Read
                };
                SandboxGrant::new(path, access)
            })
            .collect()
    }

    /// The backend with `granted` added and exec denied under `no_exec`, or
    /// the admitted one when nothing is granted or the mechanism cannot
    /// express a per-path grant.
    fn backend_under(
        &self,
        granted: &[SandboxGrant],
        no_exec: &[CanonPath],
    ) -> Result<Arc<dyn Backend>, ProcessError> {
        // A stored grant the profile cannot express (a hand-edited ledger) is
        // left out, so it cannot make every command of the workspace fail.
        let granted = granted
            .iter()
            .filter(|grant| denial::renderable(grant.path.as_path()))
            .filter(|grant| {
                grant.access != SandboxAccess::Write
                    || self.confinement.allows_source_write(&grant.path)
            })
            .cloned()
            .collect::<Vec<_>>();
        let granted = granted.as_slice();
        if granted.is_empty() {
            return Ok(Arc::clone(&self.backend));
        }
        let mut cache = self
            .widened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((known, tainted, backend)) = cache.as_ref()
            && known.as_slice() == granted
            && tainted.as_slice() == no_exec
        {
            return Ok(Arc::clone(backend));
        }
        let Some(widened) = self.backend.widened(granted, no_exec)? else {
            return Ok(Arc::clone(&self.backend));
        };
        *cache = Some((granted.to_vec(), no_exec.to_vec(), Arc::clone(&widened)));
        Ok(widened)
    }

    pub(crate) async fn spawn_duplex(
        self: Arc<Self>,
        spec: SpawnSpec,
    ) -> Result<Box<dyn DuplexSession>, TransportError> {
        super::runtime_handle()
            .spawn(async move { spawn_duplex(self, spec).await })
            .await
            .map_err(|error| {
                TransportError::definitely_unsent(TransportFailure::Exchange(format!(
                    "duplex spawn task failed: {error}"
                )))
            })?
    }
}

fn wake_background(waker: &Mutex<Option<BackgroundWake>>) {
    let wake = waker.lock().expect("background waker lock").clone();
    if let Some(wake) = wake {
        wake();
    }
}

fn is_promoted(tracked: Option<TrackedExec<'_>>) -> bool {
    tracked.is_some_and(|(registry, id)| {
        registry
            .lock()
            .expect("background exec lock")
            .get(&id)
            .is_none_or(|entry| entry.promoted)
    })
}

async fn execute(
    context: ExecutionContext,
    spec: &SpawnSpec,
    handler: Option<(Vec<u8>, EffectScope)>,
    background_cancel: Option<CancelToken>,
    live_output: Option<Arc<Mutex<LiveOutput>>>,
) -> Result<ToolResult, ProcessError> {
    let ExecutionContext {
        backend,
        evidence,
        cancel,
        limits,
    } = context;
    let mut command = prefixed_command(backend.launch_prefix(), spec)?;
    command.envs(backend.launch_env());
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let stdout_writer = evidence.begin().map_err(ProcessError::Evidence)?;
    let stderr_writer = match evidence.begin() {
        Ok(writer) => writer,
        Err(error) => {
            let _ = abort_writer(stdout_writer).await;
            return Err(ProcessError::Evidence(error));
        }
    };

    if let Err(error) = super::identity::revalidate(spec) {
        let _ = abort_writers([stdout_writer, stderr_writer]).await;
        return Err(error);
    }
    let mut child = match ManagedChild::spawn(command) {
        Ok(child) => child,
        Err(error) => {
            let launch = ProcessError::Launch {
                executable: executable(spec),
                reason: error.to_string(),
            };
            let _ = abort_writers([stdout_writer, stderr_writer]).await;
            return Err(launch);
        }
    };
    let stdin = child.take_stdin();
    let Some(stdout) = child.take_stdout() else {
        let cleaned = child.terminate(limits.termination_grace()).await;
        let _ = abort_writers([stdout_writer, stderr_writer]).await;
        return Err(after_abort(
            ProcessError::Invariant("stdout pipe was not installed".into()),
            cleaned,
        ));
    };
    let Some(stderr) = child.take_stderr() else {
        let cleaned = child.terminate(limits.termination_grace()).await;
        let _ = abort_writers([stdout_writer, stderr_writer]).await;
        return Err(after_abort(
            ProcessError::Invariant("stderr pipe was not installed".into()),
            cleaned,
        ));
    };

    let mut stdout_task = Some(start_drain(
        stdout,
        StreamProvenance::Stdout,
        stdout_writer,
        limits.preview_bytes(),
        live_output.clone(),
    ));
    let mut stderr_task = Some(start_drain(
        stderr,
        StreamProvenance::Stderr,
        stderr_writer,
        limits.preview_bytes(),
        live_output,
    ));
    if let Some((input, scope)) = &handler {
        let Some(mut stdin) = stdin else {
            let cleaned = child.terminate(limits.termination_grace()).await;
            let _ = abort_outputs(stdout_task.take(), stderr_task.take(), None, None).await;
            return Err(after_abort(
                ProcessError::Invariant("stdin pipe was not installed".into()),
                cleaned,
            ));
        };
        if let Err(error) = write_handler_input(&mut stdin, input, &cancel, scope).await {
            let cleaned = child.terminate(limits.termination_grace()).await;
            let _ = abort_outputs(stdout_task.take(), stderr_task.take(), None, None).await;
            return Err(after_abort(error, cleaned));
        }
    } else {
        // An EOF pipe gives the child null input without handing a sandboxed
        // helper a descriptor for a filesystem device.
        drop(stdin);
    }
    let started = ActiveClock::start();
    let mut running = RunningProcess {
        child,
        stdout_task,
        stderr_task,
        status: None,
        descendants_cleaned: false,
        descendants: Descendants::None,
        stdout_pending: None,
        stderr_pending: None,
    };
    loop {
        if let Err(error) = running
            .tick(
                spec,
                &cancel,
                background_cancel.as_ref(),
                handler.as_ref().map(|(_, scope)| scope),
                &started,
                limits.termination_grace(),
            )
            .await
        {
            let cleaned = running.abort(limits.termination_grace()).await;
            return Err(after_abort(error, cleaned));
        }
        if running.outputs_ready() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let RunningProcess {
        status,
        descendants,
        stdout_pending,
        stderr_pending,
        ..
    } = running;

    let stdout = match commit_stream(stdout_pending.expect("stdout reached EOF")).await {
        Ok(block) => block,
        Err(error) => {
            let _ = abort_pending(stderr_pending.expect("stderr reached EOF")).await;
            return Err(error);
        }
    };
    let stderr = commit_stream(stderr_pending.expect("stderr reached EOF")).await?;
    let mut result = ToolResult::new(vec![stdout, stderr]);
    if let Some(note) = descendants.note() {
        result.content.push(ToolContentBlock::builtin(note));
    }
    let status = status.expect("loop exits only with process status");
    if !status.success() {
        return Err(status_error(status, result));
    }

    Ok(result)
}

/// The call owns its whole process group, so a detached child cannot outlive
/// it. Say so, and name the mode that keeps a process running.
const STOPPED_DESCENDANTS_NOTE: &str = "processes that this command left running \
     (for example a nohup or & child) were stopped when the command ended; \
     to keep a process running, start it with exec background=true";

/// What cleanup after the child's exit confirmed about processes it left behind.
#[derive(Clone, Copy)]
enum Descendants {
    None,
    Stopped,
    /// A process outlived the child and cleanup could not confirm it stopped.
    Unconfirmed,
}

impl Descendants {
    fn observed(outlived: bool, cleaned: bool) -> Self {
        match (outlived, cleaned) {
            (false, _) => Self::None,
            (true, true) => Self::Stopped,
            (true, false) => Self::Unconfirmed,
        }
    }

    fn note(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Stopped => Some(STOPPED_DESCENDANTS_NOTE),
            Self::Unconfirmed => Some(UNCONFIRMED_DESCENDANTS_NOTE),
        }
    }
}

/// Said instead of the note above when the group was still present after the
/// grace period.
const UNCONFIRMED_DESCENDANTS_NOTE: &str = "processes that this command left running \
     (for example a nohup or & child) may still be running: stopping them when the command \
     ended could not be confirmed";

struct RunningProcess {
    child: ManagedChild,
    stdout_task: Option<DrainHandle>,
    stderr_task: Option<DrainHandle>,
    status: Option<ExitStatus>,
    descendants_cleaned: bool,
    descendants: Descendants,
    stdout_pending: Option<PendingStream>,
    stderr_pending: Option<PendingStream>,
}

impl RunningProcess {
    fn outputs_ready(&self) -> bool {
        self.status.is_some() && self.stdout_pending.is_some() && self.stderr_pending.is_some()
    }

    async fn abort(&mut self, grace: Duration) -> bool {
        request_abort(&mut self.stdout_task);
        request_abort(&mut self.stderr_task);
        let cleaned = self.child.terminate(grace).await;
        let _ = abort_outputs(
            self.stdout_task.take(),
            self.stderr_task.take(),
            self.stdout_pending.take(),
            self.stderr_pending.take(),
        )
        .await;
        cleaned
    }

    fn check_stop(
        &self,
        spec: &SpawnSpec,
        cancel: &CancelToken,
        background_cancel: Option<&CancelToken>,
        scope: Option<&EffectScope>,
        started: &ActiveClock,
    ) -> Result<(), ProcessError> {
        if cancel.is_cancelled()
            || background_cancel.is_some_and(CancelToken::is_cancelled)
            || scope.is_some_and(EffectScope::is_cancelled)
        {
            return Err(ProcessError::Cancelled);
        }
        if let Some(scope) = scope
            && Instant::now() >= scope.deadline()
        {
            return Err(ProcessError::Timeout {
                timeout: scope.timeout(),
            });
        }
        if spec
            .timeout()
            .is_some_and(|timeout| started.elapsed() >= timeout)
        {
            let timeout = spec.timeout().expect("checked as present");
            tracing::warn!(
                elapsed_ms = started.elapsed().as_millis(),
                timeout_ms = timeout.as_millis(),
                child_exited = self.status.is_some(),
                descendants_cleaned = self.descendants_cleaned,
                stdout_drained = self.stdout_pending.is_some(),
                stderr_drained = self.stderr_pending.is_some(),
                "process deadline expired"
            );
            return Err(ProcessError::Timeout { timeout });
        }
        Ok(())
    }

    async fn tick(
        &mut self,
        spec: &SpawnSpec,
        cancel: &CancelToken,
        background_cancel: Option<&CancelToken>,
        scope: Option<&EffectScope>,
        started: &ActiveClock,
        grace: Duration,
    ) -> Result<(), ProcessError> {
        self.check_stop(spec, cancel, background_cancel, scope, started)?;
        self.observe_exit(grace).await?;
        if self
            .stdout_task
            .as_ref()
            .is_some_and(DrainHandle::is_finished)
        {
            self.stdout_pending =
                Some(join_drain(self.stdout_task.take().expect("present")).await?);
        }
        if self
            .stderr_task
            .as_ref()
            .is_some_and(DrainHandle::is_finished)
        {
            self.stderr_pending =
                Some(join_drain(self.stderr_task.take().expect("present")).await?);
        }
        Ok(())
    }

    async fn observe_exit(&mut self, grace: Duration) -> Result<(), ProcessError> {
        if self.status.is_none() {
            self.status = self
                .child
                .try_wait()
                .map_err(|error| ProcessError::Backend(error.to_string()))?;
        }
        if self.status.is_some() && !self.descendants_cleaned {
            let outlived = self.child.group_outlived_child().await;
            let cleaned = self.child.cleanup_after_exit(grace).await;
            self.descendants = Descendants::observed(outlived, cleaned);
            self.descendants_cleaned = true;
        }
        Ok(())
    }
}

async fn write_handler_input(
    stdin: &mut tokio::process::ChildStdin,
    input: &[u8],
    parent_cancel: &CancelToken,
    scope: &EffectScope,
) -> Result<(), ProcessError> {
    let mut write = Box::pin(async {
        stdin.write_all(input).await?;
        stdin.shutdown().await
    });
    loop {
        tokio::select! {
            result = &mut write => {
                // A handler may finish without consuming all of its input.
                // Its exit status and output, not unused stdin, decide success.
                if let Err(error) = result
                    && error.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(ProcessError::Backend(format!(
                        "writing hook handler stdin failed: {error}"
                    )));
                }
                return Ok(());
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(scope.deadline())) => {
                return Err(ProcessError::Timeout { timeout: scope.timeout() });
            }
            _ = tokio::time::sleep(Duration::from_millis(2)) => {
                if parent_cancel.is_cancelled() || scope.is_cancelled() {
                    return Err(ProcessError::Cancelled);
                }
            }
        }
    }
}

async fn spawn_duplex(
    context: Arc<RunProcessContext>,
    spec: SpawnSpec,
) -> Result<Box<dyn DuplexSession>, TransportError> {
    if !context.confinement.admits_mcp() {
        return Err(TransportError::definitely_unsent(TransportFailure::Offline));
    }
    if let Err(missing) = context
        .confinement
        .requirements()
        .check(context.capabilities)
    {
        let failure = if missing.missing().contains(ExecCaps::NO_IP_NETWORK) {
            TransportFailure::Offline
        } else {
            TransportFailure::Exchange(missing.to_string())
        };
        return Err(TransportError::definitely_unsent(failure));
    }
    if context.cancel.is_cancelled() {
        return Err(TransportError::definitely_unsent(
            TransportFailure::Cancelled,
        ));
    }

    // Management discovery has no model tool call to surface a child refusal.
    // Refuse an unreachable host-observed image before the wrapper starts, so
    // the MCP registry can retain a typed path instead of a protocol EOF.
    let spec = if spec.identity().is_some() {
        spec
    } else {
        super::identity::capture(&spec).map_err(process_before_spawn)?
    };
    if let Some(identity) = spec.identity()
        && !identity.files.is_empty()
        && context.confinement.level() != ego_core::permit::Confinement::Off
    {
        let denial = if let Some(root) = context.confinement.roots().iter().find(|root| {
            root.access() == ego_core::permit::RootAccess::Read
                && identity.target.is_or_under(root.path())
        }) {
            Some(ego_core::permit::ExecutableDenial::ReadOnlyRoot {
                path: identity.target.clone(),
                root: root.path().clone(),
            })
        } else if !super::setup_exec_reachable(&context.confinement, &identity.target)
            .map_err(process_before_spawn)?
        {
            Some(ego_core::permit::ExecutableDenial::OutsidePerimeter {
                path: identity.target.clone(),
            })
        } else {
            None
        };
        if let Some(denial) = denial {
            return Err(TransportError::definitely_unsent(
                TransportFailure::ExecutableDenied(denial),
            ));
        }
    }
    let mut command =
        prefixed_command(context.backend.launch_prefix(), &spec).map_err(process_before_spawn)?;
    command.envs(context.backend.launch_env());
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let stderr_writer = context
        .evidence
        .begin()
        .map_err(|error| process_before_spawn(ProcessError::Evidence(error)))?;
    let mut child = match ManagedChild::spawn(command) {
        Ok(child) => child,
        Err(error) => {
            let _ = abort_writer(stderr_writer).await;
            return Err(process_before_spawn(ProcessError::Launch {
                executable: executable(&spec),
                reason: error.to_string(),
            }));
        }
    };
    let Some(stdin) = child.take_stdin() else {
        let cleaned = child.terminate(context.limits.termination_grace()).await;
        let _ = abort_writer(stderr_writer).await;
        return Err(process_before_spawn(after_abort(
            ProcessError::Invariant("stdin pipe was not installed".into()),
            cleaned,
        )));
    };
    let Some(stdout) = child.take_stdout() else {
        let cleaned = child.terminate(context.limits.termination_grace()).await;
        let _ = abort_writer(stderr_writer).await;
        return Err(process_before_spawn(after_abort(
            ProcessError::Invariant("stdout pipe was not installed".into()),
            cleaned,
        )));
    };
    let Some(stderr) = child.take_stderr() else {
        let cleaned = child.terminate(context.limits.termination_grace()).await;
        let _ = abort_writer(stderr_writer).await;
        return Err(process_before_spawn(after_abort(
            ProcessError::Invariant("stderr pipe was not installed".into()),
            cleaned,
        )));
    };

    let delivery = Arc::new(AtomicBool::new(false));
    let started = ActiveClock::start();
    let supervisor = start_duplex_supervisor(
        child,
        context.cancel.clone(),
        spec.timeout(),
        started,
        context.limits.termination_grace(),
    );
    Ok(Box::new(ProcessDuplex {
        stdin: Some(stdin.compat_write()),
        stdout: Some(stdout.compat()),
        lifecycle: Some(DuplexLifecycle {
            stderr: start_drain(
                stderr,
                StreamProvenance::Stderr,
                stderr_writer,
                context.limits.preview_bytes(),
                None,
            ),
            supervisor,
        }),
        delivery,
        _context: context,
    }))
}

fn after_abort(error: ProcessError, cleaned: bool) -> ProcessError {
    if cleaned {
        error
    } else {
        ProcessError::CleanupUnconfirmed {
            cause: Box::new(error),
        }
    }
}

fn detached_outcome(result: Result<ToolResult, ProcessError>) -> DetachedExecOutcome {
    match result {
        Ok(result) => DetachedExecOutcome::Exited { code: 0, result },
        Err(ProcessError::Exit {
            code: Some(code),
            result,
        }) => DetachedExecOutcome::Exited {
            code,
            result: *result,
        },
        Err(ProcessError::Signal { signal, result }) => DetachedExecOutcome::Signalled {
            signal,
            result: *result,
        },
        Err(ProcessError::Cancelled) => DetachedExecOutcome::Cancelled,
        Err(ProcessError::Timeout { timeout }) => DetachedExecOutcome::TimedOut {
            timeout_ms: timeout.as_millis().min(u128::from(u64::MAX)) as u64,
        },
        Err(error) => DetachedExecOutcome::Failed {
            reason: error.to_string(),
        },
    }
}

fn process_before_spawn(error: ProcessError) -> TransportError {
    TransportError::definitely_unsent(TransportFailure::Exchange(error.to_string()))
}

struct DuplexLifecycle {
    stderr: DrainHandle,
    supervisor: DuplexSupervisor,
}

struct ProcessDuplex {
    stdin: Option<Compat<tokio::process::ChildStdin>>,
    stdout: Option<Compat<tokio::process::ChildStdout>>,
    lifecycle: Option<DuplexLifecycle>,
    delivery: Arc<AtomicBool>,
    _context: Arc<RunProcessContext>,
}

impl FuturesAsyncRead for ProcessDuplex {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let Some(stdout) = self.stdout.as_mut() else {
            return Poll::Ready(Ok(0));
        };
        Pin::new(stdout).poll_read(context, buffer)
    }
}

impl FuturesAsyncWrite for ProcessDuplex {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "duplex stdin is closed",
            )));
        };
        match Pin::new(stdin).poll_write(context, buffer) {
            Poll::Ready(Ok(written)) => {
                if written != 0 {
                    self.delivery.store(true, Ordering::Release);
                }
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_flush(context),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_close(context),
            None => Poll::Ready(Ok(())),
        }
    }
}

impl DuplexSession for ProcessDuplex {
    fn delivery(&self) -> DeliveryCertainty {
        delivery_certainty(&self.delivery)
    }

    fn settle(self: Box<Self>) -> BoxFuture<'static, DuplexSettlement> {
        settle_on_runtime(*self, false)
    }

    fn interrupt(self: Box<Self>) -> BoxFuture<'static, DuplexSettlement> {
        settle_on_runtime(*self, true)
    }
}

fn settle_on_runtime(
    session: ProcessDuplex,
    interrupt: bool,
) -> BoxFuture<'static, DuplexSettlement> {
    let delivery = Arc::clone(&session.delivery);
    let task = super::runtime_handle().spawn(settle_duplex(session, interrupt));
    Box::pin(async move {
        task.await.unwrap_or_else(|error| {
            DuplexSettlement::new(
                DuplexEnd::Failed,
                CleanupCertainty::Uncertain,
                delivery_certainty(&delivery),
                Err(EvidenceError::Io {
                    message: format!("duplex settlement task failed: {error}"),
                }),
            )
        })
    })
}

async fn settle_duplex(mut session: ProcessDuplex, interrupt: bool) -> DuplexSettlement {
    drop(session.stdin.take());
    drop(session.stdout.take());
    let delivery = delivery_certainty(&session.delivery);
    let Some(lifecycle) = session.lifecycle.take() else {
        return DuplexSettlement::new(
            DuplexEnd::Failed,
            CleanupCertainty::Uncertain,
            delivery,
            Err(EvidenceError::Io {
                message: "duplex lifecycle was already consumed".into(),
            }),
        );
    };

    let (end, cleanup) = lifecycle.supervisor.finish(interrupt).await;
    let evidence = finalize_stderr(lifecycle.stderr).await;
    DuplexSettlement::new(end, cleanup, delivery, evidence)
}

enum DuplexControl {
    Interrupt,
}

struct DuplexSupervisor {
    control: mpsc::UnboundedSender<DuplexControl>,
    task: JoinHandle<(DuplexEnd, CleanupCertainty)>,
}

impl DuplexSupervisor {
    async fn finish(self, interrupt: bool) -> (DuplexEnd, CleanupCertainty) {
        let Self { control, task } = self;
        if interrupt {
            let _ = control.send(DuplexControl::Interrupt);
        }
        let (end, cleanup) = task
            .await
            .unwrap_or((DuplexEnd::Failed, CleanupCertainty::Uncertain));
        drop(control);
        if interrupt {
            (DuplexEnd::Interrupted, cleanup)
        } else {
            (end, cleanup)
        }
    }
}

fn start_duplex_supervisor(
    child: ManagedChild,
    cancel: CancelToken,
    timeout: Option<Duration>,
    started: ActiveClock,
    grace: Duration,
) -> DuplexSupervisor {
    let (control, receiver) = mpsc::unbounded_channel();
    let task = tokio::spawn(supervise_duplex_child(
        child, receiver, cancel, timeout, started, grace,
    ));
    DuplexSupervisor { control, task }
}

/// What ended one wait of the duplex supervisor.
enum DuplexEvent {
    Cancelled,
    /// The deadline passed, or the active clock needs a second look.
    Deadline,
    Exit(std::io::Result<ExitStatus>),
    Control(Option<DuplexControl>),
}

/// Own the child until it exits, is cancelled, is interrupted or reaches its
/// deadline. Every one of those wakes this task by itself, so a retained child
/// that has nothing to say costs the process no timer.
async fn supervise_duplex_child(
    mut child: ManagedChild,
    mut control: mpsc::UnboundedReceiver<DuplexControl>,
    cancel: CancelToken,
    timeout: Option<Duration>,
    started: ActiveClock,
    grace: Duration,
) -> (DuplexEnd, CleanupCertainty) {
    loop {
        // The active clock stops while the process is suspended, so the
        // sleep can end early: the deadline is judged again after it.
        let deadline = async {
            match timeout {
                Some(timeout) => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if !remaining.is_zero() {
                        tokio::time::sleep(remaining).await;
                    }
                }
                None => std::future::pending::<()>().await,
            }
        };
        // Biased, in the order a finished child is judged: a cancellation or
        // a passed deadline wins over an exit that happened at the same time.
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => DuplexEvent::Cancelled,
            () = deadline => DuplexEvent::Deadline,
            status = child.wait() => DuplexEvent::Exit(status),
            command = control.recv() => DuplexEvent::Control(command),
        };
        match event {
            DuplexEvent::Cancelled => {
                let complete = child.terminate(grace).await;
                return (DuplexEnd::Cancelled, cleanup_certainty(complete));
            }
            DuplexEvent::Deadline => {
                let Some(timeout) = timeout.filter(|timeout| started.elapsed() >= *timeout) else {
                    continue;
                };
                let complete = child.terminate(grace).await;
                return (DuplexEnd::TimedOut { timeout }, cleanup_certainty(complete));
            }
            DuplexEvent::Exit(Ok(status)) => {
                let complete = child.cleanup_after_exit(grace).await;
                return (duplex_end(status), cleanup_certainty(complete));
            }
            DuplexEvent::Exit(Err(_)) => {
                child.terminate(grace).await;
                return (DuplexEnd::Failed, CleanupCertainty::Uncertain);
            }
            DuplexEvent::Control(command) => {
                let complete = child.terminate(grace).await;
                let end = match command {
                    Some(DuplexControl::Interrupt) => DuplexEnd::Interrupted,
                    None => DuplexEnd::Failed,
                };
                return (end, cleanup_certainty(complete));
            }
        }
    }
}

fn duplex_end(status: ExitStatus) -> DuplexEnd {
    if let Some(code) = status.code() {
        return DuplexEnd::Exited { code };
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        DuplexEnd::Signalled {
            signal: status.signal(),
        }
    }
    #[cfg(not(unix))]
    {
        DuplexEnd::Signalled { signal: None }
    }
}

fn cleanup_certainty(complete: bool) -> CleanupCertainty {
    if complete {
        CleanupCertainty::Complete
    } else {
        CleanupCertainty::Uncertain
    }
}

async fn finalize_stderr(handle: DrainHandle) -> Result<ToolResult, EvidenceError> {
    let pending = join_drain(handle).await.map_err(process_to_evidence)?;
    let block = commit_stream(pending).await.map_err(process_to_evidence)?;
    Ok(ToolResult::new(vec![block]))
}

fn process_to_evidence(error: ProcessError) -> EvidenceError {
    match error {
        ProcessError::Evidence(error) => error,
        ProcessError::EvidenceLimit { limit, .. } => EvidenceError::Limit { limit },
        error => EvidenceError::Io {
            message: error.to_string(),
        },
    }
}

fn delivery_certainty(delivery: &AtomicBool) -> DeliveryCertainty {
    if delivery.load(Ordering::Acquire) {
        DeliveryCertainty::PossiblySent
    } else {
        DeliveryCertainty::DefinitelyUnsent
    }
}

struct DrainHandle {
    task: JoinHandle<Result<PendingStream, DrainFailure>>,
    abort: Option<oneshot::Sender<()>>,
}

impl DrainHandle {
    fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    fn request_abort(&mut self) {
        if let Some(abort) = self.abort.take() {
            let _ = abort.send(());
        }
    }
}

struct PendingStream {
    stream: StreamProvenance,
    writer: Box<dyn EvidenceWriter>,
    preview: BoundedPreview,
}

enum DrainFailure {
    Aborted,
    Process(ProcessError),
}

enum WriterMessage {
    Chunk(Vec<u8>),
    Finish,
}

fn start_drain(
    pipe: impl AsyncRead + Unpin + Send + 'static,
    stream: StreamProvenance,
    writer: Box<dyn EvidenceWriter>,
    preview_bytes: usize,
    live_output: Option<Arc<Mutex<LiveOutput>>>,
) -> DrainHandle {
    let (abort, cancelled) = oneshot::channel();
    DrainHandle {
        task: tokio::spawn(drain(
            pipe,
            stream,
            writer,
            preview_bytes,
            live_output,
            cancelled,
        )),
        abort: Some(abort),
    }
}

async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    stream: StreamProvenance,
    writer: Box<dyn EvidenceWriter>,
    preview_bytes: usize,
    live_output: Option<Arc<Mutex<LiveOutput>>>,
    mut cancelled: oneshot::Receiver<()>,
) -> Result<PendingStream, DrainFailure> {
    let (sender, receiver) = mpsc::channel(PIPE_CHANNEL_CHUNKS);
    let mut worker = tokio::task::spawn_blocking(move || {
        write_stream(receiver, stream, writer, preview_bytes, live_output)
    });
    let mut chunk = [0_u8; PIPE_CHUNK_BYTES];
    loop {
        let read = tokio::select! {
            result = &mut worker => return joined_worker(result),
            _ = &mut cancelled => {
                drop(sender);
                return joined_worker(worker.await);
            }
            result = pipe.read(&mut chunk) => match result {
                Ok(read) => read,
                Err(error) => {
                    drop(sender);
                    return after_pipe_failure(worker.await, error.to_string());
                }
            },
        };
        if read == 0 {
            let mut send = Box::pin(sender.send(WriterMessage::Finish));
            tokio::select! {
                result = &mut worker => return joined_worker(result),
                _ = &mut cancelled => {
                    drop(send);
                    drop(sender);
                    return joined_worker(worker.await);
                }
                result = &mut send => {
                    if result.is_err() {
                        return joined_worker(worker.await);
                    }
                }
            }
            drop(send);
            drop(sender);
            return joined_worker(worker.await);
        }
        let mut send = Box::pin(sender.send(WriterMessage::Chunk(chunk[..read].to_vec())));
        tokio::select! {
            result = &mut worker => return joined_worker(result),
            _ = &mut cancelled => {
                drop(send);
                drop(sender);
                return joined_worker(worker.await);
            }
            result = &mut send => {
                if result.is_err() {
                    return joined_worker(worker.await);
                }
            }
        }
    }
}

async fn join_drain(handle: DrainHandle) -> Result<PendingStream, ProcessError> {
    match handle.task.await {
        Ok(Ok(pending)) => Ok(pending),
        Ok(Err(DrainFailure::Process(error))) => Err(error),
        Ok(Err(DrainFailure::Aborted)) => Err(ProcessError::Invariant(
            "an output drain aborted without a lifecycle failure".into(),
        )),
        Err(error) => Err(ProcessError::Backend(format!(
            "output drain task failed: {error}"
        ))),
    }
}

fn write_stream(
    mut receiver: mpsc::Receiver<WriterMessage>,
    stream: StreamProvenance,
    mut writer: Box<dyn EvidenceWriter>,
    preview_bytes: usize,
    live_output: Option<Arc<Mutex<LiveOutput>>>,
) -> Result<PendingStream, DrainFailure> {
    let secrets = crate::secrets::from_env();
    let mut masking = secrets.stream();
    let mut preview = BoundedPreview::new(preview_bytes);
    while let Some(message) = receiver.blocking_recv() {
        match message {
            WriterMessage::Chunk(chunk) => {
                let chunk = masking.push(&chunk, false);
                if let Err(error) = writer.append(&chunk) {
                    let process = evidence_error(stream, error);
                    let _ = writer.abort();
                    return Err(DrainFailure::Process(process));
                }
                preview.append(&chunk);
                if let Some(output) = &live_output {
                    let mut output = output.lock().map_err(|_| {
                        DrainFailure::Process(ProcessError::Backend(
                            "background output lock poisoned".into(),
                        ))
                    })?;
                    output.latest.append(&chunk, preview_bytes);
                    match stream {
                        StreamProvenance::Stdout => output.stdout.append(&chunk, preview_bytes),
                        StreamProvenance::Stderr => output.stderr.append(&chunk, preview_bytes),
                    }
                    let wake = output.monitor.as_mut().and_then(|(monitor, waker)| {
                        monitor.push(stream, &chunk).then(|| Arc::clone(waker))
                    });
                    // Never call host code under the output lock.
                    drop(output);
                    if let Some(waker) = wake {
                        wake_background(&waker);
                    }
                }
            }
            WriterMessage::Finish => {
                let tail = masking.push(&[], true);
                if let Err(error) = writer.append(&tail) {
                    let process = evidence_error(stream, error);
                    let _ = writer.abort();
                    return Err(DrainFailure::Process(process));
                }
                preview.append(&tail);
                return Ok(PendingStream {
                    stream,
                    writer,
                    preview,
                });
            }
        }
    }
    match writer.abort() {
        Ok(()) => Err(DrainFailure::Aborted),
        Err(error) => Err(DrainFailure::Process(ProcessError::Evidence(error))),
    }
}

fn joined_worker(
    result: Result<Result<PendingStream, DrainFailure>, tokio::task::JoinError>,
) -> Result<PendingStream, DrainFailure> {
    result.map_err(|error| {
        DrainFailure::Process(ProcessError::Backend(format!(
            "evidence writer task failed: {error}"
        )))
    })?
}

fn after_pipe_failure(
    result: Result<Result<PendingStream, DrainFailure>, tokio::task::JoinError>,
    reason: String,
) -> Result<PendingStream, DrainFailure> {
    match joined_worker(result) {
        Err(DrainFailure::Aborted) => Err(DrainFailure::Process(ProcessError::Backend(reason))),
        other => other,
    }
}

fn request_abort(handle: &mut Option<DrainHandle>) {
    if let Some(handle) = handle {
        handle.request_abort();
    }
}

async fn abort_outputs(
    mut stdout: Option<DrainHandle>,
    mut stderr: Option<DrainHandle>,
    stdout_pending: Option<PendingStream>,
    stderr_pending: Option<PendingStream>,
) -> Result<(), ProcessError> {
    request_abort(&mut stdout);
    request_abort(&mut stderr);
    let mut first_error = None;
    for handle in [stdout, stderr].into_iter().flatten() {
        match handle.task.await {
            Ok(Err(DrainFailure::Aborted)) => {}
            Ok(Ok(pending)) => record_error(&mut first_error, abort_pending(pending).await),
            Ok(Err(DrainFailure::Process(error))) => {
                record_error(&mut first_error, Err(error));
            }
            Err(error) => record_error(
                &mut first_error,
                Err(ProcessError::Backend(format!(
                    "output drain task failed: {error}"
                ))),
            ),
        }
    }
    for pending in [stdout_pending, stderr_pending].into_iter().flatten() {
        record_error(&mut first_error, abort_pending(pending).await);
    }
    first_error.map_or(Ok(()), Err)
}

fn record_error(slot: &mut Option<ProcessError>, result: Result<(), ProcessError>) {
    if slot.is_none()
        && let Err(error) = result
    {
        *slot = Some(error);
    }
}

async fn abort_writers(writers: [Box<dyn EvidenceWriter>; 2]) -> Result<(), ProcessError> {
    let mut first_error = None;
    for writer in writers {
        record_error(&mut first_error, abort_writer(writer).await);
    }
    first_error.map_or(Ok(()), Err)
}

async fn abort_pending(pending: PendingStream) -> Result<(), ProcessError> {
    abort_writer(pending.writer).await
}

async fn abort_writer(writer: Box<dyn EvidenceWriter>) -> Result<(), ProcessError> {
    tokio::task::spawn_blocking(move || writer.abort())
        .await
        .map_err(|error| ProcessError::Backend(format!("evidence abort task failed: {error}")))?
        .map_err(ProcessError::Evidence)
}

async fn commit_stream(pending: PendingStream) -> Result<ToolContentBlock, ProcessError> {
    let PendingStream {
        stream,
        writer,
        preview,
    } = pending;
    let reference = tokio::task::spawn_blocking(move || writer.commit())
        .await
        .map_err(|error| ProcessError::Backend(format!("evidence commit task failed: {error}")))?
        .map_err(ProcessError::Evidence)?;
    if reference.bytes != preview.total {
        return Err(ProcessError::Invariant(format!(
            "{stream} evidence committed {} bytes after draining {}",
            reference.bytes, preview.total
        )));
    }
    let (head, tail) = preview.into_parts();
    Ok(ToolContentBlock::process_preview(
        stream, &head, &tail, reference,
    ))
}

fn evidence_error(stream: StreamProvenance, error: EvidenceError) -> ProcessError {
    match error {
        EvidenceError::Limit { limit } => ProcessError::EvidenceLimit { stream, limit },
        error => ProcessError::Evidence(error),
    }
}

struct BoundedPreview {
    budget: usize,
    total: u64,
    small: Option<Vec<u8>>,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl BoundedPreview {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            total: 0,
            small: Some(Vec::with_capacity(budget)),
            head: Vec::with_capacity(budget / 2),
            tail: Vec::with_capacity(budget.saturating_sub(budget / 2)),
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        if let Some(small) = &mut self.small
            && small.len().saturating_add(bytes.len()) <= self.budget
        {
            small.extend_from_slice(bytes);
            return;
        }
        if let Some(small) = self.small.take() {
            self.append_large(&small);
        }
        self.append_large(bytes);
    }

    fn append_large(&mut self, bytes: &[u8]) {
        let head_budget = self.budget / 2;
        let head_bytes = head_budget.saturating_sub(self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..head_bytes]);
        self.append_tail(&bytes[head_bytes..]);
    }

    fn append_tail(&mut self, bytes: &[u8]) {
        let tail_budget = self.budget.saturating_sub(self.budget / 2);
        if tail_budget == 0 {
            return;
        }
        if bytes.len() >= tail_budget {
            self.tail.clear();
            self.tail
                .extend_from_slice(&bytes[bytes.len().saturating_sub(tail_budget)..]);
            return;
        }
        let excess = self
            .tail
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(tail_budget);
        if excess != 0 {
            self.tail.drain(..excess);
        }
        self.tail.extend_from_slice(bytes);
    }

    /// The retained head and tail. A byte cut that splits a UTF-8 character
    /// drops the partial character, so text output keeps a text preview; the
    /// dropped bytes count as omitted because the caller derives that number
    /// from the retained length.
    fn into_parts(self) -> (Vec<u8>, Vec<u8>) {
        let (mut head, mut tail) = match self.small {
            Some(bytes) => return (bytes, Vec::new()),
            None => (self.head, self.tail),
        };
        if let Err(error) = std::str::from_utf8(&head)
            && error.error_len().is_none()
        {
            head.truncate(error.valid_up_to());
        }
        let continuation = tail
            .iter()
            .take(3)
            .take_while(|byte| (0x80..0xc0).contains(*byte))
            .count();
        tail.drain(..continuation);
        (head, tail)
    }
}

fn status_error(status: ExitStatus, result: ToolResult) -> ProcessError {
    if let Some(code) = status.code() {
        return ProcessError::Exit {
            code: Some(code),
            result: Box::new(result),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        ProcessError::Signal {
            signal: status.signal(),
            result: Box::new(result),
        }
    }
    #[cfg(not(unix))]
    {
        ProcessError::Signal {
            signal: None,
            result: Box::new(result),
        }
    }
}

#[cfg(test)]
mod duplex_tests;

#[cfg(test)]
mod descendant_note_tests {
    use super::{Descendants, ProcessError, after_abort};

    #[test]
    fn abort_failure_reports_unconfirmed_cleanup() {
        let error = after_abort(ProcessError::Cancelled, false);
        assert_eq!(
            error,
            ProcessError::CleanupUnconfirmed {
                cause: Box::new(ProcessError::Cancelled)
            }
        );
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("may still be running"));
        assert_eq!(
            after_abort(ProcessError::Cancelled, true),
            ProcessError::Cancelled
        );
    }

    // Catches: a group that survived the grace period is reported as stopped.
    #[test]
    fn only_a_confirmed_cleanup_reports_stopped() {
        let stopped = Descendants::observed(true, true).note().unwrap();
        assert!(stopped.contains("were stopped"));
        let unconfirmed = Descendants::observed(true, false).note().unwrap();
        assert!(
            unconfirmed.contains("may still be running") && !unconfirmed.contains("were stopped")
        );
        assert!(Descendants::observed(false, false).note().is_none());
    }
}

#[cfg(test)]
mod preview_tests {
    use ego_core::permit::{ToolOutputEncoding, ToolOutputProvenance};
    use ego_core::store::evidence::{EvidenceId, EvidenceRef};

    use super::*;

    // Catches: a head or tail cut at a byte offset that splits a UTF-8
    // character, which turns the whole preview into base64 and skips compact.
    #[test]
    fn a_cut_inside_a_multibyte_character_keeps_a_text_preview() {
        const BUDGET: usize = 64 * 1024;
        // Byte 32768 (the head cut) is the second byte of the first check
        // mark; the tail cut falls one byte into another check mark.
        let mut output = vec![b'a'; BUDGET / 2 - 1];
        output.extend("✓".repeat(20_000).bytes());
        let mut preview = BoundedPreview::new(BUDGET);
        for chunk in output.chunks(PIPE_CHUNK_BYTES) {
            preview.append(chunk);
        }
        let (head, tail) = preview.into_parts();
        let id = EvidenceId::parse("0".repeat(64)).expect("a SHA-256 shaped id");
        let block = ToolContentBlock::process_preview(
            StreamProvenance::Stdout,
            &head,
            &tail,
            EvidenceRef::new(id, output.len() as u64),
        );

        let ToolOutputProvenance::Process {
            encoding,
            omitted_bytes,
            ..
        } = block.provenance()
        else {
            panic!("a process preview keeps process provenance");
        };
        assert_eq!(*encoding, ToolOutputEncoding::Utf8, "{}", &block.text[..80]);
        // One byte of the head's partial character and two of the tail's.
        assert_eq!(*omitted_bytes, (output.len() - BUDGET + 3) as u64);
        assert!(block.text.starts_with(&"a".repeat(BUDGET / 2 - 1)));
        assert!(block.text.ends_with("✓✓✓"));

        let mut result = ToolResult::new(vec![block]);
        result.compact_process_progress();
        assert!(result.model_projection().is_some(), "compact runs on text");
    }
}

// Every sandbox question test drives a Unix shell.
#[cfg(all(test, unix))]
mod sandbox_question_tests {
    use std::ffi::OsString;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ego_core::event::domain::CancelCause;
    use ego_core::event::id::SessionId;
    use ego_core::permit::{
        BackendIdentity, CanonPath, Confinement, EnvPolicy, ExecCaps, ProcessError, RunConfinement,
        SandboxGrant, SandboxGrantPort, SpawnSpec,
    };
    use futures::future::BoxFuture;

    use super::*;
    use crate::exec::backend::LaunchPrefix;
    use crate::exec::null::NullBackend;

    /// Unconfined like [`NullBackend`], but claims it can open one more path.
    struct Widening;

    impl Backend for Widening {
        fn identity(&self) -> BackendIdentity {
            NullBackend.identity()
        }

        fn maximum_demonstrable_caps(&self) -> ExecCaps {
            ExecCaps::null()
        }

        fn launch_prefix(&self) -> LaunchPrefix {
            NullBackend.launch_prefix()
        }

        fn widened(
            &self,
            _: &[SandboxGrant],
            _: &[CanonPath],
        ) -> Result<Option<Arc<dyn Backend>>, ProcessError> {
            Ok(Some(Arc::new(NullBackend)))
        }

        fn can_widen(&self) -> bool {
            true
        }
    }

    /// A seat that counts questions and, when `hang`, never answers.
    struct Seat {
        asked: AtomicUsize,
        hang: bool,
    }

    impl SandboxGrantPort for Seat {
        fn granted(&self) -> Vec<SandboxGrant> {
            Vec::new()
        }

        fn ask<'a>(
            &'a self,
            _: &'a SandboxGrant,
            _command: &'a str,
        ) -> BoxFuture<'a, ego_core::permit::RefusalAnswer> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if self.hang {
                Box::pin(std::future::pending())
            } else {
                Box::pin(async { ego_core::permit::RefusalAnswer::Session })
            }
        }
    }

    struct Rig {
        context: RunProcessContext,
        cancel: CancelToken,
        seat: Arc<Seat>,
        spec: SpawnSpec,
        _dirs: Vec<tempfile::TempDir>,
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test Tokio runtime")
            .block_on(future)
    }

    /// A run whose child exits 1 printing a refusal for a file outside the
    /// workspace that its own command line names.
    fn rig(backend: Arc<dyn Backend>, hang: bool) -> Rig {
        let workspace = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside");
        let evidence = tempfile::tempdir().expect("evidence");
        let target = std::fs::canonicalize(outside.path())
            .expect("canonical outside")
            .join("f");
        std::fs::write(&target, "x").expect("outside file");
        let confinement = RunConfinement::new(
            Confinement::Workspace,
            false,
            CanonPath::new(std::fs::canonicalize(workspace.path()).expect("canonical workspace")),
        )
        .expect("confinement");
        let cancel = CancelToken::new();
        let seat = Arc::new(Seat {
            asked: AtomicUsize::new(0),
            hang,
        });
        let context = RunProcessContext::new(
            backend,
            SessionEvidenceStore::open(evidence.path(), SessionId::new(), 1024 * 1024)
                .expect("evidence store"),
            cancel.clone(),
            ExecLimits::new(4096, Duration::from_millis(250)).expect("limits"),
            confinement.clone(),
            ExecCaps::READ_SCOPED
                .union(ExecCaps::WRITE_SCOPED)
                .union(ExecCaps::WRITE_DENIED)
                .union(ExecCaps::NO_IP_NETWORK),
            Some(Arc::clone(&seat) as Arc<dyn SandboxGrantPort>),
        );
        let spec = SpawnSpec::new(
            vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from("printf '%s: Operation not permitted\\n' \"$0\" >&2; exit 1"),
                target.into_os_string(),
            ],
            Some(confinement.workspace().clone()),
            None,
            EnvPolicy::Inherited,
        )
        .expect("spawn spec");
        Rig {
            context,
            cancel,
            seat,
            spec,
            _dirs: vec![workspace, outside, evidence],
        }
    }

    // Catches: replacing an old approved output path disables unrelated commands.
    #[test]
    fn stale_owner_path_does_not_block_unrelated_workspace_command() {
        let mut rig = rig(Arc::new(Widening), false);
        let approved = std::path::PathBuf::from(&rig.spec.argv()[3]);
        let replacement = approved.with_file_name("replacement");
        std::fs::write(&replacement, "replacement").unwrap();
        let desk = ResidualWriteDesk::new();
        desk.restore_owner_grants(&[SandboxGrant::new(
            CanonPath::new(&approved),
            SandboxAccess::Read,
        )]);
        rig.context = rig.context.with_residual_desk(Some(desk));
        std::fs::remove_file(&approved).unwrap();
        std::os::unix::fs::symlink(&replacement, &approved).unwrap();
        let command = SpawnSpec::new(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf ready > unrelated-marker".into(),
            ],
            rig.spec.cwd().cloned(),
            None,
            EnvPolicy::Inherited,
        )
        .unwrap();
        let outcome = block_on(rig.context.execute(&command));
        assert!(
            outcome.is_ok(),
            "obsolete owner path blocked unrelated command: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(command.cwd().unwrap().as_path().join("unrelated-marker"))
                .unwrap(),
            "ready"
        );
    }

    // Catches: an owner path approval repeats a mutation that already ran.
    #[test]
    fn owner_grant_never_replays_partial_command() {
        let mut rig = rig(Arc::new(Widening), false);
        rig.spec = SpawnSpec::new(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf x >> marker; printf '%s: Operation not permitted\\n' \"$0\" >&2; exit 1"
                    .into(),
                rig.spec.argv()[3].clone(),
            ],
            rig.spec.cwd().cloned(),
            None,
            EnvPolicy::Inherited,
        )
        .unwrap();
        let outcome = block_on(rig.context.execute(&rig.spec));
        assert!(
            matches!(outcome, Err(ProcessError::Exit { .. })),
            "{outcome:?}"
        );
        let marker = rig.spec.cwd().unwrap().as_path().join("marker");
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "x",
            "owner approval must not replay a partially executed command"
        );
        assert_eq!(rig.seat.asked.load(Ordering::SeqCst), 1);
    }

    // Catches: xcode-select's quoted path and parenthesized errno bypass the
    // production sandbox question flow. Fixture is real R3 stderr, 2026-10-28.
    #[test]
    fn xcode_select_denial_reaches_the_existing_question_flow() {
        let mut rig = rig(Arc::new(Widening), false);
        let target = rig.spec.argv()[3].to_str().unwrap();
        let diagnostic = include_str!("../../tests/fixtures/xcode-select-denied.txt")
            .replace("/var/select/developer_dir", target);
        rig.spec = SpawnSpec::new(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '%s' \"$0\" >&2; exit 1".into(),
                diagnostic.into(),
            ],
            rig.spec.cwd().cloned(),
            None,
            EnvPolicy::Inherited,
        )
        .unwrap();
        let outcome = block_on(rig.context.execute(&rig.spec));
        assert!(
            matches!(outcome, Err(ProcessError::Exit { .. })),
            "{outcome:?}"
        );
        assert_eq!(
            rig.seat.asked.load(Ordering::SeqCst),
            1,
            "recorded xcode-select EPERM must reach the live question port"
        );
    }

    /// Catches: on a backend that cannot widen after admission (Landlock) the
    /// person is asked, answers yes, and is told a grant is in force although
    /// the retry runs under the same confinement.
    #[test]
    fn a_backend_that_cannot_widen_is_never_asked_and_says_so() {
        let rig = rig(Arc::new(NullBackend), false);
        let outcome = block_on(rig.context.execute(&rig.spec));
        let Err(ProcessError::Exit { result, .. }) = outcome else {
            panic!("the forged refusal exits 1: {outcome:?}");
        };
        assert_eq!(rig.seat.asked.load(Ordering::SeqCst), 0);
        let text = result
            .content
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("cannot open extra paths"), "{text}");
    }

    /// Catches: a sandbox question nobody answers holds a cancelled run open
    /// forever, because `ask` is awaited without watching the run's cancel
    /// token.
    #[test]
    fn a_cancelled_run_does_not_wait_for_a_sandbox_answer() {
        let rig = rig(Arc::new(Widening), true);
        let cancel = rig.cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            cancel.cancel(CancelCause::User);
        });
        let outcome = block_on(async {
            tokio::time::timeout(Duration::from_secs(10), rig.context.execute(&rig.spec)).await
        });
        canceller.join().expect("canceller thread");
        assert!(
            matches!(outcome, Ok(Err(ProcessError::Cancelled))),
            "{outcome:?}"
        );
        assert_eq!(rig.seat.asked.load(Ordering::SeqCst), 1);
    }

    /// Catches: treating every per-call token as background authority drops
    /// foreground questions, or cancellation leaves an unanswered question open.
    #[test]
    fn a_cancelled_foreground_promotable_exec_does_not_wait_for_a_sandbox_answer() {
        let rig = rig(Arc::new(Widening), true);
        let context = Arc::new(rig.context);
        let outcome = block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let cancel_call = async {
                    while rig.seat.asked.load(Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let id = context.foreground_exec().expect("still foreground");
                    context
                        .cancel_background(id)
                        .expect("cancel per-call token");
                };
                let (outcome, ()) =
                    tokio::join!(context.execute_promotable(&context, &rig.spec), cancel_call,);
                outcome
            })
            .await
            .expect("cancel must settle without a sandbox answer")
        });
        assert!(
            matches!(outcome, Err(ProcessError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(rig.seat.asked.load(Ordering::SeqCst), 1);
        assert!(
            !rig.cancel.is_cancelled(),
            "command cancellation must not cancel the run"
        );
    }

    /// Catches: completion wins the reply race after promotion was admitted,
    /// leaving a retained handle that the model never receives.
    #[test]
    fn simultaneous_promotion_and_completion_returns_background_handle() {
        let mut failures = Vec::new();
        for code in [0, 7] {
            let rig = rig(Arc::new(NullBackend), false);
            let context = Arc::new(rig.context);
            let wakes = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&wakes);
            context.set_background_waker(Arc::new(move || {
                observed.fetch_add(1, Ordering::SeqCst);
            }));
            *context.before_foreground_release.lock().unwrap() = Some(|owner, id| {
                assert!(owner.background_status(id).unwrap().outcome.is_some());
                owner.detach_foreground(id).expect("promotion admitted");
            });
            let spec = SpawnSpec::new(
                vec!["/bin/sh".into(), "-c".into(), format!("exit {code}").into()],
                rig.spec.cwd().cloned(),
                None,
                EnvPolicy::Inherited,
            )
            .unwrap();
            let result = block_on(context.execute_promotable(&context, &spec));
            let id = *context.background.lock().unwrap().keys().next().unwrap();
            let expected = format!("background exec id: {id}");
            if !matches!(&result, Ok(result) if result.content.len() == 1 && result.content[0].text == expected)
            {
                failures.push(format!("exit {code}: admitted {id}, returned {result:?}"));
            }
            assert!(matches!(
                context.background_status(id).unwrap().outcome,
                Some(DetachedExecOutcome::Exited { code: actual, .. }) if actual == code
            ));
            assert_eq!(wakes.load(Ordering::SeqCst), 1);
            assert!(context.foreground_exec().is_none());

            // A later ordinary completion must still release its registry entry.
            let ordinary = block_on(context.execute_promotable(&context, &spec));
            assert_eq!(ordinary.is_ok(), code == 0);
            assert_eq!(context.background.lock().unwrap().len(), 1);
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Catches: an explicitly background exec inherits terminal grant authority
    /// and waits for a human answer instead of settling its denied child.
    #[test]
    fn an_explicit_background_exec_never_asks_for_sandbox_authority() {
        let rig = rig(Arc::new(Widening), true);
        let executor = super::super::GuardedExec::new(Arc::new(rig.context));
        use ego_core::permit::ProcessExecutor as _;
        let id = DetachedExecId::new();
        block_on(executor.start_background(id, &rig.spec)).expect("start detached exec");
        let outcome = block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(outcome) = executor
                        .background_status(id)
                        .expect("detached status")
                        .outcome
                    {
                        break outcome;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("background denial must settle without an answer")
        });
        let DetachedExecOutcome::Exited { code, result } = outcome else {
            panic!("denied child must exit: {outcome:?}");
        };
        assert_eq!(code, 1);
        assert_eq!(rig.seat.asked.load(Ordering::SeqCst), 0);
        assert!(
            result
                .content
                .iter()
                .any(|block| block.text.contains("no one was available")),
            "{result:?}"
        );
        assert!(!rig.cancel.is_cancelled());
    }
}

//! Run bindings, recovery and settlement for one session.

use super::*;

/// What the client said about itself in `initialize`, kept for every run the
/// connection starts.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClientInit {
    pub(crate) capabilities: CapabilityCapture,
    pub(crate) host: Option<HostClient>,
    /// A v2 client declared `it.straus.ego/cardReplay` version 1.
    pub(crate) card_replay: bool,
    /// The client declared the unstable `session/fork` feature.
    pub(crate) session_fork: bool,
}

pub(crate) fn session_bindings(
    builder: &dyn RunBindingsBuilder,
    connection: ConnectionTo<Client>,
    session: v1::SessionId,
    client: &ClientInit,
    root: &RunRoot,
    mcp: Option<&Arc<dyn SessionMcpAdmission>>,
    session_approval: Arc<AtomicBool>,
) -> RunExecutionBindings {
    let bindings = builder.build(
        connection,
        session,
        client.capabilities,
        root,
        session_approval,
    );
    let bindings = match &client.host {
        Some(host) => bindings.with_host(host.clone()),
        None => bindings,
    };
    match mcp {
        Some(mcp) => bindings.with_mcp(
            mcp.admitted_tools(),
            mcp.mcp_errors().to_vec(),
            mcp.mcp_runtime(),
        ),
        None => bindings,
    }
}

pub(crate) async fn current_run<S, E, C, I>(
    controller: &RunController<S, E, C, I>,
    session: SessionId,
) -> Result<Option<(ego_core::run::RunId, ego_core::run::RunRevision)>, RunError>
where
    S: SessionStore,
    E: RunExecutor,
    C: Clock,
    I: IdSource,
{
    match controller.status_by_session(session).await {
        Ok(snapshot) => Ok(Some((snapshot.run_id(), snapshot.revision()))),
        Err(RunError::Store(StoreError::NotFound)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) struct RecoveredSessionRun {
    pub(crate) run: Option<(ego_core::run::RunId, ego_core::run::RunRevision)>,
    pub(crate) active: Option<(CancelKey, RunSubscription, RunExecution)>,
}

pub(crate) async fn recover_current_run<S, E, C, I>(
    controller: &RunController<S, E, C, I>,
    session: SessionId,
    bindings: RunExecutionBindings,
) -> Result<RecoveredSessionRun, String>
where
    S: SessionStore,
    E: RunExecutor,
    C: Clock,
    I: IdSource,
{
    let Some((run_id, revision)) = current_run(controller, session)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(RecoveredSessionRun {
            run: None,
            active: None,
        });
    };
    let snapshot = controller
        .status(run_id)
        .await
        .map_err(|error| error.to_string())?;
    if !matches!(
        snapshot.status(),
        RunStatus::Running | RunStatus::Cancelling
    ) {
        return Ok(RecoveredSessionRun {
            run: Some((run_id, revision)),
            active: None,
        });
    }
    match controller
        .recover(run_id, bindings)
        .await
        .map_err(|error| error.to_string())?
    {
        RunRecoveryOutcome::Reattached(reattachment) => {
            let snapshot = reattachment.snapshot().clone();
            let key = reattachment.cancel_key().clone();
            let subscription = reattachment.subscription();
            let execution = reattachment.into_execution();
            Ok(RecoveredSessionRun {
                run: Some((snapshot.run_id(), snapshot.revision())),
                active: Some((key, subscription, execution)),
            })
        }
        RunRecoveryOutcome::Observed(observation) => {
            let snapshot = observation.snapshot();
            if matches!(
                snapshot.status(),
                RunStatus::Running | RunStatus::Cancelling
            ) {
                return Err(format!(
                    "session {session} already has a live turn attached to this process"
                ));
            }
            Ok(RecoveredSessionRun {
                run: Some((snapshot.run_id(), snapshot.revision())),
                active: None,
            })
        }
    }
}

pub(crate) fn prompt_result(snapshot: &RunSnapshot) -> Result<v1::StopReason, String> {
    match snapshot.settlement() {
        Some(RunSettlement::Completed) => stop_reason_v1(&ego_core::run::RunTermination::Done),
        Some(RunSettlement::ContextOverflow) => {
            stop_reason_v1(&ego_core::run::RunTermination::ContextOverflow {
                message: "the provider context window is exhausted; invoke _it.straus.ego/compact"
                    .to_string(),
            })
        }
        Some(RunSettlement::Paused) => stop_reason_v1(&ego_core::run::RunTermination::Paused),
        // A cancellation, however early it arrived, is what the host asked
        // for and answers `cancelled`.
        Some(RunSettlement::Cancelled { .. }) | Some(RunSettlement::CancelledBeforeStart) => {
            stop_reason_v1(&ego_core::run::RunTermination::Signalled(
                ego_core::run::Signal::Int,
            ))
        }
        // A known turn failure. This used to answer `cancelled`
        // alongside the line above, which told a host its own cancellation
        // had succeeded when in fact this agent had broken. It is an error,
        // for the same reason `Uncertain` below is one.
        Some(settlement @ RunSettlement::Interrupted { .. }) => {
            Err(failure_message("the turn failed", settlement))
        }
        Some(RunSettlement::PermissionRequired { action, by }) => {
            stop_reason_v1(&ego_core::run::RunTermination::PermissionRequired {
                action: action.clone(),
                by: by.clone(),
            })
        }
        Some(settlement @ RunSettlement::Uncertain { .. }) => Err(failure_message(
            "the run outcome is uncertain and requires explicit recovery",
            settlement,
        )),
        None => Err("the admitted turn ended without a settlement".to_string()),
    }
}

/// The `data.kind` of a v1 prompt that failed after admission.
///
/// The same kinds a v2 turn ends with on `state_update idle`, so a host that
/// serves both versions matches one table: the settlement names the cause
/// when it can, and otherwise the last turn's exit reason does.
pub(crate) fn turn_failure_kind_v1(
    settlement: Option<&RunSettlement>,
    exit: Option<ego_core::event::domain::ExitReason>,
) -> &'static str {
    match settlement {
        Some(RunSettlement::ContextOverflow) => ego_acp::errors::KIND_CONTEXT_OVERFLOW,
        Some(RunSettlement::PermissionRequired { .. }) => "permission",
        Some(RunSettlement::Uncertain { .. }) => "uncertain",
        _ => exit
            .and_then(crate::project::turn_failure_kind)
            .unwrap_or("internal"),
    }
}

/// The sentence a failed turn answers with: what kind of failure it was, and —
/// when the settlement kept one — why.
///
/// The kind is stated first and unconditionally so the answer is the same
/// shape whether or not a diagnostic survived. That matters most on a replay:
/// a retry of a request answered before this build ran finds no diagnostic on
/// the receipt, and must still say something a host can act on rather than
/// answering a bare cause with no category.
pub(crate) fn failure_message(kind: &str, settlement: &RunSettlement) -> String {
    match settlement.diagnostic() {
        Some(diagnostic) => format!("{kind}: {diagnostic}"),
        None => kind.to_owned(),
    }
}

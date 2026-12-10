use ego_acp::errors::KIND_CONTEXT_OVERFLOW;
use ego_core::event::domain::ExitReason;
use ego_core::run::RunSettlement;

/// The `error.data.kind` named by a turn's exit reason, when it is a failure.
pub fn turn_failure_kind(exit: ExitReason) -> Option<&'static str> {
    match exit {
        ExitReason::Completed | ExitReason::Cancelled(_) | ExitReason::Paused => None,
        ExitReason::Budget => Some("budget"),
        ExitReason::Guard => Some("guard"),
        ExitReason::Provider => Some("provider"),
        ExitReason::ContextOverflow => Some(KIND_CONTEXT_OVERFLOW),
        ExitReason::Internal => Some("internal"),
        ExitReason::Usage => Some("usage"),
        ExitReason::PermissionRequired => Some("permission"),
    }
}

/// The failure kind sent to either ACP version after a turn settles.
pub(crate) fn failure_kind(
    settlement: Option<&RunSettlement>,
    exit: Option<ExitReason>,
) -> Option<&'static str> {
    match settlement {
        Some(RunSettlement::ContextOverflow) => Some(KIND_CONTEXT_OVERFLOW),
        Some(RunSettlement::PermissionRequired { .. }) => Some("permission"),
        Some(RunSettlement::Uncertain { .. }) => Some("uncertain"),
        Some(RunSettlement::Completed) => exit.and_then(turn_failure_kind),
        Some(RunSettlement::Interrupted { .. }) | None => {
            Some(exit.and_then(turn_failure_kind).unwrap_or("internal"))
        }
        Some(
            RunSettlement::Paused
            | RunSettlement::Cancelled { .. }
            | RunSettlement::CancelledBeforeStart,
        ) => None,
    }
}

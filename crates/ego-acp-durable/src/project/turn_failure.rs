use ego_acp::errors::{KIND_AUTH_EXPIRED, KIND_CONTEXT_OVERFLOW};
use ego_core::event::domain::ExitReason;
use ego_core::generation_model_source::ExpiredLogin;
use ego_core::public::PublicEvent;
use ego_core::run::RunSettlement;

/// How the last turn of a prompt ended, as its published events said.
#[derive(Debug, Clone, Default)]
pub struct TurnExit {
    pub reason: Option<ExitReason>,
    /// The login the provider refused to refresh; reported only when the
    /// turn ended [`ExitReason::AuthExpired`].
    pub login: Option<ExpiredLogin>,
}

impl TurnExit {
    /// Record what one published event says about how the turn ends.
    pub fn observe(&mut self, event: &PublicEvent) {
        match event {
            PublicEvent::LoginExpired { login, .. } => self.login = Some(login.clone()),
            PublicEvent::TurnCompleted { exit_reason, .. } => self.reason = Some(*exit_reason),
            _ => {}
        }
    }
}

impl From<Option<ExitReason>> for TurnExit {
    fn from(reason: Option<ExitReason>) -> Self {
        Self {
            reason,
            login: None,
        }
    }
}

/// The `error.data` of a failed turn in either ACP version: `kind`, the
/// renewable login for `auth_expired`, and a surviving diagnostic.
pub(crate) fn failure_data(
    kind: &str,
    exit: &TurnExit,
    detail: Option<String>,
) -> serde_json::Value {
    let mut data = serde_json::json!({ "kind": kind });
    if kind == KIND_AUTH_EXPIRED
        && let Some(login) = &exit.login
    {
        data["provider"] = login.provider.clone().into();
        if let Some(account) = login.account {
            data["account"] = account.into();
        }
    }
    if let Some(detail) = detail {
        data["detail"] = detail.into();
    }
    data
}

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
        ExitReason::AuthExpired => Some(KIND_AUTH_EXPIRED),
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

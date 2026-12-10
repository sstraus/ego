//! Shared advisory request fixture; execution evidence stays with each scenario.

use ego_core::config::{Mode, ModelRef};
use ego_core::generator::types::GenRequest;
use ego_core::permit::judge::{JudgeConfig, JudgeInput, JudgeTaskContext};
use ego_core::permit::{
    CanonPath, Classification, Confinement, EnvPolicy, ExecCaps, Op, PolicyEngine, PreparedCall,
    RunConfinement, SpawnSpec,
};

/// A Unix-style absolute fixture path in the native absolute form: unchanged on
/// Unix, drive-qualified on Windows, where a bare `/ws` is root-relative.
pub fn native(unix: &str) -> std::path::PathBuf {
    if cfg!(windows) {
        format!("C:{}", unix.replace('/', "\\")).into()
    } else {
        unix.into()
    }
}

/// Native absolute workspace root shared by the remembered-rule fixtures.
pub const WORKSPACE: &str = if cfg!(windows) {
    "C:\\workspace"
} else {
    "/workspace"
};

pub fn judge_call(argv: &[String]) -> PreparedCall {
    PreparedCall::new(
        "exec",
        Op::Spawn {
            spec: SpawnSpec::new(
                argv.iter().map(Into::into).collect(),
                Some(CanonPath::new(native("/ws"))),
                None,
                EnvPolicy::Inherited,
            )
            .unwrap(),
        },
    )
}

pub fn judge_request(call: &PreparedCall, context: &JudgeTaskContext) -> GenRequest {
    let policy = PolicyEngine::new(
        CanonPath::new(native("/ws")),
        Mode::Auto,
        Default::default(),
    );
    let Classification::Ask(pending) = policy.classify(call.clone()) else {
        panic!("command must reach the advisory boundary");
    };
    JudgeInput::new(
        call,
        &RunConfinement::new(Confinement::Workspace, false, CanonPath::new(native("/ws"))).unwrap(),
        ExecCaps::empty(),
        pending.request().why(),
    )
    .request_with_context(
        &JudgeConfig {
            identity: ModelRef("openrouter/example/judge".into()),
            request_model: "example/judge".into(),
            max_output_tokens: Some(512),
        },
        context,
        None,
    )
}

pub use ego_test_support::fixed_clock;
pub mod hook_journal;

use ego_core::run::RunRevision;
use ego_core::store::session_store::StoreError;

pub fn event_only_store_error() -> StoreError {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "this event-only fixture does not accept run transactions",
    )
    .into()
}

pub fn last_run_revision(
    entries: &[ego_core::store::session_store::SessionEntry],
) -> Option<RunRevision> {
    use ego_core::store::session_store::SessionEntry;

    entries.iter().rev().find_map(|entry| match entry {
        SessionEntry::RunTransaction(transaction) => Some(transaction.revision()),
        SessionEntry::Event(_)
        | SessionEntry::Evidence(_)
        | SessionEntry::NoticeDelivered(_)
        | SessionEntry::ModelSelected(_) => None,
    })
}

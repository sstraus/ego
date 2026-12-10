//! Round-ten critic cases: the private diagnostic port as seen by the registry.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ego_core::config::{ConfigLayer, McpServerConfig, ResolvedMcpEntry, Source, Trust, resolve};
use ego_core::turn::{
    McpRegistryEvent, McpRegistryJournal, McpRegistryJournalError, McpRegistryJournalErrorKind,
    McpRegistryJournalOperation,
};
use ego_mcp::{
    McpAdmittedCandidate, McpCandidateAdmission, McpCandidateRequest, McpError, McpFailure,
    McpRegistryCandidate, McpRegistryController, McpRegistryRefresh, McpServerAdmission,
    McpTransportMaterial, RegistryScope, RegistryTrigger,
};

const MARKER: &str = "CRITIC-R10-RAW-CAUSE-9d41";

#[derive(Default)]
struct Journal {
    events: Mutex<Vec<McpRegistryEvent>>,
    private: Mutex<Vec<(String, String)>>,
    fail_private: bool,
}

impl McpRegistryJournal for Journal {
    fn append(&self, event: McpRegistryEvent) -> Result<(), McpRegistryJournalError> {
        self.events.lock().expect("events").push(event);
        Ok(())
    }
    fn record_private_diagnostic(
        &self,
        server: &str,
        cause: &str,
    ) -> Result<(), McpRegistryJournalError> {
        if self.fail_private {
            return Err(McpRegistryJournalError::new(
                McpRegistryJournalOperation::PrivateDiagnostic,
                McpRegistryJournalErrorKind::Unavailable,
            ));
        }
        self.private
            .lock()
            .expect("private")
            .push((server.to_owned(), cause.to_owned()));
        Ok(())
    }
    fn replay(&self) -> Result<Vec<McpRegistryEvent>, McpRegistryJournalError> {
        Ok(self.events.lock().expect("events").clone())
    }
    fn begin_refresh(
        &self,
        request_id: String,
        trigger: String,
        server_scope: Option<String>,
    ) -> Result<u64, McpRegistryJournalError> {
        let mut events = self.events.lock().expect("events");
        let epoch = events.len() as u64 + 1;
        events.push(McpRegistryEvent::RefreshRequested {
            request_id,
            trigger,
            server_scope,
            config_revision: epoch,
        });
        Ok(epoch)
    }
}

enum Outcome {
    Invalid(String),
    Denied(&'static str),
    ReadRoot(&'static str, &'static str),
    CredentialRequired,
}

struct Admission {
    queue: Mutex<VecDeque<Outcome>>,
}

impl McpCandidateAdmission for Admission {
    fn admit(
        &self,
        _request: McpCandidateRequest,
    ) -> ego_mcp::McpFuture<'static, Result<McpAdmittedCandidate, McpError>> {
        let outcome = self
            .queue
            .lock()
            .expect("queue")
            .pop_front()
            .expect("outcome");
        Box::pin(async move {
            Err(match outcome {
                Outcome::Invalid(cause) => McpError::new(McpFailure::InvalidValue, cause),
                Outcome::Denied(path) => {
                    denied(ego_core::permit::ExecutableDenial::OutsidePerimeter {
                        path: ego_core::permit::CanonPath::new(path),
                    })
                }
                Outcome::ReadRoot(path, root) => {
                    denied(ego_core::permit::ExecutableDenial::ReadOnlyRoot {
                        path: ego_core::permit::CanonPath::new(path),
                        root: ego_core::permit::CanonPath::new(root),
                    })
                }
                Outcome::CredentialRequired => McpError::without_detail(McpFailure::Credential),
            })
        })
    }
}

fn denied(denial: ego_core::permit::ExecutableDenial) -> McpError {
    ego_core::permit::TransportError::definitely_unsent(
        ego_core::permit::TransportFailure::ExecutableDenied(denial),
    )
    .into()
}

fn refresh() -> McpRegistryRefresh {
    let layer = ConfigLayer::parse(
        Source::User,
        "[mcp.servers.alpha]\ntransport = 'stdio'\ncommand = 'mcp-alpha'\n",
    )
    .expect("layer");
    let config = resolve(&[layer], Trust::Trusted, None)
        .expect("resolved")
        .mcp;
    let candidates = config
        .entries()
        .iter()
        .filter_map(|(name, entry)| match entry {
            ResolvedMcpEntry::Configured {
                server, provenance, ..
            } => {
                let McpServerConfig::Stdio(_) = server else {
                    unreachable!()
                };
                Some(McpRegistryCandidate::ready(
                    Arc::new(
                        McpServerAdmission::new(
                            name.clone(),
                            server.clone(),
                            McpTransportMaterial::stdio(Vec::new()),
                        )
                        .expect("admission"),
                    ),
                    provenance.clone(),
                ))
            }
            ResolvedMcpEntry::Tombstone { .. } => None,
        })
        .collect::<Vec<_>>();
    McpRegistryRefresh::new(candidates, RegistryTrigger::Add, RegistryScope::All).expect("refresh")
}

fn controller(outcomes: Vec<Outcome>, journal: Arc<Journal>) -> Arc<McpRegistryController> {
    McpRegistryController::new(
        journal as Arc<dyn McpRegistryJournal>,
        Arc::new(Admission {
            queue: Mutex::new(outcomes.into()),
        }) as Arc<dyn McpCandidateAdmission>,
    )
    .expect("controller")
}

/// Catches: optional private-log failure suppressing required failure evidence
/// or leaking the backend cause through public status or journal events.
#[tokio::test(flavor = "current_thread")]
async fn private_log_failure_preserves_failure_evidence_and_hides_the_cause() {
    let journal = Arc::new(Journal {
        fail_private: true,
        ..Journal::default()
    });
    let registry = controller(
        vec![Outcome::Invalid(MARKER.to_owned())],
        Arc::clone(&journal),
    );
    registry
        .reconcile(refresh())
        .await
        .expect("optional private logging cannot suppress failure evidence");
    assert_eq!(
        registry.status().mcp_errors(),
        ["MCP server 'alpha': server configuration is invalid; inspect with 'ego mcp ls'"]
    );
    assert!(journal.private.lock().expect("private").is_empty());
    let recorded = journal.events.lock().expect("events");
    assert!(recorded.iter().any(|event| matches!(
        event,
        McpRegistryEvent::RefreshFailed { cause, .. }
            if cause == "server configuration is invalid; inspect with 'ego mcp ls'"
    )));
    assert!(
        recorded
            .iter()
            .any(|event| matches!(event, McpRegistryEvent::SnapshotPublished { .. }))
    );
    drop(recorded);
    let events = format!("{:?}", journal.events.lock().expect("events"));
    assert!(!events.contains(MARKER), "{events}");
}

/// Catches: the port receiving the cause twice, a record for missing credentials
/// (which carry no backend text), or a record under the wrong name.
#[tokio::test(flavor = "current_thread")]
async fn private_port_gets_exactly_one_record_per_invalid_failure_and_none_for_missing_credential()
{
    let journal = Arc::new(Journal::default());
    let registry = controller(
        vec![
            Outcome::Invalid(MARKER.to_owned()),
            Outcome::CredentialRequired,
        ],
        Arc::clone(&journal),
    );
    registry
        .reconcile(refresh())
        .await
        .expect("invalid publishes status");
    assert_eq!(
        *journal.private.lock().expect("private"),
        [("alpha".to_owned(), MARKER.to_owned())]
    );
    registry
        .reconcile(refresh())
        .await
        .expect("missing credential publishes status");
    assert_eq!(journal.private.lock().expect("private").len(), 1);
}

/// Catches: a typed host executable denial is sanitized into invalid configuration.
#[tokio::test(flavor = "current_thread")]
async fn workspace_mcp_denial_reports_exact_exec_path_without_raw_cause() {
    let journal = Arc::new(Journal::default());
    let registry = controller(
        vec![Outcome::Denied("/operator/tools/mcp-server")],
        Arc::clone(&journal),
    );
    registry.reconcile(refresh()).await.unwrap();
    let errors = registry.status().mcp_errors();
    assert_eq!(
        errors,
        [
            "MCP server 'alpha': sandbox denies execution of /operator/tools/mcp-server; add this exact canonical path to exec_paths with 'ego config edit'. Saved changes apply after resuming the session"
        ]
    );
    assert!(journal.private.lock().unwrap().is_empty());
    assert!(!format!("{:?}", journal.events.lock().unwrap()).contains("/operator/tools"));
}

/// Catches: a host filename injects terminal controls into public MCP diagnostics.
#[tokio::test(flavor = "current_thread")]
async fn workspace_mcp_denial_escapes_filename_controls() {
    let journal = Arc::new(Journal::default());
    let registry = controller(
        vec![Outcome::Denied("/operator/tools/server\n\u{1b}[2J")],
        journal,
    );
    registry.reconcile(refresh()).await.unwrap();
    let message = registry.status().mcp_errors().join(" ");
    assert!(
        message.contains("'/operator/tools/server\\n\\u{1b}[2J'"),
        "{message:?}"
    );
    assert!(!message.contains('\n'));
    assert!(!message.contains('\u{1b}'));
}

/// Catches: registry drops the read-root reason or emits active root-name controls.
#[tokio::test(flavor = "current_thread")]
async fn workspace_mcp_read_root_denial_preserves_remedy_and_escapes_root() {
    let journal = Arc::new(Journal::default());
    let registry = controller(
        vec![Outcome::ReadRoot(
            "/operator/tools/server",
            "/operator/read\n\u{1b}[2J",
        )],
        Arc::clone(&journal),
    );
    registry.reconcile(refresh()).await.unwrap();
    let message = registry.status().mcp_errors().join(" ");
    assert!(
        message.contains("execution of /operator/tools/server"),
        "{message}"
    );
    assert!(
        message.contains("read-only root '/operator/read\\n\\u{1b}[2J'"),
        "{message:?}"
    );
    assert!(
        message.contains("change or remove its read-only restriction"),
        "{message}"
    );
    assert!(!message.contains("exec_paths"), "{message}");
    assert!(!message.contains('\n'));
    assert!(!message.contains('\u{1b}'));
    assert!(journal.private.lock().unwrap().is_empty());
    assert!(!format!("{:?}", journal.events.lock().unwrap()).contains("/operator/"));
}

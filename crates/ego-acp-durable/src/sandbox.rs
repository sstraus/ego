//! ACP seat for sandbox denials: the connected host is the human who may open
//! one more path to the commands of its own session.
//!
//! The permission seat in [`crate::permission`] answers "may this call run".
//! This one answers a different question that only exists after a command ran:
//! the sandbox refused a path, and only a person can say it may be reached. A
//! session answer is journaled by the executing turn before it is applied;
//! same-ID resume and compaction restore that receipt. An "always" answer
//! also reaches [`SandboxGrantStore`] for future sessions in the workspace.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use agent_client_protocol::{Client, ConnectionTo};
use agent_client_protocol_schema::{ProtocolVersion, v1, v2};
use ego_core::event::id::ItemId;
use ego_core::permit::{RefusalAnswer, SandboxAccess, SandboxGrant, SandboxGrantPort};
use futures::future::BoxFuture;

/// Grants a person asked to keep for a workspace, owned by the binary.
pub trait SandboxGrantStore: std::fmt::Debug + Send + Sync {
    fn load(&self, workspace: &Path) -> Vec<SandboxGrant>;

    fn remember<'a>(
        &'a self,
        workspace: &'a Path,
        grant: &'a SandboxGrant,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

/// The session's in-memory grants, shared by every prompt of that session.
pub type SessionSandboxGrants = Arc<Mutex<Vec<SandboxGrant>>>;

#[derive(Clone)]
pub struct AcpSandboxGrants {
    session: v1::SessionId,
    connection: ConnectionTo<Client>,
    workspace: PathBuf,
    store: Option<Arc<dyn SandboxGrantStore>>,
    session_grants: SessionSandboxGrants,
    rules: Option<Arc<dyn crate::permission::PermissionRuleWriter>>,
    protocol: ProtocolVersion,
}

/// One answer the sandbox question offers, independent of the wire version.
struct SandboxAnswer {
    id: &'static str,
    name: String,
    kind: AnswerKind,
}

#[derive(Clone, Copy)]
enum AnswerKind {
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

impl AcpSandboxGrants {
    /// Wire IDs of the three answers.
    pub const ALLOW_SESSION: &'static str = "sandbox-session";
    pub const ALLOW_ALWAYS: &'static str = "sandbox-always";
    pub const DENY: &'static str = "sandbox-deny";
    pub const DENY_ALWAYS: &'static str = "sandbox-deny-always";

    pub fn new(
        session: v1::SessionId,
        connection: ConnectionTo<Client>,
        workspace: PathBuf,
        store: Option<Arc<dyn SandboxGrantStore>>,
        session_grants: SessionSandboxGrants,
    ) -> Self {
        Self {
            session,
            connection,
            workspace,
            store,
            session_grants,
            rules: None,
            protocol: ProtocolVersion::V1,
        }
    }

    /// Ask on the wire version the connection negotiated.
    pub fn with_protocol(mut self, protocol: ProtocolVersion) -> Self {
        self.protocol = protocol;
        self
    }

    pub fn with_rules(
        mut self,
        rules: Option<Arc<dyn crate::permission::PermissionRuleWriter>>,
    ) -> Self {
        self.rules = rules;
        self
    }

    fn title(grant: &SandboxGrant) -> String {
        format!("The sandbox refused a command access to {}.", grant.path)
    }

    fn description(grant: &SandboxGrant) -> String {
        let action = match grant.access {
            SandboxAccess::Read => "read",
            SandboxAccess::Write => "write",
            SandboxAccess::Exec => "run programs from",
        };
        format!(
            "Allow it to {action} {path}? No command will be retried; prior effects may already \
             have occurred.",
            path = grant.path
        )
    }

    /// The answers, each named with the scope it really has.
    fn answers(grant: &SandboxGrant, rememberable: bool) -> Vec<SandboxAnswer> {
        let mut answers = vec![SandboxAnswer {
            id: Self::ALLOW_SESSION,
            name: format!("Allow {grant} for this session"),
            kind: AnswerKind::AllowAlways,
        }];
        if rememberable && grant.access != SandboxAccess::Exec {
            answers.push(SandboxAnswer {
                id: Self::ALLOW_ALWAYS,
                name: format!("Allow {grant} always as a root (confirmation follows)"),
                kind: AnswerKind::AllowAlways,
            });
        }
        if rememberable
            && ego_core::config::rule_management::RememberPlan::for_sandbox_path(grant).is_some()
        {
            answers.push(SandboxAnswer {
                id: Self::DENY_ALWAYS,
                name: "Keep blocked (remember rule)".to_owned(),
                kind: AnswerKind::RejectAlways,
            });
        }
        answers.push(SandboxAnswer {
            id: Self::DENY,
            name: "Deny".to_owned(),
            kind: AnswerKind::RejectOnce,
        });
        answers
    }

    /// The v1 question, addressed to the host.
    ///
    /// v1 has no permission subject other than a tool call, and the command is
    /// already finished with its streamed call id out of reach of the process
    /// executor. The v1 prompt therefore carries a call id of its own and says
    /// what it is about in its title. v2 uses [`Self::request_v2`] instead.
    pub fn request(
        session: &v1::SessionId,
        grant: &SandboxGrant,
        command: &str,
        rememberable: bool,
    ) -> v1::RequestPermissionRequest {
        let title = format!(
            "{}\n{}:\n{command}",
            Self::title(grant),
            Self::description(grant).trim_end_matches('.')
        );
        let tool_call = v1::ToolCallUpdate::new(
            v1::ToolCallId::new(format!("sandbox-{}", ItemId::new())),
            v1::ToolCallUpdateFields::new().title(title),
        );
        let options = Self::answers(grant, rememberable)
            .into_iter()
            .map(|answer| {
                let kind = match answer.kind {
                    AnswerKind::AllowAlways => v1::PermissionOptionKind::AllowAlways,
                    AnswerKind::RejectOnce => v1::PermissionOptionKind::RejectOnce,
                    AnswerKind::RejectAlways => v1::PermissionOptionKind::RejectAlways,
                };
                v1::PermissionOption::new(v1::PermissionOptionId::new(answer.id), answer.name, kind)
            })
            .collect();
        v1::RequestPermissionRequest::new(session.clone(), tool_call, options)
    }

    /// The v2 question: the subject is the refused command and its working
    /// directory, not an invented tool call.
    pub fn request_v2(
        session: &v2::SessionId,
        grant: &SandboxGrant,
        command: &str,
        cwd: &Path,
        rememberable: bool,
    ) -> v2::RequestPermissionRequest {
        let options = Self::answers(grant, rememberable)
            .into_iter()
            .map(|answer| {
                let kind = match answer.kind {
                    AnswerKind::AllowAlways => v2::PermissionOptionKind::AllowAlways,
                    AnswerKind::RejectOnce => v2::PermissionOptionKind::RejectOnce,
                    AnswerKind::RejectAlways => v2::PermissionOptionKind::RejectAlways,
                };
                v2::PermissionOption::new(v2::PermissionOptionId::new(answer.id), answer.name, kind)
            })
            .collect();
        v2::RequestPermissionRequest::new(session.clone(), Self::title(grant), options)
            .description(Self::description(grant))
            .subject(v2::RequestPermissionSubject::from(
                v2::CommandPermissionSubject::new(command, cwd.to_path_buf()),
            ))
    }

    /// Send the question on the negotiated version; the selected option id,
    /// or `None` for a cancellation or a transport failure.
    async fn ask_host(&self, grant: &SandboxGrant, command: &str) -> Option<String> {
        let rememberable = self.store.is_some();
        let keep = |id: &str| self.rules.is_some() || id != Self::DENY_ALWAYS;
        if self.protocol >= ProtocolVersion::V2 {
            let mut wire = Self::request_v2(
                &v2::SessionId::new(self.session.0.clone()),
                grant,
                command,
                &self.workspace,
                rememberable,
            );
            wire.options
                .retain(|option| keep(option.option_id.0.as_ref()));
            match self.connection.send_request(wire).block_task().await {
                Ok(v2::RequestPermissionResponse {
                    outcome: v2::RequestPermissionOutcome::Selected(selected),
                    ..
                }) => Some(selected.option_id.0.to_string()),
                Ok(_) => None,
                Err(error) => {
                    // A transport failure leaves the sandbox as it was.
                    tracing::warn!(%error, "ACP sandbox question failed");
                    None
                }
            }
        } else {
            let mut wire = Self::request(&self.session, grant, command, rememberable);
            wire.options
                .retain(|option| keep(option.option_id.0.as_ref()));
            match self.connection.send_request(wire).block_task().await {
                Ok(v1::RequestPermissionResponse {
                    outcome: v1::RequestPermissionOutcome::Selected(selected),
                    ..
                }) => Some(selected.option_id.0.to_string()),
                Ok(_) => None,
                Err(error) => {
                    tracing::warn!(%error, "ACP sandbox question failed");
                    None
                }
            }
        }
    }

    fn keep_for_session(&self, grant: &SandboxGrant) {
        let mut grants = self
            .session_grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !grants.contains(grant) {
            grants.push(grant.clone());
        }
    }

    async fn decide(&self, grant: &SandboxGrant, command: &str) -> RefusalAnswer {
        if let Some(rules) = &self.rules {
            match rules.denies_sandbox(grant, &self.workspace) {
                Ok(true) => return RefusalAnswer::Deny,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "ACP sandbox deny rules could not be read");
                    return RefusalAnswer::Deny;
                }
            }
        }
        let Some(selected) = self.ask_host(grant, command).await else {
            return RefusalAnswer::Deny;
        };
        match selected.as_str() {
            Self::ALLOW_SESSION => {
                self.keep_for_session(grant);
                RefusalAnswer::Session
            }
            Self::DENY_ALWAYS => {
                if let (Some(rules), Some(plan)) = (
                    &self.rules,
                    ego_core::config::rule_management::RememberPlan::for_sandbox_path(grant),
                ) && let Err(error) = rules
                    .remember(ego_core::config::ManagedRuleEffect::Deny, plan)
                    .await
                {
                    tracing::warn!(%error, "ACP sandbox deny could not be stored");
                }
                RefusalAnswer::Deny
            }
            Self::ALLOW_ALWAYS if self.store.is_some() && grant.access != SandboxAccess::Exec => {
                RefusalAnswer::Always
            }
            _ => RefusalAnswer::Deny,
        }
    }
}

impl SandboxGrantPort for AcpSandboxGrants {
    fn granted(&self) -> Vec<SandboxGrant> {
        let mut granted = self
            .store
            .as_ref()
            .map(|store| store.load(&self.workspace))
            .unwrap_or_default();
        let session = self
            .session_grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for grant in session.iter() {
            if !granted.contains(grant) {
                granted.push(grant.clone());
            }
        }
        granted
    }

    fn ask<'a>(
        &'a self,
        request: &'a SandboxGrant,
        command: &'a str,
    ) -> BoxFuture<'a, RefusalAnswer> {
        Box::pin(self.decide(request, command))
    }
}

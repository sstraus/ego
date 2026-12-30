//! What the model is told about the agent it runs in.
//!
//! Without it the model answers "which model are you?" from its training data
//! and "which repository?" by running `pwd`, although every one of those facts
//! was resolved before the request was built.

use crate::config::ModelRef;
use crate::generator::types::ThinkingLevel;
use crate::permit::Confinement;
use crate::turn::GenerationPolicySnapshot;

/// The facts about this agent that only the harness resolves: which build it
/// is, how its processes are confined, and which host connected to it.
///
/// The rest of the identity — model, effort, workspace, permission mode, tools,
/// MCP servers — is read per generation from the resolved profile, the captured
/// policy and the admitted catalogue. The request's tool catalogue already
/// tells the model which tools it can call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentIdentity {
    pub version: String,
    pub sandbox: Confinement,
    pub offline: bool,
    /// The client that initialized the ACP connection, when there is one.
    pub host: Option<HostClient>,
    /// Configuration entries that were skipped or degraded at startup, so the
    /// model can tell the user what is wrong (story 966-97ad).
    pub config_notes: Vec<String>,
    /// Whether background completion wakes an idle session.
    pub background_completion_wakes: bool,
}

/// An ACP client as it named itself in `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostClient {
    pub name: String,
    pub version: String,
}

impl AgentIdentity {
    pub(crate) fn stable_text(&self) -> String {
        crate::model_prompts::stable_identity(&self.version, self.sandbox == Confinement::Adaptive)
    }

    pub(crate) fn render(
        &self,
        session: crate::event::id::SessionId,
        model: &ModelRef,
        thinking: ThinkingLevel,
        policy: &GenerationPolicySnapshot,
        mcp_servers: &[String],
        tool_facts: (Option<std::num::NonZeroU32>, bool),
    ) -> String {
        let (web_search_limit, parallel_tool_calls) = tool_facts;
        let host = match &self.host {
            Some(host) => format!("{} {} over ACP", host.name, host.version),
            None => "CLI".to_owned(),
        };
        // Hosts without session ownership must not promise detached completion.
        let commands = if self.host.is_some() && !self.background_completion_wakes {
            "\n- A background exec stops when the turn ends, and no completion follows. Run it in the foreground, wait for it before you end the turn, give the work to a background task that runs it in the foreground, or tell the user that it stops."
        } else {
            ""
        };
        let network = if self.offline { "offline" } else { "online" };
        let servers = if mcp_servers.is_empty() {
            String::new()
        } else {
            let names = mcp_servers
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("\n- MCP servers: {names}")
        };
        let notices = if self.config_notes.is_empty() {
            String::new()
        } else {
            format!(
                "\n- Configuration notices (ego skipped or narrowed these entries; tell the user): {}",
                self.config_notes.join(" | ")
            )
        };
        let search = web_search_limit.map_or_else(String::new, |limit| {
            format!("\n- {}", crate::model_prompts::web_search_budget(limit))
        });
        format!(
            "Current runtime facts (ego-owned; updated when facts change):\n\
             - Ego session ID: {session}\n\
             - Model: {model} (reasoning effort: {thinking})\n\
             - Workspace root: {workspace}\n\
             - Posture: permission mode: {mode}; sandbox: {sandbox}; network: {network}\n\
             - Host: {host}\n\
             - Tool calls per response: {calls}\n\
             - Background completion wakes this session: {wakes}{commands}{servers}{search}{notices}",
            thinking = thinking.as_str(),
            workspace = policy.workspace().as_path().display(),
            mode = policy.mode(),
            sandbox = self.sandbox,
            calls = if parallel_tool_calls {
                "several"
            } else {
                "one"
            },
            wakes = if self.background_completion_wakes {
                "yes"
            } else {
                "no"
            },
        )
    }
}

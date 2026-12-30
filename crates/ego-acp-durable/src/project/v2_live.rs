//! The live v2 projection of one session: the per-event mapping plus the
//! little state the standard updates need and a public event does not carry.
//!
//! - a tool completion carries neither the tool's name nor its arguments, yet
//!   an exec ends its terminal and an edit lists the files it changed;
//! - `state_update.background` is a complete snapshot of the running children
//!   and execs, so the set has to be kept between events;
//! - a tool call the client cancelled already reported its final status, so
//!   its later completion sends nothing.

use std::collections::{BTreeMap, HashMap};

use super::*;
use ego_core::generator::types::Image;
use ego_core::public::ChildIdentity;

/// The live v2 projection state of one session.
#[derive(Debug, Default)]
pub struct V2Live {
    root: Option<PathBuf>,
    tools: HashMap<ItemId, LiveTool>,
    /// Running children by reported session id; `true` for a durable child,
    /// which outlives the turn that started it.
    children: BTreeMap<String, bool>,
    /// Detached execs outlive their launching tool call and turn.
    detached: BTreeMap<ego_core::event::id::DetachedExecId, ItemId>,
    /// A provider wait is shown and not yet cleared.
    retrying: bool,
}

#[derive(Debug)]
struct LiveTool {
    start: ToolStart,
    cancelled: bool,
}

/// The updates one event produced, and whether the background set changed.
#[derive(Debug, Default)]
pub struct V2Projected {
    pub updates: Vec<v2::SessionUpdate>,
    pub background_changed: bool,
}

impl V2Live {
    /// The workspace root relative tool paths are resolved against.
    pub fn set_root(&mut self, root: PathBuf) {
        self.root = Some(root);
    }

    /// Project `event`, using the reduction after it.
    pub fn project(
        &mut self,
        event: &PublicEvent,
        state_after: &SessionState,
        caps: &ModelCapabilities,
        // The hydrated images of a user message; empty for every other event.
        images: &[Image],
    ) -> V2Projected {
        let root = self.root.clone();
        let root = root.as_deref();
        let mut projected = V2Projected::default();
        self.detached.retain(|id, item| {
            let Some(Some(snapshot)) = state_after.detached_execs.get(id) else {
                return true;
            };
            if snapshot.outcome.is_none() {
                return true;
            }
            projected.updates.push(terminal_settled_v2(*item, snapshot));
            projected.background_changed = true;
            false
        });
        // ego metadata on `session_info_update`: a provider wait until the
        // provider answers, and the goal at each turn boundary, as on v1.
        if let Some(status) = provider_retry_v2(event) {
            self.retrying = true;
            projected.updates.push(status);
        } else if self.retrying && ends_retry_status(event) {
            self.retrying = false;
            projected.updates.push(provider_retry_cleared_v2());
        }
        if matches!(
            event,
            PublicEvent::TurnStarted { .. } | PublicEvent::TurnCompleted { .. }
        ) && let Some(goal) = project_objective_v2(state_after.goal.as_ref())
        {
            projected.updates.push(goal);
        }
        match event {
            PublicEvent::ItemStarted {
                item,
                kind: ItemKind::Tool,
                name: Some(name),
                text,
                ..
            } => {
                let start = ToolStart::new(name, text.as_deref().unwrap_or_default());
                projected
                    .updates
                    .push(v2::SessionUpdate::ToolCallUpdate(tool_started_v2(
                        *item,
                        &start,
                        root,
                        ToolProjection::Live,
                    )));
                if start.has_terminal() {
                    projected
                        .updates
                        .push(terminal_started_v2(*item, &start, root));
                    projected.background_changed = true;
                }
                self.tools.insert(
                    *item,
                    LiveTool {
                        start,
                        cancelled: false,
                    },
                );
            }
            PublicEvent::ItemDelta {
                item,
                kind: ItemKind::Tool,
                text,
                ..
            } => match self.tools.get(item) {
                Some(tool) if tool.cancelled => {}
                Some(tool) if tool.start.has_terminal() => {
                    projected.updates.push(terminal_output_v2(*item, text));
                }
                _ => projected.updates.extend(project_v2(event)),
            },
            PublicEvent::ItemCompleted {
                item,
                kind: ItemKind::Tool,
                ok,
                text,
                ..
            } => {
                let tool = self.tools.remove(item);
                let exec = tool.as_ref().is_some_and(|tool| tool.start.has_terminal());
                projected.background_changed |= exec;
                if tool.as_ref().is_some_and(|tool| tool.cancelled) {
                    return projected;
                }
                if exec {
                    // The exec result names the process admitted before launch.
                    // Tool completion is not process completion for background exec.
                    let detached = text
                        .as_deref()
                        .and_then(|text| text.strip_prefix("background exec id: "))
                        .and_then(|id| id.trim().parse().ok());
                    if let Some(id) = detached {
                        self.detached.insert(id, *item);
                    } else {
                        projected.updates.push(terminal_exited_v2(*item));
                    }
                }
                projected
                    .updates
                    .push(v2::SessionUpdate::ToolCallUpdate(tool_completed_v2(
                        *item,
                        *ok,
                        text.as_deref(),
                        tool.as_ref().map(|tool| &tool.start),
                        root,
                        ToolProjection::Live,
                    )));
            }
            PublicEvent::ChildLifecycle { child, phase, .. } => {
                let id = child_session_id(child);
                match phase {
                    ego_core::public::ChildPhase::Started => {
                        let durable = matches!(child, ChildIdentity::Durable { .. });
                        self.children.insert(id, durable);
                    }
                    ego_core::public::ChildPhase::Settled { .. } => {
                        self.children.remove(&id);
                    }
                }
                projected.background_changed = true;
                projected.updates.extend(project_child_v2(event));
            }
            PublicEvent::PlanUpdated { update, .. } => {
                projected
                    .updates
                    .push(project_plan_v2(&plan_after(update, state_after)));
            }
            PublicEvent::Error { .. } => {
                projected.updates.extend(hook_notice_v2(event, state_after));
            }
            PublicEvent::TurnCompleted { .. } => {
                projected.background_changed |= self.end_turn();
            }
            PublicEvent::ItemCompleted {
                item,
                kind: ItemKind::UserMessage,
                text: Some(text),
                ..
            } => projected.updates.push(user_message_v2(*item, text, images)),
            _ => projected
                .updates
                .extend(project_acp_v2(event, state_after, caps)),
        }
        projected
    }

    /// Drop foreground presentation at the turn boundary. Detached terminals
    /// and durable children remain until their session-owned work settles.
    pub fn end_turn(&mut self) -> bool {
        let before = (self.tools.len(), self.children.len());
        self.tools.clear();
        self.children.retain(|_, durable| *durable);
        before != (self.tools.len(), self.children.len())
    }

    /// The item of `tool_call` while it is a running exec not yet cancelled,
    /// the only tool call that can be cancelled alone.
    pub fn running_exec(&self, tool_call: &str) -> Option<ItemId> {
        self.tools
            .iter()
            .find(|(item, tool)| {
                item_id_string(**item) == tool_call && tool.start.has_terminal() && !tool.cancelled
            })
            .map(|(item, _)| *item)
    }

    /// Report `tool_call` as cancelled if it is still a running exec: its
    /// final `tool_call_update` and the end of its terminal. `None` when it
    /// already ended, whose completion then reported its final status.
    pub fn cancel_exec(&mut self, tool_call: &str) -> Option<Vec<v2::SessionUpdate>> {
        let item = self.running_exec(tool_call)?;
        self.tools.get_mut(&item)?.cancelled = true;
        Some(vec![
            terminal_exited_v2(item),
            v2::SessionUpdate::ToolCallUpdate(tool_cancelled_v2(tool_call)),
        ])
    }

    /// Publish authoritative process exits even if continuation preflight fails.
    pub(crate) fn refresh_processes(
        &mut self,
        processes: &dyn ego_core::permit::ProcessExecutor,
    ) -> Vec<v2::SessionUpdate> {
        let mut updates = Vec::new();
        self.detached
            .retain(|id, item| match processes.background_status(*id) {
                Ok(snapshot) if snapshot.outcome.is_some() => {
                    updates.push(terminal_settled_v2(*item, &snapshot));
                    false
                }
                _ => true,
            });
        updates
    }

    /// The complete background snapshot: running children and running execs.
    pub fn background(&self) -> Vec<v2::BackgroundWork> {
        let children = self.children.keys().map(|session| {
            v2::BackgroundWork::Subagent(v2::BackgroundSubagent::new(session.clone()))
        });
        let terminals = self
            .tools
            .iter()
            .filter(|(_, tool)| tool.start.has_terminal() && !tool.cancelled)
            .map(|(item, _)| {
                v2::BackgroundWork::Terminal(v2::BackgroundTerminal::new(item_id_string(*item)))
            });
        let detached = self.detached.values().map(|item| {
            v2::BackgroundWork::Terminal(v2::BackgroundTerminal::new(item_id_string(*item)))
        });
        let mut terminals: Vec<_> = terminals.chain(detached).collect();
        terminals.sort_by_key(|work| serde_json::to_string(work).unwrap_or_default());
        children.chain(terminals).collect()
    }
}

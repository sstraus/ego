//! Native terminal metadata from public events and owned operation lifetimes.

use ego_core::event::domain::ExitReason;
use ego_core::event::id::{SessionId, TurnId};
use ego_core::public::{ChildPhase, ItemKind, PublicEvent};
use serde_json::json;

use crate::render::osc::Osc;

/// The terminal host owns activity separately from a compaction's model turns.
/// Dropping the operation settles that activity on every exit, including a
/// cancelled future or an error before a successor session is adopted.
pub(in crate::run) struct NativeCompaction<'a> {
    output: Option<&'a dyn crate::output::TextOutput>,
    osc: Osc,
    session: SessionId,
}

impl<'a> NativeCompaction<'a> {
    pub(in crate::run) fn start(
        output: Option<&'a dyn crate::output::TextOutput>,
        capabilities: crate::render::Capabilities,
        session: SessionId,
    ) -> Self {
        let owner = Self {
            output,
            osc: Osc::new(capabilities),
            session,
        };
        owner.emit("compaction_start");
        owner
    }

    fn emit(&self, event: &str) {
        let frame = self
            .osc
            .agent_event(self.session, None, event, None, json!({}));
        if !frame.is_empty()
            && let Some(output) = self.output
        {
            output.signal(&frame);
        }
    }
}

impl Drop for NativeCompaction<'_> {
    fn drop(&mut self) {
        self.emit("compaction_end");
    }
}

#[derive(Default)]
pub(super) struct NativeEvents {
    session: Option<SessionId>,
    turn: Option<TurnId>,
}

impl NativeEvents {
    pub(super) fn observe(&mut self, osc: Osc, event: &PublicEvent) -> String {
        match event {
            PublicEvent::SessionStarted { session, .. } => {
                self.session = Some(*session);
                self.turn = None;
                return osc.agent_event(*session, None, "session_start", None, json!({}));
            }
            PublicEvent::TurnStarted { turn } => {
                if self.turn == Some(*turn) {
                    return String::new();
                }
                self.turn = Some(*turn);
                return self.frame(osc, "turn_start", None, json!({}));
            }
            _ => {}
        }
        let (turn, event_name, id, data) = match event {
            PublicEvent::ItemStarted {
                turn,
                item,
                kind,
                name,
                ..
            } if *kind == ItemKind::Tool => (
                *turn,
                "tool_start",
                Some(*item),
                json!({"label": name.as_deref().map(label)}),
            ),
            PublicEvent::ItemCompleted {
                turn,
                item,
                kind,
                ok,
                ..
            } if *kind == ItemKind::Tool => (
                *turn,
                "tool_end",
                Some(*item),
                json!({"outcome": if *ok { "completed" } else { "failed" }}),
            ),
            PublicEvent::ChildLifecycle {
                turn,
                item,
                child,
                phase,
            } => {
                let (event, outcome) = match phase {
                    ChildPhase::Started => ("child_start", None),
                    ChildPhase::Settled { outcome } => ("child_end", Some(outcome)),
                };
                (
                    *turn,
                    event,
                    Some(*item),
                    json!({"child": child, "outcome": outcome}),
                )
            }
            // Execution identity is consumed by ego's task surfaces; it does not
            // introduce a new event into the terminal host's closed vocabulary.
            PublicEvent::GenerationProfileSelected { .. } => return String::new(),
            PublicEvent::ChildProgress {
                turn,
                item,
                activity,
                output_tokens,
            } => (
                *turn,
                "child_activity",
                Some(*item),
                json!({"label": label(activity), "output_tokens": output_tokens}),
            ),
            PublicEvent::Error {
                turn, item, kind, ..
            } => (*turn, "error", *item, json!({"kind": kind})),
            PublicEvent::TurnCompleted {
                turn,
                ok,
                exit_reason,
            } => {
                let outcome = match exit_reason {
                    ExitReason::Cancelled(_) => "interrupted",
                    ExitReason::Paused => "paused",
                    ExitReason::Completed if *ok => "completed",
                    _ => "failed",
                };
                (
                    *turn,
                    "turn_end",
                    None,
                    json!({"outcome": outcome, "reason": exit_reason}),
                )
            }
            _ => return String::new(),
        };
        if self.turn != Some(turn) {
            return String::new();
        }
        let frame = self.frame(osc, event_name, id, data);
        if event_name == "turn_end" {
            self.turn = None;
        }
        frame
    }

    fn frame(
        &self,
        osc: Osc,
        event: &str,
        id: Option<ego_core::event::id::ItemId>,
        data: serde_json::Value,
    ) -> String {
        self.session.map_or_else(String::new, |session| {
            osc.agent_event(session, self.turn, event, id, data)
        })
    }

    pub(super) fn finish(&mut self, osc: Osc, outcome: &str) -> String {
        let turn = self
            .turn
            .map(|_| self.frame(osc, "turn_end", None, json!({"outcome": outcome})))
            .unwrap_or_default();
        self.turn = None;
        let session = self
            .session
            .take()
            .map(|session| {
                osc.agent_event(
                    session,
                    None,
                    "session_end",
                    None,
                    json!({"outcome": outcome}),
                )
            })
            .unwrap_or_default();
        [turn, session].concat()
    }
}

fn label(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(256)
        .collect()
}

#[cfg(test)]
mod compaction_tests {
    use super::*;
    use crate::output::{Diagnostics, TextOutput};
    use base64::Engine;
    use futures::FutureExt;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorded(Mutex<Vec<String>>);
    impl Diagnostics for Recorded {
        fn note(&self, _: &str) {
            panic!("compaction control is not a diagnostic");
        }
    }
    impl TextOutput for Recorded {
        fn write(&self, text: &str) {
            self.0.lock().unwrap().push(text.into());
        }
        fn line(&self, _: &str) {
            panic!("compaction control is not a transcript row");
        }
    }

    // Catches: an error or cancellation drops foreground compaction without its
    // native end, or a terminal without the capability receives control bytes.
    #[test]
    fn native_compaction_scope_settles_success_error_and_dropped_future() {
        let output = Recorded::default();
        let session = SessionId::new();
        let mut caps = crate::render::Capabilities::plain();
        caps.osc = crate::render::OscProfile::Tuic;
        for fail in [false, true] {
            let result: Result<(), &str> = futures::executor::block_on(async {
                let _scope = NativeCompaction::start(Some(&output), caps, session);
                if fail {
                    return Err("preparation failed");
                }
                Ok(())
            });
            assert_eq!(result.is_err(), fail);
        }
        assert!(
            async {
                let _scope = NativeCompaction::start(Some(&output), caps, session);
                futures::future::pending::<()>().await;
            }
            .now_or_never()
            .is_none()
        );
        caps.osc = crate::render::OscProfile::Standard;
        drop(NativeCompaction::start(Some(&output), caps, session));
        let signals = output.0.lock().unwrap();
        assert_eq!(signals.len(), 6);
        for (index, bytes) in signals.iter().enumerate() {
            let encoded = bytes
                .strip_prefix("\x1b]7770;agent-event=")
                .unwrap()
                .strip_suffix("\x1b\\")
                .unwrap();
            let frame: serde_json::Value = serde_json::from_slice(
                &base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                frame,
                json!({
                    "version": 1, "agent": "ego", "session": session,
                    "turn": null, "event": if index % 2 == 0 { "compaction_start" } else { "compaction_end" },
                    "id": null, "data": {}
                })
            );
        }
    }
}

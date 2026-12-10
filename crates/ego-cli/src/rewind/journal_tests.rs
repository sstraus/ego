use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
use ego_core::event::id::{EventId, ItemId, Producer, Seq, TurnId};
use ego_core::event::time::Timestamp;
use ego_core::permit::ToolResult;
use ego_core::store::session_store::SessionEntry;

use super::recorded;

// Catches: rewinding past a legacy successful notebook edit whose result
// contains text but no checkpoint or per-file write evidence.
#[test]
fn rewind_detects_uncheckpointed_legacy_notebook_edit() {
    let mut seq = Seq::ZERO;
    let item = ItemId::new();
    let turn = TurnId::new();
    let mut entry = |kind| {
        SessionEntry::Event(DomainEvent {
            env: Envelope {
                seq: seq.next(),
                id: EventId::new(),
                turn,
                item: Some(item),
                parent: None,
                ts: Timestamp::EPOCH,
                producer: Producer::Main,
            },
            kind,
        })
    };
    let entries = [
        entry(EventKind::ToolCallStarted {
            name: "notebook_edit".to_owned(),
            args: r#"{"path":"analysis.ipynb","edit_mode":"replace","cell_id":"first","new_source":"x = 1"}"#.to_owned(),
            call_id: Some("notebook-call".to_owned()),
        }),
        entry(EventKind::ToolCallCompleted {
            ok: true,
            result: ToolResult::builtin("Updated notebook"),
        }),
    ];
    assert_eq!(recorded(&entries, Seq::ZERO).unsaved, ["analysis.ipynb"]);
}

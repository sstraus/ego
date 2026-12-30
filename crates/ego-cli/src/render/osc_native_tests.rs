use super::*;
use ego_core::event::id::{ItemId, SessionId, TurnId};
use serde_json::json;

// Input: TUIC profile and a busy lifecycle update. Expected: this process's
// own PID, never an inherited terminal UUID, precedes the state payload.
// Catches: an anonymous coarse frame lets a nested process impersonate its parent.
#[test]
fn lifecycle_wire_names_its_own_process_instance() {
    let osc = Osc::new(Capabilities {
        osc: OscProfile::Tuic,
        ..Capabilities::plain()
    });
    let bytes = osc.state(State::Busy);
    let payload = bytes
        .strip_prefix("\x1b]7770;writer=")
        .expect("identified writer envelope")
        .strip_suffix("\x07")
        .expect("complete frame");
    let fields: Vec<_> = payload.splitn(4, ':').collect();
    assert_eq!(fields.len(), 4);
    assert_eq!(fields[0], "1");
    assert_eq!(fields[1], std::process::id().to_string());
    assert_eq!(&fields[2..], &["state", "busy"]);
    let identity = format!("1:{}:", fields[1]);
    for (bytes, expected) in [
        (osc.state(State::Awaiting), "state:awaiting"),
        (osc.state(State::Idle), "state:idle"),
        (osc.error("refused; bad\x07\x1b"), "error:refused, bad"),
        (osc.recovery_clear(), "ego-recovery:clear"),
    ] {
        assert_eq!(bytes, format!("\x1b]7770;writer={identity}{expected}\x07"));
    }
    let session = SessionId::new();
    let turn = TurnId::new();
    let item = ItemId::new();
    let bytes = osc.agent_event(
        session,
        Some(turn),
        "modal_open",
        Some(item),
        json!({"prompt": "你好;\u{7}\u{1b}\\"}),
    );
    let prefix = format!("\x1b]7770;writer={identity}agent-event:");
    let encoded = bytes
        .strip_prefix(&prefix)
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
        json!({"version": 1, "agent": "ego", "session": session,
        "turn": turn, "event": "modal_open", "id": item,
        "data": {"prompt": "你好;\u{7}\u{1b}\\"}})
    );
    assert_eq!(
        osc.agent_event(
            session,
            Some(turn),
            "modal_open",
            Some(item),
            json!({"prompt": "x".repeat(16 * 1024)})
        ),
        ""
    );
    for profile in [OscProfile::None, OscProfile::Standard] {
        let other = Osc::new(Capabilities {
            osc: profile,
            ..Capabilities::plain()
        });
        assert_eq!(other.state(State::Busy), "");
        assert_eq!(
            other.agent_event(session, None, "session_start", None, json!({})),
            ""
        );
    }
}

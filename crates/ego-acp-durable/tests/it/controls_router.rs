//! router contract for the ACP session config options (story 091).
//!
//! Every request below crosses the pinned SDK's real v1 router, because the
//! router is the only thing that can say whether a method is reachable. The
//! projection tests in `controls.rs` prove the shape; these prove the
//! negotiation: a connection that owns no operator seat must offer no picker
//! and answer `method_not_found`, and a connection that owns one must publish
//! it on the session it opened.

use std::sync::{Arc, Mutex};

use ego_core::config::{Mode, ModelRef};
use ego_core::control::{
    AudioInput, ControlError, ControlSelect, SessionControlChange, SessionControlState,
    SessionControls,
};
use ego_core::event::id::SessionId;
use ego_core::generator::types::ThinkingLevel;
use ego_core::permit::Confinement;

use crate::support;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/story091-controls");
const UNSELECTED: &str = "__ego_unselected__";

/// A seat that answers for one session and remembers what was staged.
#[derive(Debug, Default)]
struct Seat {
    staged: Mutex<Vec<(SessionId, SessionControlChange)>>,
}

impl Seat {
    fn state(&self) -> SessionControlState {
        let staged = self.staged.lock().expect("seat lock");
        let mode = staged.iter().rev().find_map(|(_, change)| match change {
            SessionControlChange::Mode(mode) => Some(*mode),
            _ => None,
        });
        let model = staged.iter().rev().find_map(|(_, change)| match change {
            SessionControlChange::Model(model) => Some(model.clone()),
            _ => None,
        });
        SessionControlState {
            auto_unavailable_reason: None,
            model_labels: Default::default(),
            model: ControlSelect {
                current: Some(
                    model
                        .clone()
                        .unwrap_or(ModelRef("ollama/gemma4:e4b-mlx".to_owned())),
                ),
                chosen: model,
                available: vec![
                    ModelRef("ollama/gemma4:e4b-mlx".to_owned()),
                    ModelRef("ollama/qwen3".to_owned()),
                ],
            },
            effort: ControlSelect {
                current: Some(ThinkingLevel::Off),
                chosen: None,
                available: vec![ThinkingLevel::Off],
            },
            mode: ControlSelect {
                current: Some(mode.unwrap_or(Mode::Default)),
                chosen: mode,
                available: vec![Mode::Plan, Mode::Default],
            },
            sandbox: ControlSelect {
                current: Some(Confinement::Workspace),
                chosen: None,
                available: vec![Confinement::Ro, Confinement::Workspace],
            },
        }
    }
}

impl SessionControls for Seat {
    fn state(&self, _session: SessionId) -> Result<SessionControlState, ControlError> {
        Ok(Seat::state(self))
    }

    fn stage(
        &self,
        session: SessionId,
        change: SessionControlChange,
    ) -> Result<SessionControlState, ControlError> {
        self.staged
            .lock()
            .expect("seat lock")
            .push((session, change));
        Ok(Seat::state(self))
    }
}

#[derive(Debug, Default)]
struct UnselectedSeat {
    staged: Mutex<usize>,
}

impl SessionControls for UnselectedSeat {
    fn state(&self, _session: SessionId) -> Result<SessionControlState, ControlError> {
        Ok(SessionControlState {
            auto_unavailable_reason: None,
            model_labels: Default::default(),
            model: ControlSelect {
                current: None,
                chosen: None,
                available: vec![ModelRef("ollama/gemma4:e4b-mlx".to_owned())],
            },
            effort: ControlSelect {
                current: None,
                chosen: None,
                available: vec![ThinkingLevel::Low, ThinkingLevel::High],
            },
            mode: ControlSelect {
                current: Some(Mode::Default),
                chosen: None,
                available: vec![Mode::Plan, Mode::Default],
            },
            sandbox: ControlSelect {
                current: Some(Confinement::Workspace),
                chosen: None,
                available: vec![Confinement::Ro, Confinement::Workspace],
            },
        })
    }

    fn stage(
        &self,
        _session: SessionId,
        _change: SessionControlChange,
    ) -> Result<SessionControlState, ControlError> {
        *self.staged.lock().expect("stage counter lock") += 1;
        Err(ControlError::Internal(
            "the opaque unselected value must not reach the domain".to_owned(),
        ))
    }
}

fn router(seat: Option<Arc<dyn SessionControls>>) -> ego_acp_durable::serve::AcpRouter {
    support::agent_with_compaction(
        Arc::new(support::Store::default()),
        Arc::new(support::Executor::default()),
        Arc::new(support::TEST_CLOCK),
        Arc::new(support::TestIds::default()),
        Arc::new(support::CompactionCommandFixture),
        seat,
    )
}

fn option<'a>(response: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    response["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("no configOptions in {response}"))
        .iter()
        .find(|option| option["id"] == id)
        .unwrap_or_else(|| panic!("no `{id}` option in {response}"))
}

/// A session opened by a connection that owns an operator seat publishes the
/// picker on `session/new`, because ACP v1 has no capability flag for config
/// options: returning them *is* the advertisement.
#[tokio::test]
async fn a_session_publishes_its_controls_when_the_connection_owns_a_seat() {
    let mut connection = support::Connected::new(router(Some(Arc::new(Seat::default()))));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    assert_eq!(option(&session, "model")["category"], "model");
    assert_eq!(option(&session, "effort")["category"], "thought_level");
    assert_eq!(option(&session, "mode")["currentValue"], "default");
    connection.abort().await;
}

/// No seat is not an empty picker. A host must be able to tell "ego has no
/// controls here" from "ego has controls and none are set", which is the same
/// rule `docs/integrations/acp.md` applies to absent usage and cost.
#[tokio::test]
async fn a_connection_without_a_seat_publishes_no_picker_at_all() {
    let mut connection = support::Connected::new(router(None));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    assert!(
        session["result"].get("configOptions").is_none(),
        "an absent seat must not publish an empty picker: {session}"
    );
    connection.abort().await;
}

/// An unadvertised control is unavailable, not partially emulated.
#[tokio::test]
async fn setting_a_config_option_without_a_seat_is_method_not_found() {
    let mut connection = support::Connected::new(router(None));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    let id = session["result"]["sessionId"]
        .as_str()
        .expect("a session id");
    let (answer, _) = connection
        .request(
            "session/set_config_option",
            serde_json::json!({"sessionId": id, "configId": "mode", "value": "plan"}),
        )
        .await;
    assert_eq!(answer["error"]["code"], -32601, "{answer}");
    connection.abort().await;
}

/// The response is the whole replacement set, so a host that changes one
/// control learns what that did to the others in the same round trip.
/// Catches: a successful mode change leaving the host's mode and config views stale.
#[tokio::test]
async fn a_staged_change_answers_with_the_whole_replacement_set() {
    let seat = Arc::new(Seat::default());
    let mut connection =
        support::Connected::new(router(Some(Arc::clone(&seat) as Arc<dyn SessionControls>)));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    let id = session["result"]["sessionId"]
        .as_str()
        .expect("a session id");
    let (answer, _) = connection
        .request(
            "session/set_config_option",
            serde_json::json!({"sessionId": id, "configId": "mode", "value": "plan"}),
        )
        .await;
    assert_eq!(option(&answer, "mode")["currentValue"], "plan", "{answer}");
    assert_eq!(
        option(&answer, "model")["currentValue"],
        "ollama/gemma4:e4b-mlx"
    );
    let staged = seat.staged.lock().expect("seat lock").clone();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].0.to_string(), id);
    assert_eq!(staged[0].1, SessionControlChange::Mode(Mode::Plan));
    let notifications = connection.announced(ROOT).await;
    // `current_mode_update` is legacy: it is only valid for a `modes` list the
    // agent never announces, so the picker update is the whole answer.
    assert_eq!(
        notifications.len(),
        1,
        "unexpected accepted-change updates: {notifications:?}"
    );
    assert_eq!(notifications[0]["params"]["sessionId"], id);
    assert_eq!(
        notifications[0]["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    assert_eq!(
        notifications[0]["params"]["update"]["configOptions"],
        answer["result"]["configOptions"]
    );
    connection.abort().await;
}

// Catches: a changed model appearing in the response but never refreshing the host picker.
#[tokio::test]
async fn an_accepted_model_change_publishes_the_replacement_config_options() {
    let seat = Arc::new(Seat::default());
    let mut connection = support::Connected::new(router(Some(seat)));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    let id = session["result"]["sessionId"].as_str().unwrap();
    let (answer, _) = connection
        .request(
            "session/set_config_option",
            serde_json::json!({
                "sessionId": id, "configId": "model", "value": "ollama/qwen3"
            }),
        )
        .await;
    assert_eq!(option(&answer, "model")["currentValue"], "ollama/qwen3");
    let notifications = connection.announced(ROOT).await;
    assert_eq!(
        notifications.len(),
        1,
        "model update missing or duplicated: {notifications:?}"
    );
    assert_eq!(notifications[0]["params"]["sessionId"], id);
    assert_eq!(
        notifications[0]["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    assert_eq!(
        notifications[0]["params"]["update"]["configOptions"],
        answer["result"]["configOptions"]
    );
    connection.abort().await;
}

/// A value the session never offered never reaches the seat. Refusing at the
/// projection is what keeps "the seat was asked" and "the seat agreed" from
/// being the same event.
#[tokio::test]
async fn an_unoffered_value_is_refused_before_the_seat_is_asked() {
    let seat = Arc::new(Seat::default());
    let mut connection =
        support::Connected::new(router(Some(Arc::clone(&seat) as Arc<dyn SessionControls>)));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    let id = session["result"]["sessionId"]
        .as_str()
        .expect("a session id");
    let (answer, _) = connection
        .request(
            "session/set_config_option",
            serde_json::json!({"sessionId": id, "configId": "mode", "value": "yolo"}),
        )
        .await;
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    assert!(
        seat.staged.lock().expect("seat lock").is_empty(),
        "a refused value must never reach the seat"
    );
    assert!(
        connection.announced(ROOT).await.is_empty(),
        "refused changes must not publish a successful update"
    );
    connection.abort().await;
}

#[tokio::test]
async fn an_opaque_unselected_answer_is_a_wire_noop_without_staging() {
    let seat = Arc::new(UnselectedSeat::default());
    let mut connection =
        support::Connected::new(router(Some(Arc::clone(&seat) as Arc<dyn SessionControls>)));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    let id = session["result"]["sessionId"]
        .as_str()
        .expect("a session id");
    let (answer, _) = connection
        .request(
            "session/set_config_option",
            serde_json::json!({
                "sessionId": id,
                "configId": "model",
                "value": UNSELECTED
            }),
        )
        .await;
    assert!(answer["result"]["configOptions"].is_array(), "{answer}");
    assert_eq!(*seat.staged.lock().expect("stage counter lock"), 0);
    assert!(
        connection.announced(ROOT).await.is_empty(),
        "an unselected noop must not publish a change"
    );
    connection.abort().await;
}

/// A seat whose model catalogue answer about audio is fixed by the test.
#[derive(Debug)]
struct AudioSeat(AudioInput);

impl SessionControls for AudioSeat {
    fn state(&self, _session: SessionId) -> Result<SessionControlState, ControlError> {
        Ok(Seat::state(&Seat::default()))
    }

    fn stage(
        &self,
        session: SessionId,
        change: SessionControlChange,
    ) -> Result<SessionControlState, ControlError> {
        Seat::default().stage(session, change)
    }

    fn audio_input(&self, _session: Option<SessionId>) -> AudioInput {
        self.0.clone()
    }
}

const WAV: &str = "UklGRmQBAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YUABAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";

// Catches: `initialize` inviting audio blocks although a selectable model
// cannot read them (the conformance kit then sends audio and the turn fails
// after admission).
#[tokio::test]
async fn audio_is_advertised_only_when_the_controls_vouch_for_every_model() {
    for (audio, advertised) in [
        (AudioInput::Supported, true),
        (AudioInput::Unknown, false),
        (
            AudioInput::Unsupported {
                model: "anthropic/claude-opus-5-5".to_owned(),
            },
            false,
        ),
    ] {
        let fixture = support::DurableAcpFixture::new();
        let mut connection = support::Connected::new(
            fixture.router_with_confinement_and_controls(Some(Arc::new(AudioSeat(audio))), None),
        );
        let response = connection.initialize().await;
        assert_eq!(
            response["result"]["agentCapabilities"]["promptCapabilities"]["audio"], advertised,
            "{response}"
        );
        connection.abort().await;
    }
}

// Catches: an audio block to a model without audio input being admitted and
// failing later as an internal 1020, instead of invalid params that names the model.
#[tokio::test]
async fn an_audio_block_for_a_model_without_audio_is_refused_before_admission() {
    let seat = AudioSeat(AudioInput::Unsupported {
        model: "anthropic/claude-opus-5-5".to_owned(),
    });
    let mut connection = support::Connected::new(router(Some(Arc::new(seat))));
    connection.initialize().await;
    let session = connection.new_session(ROOT).await;
    let id = session["result"]["sessionId"]
        .as_str()
        .expect("a session id");
    let (answer, _) = connection
        .request(
            "session/prompt",
            serde_json::json!({"sessionId": id, "prompt": [
                {"type": "text", "text": "listen"},
                {"type": "audio", "mimeType": "audio/wav", "data": WAV}
            ]}),
        )
        .await;
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    assert!(
        answer.to_string().contains("anthropic/claude-opus-5-5"),
        "{answer}"
    );
    connection.abort().await;
}

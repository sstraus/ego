//! A user message echoes the images of its prompt at their text positions,
//! live and on replay.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ego_acp_durable::project::{V2Live, project_replay_v2};
use ego_core::event::id::{ItemId, TurnId};
use ego_core::generator::capabilities::{
    AudioInputSupport, CacheRetention, CancelSemantics, ImageInputSupport, ModelCapabilities,
    ReasoningCarryover, ReasoningEffortSupport, Transport,
};
use ego_core::generator::types::{Image, ImageMediaType};
use ego_core::public::{ItemKind, PublicEvent};
use ego_core::session_lifecycle::ReplayFrame;
use ego_core::state::SessionState;
use serde_json::{Value, json};

/// A one-pixel PNG, as in `prompt.rs`.
const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn png_at(offset: usize) -> Image {
    Image::new(PNG_1X1.to_vec(), ImageMediaType::Png)
        .unwrap()
        .with_text_offset(offset)
}

fn image_block() -> Value {
    json!({ "type": "image", "mimeType": "image/png", "data": BASE64.encode(PNG_1X1) })
}

fn user_message(item: ItemId, text: &str) -> PublicEvent {
    PublicEvent::ItemCompleted {
        turn: TurnId::new(),
        item,
        kind: ItemKind::UserMessage,
        ok: true,
        text: Some(text.to_owned()),
    }
}

fn frame(event: PublicEvent, images: Vec<Image>) -> ReplayFrame {
    ReplayFrame {
        event,
        state: SessionState::default(),
        inherited: false,
        images,
    }
}

fn capabilities() -> ModelCapabilities {
    ModelCapabilities {
        schema_version: ModelCapabilities::SCHEMA_VERSION,
        audio_input: AudioInputSupport::Unknown,
        max_context_tokens: Some(200_000),
        max_output_tokens: Some(64_000),
        max_tools: Some(128),
        supports_parallel_tool_calls: true,
        supports_thinking_block_binding: false,
        reasoning_carryover: ReasoningCarryover::Portable,
        reasoning_efforts: ReasoningEffortSupport::Any,
        reasoning_state_dialect: None,
        cancel: CancelSemantics::Cooperative,
        cache: CacheRetention::Short,
        transport: Transport::Sse,
        image_input: ImageInputSupport::Unknown,
        default_reasoning_effort: None,
    }
}

fn v2_user_content(updates: Vec<agent_client_protocol_schema::v2::SessionUpdate>) -> Value {
    let updates: Vec<Value> = updates
        .into_iter()
        .map(|update| serde_json::to_value(update).unwrap())
        .collect();
    let messages: Vec<&Value> = updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "user_message")
        .collect();
    assert_eq!(messages.len(), 1, "{updates:#?}");
    messages[0]["content"].clone()
}

// Catches: the replayed user message dropping its images, or placing them
// ahead of the text they were pasted after (the offset is in UTF-8 bytes).
#[test]
fn replayed_v2_user_message_splits_its_text_around_each_image() {
    let item = ItemId::new();
    let text = "voilà after";
    let offset = "voilà ".len();
    let content = v2_user_content(project_replay_v2(
        &[frame(user_message(item, text), vec![png_at(offset)])],
        std::path::Path::new("/workspace"),
        false,
    ));
    assert_eq!(
        content,
        json!([
            { "type": "text", "text": "voilà " },
            image_block(),
            { "type": "text", "text": "after" },
        ])
    );
}

// Catches: an empty text block around an image-only prompt.
#[test]
fn image_only_prompt_replays_only_image_blocks() {
    let content = v2_user_content(project_replay_v2(
        &[frame(
            user_message(ItemId::new(), ""),
            vec![png_at(0), png_at(0)],
        )],
        std::path::Path::new("/workspace"),
        false,
    ));
    assert_eq!(content, json!([image_block(), image_block()]));
}

// Catches: the live echo still sending the text alone while replay shows the image.
#[test]
fn live_v2_user_message_carries_its_images() {
    let mut live = V2Live::default();
    let projected = live.project(
        &user_message(ItemId::new(), "see"),
        &SessionState::default(),
        &capabilities(),
        &[png_at(3)],
    );
    assert_eq!(
        v2_user_content(projected.updates),
        json!([{ "type": "text", "text": "see" }, image_block()])
    );
}

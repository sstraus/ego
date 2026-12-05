//! A user message's content: its text with each prompt image at its place.

use agent_client_protocol_schema::v2;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ego_core::event::id::ItemId;
use ego_core::generator::types::Image;

use super::item_id_string;

enum Part<'a> {
    Text(&'a str),
    Image(&'a Image),
}

/// Split `text` around each image at its UTF-8 `text_offset` (absent means
/// leading), without empty text segments. A message without images keeps its
/// one text segment, even when it is empty.
fn parts<'a>(text: &'a str, images: &'a [Image]) -> Vec<Part<'a>> {
    if images.is_empty() {
        return vec![Part::Text(text)];
    }
    let mut ordered: Vec<&Image> = images.iter().collect();
    ordered.sort_by_key(|image| image.text_offset().unwrap_or(0));
    let mut parts = Vec::with_capacity(2 * ordered.len() + 1);
    let mut at = 0;
    for image in ordered {
        let mut offset = image.text_offset().unwrap_or(0).clamp(at, text.len());
        while !text.is_char_boundary(offset) {
            offset += 1;
        }
        if offset > at {
            parts.push(Part::Text(&text[at..offset]));
        }
        parts.push(Part::Image(image));
        at = offset;
    }
    if at < text.len() {
        parts.push(Part::Text(&text[at..]));
    }
    parts
}

/// The v2 `user_message` of `item`: text blocks with image blocks between them.
pub fn user_message_v2(item: ItemId, text: &str, images: &[Image]) -> v2::SessionUpdate {
    let content: Vec<v2::ContentBlock> = parts(text, images)
        .into_iter()
        .map(|part| match part {
            Part::Text(text) => text.into(),
            Part::Image(image) => v2::ContentBlock::Image(v2::ImageContent::new(
                BASE64.encode(image.bytes()),
                image.media_type().mime(),
            )),
        })
        .collect();
    v2::SessionUpdate::UserMessage(v2::UserMessage::new(item_id_string(item)).content(content))
}

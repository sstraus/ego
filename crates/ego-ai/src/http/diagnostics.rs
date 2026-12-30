//! Measure the outgoing payload without retaining its contents.

use ego_core::generator::exchange::{ExchangeRequest, RequestHistory};
use serde_json::Value;

pub(crate) fn request(body: &[u8]) -> ExchangeRequest {
    let value = serde_json::from_slice::<Value>(body).ok();
    parsed_request(body.len(), value.as_ref())
}

/// Reuse an already decoded outgoing request, notably the WebSocket rewrite.
pub(crate) fn parsed_request(wire_bytes: usize, value: Option<&Value>) -> ExchangeRequest {
    let mut count = 0;
    let mut bytes = 0;
    if let Some(value) = value {
        // Request tool schemas are not message content, even if they contain
        // objects shaped like an image part.
        for key in ["input", "messages"] {
            if let Some(content) = value.get(key) {
                images(content, &mut count, &mut bytes);
            }
        }
    }
    ExchangeRequest {
        wire_bytes: wire_bytes as u64,
        image_count: value.map(|_| count),
        image_bytes: value.map(|_| bytes),
        history: if value.is_some_and(|v| v["previous_response_id"].is_string()) {
            RequestHistory::Incremental
        } else {
            RequestHistory::Full
        },
    }
}

fn encoded_bytes(data: &str) -> u64 {
    // All supported image encoders emit padded standard base64.
    let padding = data
        .as_bytes()
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'=')
        .count();
    (data.len() as u64 / 4 * 3).saturating_sub(padding as u64)
}

fn images(value: &Value, count: &mut u64, bytes: &mut u64) {
    match value {
        Value::Array(values) => {
            for value in values {
                images(value, count, bytes);
            }
        }
        Value::Object(object) => {
            let kind = object.get("type").and_then(Value::as_str);
            let data = match kind {
                Some("input_image") => object
                    .get("image_url")
                    .and_then(Value::as_str)
                    .and_then(data_url),
                Some("image_url") => object
                    .get("image_url")
                    .and_then(|image| image.get("url"))
                    .and_then(Value::as_str)
                    .and_then(data_url),
                Some("image") => {
                    inline_image(value).or_else(|| value.get("source").and_then(inline_image))
                }
                _ => None,
            };
            if let Some(data) = data {
                *count += 1;
                *bytes += encoded_bytes(data);
                return;
            }
            for (key, value) in object {
                // A tool's structured input is data, not another message image.
                if (kind == Some("tool_use") && key == "input")
                    || (kind == Some("function_call") && key == "arguments")
                    || key == "toolUse"
                {
                    continue;
                }
                images(value, count, bytes);
            }
        }
        _ => {}
    }
}

fn data_url(url: &str) -> Option<&str> {
    url.starts_with("data:image/")
        .then(|| url.split_once(";base64,").map(|(_, data)| data))
        .flatten()
}

fn inline_image(value: &Value) -> Option<&str> {
    let mime = ["media_type", "mime_type", "mimeType"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))?;
    mime.starts_with("image/")
        .then(|| value.get("data").and_then(Value::as_str))
        .flatten()
}

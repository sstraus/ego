//! Tool presentation shared by every projection.

use super::*;

/// The bare-string wire form ACP ids use (`MessageId`, `ToolCallId`, …).
///
/// `event::id::ItemId` exposes no accessor for its inner `Uuid`; its
/// `Serialize` impl (a one-field tuple struct with no custom implementation)
/// is what serde calls a newtype, which every serializer — `serde_json`
/// included — renders exactly as the inner value, here a plain JSON string.
/// That is already relied on elsewhere in this workspace
/// (`ego-core/tests/it/public_golden.rs`'s `id()` helper deserialises a bare UUID
/// literal straight into these newtypes), so encoding through it rather than
/// formatting the `Uuid` by hand keeps this file decoupled from `event::id`'s
/// internal representation.
pub(crate) fn item_id_string(item: ItemId) -> String {
    let value = serde_json::to_value(item).expect("ItemId serialisation is infallible");
    let serde_json::Value::String(s) = value else {
        unreachable!("ItemId always serialises as a bare JSON string (see event::id::ItemId)");
    };
    s
}

/// A tool call's starting arguments are documented as raw (unvalidated) — the
/// JSON object an LLM emitted, never guaranteed well-formed. Preserve
/// structure when it parses; degrade to a JSON string rather than panicking or
/// dropping the value when it does not.
pub(crate) fn tool_raw_input(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
}

pub(crate) fn tool_presentation(
    name: &str,
    input: &serde_json::Value,
    root: Option<&std::path::Path>,
) -> (String, v1::ToolKind, Vec<v1::ToolCallLocation>) {
    let kind = match name {
        "exec" => v1::ToolKind::Execute,
        "read" | "read_tool_result" => v1::ToolKind::Read,
        "edit" | "write" => v1::ToolKind::Edit,
        "glob" | "grep" => v1::ToolKind::Search,
        _ => v1::ToolKind::Other,
    };
    let paths: Vec<&str> = if matches!(name, "read" | "write" | "edit") {
        input
            .get("files")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|file| file.get("path").and_then(serde_json::Value::as_str))
            .filter(|path| !path.is_empty())
            .collect()
    } else {
        input
            .get("path")
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.is_empty())
            .into_iter()
            .collect()
    };
    let title = if name == "exec" {
        input
            .get("argv")
            .and_then(serde_json::Value::as_array)
            .and_then(|argv| {
                argv.iter()
                    .map(serde_json::Value::as_str)
                    .collect::<Option<Vec<_>>>()
            })
            .filter(|argv| !argv.is_empty())
            .map(|argv| argv.join(" "))
            .unwrap_or_else(|| name.to_owned())
    } else {
        if paths.is_empty() {
            name.to_owned()
        } else {
            format!("{name} {}", paths.join(", "))
        }
    };
    let locations = if matches!(name, "read" | "edit" | "write") {
        paths
            .into_iter()
            .map(std::path::Path::new)
            .filter_map(|path| {
                if path.is_absolute() {
                    Some(path.to_path_buf())
                } else {
                    root.map(|root| root.join(path))
                }
            })
            .map(v1::ToolCallLocation::new)
            .collect()
    } else {
        Vec::new()
    };
    (title, kind, locations)
}

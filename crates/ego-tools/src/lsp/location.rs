//! Convert language-server locations to workspace paths and character columns.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ego_core::code_intel::{Location, MAX_ITEMS};
use serde_json::Value;

use super::{read_source, text};

pub(super) fn locations(
    uri_root: &Path,
    result: &Value,
    source_path: Option<&Path>,
    source: &str,
) -> Vec<Location> {
    let entries: Vec<&Value> = match result {
        Value::Array(entries) => entries.iter().collect(),
        Value::Object(_) => vec![result],
        _ => Vec::new(),
    };
    let mut files: HashMap<PathBuf, Option<String>> = HashMap::new();
    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            // Location, or LocationLink when a server sends links anyway.
            let uri = entry
                .get("uri")
                .or_else(|| entry.get("targetUri"))?
                .as_str()?;
            let start = entry
                .pointer("/range/start")
                .or_else(|| entry.pointer("/targetSelectionRange/start"))?;
            let line = start.get("line")?.as_u64()? as u32;
            let offset = start.get("character")?.as_u64()? as u32;
            let path = url::Url::parse(uri).ok()?.to_file_path().ok()?;
            let inside = path.starts_with(uri_root);
            // Read source lines only for the entries the answer can show.
            let contents = if !inside || index >= MAX_ITEMS {
                None
            } else if source_path == Some(path.as_path()) {
                Some(source)
            } else {
                files
                    .entry(path.clone())
                    .or_insert_with(|| read_source(&path).ok())
                    .as_deref()
            };
            let source_line = contents.and_then(|text| text::line_of(text, line as usize));
            Some(Location {
                path: if inside {
                    path.strip_prefix(uri_root)
                        .unwrap_or(&path)
                        .display()
                        .to_string()
                } else {
                    path.display().to_string()
                },
                line: line + 1,
                column: source_line.map_or(offset + 1, |text| text::char_column(text, offset)),
                text: source_line.map(str::to_owned),
            })
        })
        .collect()
}

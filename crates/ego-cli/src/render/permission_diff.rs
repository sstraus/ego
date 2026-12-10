//! Bounded display of canonical pending write changes, without filesystem reads.

use ego_core::permit::Change;

use super::{Capabilities, diff::render_unified};

/// Keep the pending change readable without filling the permission prompt.
const MAX_DIFF_LINES: usize = 30;

/// Render fragment replacements or proposed whole-file content for a permission prompt.
pub fn render(change: &Change, capabilities: Capabilities) -> String {
    let (old, new, before, after, note) = match change {
        Change::Notebook(edit) => {
            let encoded = serde_json::to_string(edit).expect("closed cell edit codec");
            let preview: String = encoded.chars().take(2000).collect();
            return format!(
                "Notebook cell edit: {}{}\nOther cells, metadata and outputs are retained.",
                ego_core::permit::terminal_safe(&preview),
                if preview.len() < encoded.len() {
                    "… (truncated)"
                } else {
                    ""
                },
            );
        }
        Change::Replace {
            replace_all,
            chunks,
        } => {
            let note = if *replace_all {
                "Replacement fragment: replace all original non-overlapping occurrences; final content depends on the file at execution time."
            } else {
                "Replacement fragment: replace exactly one occurrence; final content depends on the file at execution time."
            };
            return chunks
                .iter()
                .enumerate()
                .map(|(index, chunk)| {
                    format!(
                        "Chunk {}:\n{}",
                        index + 1,
                        render_unified(
                            &chunk.old_string,
                            &chunk.new_string,
                            "old fragment",
                            "new fragment",
                            note,
                            capabilities,
                            MAX_DIFF_LINES,
                        )
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        Change::Generated {
            media_type,
            producer,
        } => {
            return format!(
                "Generated {} from {}; the bytes are produced at execution time, so no diff is available. A new file is created and an existing file is not overwritten.",
                ego_core::permit::terminal_safe(media_type),
                ego_core::permit::terminal_safe(producer),
            );
        }
        Change::Whole(bytes) => match std::str::from_utf8(bytes) {
            Ok(content) => (
                "",
                content,
                "/dev/null",
                "proposed content",
                "Proposed whole-file content; previous content is not read (an existing file is overwritten).",
            ),
            Err(_) => {
                return format!(
                    "Binary whole-file content ({} bytes); no text diff available.",
                    bytes.len()
                );
            }
        },
    };
    render_unified(old, new, before, after, note, capabilities, MAX_DIFF_LINES)
}

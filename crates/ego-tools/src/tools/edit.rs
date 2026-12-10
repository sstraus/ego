//! `edit`: exact text replacement through the guarded seam.
//!
//! Exact replacement needs both read and write authority for one call. See
//! `docs/guides/permissions.md`.

use std::sync::LazyLock;

use ego_core::permit::{
    Change, GuardedIo, Op, PrepareCtx, PreparedCall, ToolError, ToolResult, TypedTool,
};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;

use super::batch_write::{
    ADMISSION, BatchWriteResult, MAX_FILES, WriteCount, diff_summary, prepare_batch, write_evidence,
};
use super::{resolve, wrong_op};

/// Maximum exact replacements against one file's original text.
const MAX_CHUNKS: usize = 16;
/// Input and output limit for replace_all, in MiB.
const MAX_REPLACE_ALL_MIB: usize = 16;
const MAX_REPLACE_ALL_BYTES: usize = MAX_REPLACE_ALL_MIB * 1024 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditParams {
    /// One to sixteen existing files.
    #[schemars(length(min = 1, max = MAX_FILES))]
    pub files: Vec<EditFile>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFile {
    /// Original requested path.
    pub path: String,
    /// Exact replacements against the original file.
    #[schemars(length(min = 1, max = MAX_CHUNKS))]
    pub chunks: Vec<EditChunk>,
    /// Replace all original non-overlapping matches of the single chunk.
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditChunk {
    pub old_string: String,
    pub new_string: String,
}

pub struct EditTool;

impl TypedTool for EditTool {
    type Params = EditParams;
    fn name(&self) -> &str {
        ego_core::tool_catalogue::EDIT.name
    }
    fn description(&self) -> &str {
        static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "Edit 1 to {MAX_FILES} existing UTF-8 files in order using exact original-text chunks. {ADMISSION} replace_all=true requires one chunk, replaces original non-overlapping matches, and limits input and output to {MAX_REPLACE_ALL_MIB} MiB."
            )
        });
        &DESCRIPTION
    }
    fn prepare_typed(
        &self,
        params: EditParams,
        ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        prepare_batch(self.name(), params.files, true, |file| {
            if !(1..=MAX_CHUNKS).contains(&file.chunks.len())
                || (file.replace_all && file.chunks.len() != 1)
            {
                return Err(ToolError::InvalidParams(format!(
                    "chunks must contain 1 to {MAX_CHUNKS} entries; replace_all requires exactly one"
                )));
            }
            let mut chunks = Vec::new();
            for chunk in file.chunks {
                if chunk.old_string.is_empty() || chunk.old_string == chunk.new_string {
                    return Err(ToolError::InvalidParams(
                        "old_string must be nonempty and differ from new_string".into(),
                    ));
                }
                chunks.push(ego_core::permit::ReplaceChunk {
                    old_string: chunk.old_string,
                    new_string: chunk.new_string,
                });
            }
            let path = resolve(ctx, &file.path)?;
            Ok((
                file.path,
                path,
                Change::Replace {
                    chunks,
                    replace_all: file.replace_all,
                },
            ))
        })
    }
    fn execute<'a, 'io>(
        &'a self,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolResult, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let names = call.write_items().to_vec();
            let (_, ops) = call.into_parts();
            if names.is_empty() || ops.len() != names.len() * 2 {
                return Err(wrong_op(self.name()));
            }
            let mut decoded = Vec::new();
            let mut ops = ops.into_iter();
            while let (Some(read), Some(write)) = (ops.next(), ops.next()) {
                let (
                    Op::Read { path: read_path },
                    Op::Write {
                        path,
                        change:
                            Change::Replace {
                                chunks,
                                replace_all,
                            },
                    },
                ) = (read, write)
                else {
                    return Err(wrong_op(self.name()));
                };
                if path != read_path {
                    return Err(wrong_op(self.name()));
                }
                decoded.push((path, chunks, replace_all));
            }
            let mut result = BatchWriteResult::default();
            for ((path, chunks, replace_all), name) in decoded.into_iter().zip(names) {
                if result.skip_if_failed(&name) {
                    continue;
                }
                let replacement = (|| -> Result<_, ToolError> {
                    let bytes = if replace_all {
                        io.read_bounded(&path, MAX_REPLACE_ALL_BYTES)?
                    } else {
                        io.read(&path)?
                    };
                    let before = String::from_utf8(bytes).map_err(|_| {
                        ToolError::InvalidParams(format!("{path} is not UTF-8 text"))
                    })?;
                    let (after, occurrences) =
                        apply_chunks(&before, &chunks, replace_all, &path.to_string())?;
                    Ok((before, after, occurrences))
                })();
                let (before, after, occurrences) = match replacement {
                    Ok(value) => value,
                    Err(error) => {
                        result.rejected_edit(&name, error);
                        continue;
                    }
                };
                let summary = diff_summary(&before, &after);
                let attempt = io.write_attempt(&path, after.as_bytes());
                let receipt = write_evidence(io, &path, attempt, Some(after.into_bytes()), summary);
                result.record_attempt(&name, receipt, WriteCount::Occurrences(occurrences));
            }
            result.finish()
        })
    }
}

fn apply_chunks(
    before: &str,
    chunks: &[ego_core::permit::ReplaceChunk],
    replace_all: bool,
    path: &str,
) -> Result<(String, usize), ToolError> {
    if replace_all {
        let chunk = &chunks[0];
        let count = before.matches(&chunk.old_string).count();
        if count == 0 {
            return Err(ToolError::InvalidParams(format!(
                "that text is not in {path}"
            )));
        }
        let retained = before.len() - count * chunk.old_string.len();
        if count
            .checked_mul(chunk.new_string.len())
            .and_then(|n| retained.checked_add(n))
            .is_none_or(|n| n > MAX_REPLACE_ALL_BYTES)
        {
            return Err(ToolError::InvalidParams(format!(
                "replace_all output exceeds {MAX_REPLACE_ALL_MIB} MiB; use a smaller substitution"
            )));
        }
        return Ok((before.replace(&chunk.old_string, &chunk.new_string), count));
    }
    let mut spans = Vec::new();
    for chunk in chunks {
        let mut matches = before
            .char_indices()
            .filter_map(|(i, _)| before[i..].starts_with(&chunk.old_string).then_some(i));
        let Some(start) = matches.next() else {
            return Err(ToolError::InvalidParams(format!(
                "that text is not in {path}"
            )));
        };
        let count = 1 + matches.count();
        if count > 1 {
            return Err(ToolError::InvalidParams(format!(
                "that text appears {count} times in {path}"
            )));
        }
        spans.push((start, start + chunk.old_string.len(), &chunk.new_string));
    }
    spans.sort_by_key(|span| span.0);
    let mut after = String::new();
    let mut end = 0;
    for (start, next, replacement) in spans {
        if start < end {
            return Err(ToolError::InvalidParams(format!(
                "replacement chunks overlap in {path}"
            )));
        }
        after.push_str(&before[end..start]);
        after.push_str(replacement);
        end = next;
    }
    after.push_str(&before[end..]);
    Ok((after, chunks.len()))
}

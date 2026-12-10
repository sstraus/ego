//! Ordered write receipts and recovery evidence for guarded file mutations.

use ego_core::permit::{
    BEFORE_IMAGE_LIMIT, BeforeImage, CanonPath, Change, FileWriteEvidence, GuardedIo,
    GuardedWriteAttempt, IoDenied, LineChange, Op, PreparedCall, ToolError, ToolResult,
};
use serde_json::{Value, json};

/// Maximum number of file mutations in one write or edit request.
pub(super) const MAX_FILES: usize = 16;

pub(super) const ADMISSION: &str =
    "All operations require admission before writing; execution stops on the first error.";

pub(super) fn prepare_batch<T>(
    tool: &str,
    files: Vec<T>,
    read_before_write: bool,
    prepare_file: impl Fn(T) -> Result<(String, CanonPath, Change), ToolError>,
) -> Result<PreparedCall, ToolError> {
    if !(1..=MAX_FILES).contains(&files.len()) {
        return Err(ToolError::InvalidParams(format!(
            "files must contain 1 to {MAX_FILES} entries"
        )));
    }
    let mut ops = Vec::new();
    let mut paths = Vec::new();
    let mut names = Vec::new();
    for file in files {
        let (name, path, change) = prepare_file(file)?;
        if paths.contains(&path) {
            return Err(ToolError::InvalidParams(format!(
                "duplicate resolved {tool} target"
            )));
        }
        paths.push(path.clone());
        names.push(name);
        if read_before_write {
            ops.push(Op::Read { path: path.clone() });
        }
        ops.push(Op::Write { path, change });
    }
    let mut ops = ops.into_iter();
    let mut call = PreparedCall::new(tool, ops.next().expect("nonempty"));
    for op in ops {
        call = call.with_op(op);
    }
    Ok(call.with_write_items(names))
}

/// Record evidence even for a failed attempt that might have modified the file.
pub(super) fn write_evidence(
    io: &dyn GuardedIo<'_>,
    path: &CanonPath,
    attempt: GuardedWriteAttempt,
    text_bytes: Option<Vec<u8>>,
    summary: String,
) -> (Result<(), IoDenied>, FileWriteEvidence) {
    let completed = attempt.result.is_ok();
    let notice = if completed || attempt.checkpoint.is_some() {
        io.write_notice(path)
    } else {
        None
    };
    let after_image = if completed
        && matches!(
            attempt.before_image,
            Some(BeforeImage::New | BeforeImage::Text(_))
        ) {
        text_bytes
            .filter(|bytes| bytes.len() <= BEFORE_IMAGE_LIMIT)
            .and_then(|bytes| String::from_utf8(bytes).ok())
    } else {
        None
    };
    let evidence = FileWriteEvidence {
        path: path.to_string(),
        completed,
        before_image: attempt.before_image,
        after_image,
        checkpoint: attempt.checkpoint,
        possibly_modified: attempt.possibly_modified,
        summary,
        notice,
    };
    (attempt.result, evidence)
}

pub(super) enum WriteCount {
    Bytes(usize),
    Occurrences(usize),
}

#[derive(Default)]
pub(super) struct BatchWriteResult {
    items: Vec<Value>,
    evidence: Vec<FileWriteEvidence>,
    failed: bool,
}

impl BatchWriteResult {
    /// Once the first item fails, preserve the order and report every skipped item.
    pub(super) fn skip_if_failed(&mut self, name: &str) -> bool {
        if self.failed {
            let index = self.items.len();
            self.items
                .push(json!({"index": index, "path": name, "status": "unattempted"}));
        }
        self.failed
    }

    /// The edit could not read or match the original text, so no write was attempted.
    pub(super) fn rejected_edit(&mut self, name: &str, error: ToolError) {
        let index = self.items.len();
        self.failed = true;
        self.items
            .push(json!({"index": index, "path": name, "status": "failed",
            "error": error.to_string(), "possibly_modified": false}));
    }

    pub(super) fn record_attempt(
        &mut self,
        name: &str,
        (result, evidence): (Result<(), IoDenied>, FileWriteEvidence),
        count: WriteCount,
    ) {
        let index = self.items.len();
        let item = match result {
            Ok(()) => {
                let (key, value) = match count {
                    WriteCount::Bytes(n) => ("bytes", n),
                    WriteCount::Occurrences(n) => ("occurrences", n),
                };
                json!({"index": index, "path": name, "status": "completed", (key): value,
                    "summary": evidence.summary, "notice": evidence.notice})
            }
            Err(error) => {
                self.failed = true;
                json!({"index": index, "path": name, "status": "failed",
                    "error": error.to_string(), "possibly_modified": evidence.possibly_modified,
                    "summary": evidence.summary, "notice": evidence.notice})
            }
        };
        self.items.push(item);
        self.evidence.push(evidence);
    }

    pub(super) fn finish(self) -> Result<ToolResult, ToolError> {
        let result = ToolResult::builtin(json!({"files": self.items}).to_string())
            .with_file_writes(self.evidence);
        if self.failed {
            Err(ToolError::WriteFailed(Box::new(result)))
        } else {
            Ok(result)
        }
    }
}

/// Count changed lines once even when several substitutions touch the same line.
pub(super) fn diff_lines(before: &str, after: &str) -> LineChange {
    let mut change = LineChange {
        added: 0,
        removed: 0,
    };
    for line in similar::TextDiff::from_lines(before, after).iter_all_changes() {
        match line.tag() {
            similar::ChangeTag::Insert => change.added += 1,
            similar::ChangeTag::Delete => change.removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    change
}

/// The terminal receipt tail reports added and removed line counts.
pub(super) fn diff_summary(before: &str, after: &str) -> String {
    let change = diff_lines(before, after);
    format!(" (+{} -{} lines)", change.added, change.removed)
}

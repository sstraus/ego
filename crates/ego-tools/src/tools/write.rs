//! `write`: whole-file replacements through the guarded seam.

use std::sync::LazyLock;

use super::batch_write::{
    ADMISSION, BatchWriteResult, MAX_FILES, WriteCount, diff_summary, prepare_batch, write_evidence,
};
use super::{resolve_target, wrong_op};
use ego_core::permit::{
    BEFORE_IMAGE_LIMIT, BeforeImage, Change, GuardedIo, Op, PrepareCtx, PreparedCall, ToolError,
    ToolResult, TypedTool,
};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteParams {
    /// One to sixteen complete file replacements.
    #[schemars(length(min = 1, max = MAX_FILES))]
    pub files: Vec<WriteFile>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteFile {
    /// Absolute, or relative to the working directory.
    pub path: String,
    /// The complete replacement contents.
    pub contents: String,
}

pub struct WriteTool;
impl TypedTool for WriteTool {
    type Params = WriteParams;
    fn name(&self) -> &str {
        ego_core::tool_catalogue::WRITE.name
    }
    fn description(&self) -> &str {
        static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
            format!("Replace 1 to {MAX_FILES} complete files in order. {ADMISSION}")
        });
        &DESCRIPTION
    }
    fn prepare_typed(
        &self,
        params: WriteParams,
        ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        prepare_batch(self.name(), params.files, false, |file| {
            let path = resolve_target(ctx, &file.path)?;
            Ok((file.path, path, Change::Whole(file.contents.into_bytes())))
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
            if ops.is_empty() || ops.len() != names.len() {
                return Err(wrong_op(self.name()));
            }
            let mut result = BatchWriteResult::default();
            for (op, name) in ops.into_iter().zip(names) {
                let Op::Write {
                    path,
                    change: Change::Whole(contents),
                } = op
                else {
                    return Err(wrong_op(self.name()));
                };
                if result.skip_if_failed(&name) {
                    continue;
                }
                let attempt = io.write_attempt(&path, &contents);
                let summary = match &attempt.before_image {
                    Some(BeforeImage::New) => diff_summary("", &String::from_utf8_lossy(&contents)),
                    Some(BeforeImage::Text(before)) => {
                        diff_summary(before, &String::from_utf8_lossy(&contents))
                    }
                    Some(BeforeImage::Omitted) => {
                        format!(
                            " (diff omitted: the replaced file is over {} KiB, not text, or protected)",
                            BEFORE_IMAGE_LIMIT / 1024
                        )
                    }
                    None => String::new(),
                };
                let count = WriteCount::Bytes(contents.len());
                let receipt = write_evidence(io, &path, attempt, Some(contents), summary);
                result.record_attempt(&name, receipt, count);
            }
            result.finish()
        })
    }
}

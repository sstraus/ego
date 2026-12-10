//! `read`: named files, through the guarded seam.

use std::sync::LazyLock;

use ego_core::generator::types::{Image, ImageMediaType, ImageRef, MAX_TOTAL_IMAGE_BYTES};
use ego_core::permit::{GuardedIo, Op, PrepareCtx, PreparedCall, ToolError, ToolResult, TypedTool};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::read_pdf;
use super::{resolve, wrong_op};

/// Maximum named files in a read request.
const MAX_FILES: usize = 16;
const LIMIT: usize = 32 * 1024;
const MAX_LINES: usize = 2_000;
const MAX_IMAGE_MIB: u64 = MAX_TOTAL_IMAGE_BYTES / (1024 * 1024);
const ERROR_RESERVE: usize = 512;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadParams {
    /// One to sixteen named files, in result order.
    #[schemars(length(min = 1, max = MAX_FILES))]
    pub files: Vec<ReadFile>,
    /// Maximum text lines per file in this page. Images are returned whole.
    #[schemars(range(min = 1, max = MAX_LINES))]
    pub max_lines: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFile {
    /// Absolute, or relative to the working directory.
    pub path: String,
    /// Original-byte offset, or extracted-text byte offset for PDF files.
    #[serde(default)]
    pub offset: u64,
}

pub struct ReadTool;

impl TypedTool for ReadTool {
    type Params = ReadParams;

    fn name(&self) -> &str {
        ego_core::tool_catalogue::READ.name
    }

    fn description(&self) -> &str {
        static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "Read 1 to {MAX_FILES} named files. Results are ordered JSON, bounded to {} KiB in total. Use max_lines for smaller text pages (default {MAX_LINES} lines per file). Continue with next_offset; PDF offsets count extracted-text bytes. Images require offset zero and return whole PNG or JPEG blocks, up to {MAX_IMAGE_MIB} MiB total.",
                LIMIT / 1024
            )
        });
        &DESCRIPTION
    }

    fn prepare_typed(
        &self,
        params: ReadParams,
        ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        if !(1..=MAX_FILES).contains(&params.files.len()) {
            return Err(ToolError::InvalidParams(format!(
                "files must contain 1 to {MAX_FILES} entries"
            )));
        }
        let max_lines = params.max_lines.unwrap_or(MAX_LINES);
        if !(1..=MAX_LINES).contains(&max_lines) {
            return Err(ToolError::InvalidParams(format!(
                "max_lines must be between 1 and {MAX_LINES}"
            )));
        }
        // Reserve metadata and bounded error text for every item before effects.
        let metadata = json!({"files": params.files.iter().enumerate().map(|(index, f)| json!({"index": index, "path": f.path, "status": "error", "error": "x".repeat(ERROR_RESERVE), "content": "", "next_offset": f.offset})).collect::<Vec<_>>()});
        if serde_json::to_vec(&metadata).expect("JSON value").len() > LIMIT {
            return Err(ToolError::InvalidParams(
                "file metadata exceeds read result budget".into(),
            ));
        }
        let mut paths = Vec::new();
        let mut names = Vec::new();
        for file in params.files {
            let path = resolve(ctx, &file.path)?;
            if paths.contains(&path) {
                return Err(ToolError::InvalidParams(
                    "duplicate resolved read target".into(),
                ));
            }
            paths.push(path);
            names.push((file.path, file.offset, max_lines));
        }
        let mut paths = paths.into_iter();
        let mut call = PreparedCall::new(
            self.name(),
            Op::Read {
                path: paths.next().expect("nonempty"),
            },
        );
        for path in paths {
            call = call.with_op(Op::Read { path });
        }
        Ok(call.with_read_items(names))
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
            let names = call.read_items().to_vec();
            let (_, ops) = call.into_parts();
            if names.len() != ops.len() || names.is_empty() {
                return Err(wrong_op(self.name()));
            }
            let mut images = Vec::new();
            let mut image_bytes = 0_u64;
            let mut items: Vec<Value> = names.iter().enumerate().map(|(index, (path, offset, _))| json!({"index":index,"path":path,"status":"pending","content":"","next_offset":offset})).collect();
            for (index, (op, (name, offset, max_lines))) in ops.into_iter().zip(names).enumerate() {
                let Op::Read { path } = op else {
                    return Err(wrong_op(self.name()));
                };
                let read = io.read(&path).map_err(ToolError::from).and_then(|bytes| {
                    let media_type = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                        Some(ImageMediaType::Png)
                    } else if bytes.starts_with(&[0xff, 0xd8]) {
                        Some(ImageMediaType::Jpeg)
                    } else {
                        None
                    };
                    if let Some(media_type) = media_type {
                        if offset != 0 {
                            return Err(ToolError::InvalidParams(
                                "image offsets must be zero; read the whole image".into(),
                            ));
                        }
                        if bytes.len() as u64 > MAX_TOTAL_IMAGE_BYTES - image_bytes {
                            return Err(ToolError::InvalidParams(
                                format!("images exceed the {MAX_IMAGE_MIB} MiB read result budget"),
                            ));
                        }
                        let image = Image::new(bytes, media_type)
                            .map_err(|error| ToolError::InvalidParams(error.to_string()))?;
                        image_bytes += image.bytes().len() as u64;
                        items[index] = json!({"index":index,"path":name,"status":"ok","image_index":images.len(),"media_type":media_type.mime(),"width":image.width(),"height":image.height(),"next_offset":null});
                        let reference = io.store_evidence(image.bytes())?.blob_ref();
                        images.push(ImageRef::new(reference, media_type, image.width(), image.height())
                            .map_err(|error| ToolError::InvalidParams(error.to_string()))?);
                        return Ok(None);
                    }
                    if read_pdf::is_pdf(&bytes) {
                        let text = std::panic::catch_unwind(|| read_pdf::extract_text(&bytes))
                            .map_err(|_| {
                            ToolError::InvalidParams("cannot read PDF: parser failed".into())
                        })??;
                        Ok(Some(text.into_bytes()))
                    } else {
                        Ok(Some(bytes))
                    }
                });
                match read {
                    Err(err) => {
                        let message = err.to_string();
                        let detail = if message.len() > ERROR_RESERVE / 6 {
                            let (_, start) =
                                ego_core::text_bound::head_tail(&message, 0, ERROR_RESERVE / 6);
                            format!("…{}", &message[start..])
                        } else {
                            message
                        };
                        items[index] =
                            json!({"index":index,"path":name,"status":"error","error":detail});
                    }
                    Ok(None) => {}
                    Ok(Some(bytes)) => {
                        let start = usize::try_from(offset)
                            .unwrap_or(usize::MAX)
                            .min(bytes.len());
                        let mut max = start.saturating_add(LIMIT).min(bytes.len());
                        if let Some((line, _)) = bytes[start..max]
                            .iter()
                            .enumerate()
                            .filter(|(_, b)| **b == b'\n')
                            .nth(max_lines - 1)
                        {
                            max = start + line + 1;
                        }
                        // Reserve the worst-case bounded error for each unprocessed item.
                        let reserve = (items.len() - index - 1) * ERROR_RESERVE;
                        let mut low = start;
                        let mut high = max;
                        while low < high {
                            let mid = low + (high - low).div_ceil(2);
                            items[index] = json!({"index":index,"path":name,"status":"ok","content":String::from_utf8_lossy(&bytes[start..mid]),"next_offset":mid});
                            if serde_json::to_vec(&json!({"files":items}))
                                .expect("JSON value")
                                .len()
                                + reserve
                                <= LIMIT
                            {
                                low = mid;
                            } else {
                                high = mid - 1;
                            }
                        }
                        let mut end = low;
                        if end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
                            for lead in (end.saturating_sub(3).max(start)..end).rev() {
                                let width = match bytes[lead] {
                                    0xc2..=0xdf => 2,
                                    0xe0..=0xef => 3,
                                    0xf0..=0xf4 => 4,
                                    _ => continue,
                                };
                                if lead + width > end
                                    && lead + width <= bytes.len()
                                    && std::str::from_utf8(&bytes[lead..lead + width]).is_ok()
                                {
                                    end = lead;
                                }
                                break;
                            }
                        }
                        items[index] = json!({"index":index,"path":name,"status":"ok","content":String::from_utf8_lossy(&bytes[start..end]),"next_offset":if end < bytes.len() { Some(end as u64) } else { None }});
                    }
                }
            }
            Ok(ToolResult::builtin(
                serde_json::to_string(&json!({"files":items})).expect("JSON value"),
            )
            .with_images(images))
        })
    }
}

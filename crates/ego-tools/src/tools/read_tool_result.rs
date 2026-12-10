//! `read_tool_result`: one bounded page from this session's complete process output.

use std::sync::LazyLock;

use ego_core::permit::{GuardedIo, Op, PrepareCtx, PreparedCall, ToolError, ToolResult, TypedTool};
use ego_core::store::evidence::{EVIDENCE_PAGE_BYTES, EvidenceRead, EvidenceRef};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{only_op, wrong_op};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadToolResultParams {
    /// The exact full-output reference returned by a prior tool result.
    pub reference: EvidenceRef,
    /// Original-byte offset of the fixed-size page to retrieve.
    #[serde(default)]
    pub offset: u64,
}

/// Reads one fixed page from an evidence object bound to the current session.
pub struct ReadToolResult;

impl TypedTool for ReadToolResult {
    type Params = ReadToolResultParams;

    fn name(&self) -> &str {
        ego_core::tool_catalogue::READ_TOOL_RESULT.name
    }

    fn description(&self) -> &str {
        static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "Read one fixed {} KiB page of truncated tool output owned by this session (exec, MCP results, child answers). Copy the exact full-output reference from a prior tool result and use original-byte offsets to continue; offset defaults to zero. Do not invent references",
                EVIDENCE_PAGE_BYTES / 1024
            )
        });
        &DESCRIPTION
    }

    fn prepare_typed(
        &self,
        params: Self::Params,
        _ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        let request = EvidenceRead::new(params.reference, params.offset)?;
        Ok(PreparedCall::new(self.name(), Op::ReadEvidence { request }))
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
            let Op::ReadEvidence { request } = only_op(call)? else {
                return Err(wrong_op(self.name()));
            };
            let page = io.read_evidence(&request).await?;
            Ok(ToolResult::new(vec![
                ego_core::permit::ToolContentBlock::evidence_page(page),
            ]))
        })
    }
}

//! Subscribe the model to new output lines of a session-owned exec.

use std::sync::LazyLock;

use ego_core::event::id::DetachedExecId;
use ego_core::permit::{
    DetachedExecMonitor, GuardedIo, Op, PrepareCtx, PreparedCall, SessionProcessAction, ToolError,
    ToolResult, TypedTool,
};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{only_op, wrong_op};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecMonitorParams {
    pub id: String,
    /// Regular expression a complete line must match; omitted or null
    /// delivers every new line.
    #[serde(default)]
    pub pattern: Option<String>,
    #[schemars(description = format!(
        "Lines one delivery carries, from 1 to {}; omitted or null uses {}.",
        DetachedExecMonitor::MAX_LINES,
        DetachedExecMonitor::DEFAULT_LINES
    ))]
    #[serde(default)]
    pub max_lines: Option<usize>,
    /// Wake once if no line matches within this many milliseconds; never stops the exec.
    #[serde(default)]
    pub until_ms: Option<u64>,
}

impl ExecMonitorParams {
    /// Range and pattern are validated once, where the monitor is installed.
    fn monitor(&self) -> DetachedExecMonitor {
        DetachedExecMonitor {
            pattern: self.pattern.clone(),
            max_lines: self.max_lines.unwrap_or(DetachedExecMonitor::DEFAULT_LINES),
            until_ms: self.until_ms,
        }
    }
}

pub struct ExecMonitorTool;

impl TypedTool for ExecMonitorTool {
    type Params = ExecMonitorParams;

    fn name(&self) -> &str {
        ego_core::tool_catalogue::EXEC_MONITOR.name
    }

    fn description(&self) -> &str {
        static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "Watch new complete output lines of a background exec ID owned by this session, without polling. Set pattern to a regular expression to receive only matching lines; omit it to receive every new line. Queued lines enter your context at the next step boundary, and wake an idle interactive session. Each delivery has at most max_lines lines (default {}, at most {}) and {} bytes; lines longer than {} bytes are cut, and later lines are counted as omitted. An owned exec that has already settled returns a normal no-new-output receipt; use exec_status for its output and outcome. The monitor ends when the exec settles or is cancelled; calling exec_monitor again for the same ID replaces the pattern and limit, but only exec_cancel removes the monitor. Without a pattern, every delivery can start a new turn of an idle session until the exec settles; use a pattern for servers and long builds. Match failure lines too and set until_ms to detect hangs",
                DetachedExecMonitor::DEFAULT_LINES,
                DetachedExecMonitor::MAX_LINES,
                DetachedExecMonitor::DELIVERY_BYTES,
                DetachedExecMonitor::LINE_BYTES
            )
        });
        &DESCRIPTION
    }

    fn prepare_typed(
        &self,
        params: Self::Params,
        _ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        let id = params.id.parse::<DetachedExecId>().map_err(|error| {
            ToolError::InvalidParams(format!("invalid background exec ID: {error}"))
        })?;
        let monitor = params.monitor();
        Ok(PreparedCall::new(
            self.name(),
            Op::SessionProcess {
                id,
                action: SessionProcessAction::Inspect,
            },
        )
        .with_monitor(monitor))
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
            let monitor = call
                .monitor()
                .cloned()
                .ok_or_else(|| wrong_op(self.name()))?;
            let Op::SessionProcess {
                id,
                action: SessionProcessAction::Inspect,
            } = only_op(call)?
            else {
                return Err(wrong_op(self.name()));
            };
            let filter = match &monitor.pattern {
                Some(pattern) => format!("lines matching {pattern:?}"),
                None => "every new line".to_owned(),
            };
            let max_lines = monitor.max_lines;
            io.background_monitor(id, monitor)
                .map_err(ToolError::Process)?;
            let status = io.background_status(id).map_err(ToolError::Process)?;
            if status.outcome.is_some() {
                return Ok(ToolResult::builtin(format!(
                    "background exec {id} has settled; there is no new output to monitor. Use exec_status to read its output and outcome."
                )));
            }
            Ok(ToolResult::builtin(format!(
                "background exec {id}: monitoring {filter}, at most {max_lines} lines per delivery, until it settles"
            )))
        })
    }
}

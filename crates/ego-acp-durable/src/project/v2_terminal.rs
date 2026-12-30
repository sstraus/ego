//! An exec as a v2 agent-owned terminal: `terminal_update` when it starts
//! and ends, `terminal_output_chunk` for each piece of output.
//!
//! The terminal id is the exec's tool call id, so the terminal content of the
//! tool call and the terminal updates name the same terminal.

use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

/// The terminal an exec opened, with the command it runs.
pub(crate) fn terminal_started_v2(
    item: ItemId,
    start: &ToolStart,
    root: Option<&std::path::Path>,
) -> v2::SessionUpdate {
    let (command, _, _) = tool_presentation(&start.name, &start.input, root);
    let mut update = v2::TerminalUpdate::new(item_id_string(item)).command(command);
    let cwd = start
        .input
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .map(|cwd| match root {
            Some(root) if cwd.is_relative() => root.join(cwd),
            _ => cwd,
        })
        .or_else(|| root.map(std::path::Path::to_path_buf))
        .filter(|cwd| cwd.is_absolute());
    if let Some(cwd) = cwd {
        update = update.cwd(cwd);
    }
    v2::SessionUpdate::TerminalUpdate(update)
}

/// One piece of exec output, base64-encoded as the standard requires.
pub(crate) fn terminal_output_v2(item: ItemId, text: &str) -> v2::SessionUpdate {
    v2::SessionUpdate::TerminalOutputChunk(v2::TerminalOutputChunk::new(
        item_id_string(item),
        BASE64.encode(text.as_bytes()),
    ))
}

/// The terminal of a finished exec. The exit code is not part of the public
/// event, so the exit status says only that the process ended.
pub(crate) fn terminal_exited_v2(item: ItemId) -> v2::SessionUpdate {
    v2::SessionUpdate::TerminalUpdate(
        v2::TerminalUpdate::new(item_id_string(item)).exit_status(v2::TerminalExitStatus::new()),
    )
}

/// A detached terminal ends when its owned process settles, not when exec returns.
pub(crate) fn terminal_settled_v2(
    item: ItemId,
    snapshot: &ego_core::permit::DetachedExecSnapshot,
) -> v2::SessionUpdate {
    use ego_core::permit::DetachedExecOutcome;
    let mut status = v2::TerminalExitStatus::new();
    match &snapshot.outcome {
        Some(DetachedExecOutcome::Exited { code, .. }) => {
            status.exit_code = Some(i64::from(*code));
        }
        Some(DetachedExecOutcome::Signalled { signal, .. }) => {
            status.signal = signal.map(|signal| signal.to_string());
        }
        _ => {}
    }
    v2::SessionUpdate::TerminalUpdate(
        v2::TerminalUpdate::new(item_id_string(item)).exit_status(status),
    )
}

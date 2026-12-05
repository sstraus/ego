//! Tool calls on v2: one `tool_call_update` upsert per change, with the
//! standard kinds, the files an edit or write changed as `diff.changes[]`,
//! and per-call cancellation for an exec.

use super::*;

/// What a tool call started with, kept until it completes: a completion
/// event carries neither the tool's name nor its arguments.
#[derive(Debug, Clone)]
pub(crate) struct ToolStart {
    pub(crate) name: String,
    pub(crate) input: serde_json::Value,
}

impl ToolStart {
    pub(crate) fn is_exec(&self) -> bool {
        self.name == "exec"
    }
}

/// The standard kind of an ego tool.
pub(crate) fn tool_kind_v2(name: &str) -> v2::ToolKind {
    match name {
        "exec" => v2::ToolKind::Execute,
        "read" | "read_tool_result" => v2::ToolKind::Read,
        "edit" | "write" | "notebook_edit" => v2::ToolKind::Edit,
        "glob" | "grep" => v2::ToolKind::Search,
        "web_fetch" | "web_search" => v2::ToolKind::Fetch,
        _ => v2::ToolKind::Other,
    }
}

/// The absolute paths `start` names, relative ones joined to `root`.
fn locations(start: &ToolStart, root: Option<&std::path::Path>) -> Vec<PathBuf> {
    let (_, _, locations) = tool_presentation(&start.name, &start.input, root);
    locations
        .into_iter()
        .map(|location| location.path)
        .collect()
}

/// The upsert that opens a tool call. An exec shows as a terminal named by
/// the tool call id and can be cancelled on its own.
pub(crate) fn tool_started_v2(
    item: ItemId,
    start: &ToolStart,
    root: Option<&std::path::Path>,
) -> v2::ToolCallUpdate {
    let id = item_id_string(item);
    let (title, _, _) = tool_presentation(&start.name, &start.input, root);
    let update = v2::ToolCallUpdate::new(id.clone())
        .name(start.name.clone())
        .title(title)
        .kind(tool_kind_v2(&start.name))
        .status(v2::ToolCallStatus::Pending)
        .locations(
            locations(start, root)
                .into_iter()
                .map(v2::ToolCallLocation::new)
                .collect::<Vec<_>>(),
        )
        .raw_input(start.input.clone());
    if !start.is_exec() {
        return update;
    }
    update
        .content(vec![v2::ToolCallContent::from(v2::Terminal::new(id))])
        .capabilities(v2::ToolCallCapabilities::new().cancel(v2::ToolCallCancelCapabilities::new()))
}

/// The final upsert of a tool call. An edit or write also lists the files it
/// changed, so a client can offer them for review.
pub(crate) fn tool_completed_v2(
    item: ItemId,
    ok: bool,
    text: Option<&str>,
    start: Option<&ToolStart>,
    root: Option<&std::path::Path>,
) -> v2::ToolCallUpdate {
    let mut content = vec![v2::ToolCallContent::from(
        text.unwrap_or_default().to_owned(),
    )];
    if let Some(start) = start {
        if start.is_exec() {
            content.insert(
                0,
                v2::ToolCallContent::from(v2::Terminal::new(item_id_string(item))),
            );
        }
        if ok && matches!(start.name.as_str(), "edit" | "write") {
            let changes: Vec<_> = locations(start, root)
                .into_iter()
                .map(v2::DiffChange::modify)
                .collect();
            if !changes.is_empty() {
                content.push(v2::ToolCallContent::from(v2::Diff::new(changes)));
            }
        }
    }
    v2::ToolCallUpdate::new(item_id_string(item))
        .status(tool_status_v2(ok))
        .content(content)
}

/// The final upsert of a tool call the client cancelled.
pub(crate) fn tool_cancelled_v2(tool_call: &str) -> v2::ToolCallUpdate {
    v2::ToolCallUpdate::new(tool_call.to_owned()).status(v2::ToolCallStatus::Cancelled)
}

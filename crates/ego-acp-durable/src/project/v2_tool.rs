//! Tool calls on v2: one `tool_call_update` upsert per change, with the
//! standard kinds, the files an edit or write changed as `diff.changes[]`,
//! and per-call cancellation for an exec.

use super::*;
use ego_core::tool_catalogue::{Kind, by_name};

/// What a tool call started with, kept until it completes: a completion
/// event carries neither the tool's name nor its arguments.
#[derive(Debug, Clone)]
pub(crate) struct ToolStart {
    pub(crate) name: String,
    pub(crate) input: serde_json::Value,
}

impl ToolStart {
    pub(crate) fn new(name: &str, input: &str) -> Self {
        Self {
            name: name.to_owned(),
            input: tool_raw_input(input),
        }
    }

    pub(crate) fn has_terminal(&self) -> bool {
        by_name(&self.name).is_some_and(|tool| tool.terminal)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolProjection {
    Live,
    History,
}

/// The absolute paths `start` names, relative ones joined to `root`.
fn locations(start: &ToolStart, root: Option<&std::path::Path>) -> Vec<PathBuf> {
    let (_, _, locations) = tool_presentation(&start.name, &start.input, root);
    locations
        .into_iter()
        .map(|location| location.path)
        .collect()
}

/// The upsert that opens a tool call. A live exec exposes its terminal and
/// can be cancelled on its own.
pub(crate) fn tool_started_v2(
    item: ItemId,
    start: &ToolStart,
    root: Option<&std::path::Path>,
    projection: ToolProjection,
) -> v2::ToolCallUpdate {
    let id = item_id_string(item);
    let (title, kind, locations) = tool_presentation(&start.name, &start.input, root);
    let mut update = v2::ToolCallUpdate::new(id.clone())
        .name(start.name.clone())
        .title(title)
        .kind(match kind {
            Kind::Read => v2::ToolKind::Read,
            Kind::Edit => v2::ToolKind::Edit,
            Kind::Execute => v2::ToolKind::Execute,
            Kind::Search => v2::ToolKind::Search,
            Kind::Fetch => v2::ToolKind::Fetch,
            Kind::Other => v2::ToolKind::Other,
        })
        .status(v2::ToolCallStatus::Pending)
        .raw_input(start.input.clone());
    if projection == ToolProjection::Live || !locations.is_empty() {
        update = update.locations(
            locations
                .into_iter()
                .map(|location| v2::ToolCallLocation::new(location.path))
                .collect::<Vec<_>>(),
        );
    }
    if projection == ToolProjection::History || !start.has_terminal() {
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
    projection: ToolProjection,
) -> v2::ToolCallUpdate {
    let mut content = vec![v2::ToolCallContent::from(
        text.unwrap_or_default().to_owned(),
    )];
    if let Some(start) = start {
        if projection == ToolProjection::Live && start.has_terminal() {
            content.insert(
                0,
                v2::ToolCallContent::from(v2::Terminal::new(item_id_string(item))),
            );
        }
        if ok
            && by_name(&start.name)
                .is_some_and(|tool| tool.kind == Kind::Edit && tool.batch_file_paths)
        {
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

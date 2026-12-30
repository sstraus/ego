//! Reedline prompt and status rows for the live seat.

use super::*;

#[path = "waiting/rows.rs"]
mod rows;

use rows::{live_plan_rows, status_row};

/// The prompt: two characters and nothing else.
///
/// No model name, no token count, no cwd. Everything a status line could say
/// is either already on the screen or answerable by asking, and a prompt that
/// redraws a changing right-hand side is a second writer competing with the
/// renderer for the same row.
pub(super) struct Waiting {
    status: SharedStatus,
}

impl Waiting {
    pub(super) fn new(status: SharedStatus) -> Self {
        Self { status }
    }
}

fn status_prefix(status: &SurfaceStatus) -> String {
    let mut rows = Vec::new();
    rows.extend(
        status
            .image_chips
            .iter()
            .map(|name| format!("[image: {name}]")),
    );
    if !status.native_status {
        if status.queue.pending_steers > 0 {
            rows.push(QUEUE_LABEL.to_string());
        }
        if status.queue.interrupt_pending {
            rows.push("interrupt pending".to_string());
        }
    }
    if let Some(notice) = status.notice.as_ref() {
        rows.push(notice.clone());
    }
    if rows.is_empty() {
        String::new()
    } else if rows.iter().any(|row| row.contains('\n')) {
        format!("{}\n", rows.join("\n"))
    } else {
        format!("{} | ", rows.join(" | "))
    }
}

pub(super) fn status_right(status: &SharedStatus) -> String {
    let painter = Arc::clone(&status.lock().expect("surface status lock").painter);
    painter
        .current_status()
        .map(|line| line.text().to_string())
        .unwrap_or_default()
}

impl Prompt for Waiting {
    fn supports_indicator_row_updates(&self) -> bool {
        let status = self.status.lock().expect("surface status lock");
        (status.activity
            || !status.background_children.rows.is_empty()
            || status.background_children.attached_alias().is_some())
            && !status.permission_modal
    }

    fn render_prompt_footer(&self) -> Cow<'_, str> {
        let status = self.status.lock().expect("surface status lock");
        if !status.native_status {
            return Cow::Borrowed("");
        }
        Cow::Owned(
            status
                .painter
                .current_status()
                .map(|line| line.terminal_footer(&status.permission_capabilities))
                .unwrap_or_default(),
        )
    }

    fn bottom_padding(&self) -> u16 {
        // Terminal hosts can overlay controls on the final physical row.
        1
    }

    fn render_prompt_submission(&self, buffer: &str, width: u16) -> Option<String> {
        background_notice::row(buffer, usize::from(width).saturating_sub(1))
            .or_else(|| {
                let text = buffer.replace('\n', "\n… ");
                let depth = self
                    .status
                    .lock()
                    .expect("surface status lock")
                    .permission_capabilities
                    .depth;
                if depth == crate::render::Depth::None {
                    Some(format!("> {text}"))
                } else {
                    Some(format!("\x1b[36m>\x1b[39m \x1b[1m{text}\x1b[0m"))
                }
            })
            .map(|receipt| format!("\n{receipt}"))
    }

    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, mode: PromptEditMode) -> Cow<'_, str> {
        let status = self.status.lock().expect("surface status lock");
        let row = status_row(&status);
        let plan = live_plan_rows(&status, &row);
        let mode = match mode {
            PromptEditMode::Vi(reedline::PromptViMode::Normal) => "[NORMAL] ",
            PromptEditMode::Vi(reedline::PromptViMode::Visual) => "[VISUAL] ",
            PromptEditMode::Vi(reedline::PromptViMode::Insert) => "[INSERT] ",
            _ => "",
        };
        let queued = queued_rows(&status, plan.lines().count() + row.lines().count());
        Cow::Owned(format!(
            "{plan}{queued}{row}{}{mode}> ",
            status_prefix(&status)
        ))
    }

    /// Alt+Enter and a bracketed paste both put a real newline in the buffer,
    /// and this is the only mark that the line being typed is still one line.
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("… ")
    }

    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(format!("(search: {}) ", search.term))
    }
}

/// Queue receipts retain the full input. Live previews must leave room for the editor.
fn queued_rows(status: &SurfaceStatus, occupied: usize) -> String {
    let admitted = status
        .queued_previews
        .iter()
        .filter(|preview| preview.admitted);
    let count = admitted.clone().count();
    if count == 0 {
        return String::new();
    }
    let fallback_width = if status.width == 0 { 80 } else { status.width };
    let (width, height) = crossterm::terminal::size()
        .ok()
        .filter(|(width, height)| *width > 0 && *height > 0)
        .map(|(w, h)| (usize::from(w), usize::from(h)))
        .unwrap_or((fallback_width, 24));
    let budget = (height / 4).min(height.saturating_sub(occupied + 4)).min(3);
    let mut rows = String::new();
    for (index, preview) in admitted.skip(count.saturating_sub(budget)).enumerate() {
        let mut line = if index == 0 && count > budget {
            format!("+{} earlier · > ", count - budget)
        } else {
            String::from("> ")
        };
        if let Some(label) = crate::render::attachments::label(preview.images) {
            line.push_str(&label);
            line.push(' ');
        }
        if let Some((first, _)) = preview.text.split_once('\n') {
            line.push_str(&format!(
                "[{} lines] {first}…",
                preview.text.lines().count()
            ));
        } else {
            line.push_str(&preview.text);
        }
        rows.push_str(&picker_surface::truncate_cells(
            &line,
            width.saturating_sub(1),
        ));
        rows.push('\n');
    }
    rows
}

use crate::terminal_extensions::semantic_prompt::{PromptKind, SemanticPromptMarkers};
#[cfg(feature = "helix")]
use crate::PromptHelixMode;
use crate::{CursorConfig, PromptEditMode, PromptViMode};

#[cfg(feature = "external_printer")]
use crate::LineBuffer;
use {
    super::utils::{
        coerce_crlf, deferred_wrap_row, estimate_required_lines, line_width, printed_cursor,
    },
    crate::{
        menu::{Menu, ReedlineMenu},
        painting::PromptLines,
        Prompt,
    },
    crossterm::{
        cursor::{self, MoveTo, RestorePosition, SavePosition},
        style::{Attribute, Print, ResetColor, SetAttribute},
        terminal::{self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate},
        QueueableCommand,
    },
    std::io::{IsTerminal, Result, Write},
    std::ops::RangeInclusive,
    unicode_segmentation::UnicodeSegmentation,
    unicode_width::UnicodeWidthStr,
};

// Returns a string that skips N number of lines with the next offset of lines
// An offset of 0 would return only one line after skipping the required lines
fn skip_buffer_lines(string: &str, skip: usize, offset: Option<usize>) -> &str {
    let mut matches = string.match_indices('\n');
    let index = if skip == 0 {
        0
    } else {
        matches
            .clone()
            .nth(skip - 1)
            .map(|(index, _)| index + 1)
            .unwrap_or(string.len())
    };

    let limit = match offset {
        Some(offset) => {
            let offset = skip + offset;
            matches
                .nth(offset)
                .map(|(index, _)| index)
                .unwrap_or(string.len())
        }
        None => string.len(),
    };

    string[index..limit].trim_end_matches('\n')
}

fn skip_buffer_lines_range(string: &str, skip: usize, offset: Option<usize>) -> (usize, usize) {
    let mut matches = string.match_indices('\n');
    let index = if skip == 0 {
        0
    } else {
        matches
            .clone()
            .nth(skip - 1)
            .map(|(index, _)| index + 1)
            .unwrap_or(string.len())
    };

    let limit = match offset {
        Some(offset) => {
            let offset = skip + offset;
            matches
                .nth(offset)
                .map(|(index, _)| index)
                .unwrap_or(string.len())
        }
        None => string.len(),
    };

    (index, limit)
}

/// The writer used by crossterm operations.
///
/// In production this is a buffered stderr handle. During tests it can be
/// backed by a sink, so painting runs normally without spilling escape
/// sequences onto the real terminal: crossterm writes straight to the file
/// descriptor, which bypasses libtest's output capture.
pub enum W {
    /// Buffered stderr — the real terminal.
    // Constructed only in non-test builds; under `cfg(test)` we always use `Sink`.
    #[cfg_attr(test, allow(dead_code))]
    Terminal(std::io::BufWriter<std::io::Stderr>),
    /// Discards all output, used in tests.
    #[cfg(test)]
    Sink(std::io::Sink),
    /// Captures all output into a buffer so tests can assert on the exact
    /// escape-byte stream the painter emits (not tmux-specific — any
    /// output-level invariant).
    #[cfg(test)]
    Capture(Vec<u8>),
    /// Fails once after a byte budget, then accepts cleanup writes.
    #[cfg(test)]
    FailOnce {
        bytes: Vec<u8>,
        remaining: usize,
        failed: bool,
    },
}

impl W {
    /// Writer targeting the real terminal (buffered stderr).
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn terminal() -> Self {
        W::Terminal(std::io::BufWriter::new(std::io::stderr()))
    }

    /// Writer that discards everything, for tests that exercise painting
    /// without printing to the terminal.
    #[cfg(test)]
    pub(crate) fn sink() -> Self {
        W::Sink(std::io::sink())
    }

    /// Writer that buffers everything written to it, so a test can inspect the
    /// emitted bytes after painting.
    #[cfg(test)]
    pub(crate) fn capture() -> Self {
        W::Capture(Vec::new())
    }

    /// Bytes captured so far. Panics unless this is a [`W::capture`] writer.
    #[cfg(test)]
    pub(crate) fn captured(&self) -> &[u8] {
        match self {
            W::Capture(buf) => buf,
            W::FailOnce { bytes, .. } => bytes,
            _ => panic!("captured() called on a non-capturing writer"),
        }
    }
}

impl Write for W {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        match self {
            W::Terminal(w) => w.write(buf),
            #[cfg(test)]
            W::Sink(w) => w.write(buf),
            #[cfg(test)]
            W::Capture(w) => w.write(buf),
            #[cfg(test)]
            W::FailOnce {
                bytes,
                remaining,
                failed,
            } => {
                if !*failed && *remaining == 0 {
                    *failed = true;
                    return Err(std::io::Error::other("injected paint write failure"));
                }
                let count = if *failed {
                    buf.len()
                } else {
                    buf.len().min(*remaining)
                };
                bytes.extend_from_slice(&buf[..count]);
                *remaining = remaining.saturating_sub(count);
                Ok(count)
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        match self {
            W::Terminal(w) => w.flush(),
            #[cfg(test)]
            W::Sink(w) => w.flush(),
            #[cfg(test)]
            W::Capture(w) => w.flush(),
            #[cfg(test)]
            W::FailOnce {
                remaining, failed, ..
            } => {
                if !*failed && *remaining == 0 {
                    *failed = true;
                    Err(std::io::Error::other("injected paint flush failure"))
                } else {
                    Ok(())
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PainterSuspendedState {
    previous_prompt_rows_range: RangeInclusive<u16>,
    /// The last row of the screen the prompt was captured on. Recorded here rather
    /// than read at re-use, since by then the screen may have been resized by
    /// whatever ran in between.
    bottom_row: u16,
}

/// Where a finished prompt sits once `read_line` has returned, and where that
/// return left the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptFootprint {
    /// First row the prompt occupies.
    start_row: u16,
    /// Rows the cursor can be on while nothing else has written.
    cursor_rows: RangeInclusive<u16>,
    /// Terminal size the prompt was painted for.
    screen: (u16, u16),
}

impl PromptFootprint {
    /// The caller retains exclusive terminal ownership until this footprint is
    /// retired. Only an OS-observed resize invalidates those painted coordinates.
    fn erasable_in(&self, screen: (u16, u16)) -> Option<u16> {
        (screen == self.screen).then_some(self.start_row)
    }
}

/// Screen bounds of the right prompt when it is visible.
#[derive(Debug, Clone, Copy)]
pub struct RightPromptBounds {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
}

#[derive(Debug, Clone)]
pub struct RenderSnapshot {
    pub screen_width: u16,
    pub screen_height: u16,
    pub prompt_start_row: u16,
    pub prompt_height: u16,
    pub large_buffer: bool,
    pub prompt_str_left: String,
    pub prompt_indicator: String,
    pub before_cursor: String,
    pub after_cursor: String,
    pub first_buffer_col: u16,
    pub menu_active: bool,
    pub menu_start_row: Option<u16>,
    pub large_buffer_extra_rows_after_prompt: Option<usize>,
    pub large_buffer_offset: Option<usize>,
    pub right_prompt: Option<RightPromptBounds>,
}

#[derive(Debug, PartialEq, Eq)]
enum PromptRowSelector {
    UseExistingPrompt { start_row: u16 },
    MakeNewPrompt { new_row: u16 },
}

// Selects the row where the next prompt should start on, taking into account and whether it should re-use a previous
// prompt.
fn select_prompt_row(
    suspended_state: Option<&PainterSuspendedState>,
    (column, row): (u16, u16), // NOTE: Positions are 0 based here
) -> PromptRowSelector {
    if let Some(painter_state) = suspended_state {
        // Re-use the previous prompt position when the cursor came back inside it,
        // unless it came back on the bottom row. A suspended program that scrolled
        // the terminal returns with the cursor pinned on the bottom row, still inside
        // the stored range and indistinguishable from an in-place return, so
        // re-using there would redraw over the scrolled-up output. Only that row is
        // ambiguous: scrolling cannot leave the cursor on any other row.
        // See nushell/reedline#1130.
        if row != painter_state.bottom_row
            && painter_state.previous_prompt_rows_range.contains(&row)
        {
            let start_row = *painter_state.previous_prompt_rows_range.start();
            return PromptRowSelector::UseExistingPrompt { start_row };
        }
    }

    // Assumption: if the cursor is not on the zeroth column,
    //   there is content we want to leave intact, thus advance to the next row.
    let new_row = if column > 0 { row + 1 } else { row };
    PromptRowSelector::MakeNewPrompt { new_row }
}

/// Layout values computed once per paint cycle, shared between rendering and snapshot creation.
pub(crate) struct PromptLayout {
    /// Total rows scrolled off the top (before prompt adjustment).
    extra_rows: usize,
    /// Rows scrolled off after subtracting prompt lines.
    extra_rows_after_prompt: usize,
    /// Lines to skip from before_cursor for menu space (large buffer only).
    large_buffer_offset: Option<usize>,

    /// Right prompt bounds (`Some` when rendered).
    right_prompt: Option<RightPromptBounds>,

    /// Row where the menu starts.
    menu_start_row: Option<u16>,

    /// Buffer start column on first visible line.
    first_buffer_col: u16,
}

/// Cached row where the prompt starts on screen, together with its
/// freshness.
///
/// Call [`PromptStartRow::invalidate`] from any new code path that
/// yields the tty or writes content the painter doesn't track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptStartRow {
    /// No row known yet (pre-`initialize_prompt_position`).
    Unverified,
    /// Last-known row, but something may have moved the cursor or written
    /// content the painter doesn't model since. The next `repaint_buffer`
    /// must re-query before trusting it.
    Stale(u16),
    /// Row matches the terminal as of the last successful query or paint.
    Verified(u16),
}

impl PromptStartRow {
    /// Painter's best understanding of the prompt's screen row,
    /// regardless of freshness. Defaults to `0` when never initialized,
    /// which should only happen before `initialize_prompt_position` runs;
    /// we don't expect that to happen in normal flow.
    pub(crate) fn last_known_row(self) -> u16 {
        match self {
            PromptStartRow::Verified(r) | PromptStartRow::Stale(r) => r,
            PromptStartRow::Unverified => 0,
        }
    }

    /// Record `row` as freshly verified.
    pub(crate) fn mark_verified(&mut self, row: u16) {
        *self = PromptStartRow::Verified(row);
    }

    /// Demote to stale, preserving the last-known row if any. Idempotent.
    pub(crate) fn invalidate(&mut self) {
        if let PromptStartRow::Verified(r) = *self {
            *self = PromptStartRow::Stale(r);
        }
    }
}

/// Only SGR escapes are safe in a row patch. Cursor controls, tabs and OSC
/// sequences require the full painter, even if their stripped widths fit.
fn safe_indicator_row(row: &str, width: u16) -> bool {
    let row = row.trim_end_matches('\r');
    let mut rest = row;
    while let Some(index) = rest.find('\x1b') {
        if rest[..index].chars().any(char::is_control) {
            return false;
        }
        let Some(parameters) = rest[index..].strip_prefix("\x1b[") else {
            return false;
        };
        let Some(end) = parameters.find('m') else {
            return false;
        };
        if !parameters[..end]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b';' || byte == b':')
        {
            return false;
        }
        rest = &parameters[end + 1..];
    }
    !rest.chars().any(char::is_control) && line_width(row) < usize::from(width)
}

/// Complete non-menu projection. Only asynchronous requests may reuse it;
/// editor events and menus always use the full painter.
#[derive(Clone, PartialEq, Eq)]
struct PaintedFrame {
    lines: PromptLines<'static>,
    mode: PromptEditMode,
    colors: [nu_ansi_term::Color; 3],
    ansi: bool,
    cursors: Option<CursorConfig>,
    indicator_updates: bool,
}

/// Implementation of the output to the terminal
pub struct Painter {
    // Stdout
    stdout: W,
    last_frame: Option<PaintedFrame>,
    last_cursor_margin_row: Option<u16>,
    prompt_start_row: PromptStartRow,
    // The number of lines that the prompt takes up
    prompt_height: u16,
    terminal_size: (u16, u16),
    last_required_lines: u16,
    large_buffer: bool,
    /// The cursor sits on the origin of a prompt that is not painted yet:
    /// a host-accepted submission or an erased prompt left it there.
    fresh_origin: bool,
    after_cursor_lines: Option<String>,
    /// Optional semantic prompt markers for terminal integration (OSC 133/633)
    semantic_markers: Option<Box<dyn SemanticPromptMarkers>>,
    /// Layout computed during the last paint cycle.
    pub(crate) last_layout: Option<PromptLayout>,
}

impl Painter {
    pub(crate) fn new(stdout: W) -> Self {
        Painter {
            stdout,
            last_frame: None,
            last_cursor_margin_row: None,
            prompt_start_row: PromptStartRow::Unverified,
            prompt_height: 0,
            terminal_size: (0, 0),
            last_required_lines: 0,
            large_buffer: false,
            fresh_origin: false,
            after_cursor_lines: None,
            semantic_markers: None,
            last_layout: None,
        }
    }

    /// Height of the current terminal window
    pub fn screen_height(&self) -> u16 {
        self.terminal_size.1
    }

    /// Width of the current terminal window
    pub fn screen_width(&self) -> u16 {
        self.terminal_size.0
    }

    /// Sets the semantic prompt markers for terminal integration (OSC 133/633)
    pub fn set_semantic_markers(&mut self, markers: Option<Box<dyn SemanticPromptMarkers>>) {
        self.last_frame = None;
        self.semantic_markers = markers;
    }

    /// Returns a reference to the semantic prompt markers, if any
    pub fn semantic_markers(&self) -> Option<&dyn SemanticPromptMarkers> {
        self.semantic_markers.as_deref()
    }
    /// Returns the empty lines from the prompt down.
    pub fn remaining_lines_real(&self) -> u16 {
        self.screen_height()
            .saturating_sub(self.prompt_start_row.last_known_row())
            .saturating_sub(self.prompt_height)
    }

    /// Returns the number of lines that are available or can be made available by
    /// stripping the prompt.
    ///
    /// If you want the number of empty lines below the prompt,
    /// use [`Painter::remaining_lines_real`] instead.
    pub fn remaining_lines(&self) -> u16 {
        self.screen_height()
            .saturating_sub(self.prompt_start_row.last_known_row())
    }

    pub(crate) fn prompt_start_row(&self) -> u16 {
        self.prompt_start_row.last_known_row()
    }

    /// Computes layout values shared between rendering and snapshot creation.
    fn compute_layout(&self, lines: &PromptLines, menu: Option<&ReedlineMenu>) -> PromptLayout {
        let screen_width = self.screen_width();
        let screen_height = self
            .screen_height()
            .saturating_sub(lines.footer_rows(screen_width))
            .max(1);

        // Large buffer extra rows computation
        let (extra_rows, extra_rows_after_prompt) = if self.large_buffer {
            let prompt_lines = lines.prompt_lines_with_wrap(screen_width) as usize;
            let prompt_indicator_lines = lines.prompt_indicator.lines().count();
            let before_cursor_lines = lines.before_cursor.lines().count();
            let total_lines_before =
                prompt_lines + prompt_indicator_lines + before_cursor_lines - 1;
            let extra = total_lines_before.saturating_sub(screen_height as usize);
            (extra, extra.saturating_sub(prompt_lines))
        } else {
            (0, 0)
        };

        // Large buffer offset for menu space
        let large_buffer_offset = if self.large_buffer {
            let cursor_distance = lines.distance_from_prompt(screen_width);
            menu.and_then(|menu| {
                if cursor_distance >= screen_height.saturating_sub(1) {
                    let rows = lines
                        .before_cursor
                        .lines()
                        .count()
                        .saturating_sub(extra_rows_after_prompt)
                        .saturating_sub(menu.min_rows() as usize);
                    Some(rows)
                } else {
                    None
                }
            })
        } else {
            None
        };

        // Right prompt layout — only visible when the prompt itself hasn't scrolled off
        let right_prompt =
            if lines.prompt_str_right.is_empty() || self.large_buffer && extra_rows > 0 {
                None
            } else {
                let prompt_length_right = line_width(&lines.prompt_str_right);
                let start_position = screen_width.saturating_sub(prompt_length_right as u16);
                let input_width = lines.estimate_right_prompt_line_width(screen_width);

                if input_width <= start_position {
                    let mut row = self.prompt_start_row.last_known_row();
                    if lines.right_prompt_on_last_line {
                        row += lines.prompt_lines_with_wrap(screen_width);
                    }
                    Some(RightPromptBounds {
                        row,
                        start_col: start_position,
                        end_col: start_position.saturating_add(prompt_length_right as u16),
                    })
                } else {
                    None
                }
            };

        // Menu start row
        let menu_start_row = menu.map(|menu| {
            let cursor_distance = lines.distance_from_prompt(screen_width);
            if cursor_distance >= screen_height.saturating_sub(1) {
                screen_height.saturating_sub(menu.min_rows())
            } else {
                self.prompt_start_row.last_known_row() + cursor_distance + 1
            }
        });

        // First buffer column
        let first_buffer_col = if self.large_buffer && extra_rows_after_prompt > 0 {
            0
        } else {
            let prompt_line = format!("{}{}", lines.prompt_str_left, lines.prompt_indicator);
            let last_prompt_line = prompt_line.lines().last().unwrap_or_default();
            let width = line_width(last_prompt_line);
            if width > u16::MAX as usize {
                u16::MAX
            } else {
                width as u16
            }
        };

        PromptLayout {
            extra_rows,
            extra_rows_after_prompt,
            large_buffer_offset,
            right_prompt,
            menu_start_row,
            first_buffer_col,
        }
    }

    /// Returns the state necessary before suspending the painter (to run a host command event).
    ///
    /// This state will be used to re-initialize the painter to re-use last prompt if possible.
    pub fn state_before_suspension(&self) -> PainterSuspendedState {
        let start_row = self.prompt_start_row.last_known_row();
        let final_row = start_row + self.last_required_lines;
        PainterSuspendedState {
            previous_prompt_rows_range: start_row..=final_row,
            bottom_row: self.screen_height().saturating_sub(1),
        }
    }

    /// The footprint of a prompt left painted in place by a suspension.
    pub(crate) fn footprint_in_place(&self) -> PromptFootprint {
        let start_row = self.prompt_start_row.last_known_row();
        PromptFootprint {
            start_row,
            cursor_rows: start_row..=self.last_prompt_row(start_row),
            screen: self.terminal_size,
        }
    }

    /// The footprint a prompt will have after [`Painter::move_cursor_to_end`].
    /// Call it before that move: its line feed scrolls the screen by one row
    /// when the prompt ends on the bottom row.
    pub(crate) fn footprint_after_end(&self) -> PromptFootprint {
        let start_row = self.prompt_start_row.last_known_row();
        let last_row = self.last_prompt_row(start_row);
        let bottom_row = self.screen_height().saturating_sub(1);
        let (start_row, cursor_row) = if last_row == bottom_row {
            (start_row.saturating_sub(1), bottom_row)
        } else {
            (start_row, last_row + 1)
        };
        PromptFootprint {
            start_row,
            cursor_rows: cursor_row..=cursor_row,
            screen: self.terminal_size,
        }
    }

    fn last_prompt_row(&self, start_row: u16) -> u16 {
        start_row
            .saturating_add(self.last_required_lines.max(1) - 1)
            .min(self.screen_height().saturating_sub(1))
    }

    /// Erase the footprint before the owner writes anything else. A terminal
    /// reply is not needed to rediscover coordinates this owner just painted.
    pub(crate) fn erase_footprint(&mut self, footprint: &PromptFootprint) -> Result<bool> {
        let Some(row) = footprint.erasable_in(terminal::size()?) else {
            // A resize still needs the geometry of the frame we did not erase.
            return Ok(false);
        };
        self.last_frame = None;
        self.stdout.queue(MoveTo(0, row))?;
        self.stdout.queue(Clear(ClearType::FromCursorDown))?;
        self.stdout.flush()?;
        self.prompt_start_row.mark_verified(row);
        self.last_required_lines = 1;
        self.after_cursor_lines = None;
        self.fresh_origin = true;
        Ok(true)
    }

    /// Sets the prompt origin position and screen size for a new line editor
    /// invocation
    ///
    /// Not to be used for resizes during a running line editor, use
    /// [`Painter::handle_resize()`] instead
    pub(crate) fn initialize_prompt_position(
        &mut self,
        suspended_state: Option<&PainterSuspendedState>,
    ) -> Result<()> {
        self.last_frame = None;
        // Update the terminal size
        self.terminal_size = {
            let size = terminal::size()?;
            // if reported size is 0, 0 -
            // use a default size to avoid divide by 0 panics
            if size == (0, 0) {
                (80, 24)
            } else {
                size
            }
        };
        let (position, suspended_state) = match cursor::position() {
            Ok(position) => (position, suspended_state),
            Err(error)
                if error.kind() == std::io::ErrorKind::TimedOut
                    && std::io::stdout().is_terminal() =>
            {
                // After the query's deadline, establish a position ourselves.
                // Scrolling a fresh line at the bottom preserves existing text
                // and gives us a known blank anchor without another CPR query.
                let row = self.screen_height().saturating_sub(1);
                self.stdout.queue(MoveTo(0, row))?;
                self.print_crlf()?;
                ((0, row), None)
            }
            Err(error) => return Err(error),
        };
        let prompt_selector = select_prompt_row(suspended_state, position);
        let new_row = match prompt_selector {
            PromptRowSelector::UseExistingPrompt { start_row } => start_row,
            PromptRowSelector::MakeNewPrompt { new_row } => {
                // If we are on the last line and would move beyond the last line, we need to make
                // room for the prompt.
                // Otherwise printing the prompt would scroll off the stored prompt
                // origin, causing issues after repaints.
                if new_row == self.screen_height() {
                    self.print_crlf()?;
                    new_row.saturating_sub(1)
                } else {
                    new_row
                }
            }
        };
        // Matches the cursor row we just measured; mark verified so
        // subsequent paints can skip the possibly-expensive
        // drift-detection call to cursor::position().
        self.prompt_start_row.mark_verified(new_row);
        Ok(())
    }

    /// Mark `prompt_start_row` as possibly out of sync — the next
    /// `repaint_buffer` will re-query the terminal. Call from any path
    /// that lets something other than reedline's rendering move the
    /// cursor (e.g. `$EDITOR`).
    pub(crate) fn invalidate_prompt_start_row(&mut self) {
        self.last_frame = None;
        self.prompt_start_row.invalidate();
    }

    /// Main painter for the prompt and buffer
    /// It queues all the actions required to print the prompt together with
    /// lines that make the buffer.
    /// Using the prompt lines object in this function it is estimated how the
    /// prompt should scroll up and how much space is required to print all the
    /// lines for the buffer
    ///
    /// Note. The `ScrollUp` operation in `crossterm` deletes lines from the top of
    /// the screen.
    pub(crate) fn repaint_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        prompt_mode: PromptEditMode,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        cursor_config: &Option<CursorConfig>,
    ) -> Result<()> {
        self.paint_buffer(
            prompt,
            lines,
            prompt_mode,
            menu,
            use_ansi_coloring,
            cursor_config,
            false,
        )
    }

    pub(crate) fn repaint_buffer_if_changed(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        prompt_mode: PromptEditMode,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        cursor_config: &Option<CursorConfig>,
    ) -> Result<()> {
        self.paint_buffer(
            prompt,
            lines,
            prompt_mode,
            menu,
            use_ansi_coloring,
            cursor_config,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        prompt_mode: PromptEditMode,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        cursor_config: &Option<CursorConfig>,
        only_if_changed: bool,
    ) -> Result<()> {
        let frame = menu.is_none().then(|| PaintedFrame {
            lines: lines.clone().into_owned(),
            mode: prompt_mode.clone(),
            colors: [
                prompt.get_prompt_color(),
                prompt.get_indicator_color(),
                prompt.get_prompt_right_color(),
            ],
            ansi: use_ansi_coloring,
            cursors: cursor_config.clone(),
            indicator_updates: prompt.supports_indicator_row_updates(),
        });
        if only_if_changed
            && frame.is_some()
            && frame == self.last_frame
            && matches!(self.prompt_start_row, PromptStartRow::Verified(_))
        {
            return Ok(());
        }
        if only_if_changed
            && prompt.supports_indicator_row_updates()
            && matches!(self.prompt_start_row, PromptStartRow::Verified(_))
            && !self.large_buffer
        {
            if let Some(ref frame) = frame {
                if self.repaint_indicator_rows(frame)? {
                    self.last_frame = Some(frame.clone());
                    return Ok(());
                }
            }
        }
        // Reconcile a stale anchor: something yielded the tty since the last paint
        // (a resize, an external completer, `$EDITOR`) and may have scrolled our
        // content.
        if let PromptStartRow::Stale(row) = self.prompt_start_row {
            // Cursor above the cached row => content scrolled up while the tty
            // was yielded. Re-anchor to the cursor (ground truth) rather than
            // homing to row 0, which would yank the prompt to the top. The `+1`
            // allows for output that left the cursor on the prompt row.
            // See nushell/reedline#1130.
            let anchor = match cursor::position() {
                Ok((_, cursor_row)) if cursor_row + 1 < row => cursor_row,
                _ => row,
            };
            self.prompt_start_row.mark_verified(anchor);
        }

        // Unreachable in normal flow (initialize_prompt_position runs first);
        // in release, home to row 0 rather than draw over the content there.
        let anchor_uninitialized = self.prompt_start_row == PromptStartRow::Unverified;
        debug_assert!(
            !anchor_uninitialized,
            "repaint_buffer reached before initialize_prompt_position"
        );

        // A failed or partial write must never leave a reusable frame.
        self.last_frame = None;
        self.fresh_origin = false;
        self.synchronized_paint(|painter| {
            // Reset any ANSI styling that may have been left by external commands
            // This ensures the prompt is not affected by previous output styling
            // Note: Attribute::Reset (SGR 0) resets all attributes including colors
            painter.stdout.queue(SetAttribute(Attribute::Reset))?;

            painter.stdout.queue(cursor::Hide)?;

            let screen_width = painter.screen_width();
            let screen_height = painter.screen_height();

            let bounded_lines = lines.with_bounded_footer(screen_width, screen_height);
            let lines = &bounded_lines;

            // We add one here as [`PromptLines::prompt_lines_with_wrap`] intentionally subtracts 1 from the real value.
            painter.prompt_height = lines.prompt_lines_with_wrap(screen_width) + 1;
            let lines_before_cursor = lines.required_lines(screen_width, true, None);

            // Distance parameters, computed after reconciling so they reflect the
            // re-anchored row.
            let remaining_lines = painter.remaining_lines();
            let required_lines = lines.required_lines(screen_width, false, menu);

            // Marking the painter state as larger buffer to avoid animations
            painter.large_buffer = required_lines >= screen_height;

            // Moving the start position of the cursor based on the size of the required lines
            if painter.large_buffer || anchor_uninitialized {
                for _ in 0..screen_height.saturating_sub(lines_before_cursor) {
                    painter.stdout.queue(Print(&coerce_crlf("\n")))?;
                }
                // The reset puts the prompt at row 0; cache is back in sync.
                painter.prompt_start_row.mark_verified(0);
            } else if required_lines >= remaining_lines {
                let extra = required_lines.saturating_sub(remaining_lines);
                painter.queue_universal_scroll(extra)?;
                let scrolled_row = painter
                    .prompt_start_row
                    .last_known_row()
                    .saturating_sub(extra);
                painter.prompt_start_row.mark_verified(scrolled_row);
            }

            // Moving the cursor to the start of the prompt
            // from this position everything will be printed
            let anchor_row = painter.prompt_start_row.last_known_row();
            painter.clear_from_anchor(anchor_row)?;

            let layout = painter.compute_layout(lines, menu);

            let margin_cursor_row = if painter.large_buffer {
                painter.print_large_buffer(prompt, lines, menu, use_ansi_coloring, &layout)?
            } else {
                painter.print_small_buffer(prompt, lines, menu, use_ansi_coloring, &layout)?
            };

            if !lines.footer.is_empty() {
                // The footer owns measured rows, never the editing cursor or buffer.
                if painter.large_buffer {
                    let row = screen_height.saturating_sub(lines.footer_rows(screen_width));
                    painter.stdout.queue(cursor::MoveTo(0, row))?;
                } else {
                    painter.stdout.queue(Print("\r\n"))?;
                }
                painter.stdout.queue(Print(&coerce_crlf(&lines.footer)))?;
            }

            painter.last_layout = Some(layout);

            // The last_required_lines is used to calculate safe range of the current prompt.
            painter.last_required_lines = required_lines;

            painter.after_cursor_lines = if !lines.after_cursor.is_empty() {
                Some(lines.after_cursor.to_string())
            } else {
                None
            };

            // It has to happen *here*, after every print: the position
            // `SavePosition` recorded is also the print head for the text after the
            // cursor, so disambiguating it earlier either writes a glyph onto an
            // unreserved row or overwrites the cell the next row's first grapheme
            // belongs in. Nothing is drawn at this point, so a bare move disturbs
            // neither.
            painter.queue_cursor_placement(margin_cursor_row)?;

            if let Some(shapes) = cursor_config {
                let shape = match &prompt_mode {
                    PromptEditMode::Emacs => shapes.emacs,
                    PromptEditMode::Vi(PromptViMode::Insert) => shapes.vi_insert,
                    PromptEditMode::Vi(PromptViMode::Normal | PromptViMode::Visual) => {
                        shapes.vi_normal
                    }
                    #[cfg(feature = "helix")]
                    PromptEditMode::Helix(PromptHelixMode::Insert) => shapes.hx_insert,
                    #[cfg(feature = "helix")]
                    PromptEditMode::Helix(PromptHelixMode::Normal) => shapes.hx_normal,
                    #[cfg(feature = "helix")]
                    PromptEditMode::Helix(PromptHelixMode::Select) => shapes.hx_select,
                    _ => None,
                };
                if let Some(shape) = shape {
                    painter.stdout.queue(shape)?;
                }
            }
            painter.stdout.queue(cursor::Show)?;

            painter.last_cursor_margin_row = margin_cursor_row;
            Ok(())
        })?;
        self.last_frame = frame;
        Ok(())
    }

    /// Keep every visible mutation in one host frame. Even a failed paint
    /// attempts to release synchronization; preserve the original write error.
    /// Cursor queries must happen before this boundary, never while the host
    /// is retaining the previous frame.
    fn synchronized_paint(&mut self, paint: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let painted = self
            .stdout
            .queue(BeginSynchronizedUpdate)
            .map(|_| ())
            .and_then(|()| paint(self));
        let finished = self
            .stdout
            .queue(EndSynchronizedUpdate)
            .and_then(Write::flush);
        painted.and(finished)
    }

    /// Patch only complete, unwrapped indicator rows above an unchanged editor.
    /// A wrap, menu, modal transition or geometry change takes the full path.
    fn repaint_indicator_rows(&mut self, frame: &PaintedFrame) -> Result<bool> {
        let Some(previous) = &self.last_frame else {
            return Ok(false);
        };
        if !frame.lines.prompt_str_left.is_empty() || !frame.lines.prompt_str_right.is_empty() {
            return Ok(false);
        }
        let mut comparison = frame.clone();
        comparison.lines.prompt_indicator = previous.lines.prompt_indicator.clone();
        if comparison != *previous {
            return Ok(false);
        }
        let Some((old, old_tail)) = previous.lines.prompt_indicator.rsplit_once('\n') else {
            return Ok(false);
        };
        let Some((new, new_tail)) = frame.lines.prompt_indicator.rsplit_once('\n') else {
            return Ok(false);
        };
        if old_tail != new_tail {
            return Ok(false);
        }
        let old_rows = old.split('\n').collect::<Vec<_>>();
        let new_rows = new.split('\n').collect::<Vec<_>>();
        if old_rows.len() != new_rows.len() || new_rows.len() >= usize::from(self.remaining_lines())
        {
            return Ok(false);
        }
        if old_rows
            .iter()
            .chain(&new_rows)
            .any(|row| !safe_indicator_row(row, self.screen_width()))
        {
            return Ok(false);
        }
        let changed = old_rows
            .iter()
            .zip(new_rows)
            .enumerate()
            .filter(|(_, (old, new))| **old != *new)
            .map(|(index, (_, row))| (index as u16, row.trim_end_matches('\r').to_owned()))
            .collect::<Vec<_>>();
        self.last_frame = None;
        self.synchronized_paint(|painter| {
            painter
                .stdout
                .queue(SetAttribute(Attribute::Reset))?
                .queue(cursor::Hide)?;
            for (offset, row) in changed {
                painter
                    .stdout
                    .queue(MoveTo(
                        0,
                        painter.prompt_start_row.last_known_row() + offset,
                    ))?
                    .queue(Clear(ClearType::CurrentLine))?;
                if frame.ansi {
                    painter.stdout.queue(Print(frame.colors[1].prefix()))?;
                }
                painter
                    .stdout
                    .queue(Print(row))?
                    .queue(SetAttribute(Attribute::Reset))?;
            }
            painter.queue_cursor_placement(painter.last_cursor_margin_row)?;
            painter.stdout.queue(cursor::Show)?;
            Ok(())
        })?;
        Ok(true)
    }

    /// Captures the current screen layout into a [`RenderSnapshot`] that records
    /// prompt geometry, buffer positions, right-prompt bounds, and menu state.
    /// This snapshot is later used by [`Self::screen_to_buffer_offset`] to map a
    /// terminal (column, row) click coordinate to a byte offset in the editing buffer.
    pub(crate) fn render_snapshot(
        &self,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        raw_before: &str,
        raw_after: &str,
        layout: &PromptLayout,
    ) -> RenderSnapshot {
        let large_buffer_extra_rows_after_prompt = if self.large_buffer {
            Some(layout.extra_rows_after_prompt)
        } else {
            None
        };
        let large_buffer_offset = layout.large_buffer_offset;

        RenderSnapshot {
            screen_width: self.screen_width(),
            screen_height: self.screen_height(),
            prompt_start_row: self.prompt_start_row.last_known_row(),
            prompt_height: self.prompt_height,
            large_buffer: self.large_buffer,
            prompt_str_left: lines.prompt_str_left.to_string(),
            prompt_indicator: lines.prompt_indicator.to_string(),
            before_cursor: raw_before.to_string(),
            after_cursor: raw_after.to_string(),
            first_buffer_col: layout.first_buffer_col,
            menu_active: menu.is_some(),
            menu_start_row: layout.menu_start_row,
            large_buffer_extra_rows_after_prompt,
            large_buffer_offset,
            right_prompt: layout.right_prompt,
        }
    }

    /// Maps a terminal screen coordinate (column, row) to a byte offset in the
    /// combined editing buffer (`before_cursor + after_cursor`).
    ///
    /// Returns `None` when the click lands outside the editable area: above the
    /// prompt, inside the right prompt, inside the menu, or past the end of
    /// visible buffer content.
    ///
    /// The algorithm walks grapheme-by-grapheme through the visible portion of
    /// the buffer, tracking the current (row, col) on screen. Wide characters
    /// and line wrapping are accounted for. When the tracked position matches
    /// the target coordinate, the corresponding byte offset is returned.
    pub(crate) fn screen_to_buffer_offset(
        &self,
        snapshot: &RenderSnapshot,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        // Clicks above the prompt are not in the buffer.
        if row < snapshot.prompt_start_row {
            return None;
        }

        // Clicks inside the menu area are not in the buffer.
        if snapshot.menu_active {
            if let Some(menu_start_row) = snapshot.menu_start_row {
                if row >= menu_start_row {
                    return None;
                }
            }
        }

        // Clicks inside the right prompt area are not in the buffer.
        if let Some(rp) = &snapshot.right_prompt {
            if row == rp.row && column >= rp.start_col && column < rp.end_col {
                return None;
            }
        }

        // Convert the absolute screen row to a row relative to the prompt start.
        let screen_width = snapshot.screen_width;
        let target_row = row.saturating_sub(snapshot.prompt_start_row);

        // Determine which relative row the buffer content begins on. When the
        // buffer hasn't scrolled, it starts on the last line of the prompt;
        // otherwise it starts at row 0 (the prompt itself has scrolled off).
        let buffer_start_row = if snapshot.large_buffer
            && snapshot.large_buffer_extra_rows_after_prompt.unwrap_or(0) > 0
        {
            0
        } else {
            snapshot.prompt_height.saturating_sub(1)
        };

        // Click landed in the prompt area before any buffer text.
        if target_row < buffer_start_row {
            return None;
        }

        // Compute the visible byte ranges of the before-cursor and after-cursor
        // buffer segments, accounting for lines scrolled off-screen in large
        // buffers and space reserved for menus.
        let (before_start, before_end) = if snapshot.large_buffer {
            skip_buffer_lines_range(
                &snapshot.before_cursor,
                snapshot.large_buffer_extra_rows_after_prompt.unwrap_or(0),
                snapshot.large_buffer_offset,
            )
        } else {
            (0, snapshot.before_cursor.len())
        };
        let before_visible = &snapshot.before_cursor[before_start..before_end];
        let full_before_visible = before_start == 0 && before_end == snapshot.before_cursor.len();

        let (after_start, after_end) = if snapshot.large_buffer {
            if snapshot.menu_active {
                let end = snapshot
                    .after_cursor
                    .find('\n')
                    .unwrap_or(snapshot.after_cursor.len());
                (0, end)
            } else {
                let cursor_distance = estimate_required_lines(
                    &format!(
                        "{}{}{}",
                        snapshot.prompt_str_left, snapshot.prompt_indicator, snapshot.before_cursor
                    ),
                    screen_width,
                )
                .saturating_sub(1) as u16;
                let remaining_lines = snapshot.screen_height.saturating_sub(cursor_distance);
                let offset = remaining_lines.saturating_sub(1) as usize;
                skip_buffer_lines_range(&snapshot.after_cursor, 0, Some(offset))
            }
        } else {
            (0, snapshot.after_cursor.len())
        };
        let after_visible = &snapshot.after_cursor[after_start..after_end];
        let full_after_visible = after_start == 0 && after_end == snapshot.after_cursor.len();
        let full_buffer_visible = full_before_visible && full_after_visible;

        // Walk through visible buffer content grapheme-by-grapheme, tracking
        // the screen position. When we hit the target (column, row) we return
        // the corresponding byte offset in the full buffer.
        let mut current_row = buffer_start_row;
        let mut current_col = if current_row == buffer_start_row {
            snapshot.first_buffer_col
        } else {
            0
        };

        let mut check_segment = |segment: &str, base_offset: usize| -> Option<usize> {
            for (index, grapheme) in segment.grapheme_indices(true) {
                if grapheme == "\n" {
                    current_row = current_row.saturating_add(1);
                    current_col = 0;
                    continue;
                }

                let width = grapheme.width().max(1) as u16;
                if current_col.saturating_add(width) > screen_width {
                    current_row = current_row.saturating_add(1);
                    current_col = 0;
                }

                if current_row == target_row
                    && column >= current_col
                    && column < current_col.saturating_add(width)
                {
                    return Some(base_offset + index);
                }

                current_col = current_col.saturating_add(width);
            }

            None
        };

        if let Some(offset) = check_segment(before_visible, before_start) {
            return Some(offset);
        }

        let after_base = snapshot.before_cursor.len().saturating_add(after_start);
        if let Some(offset) = check_segment(after_visible, after_base) {
            return Some(offset);
        }

        // Click is past all buffer content but still on the last buffer row;
        // treat it as a click at the very end of the buffer.
        if full_buffer_visible && target_row == current_row && column >= current_col {
            return Some(snapshot.before_cursor.len() + snapshot.after_cursor.len());
        }

        None
    }

    /// `printed_before` is what this paint put on screen ahead of the save
    /// below, which decides whether that save landed on the margin. It is only
    /// walked past the early return, so a paint with no right prompt pays
    /// nothing for it.
    fn print_right_prompt<'a>(
        &mut self,
        lines: &PromptLines,
        layout: &PromptLayout,
        printed_before: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let Some(rp) = &layout.right_prompt else {
            return Ok(());
        };
        let (start_col, row) = (rp.start_col, rp.row);

        let margin_row = self.margin_cursor_row(printed_before);

        self.stdout
            .queue(SavePosition)?
            .queue(cursor::MoveTo(start_col, row))?;

        // Emit right prompt marker (OSC 133;P;k=r)
        if let Some(markers) = &self.semantic_markers {
            self.stdout
                .queue(Print(markers.prompt_start(PromptKind::Right)))?;
        }

        self.stdout
            .queue(Print(&coerce_crlf(&lines.prompt_str_right)))?;

        self.queue_cursor_placement(margin_row)
    }

    /// Put the cursor back where the paint left it: absolutely on the margin,
    /// where the save is ambiguous, and by restoring it everywhere else.
    fn queue_cursor_placement(&mut self, margin_row: Option<u16>) -> Result<()> {
        match margin_row {
            Some(row) => self.stdout.queue(MoveTo(0, row))?,
            None => self.stdout.queue(RestorePosition)?,
        };
        Ok(())
    }

    /// Move to `row` and erase everything below it.
    ///
    /// Clearing while the cursor is on the home cell (0,0) makes tmux's
    /// `scroll-on-clear` (default on) snapshot the whole screen into scrollback
    /// on every repaint, so the prompt/menu piles up in tmux history (#1062).
    /// At row 0 we therefore erase from column 1 to dodge tmux's `cx == 0`
    /// guard, then step back to column 0; the one skipped cell is overwritten by
    /// whatever is printed next. Every other row takes the plain path.
    fn clear_from_anchor(&mut self, row: u16) -> Result<()> {
        if row == 0 {
            self.stdout
                .queue(cursor::MoveTo(1, row))?
                .queue(Clear(ClearType::FromCursorDown))?
                .queue(cursor::MoveTo(0, row))?;
        } else {
            self.stdout
                .queue(cursor::MoveTo(0, row))?
                .queue(Clear(ClearType::FromCursorDown))?;
        }
        Ok(())
    }

    fn print_menu(
        &mut self,
        menu: &dyn Menu,
        use_ansi_coloring: bool,
        layout: &PromptLayout,
        footer_rows: u16,
    ) -> Result<()> {
        let starting_row = layout.menu_start_row.unwrap_or(0);
        let remaining_lines = self
            .screen_height()
            .saturating_sub(starting_row)
            .saturating_sub(footer_rows);
        let menu_string = menu.menu_string(remaining_lines, use_ansi_coloring);
        self.clear_from_anchor(starting_row)?;
        self.stdout
            .queue(Print(menu_string.trim_end_matches('\n')))?;

        Ok(())
    }

    /// The absolute row the cursor must be moved to, when `printed` (what this
    /// paint emitted before the cursor, in order) ends at the right margin.
    ///
    /// `None` off the margin, where `RestorePosition` is unambiguous. Each print
    /// path answers for its own output rather than the caller reconstructing it:
    /// a large buffer prints line-skipped text, so the rows it occupies are not
    /// the rows the untrimmed buffer would.
    ///
    /// Also `None` past the bottom of the screen: text filling it exactly points
    /// the deferred wrap at a row the terminal has not scrolled into existence,
    /// and a move there gets clamped to the bottom row's first column, a whole
    /// row from the text. Restoring at least lands next to it.
    fn margin_cursor_row<'a>(&self, printed: impl IntoIterator<Item = &'a str>) -> Option<u16> {
        let rows = deferred_wrap_row(printed, self.screen_width())?;
        let row = self.prompt_start_row.last_known_row().saturating_add(rows);
        (row < self.screen_height()).then_some(row)
    }

    fn print_small_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        layout: &PromptLayout,
    ) -> Result<Option<u16>> {
        // Emit prompt start marker (OSC 133;A;k=i for primary prompt)
        if let Some(markers) = &self.semantic_markers {
            self.stdout
                .queue(Print(markers.prompt_start(PromptKind::Primary)))?;
        }

        // print our prompt with color
        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_prompt_color().prefix()))?;
        }

        self.stdout
            .queue(Print(&coerce_crlf(&lines.prompt_str_left)))?;

        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_indicator_color().prefix()))?;
        }

        self.stdout
            .queue(Print(&coerce_crlf(&lines.prompt_indicator)))?;

        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_prompt_right_color().prefix()))?;
        }

        self.print_right_prompt(
            lines,
            layout,
            [&*lines.prompt_str_left, &lines.prompt_indicator],
        )?;

        // Emit command input start marker (OSC 133;B) after prompt (including right prompt)
        if let Some(markers) = &self.semantic_markers {
            self.stdout.queue(Print(markers.command_input_start()))?;
        }

        if use_ansi_coloring {
            self.stdout
                .queue(SetAttribute(Attribute::Reset))?
                .queue(ResetColor)?;
        }

        self.stdout
            .queue(Print(&lines.before_cursor))?
            .queue(SavePosition)?
            .queue(Print(&lines.after_cursor))?;

        let cursor_row = self.margin_cursor_row([
            &*lines.prompt_str_left,
            &lines.prompt_indicator,
            &lines.before_cursor,
        ]);

        if let Some(menu) = menu {
            self.print_menu(
                menu,
                use_ansi_coloring,
                layout,
                lines.footer_rows(self.screen_width()),
            )?;
        } else {
            self.stdout.queue(Print(&lines.hint))?;
        }

        Ok(cursor_row)
    }

    fn print_large_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        layout: &PromptLayout,
    ) -> Result<Option<u16>> {
        let screen_width = self.screen_width();
        let screen_height = self
            .screen_height()
            .saturating_sub(lines.footer_rows(screen_width))
            .max(1);
        let cursor_distance = lines.distance_from_prompt(screen_width);
        let remaining_lines = screen_height.saturating_sub(cursor_distance);

        let extra_rows = layout.extra_rows;
        let extra_rows_after_prompt = layout.extra_rows_after_prompt;

        // Emit prompt start marker (OSC 133;A;k=i for primary prompt) only if prompt is visible
        if extra_rows == 0 {
            if let Some(markers) = &self.semantic_markers {
                self.stdout
                    .queue(Print(markers.prompt_start(PromptKind::Primary)))?;
            }
        }

        // print our prompt with color
        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_prompt_color().prefix()))?;
        }

        // In case the prompt is made out of multiple lines, the prompt is split by
        // lines and only the required ones are printed.
        //
        // Sliced rather than run through `skip_buffer_lines`, whose trailing-newline
        // trim would drop the newline that puts the indicator on the row below.
        let (prompt_start, prompt_end) =
            skip_buffer_lines_range(&lines.prompt_str_left, extra_rows, None);
        let prompt_skipped = &lines.prompt_str_left[prompt_start..prompt_end];
        self.stdout.queue(Print(&coerce_crlf(prompt_skipped)))?;

        if extra_rows == 0 {
            if use_ansi_coloring {
                self.stdout
                    .queue(Print(prompt.get_prompt_right_color().prefix()))?;
            }

            // Judged from the *skipped* prompt, which is what reached the screen.
            self.print_right_prompt(lines, layout, [prompt_skipped])?;
        }

        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_indicator_color().prefix()))?;
        }
        let indicator_skipped =
            skip_buffer_lines(&lines.prompt_indicator, extra_rows_after_prompt, None);
        self.stdout.queue(Print(&coerce_crlf(indicator_skipped)))?;

        // Emit command input start marker (OSC 133;B) after prompt indicator
        if let Some(markers) = &self.semantic_markers {
            self.stdout.queue(Print(markers.command_input_start()))?;
        }

        if use_ansi_coloring {
            self.stdout.queue(ResetColor)?;
        }

        // Selecting the lines before the cursor that will be printed
        let before_cursor_skipped = skip_buffer_lines(
            &lines.before_cursor,
            extra_rows_after_prompt,
            layout.large_buffer_offset,
        );
        self.stdout.queue(Print(before_cursor_skipped))?;
        self.stdout.queue(SavePosition)?;

        // Computed from the *skipped* text, which is what reached the screen.
        let cursor_row =
            self.margin_cursor_row([prompt_skipped, indicator_skipped, before_cursor_skipped]);

        if let Some(menu) = menu {
            // TODO: Also solve the difficult problem of displaying (parts of)
            // the content after the cursor with the completion menu
            // This only shows the rest of the line the cursor is on
            if let Some(newline) = lines.after_cursor.find('\n') {
                self.stdout.queue(Print(&lines.after_cursor[0..newline]))?;
            } else {
                self.stdout.queue(Print(&lines.after_cursor))?;
            }
            self.print_menu(
                menu,
                use_ansi_coloring,
                layout,
                lines.footer_rows(self.screen_width()),
            )?;
        } else {
            // Selecting lines for the hint
            // The -1 subtraction is done because the remaining lines consider the line where the
            // cursor is located as a remaining line. That has to be removed to get the correct offset
            // for the after-cursor and hint lines
            let offset = remaining_lines.saturating_sub(1) as usize;
            // Selecting lines after the cursor
            let after_cursor_skipped = skip_buffer_lines(&lines.after_cursor, 0, Some(offset));
            self.stdout.queue(Print(after_cursor_skipped))?;
            // Hint lines
            let hint_skipped = skip_buffer_lines(&lines.hint, 0, Some(offset));
            self.stdout.queue(Print(hint_skipped))?;
        }

        Ok(cursor_row)
    }

    /// Updates prompt origin and offset to handle a screen resize event
    pub(crate) fn handle_resize(&mut self, width: u16, height: u16) {
        let old_height = self.terminal_size.1;
        // A resize reports the cursor in the frame already on screen, not in
        // the next frame, whose indicator may have gained queued preview rows.
        #[cfg(not(test))]
        let cursor_offset = self.last_frame.as_ref().map_or(0, |frame| {
            frame
                .lines
                .required_lines(width, true, None)
                .saturating_sub(1)
        });
        self.terminal_size = (width, height);

        self.invalidate_prompt_start_row();

        // Without a cursor report, move the frame with the screen (story 808).
        // The TUIC grid scrolls every row up by the lost rows on shrink, and
        // pulls them back from history on grow. A grow with less history than
        // the added rows (a screen that never scrolled) moves the frame less
        // than this estimate. The frame must stay inside the new screen: an
        // origin below it makes the next paint scroll blank rows under the
        // unerased old frame.
        if let PromptStartRow::Stale(row) = self.prompt_start_row {
            let bottom_frame_row = height.saturating_sub(self.last_required_lines.max(1));
            let moved = (row + height).saturating_sub(old_height);
            self.prompt_start_row = PromptStartRow::Stale(moved.min(bottom_frame_row));
        }

        // `cursor::position()` is blocking and can time out, but a
        // resize happens infrequently enough that we accept the cost.
        // The row stored below is the *cursor* row, not the prompt's
        // screen origin; recover the origin with the previously painted frame.
        //
        // Known bug: on iterm2 and kitty, clearing the screen via CMD-K
        // doesn't reset the cursor position — possibly a `position()`
        // bug.
        #[cfg(not(test))]
        {
            if let Ok(position) = cursor::position() {
                self.anchor_resized_cursor(position.1, cursor_offset);
            }
        }
    }

    /// Record the cursor row a resize reported. In a painted frame the cursor
    /// is inside the frame, and the next paint walks back to its origin. On a
    /// fresh origin (story 814) the cursor already is the origin, and walking
    /// back would overwrite the rows above it.
    #[cfg_attr(test, allow(dead_code))]
    fn anchor_resized_cursor(&mut self, row: u16, cursor_offset: u16) {
        let origin = if self.fresh_origin {
            row
        } else {
            row.saturating_sub(cursor_offset)
        };
        self.prompt_start_row = PromptStartRow::Stale(origin);
    }

    /// Commit an entire submission receipt, without the editing viewport limit.
    /// The normal exit transition adds its final newline.
    pub(crate) fn print_submission(&mut self, receipt: &str) -> Result<()> {
        let start = self.prompt_start_row.last_known_row();
        self.invalidate_prompt_start_row();
        self.last_layout = None;
        self.after_cursor_lines = None;
        self.clear_from_anchor(start)?;
        self.stdout.queue(SetAttribute(Attribute::Reset))?;
        if let Some(markers) = &self.semantic_markers {
            self.stdout
                .queue(Print(markers.prompt_start(PromptKind::Primary)))?
                .queue(Print(markers.command_input_start()))?;
        }
        self.stdout.queue(Print(&coerce_crlf(receipt)))?;
        // Materialize a pending right-margin wrap before exit clears from the
        // cursor; otherwise that clear would erase the receipt's final glyph.
        let (offset, column) = printed_cursor([receipt], self.screen_width());
        let margin = self.screen_width() > 0 && column >= usize::from(self.screen_width());
        if margin {
            self.stdout
                .queue(Print(" "))?
                .queue(cursor::MoveToColumn(0))?;
        }
        self.stdout.flush()?;

        // This owner painted from a known anchor. Each emitted line feed or
        // wrap advances one row, scrolling at the bottom; no CPR is needed.
        let offset = offset.saturating_add(u16::from(margin));
        let row = start
            .saturating_add(offset)
            .min(self.screen_height().saturating_sub(1));
        let rows = offset.saturating_add(1).min(self.screen_height().max(1));
        let start = row.saturating_sub(rows - 1);
        self.prompt_start_row = PromptStartRow::Verified(start);
        self.last_required_lines = row - start + 1;
        self.last_cursor_margin_row = None;
        Ok(())
    }

    /// Writes `line` to the terminal followed by `\r\n` and
    /// invalidates the cached prompt anchor since the line scrolls the
    /// terminal independently of the painter.
    pub(crate) fn paint_line(&mut self, line: &str) -> Result<()> {
        // Invalidate up front: a partial write below can still leave
        // bytes in the kernel/tty buffer and displace the cursor.
        self.invalidate_prompt_start_row();
        self.stdout.queue(Print(line))?.queue(Print("\r\n"))?;
        self.stdout.flush()
    }

    /// Goes to the beginning of the next line
    ///
    /// Also works in raw mode
    pub(crate) fn print_crlf(&mut self) -> Result<()> {
        self.last_frame = None;
        self.stdout.queue(Print("\r\n"))?;

        self.stdout.flush()
    }

    /// Clear the screen by printing enough whitespace to start the prompt or
    /// other output back at the first line of the terminal.
    pub(crate) fn clear_screen(&mut self) -> Result<()> {
        self.stdout
            .queue(Clear(ClearType::All))?
            .queue(MoveTo(0, 0))?
            .flush()?;
        self.initialize_prompt_position(None)
    }

    pub(crate) fn clear_scrollback(&mut self) -> Result<()> {
        self.stdout
            .queue(Clear(ClearType::All))?
            .queue(Clear(ClearType::Purge))?
            .queue(MoveTo(0, 0))?
            .flush()?;
        self.initialize_prompt_position(None)
    }

    /// Park the cursor below the entry on the way out of `read_line`.
    ///
    /// Nothing repaints after this, so whatever sits below the cursor is what
    /// the host prints over. A menu or a hint is not user input, so the erase is
    /// unconditional and only the after-cursor text goes back. Text before the
    /// cursor survives, leaving a rejected command on screen as the record of
    /// what was aborted (#1143).
    pub(crate) fn move_cursor_to_end(&mut self) -> Result<()> {
        self.last_frame = None;
        self.stdout.queue(Clear(ClearType::FromCursorDown))?;
        if let Some(after_cursor) = &self.after_cursor_lines {
            self.stdout.queue(Print(after_cursor))?;
        }
        self.print_crlf()
    }

    /// Commit a host-accepted buffer without yielding terminal ownership. The
    /// final CRLF determines the next anchor, including bottom-row scrolling.
    pub(crate) fn finish_submission(&mut self) -> Result<()> {
        let next_row = *self.footprint_after_end().cursor_rows.start();
        self.move_cursor_to_end()?;
        self.prompt_start_row.mark_verified(next_row);
        self.last_required_lines = 1;
        self.after_cursor_lines = None;
        self.fresh_origin = true;
        Ok(())
    }

    /// Prints an external message
    ///
    /// This function doesn't flush the buffer. So buffer should be flushed
    /// afterwards perhaps by repainting the prompt via `repaint_buffer()`.
    #[cfg(feature = "external_printer")]
    pub(crate) fn print_external_message(
        &mut self,
        messages: Vec<String>,
        _line_buffer: &LineBuffer,
        _prompt: &dyn Prompt,
    ) -> Result<()> {
        let starting_row = self.prompt_start_row.last_known_row();
        // The painter already tracks the absolute row at which it placed the
        // prompt. Reconstructing that row from buffer bytes cannot account for
        // combining or wide graphemes, and divides by a transient zero width.
        // Erase the whole owned prompt footprint before external text can
        // wrap across its rows. Erasing only the first message row leaves old
        // prompt suffixes behind when a wrapped message is shorter on a later
        // row; repaint may scroll that contaminated row above its new anchor.
        // DEFERRED (2026-11-11) — External messages still erase the composer before
        // a cursor query and repaint; synchronizing that path requires removing
        // the intervening query, beyond atomic composer-only redraws (#1049-25be).
        self.clear_from_anchor(starting_row)?;
        let max_row = self.screen_height().saturating_sub(1);
        // Invalidate up front: a `?` early-return below can leave
        // bytes in the buffer with the cache still claiming `Verified`.
        self.invalidate_prompt_start_row();
        let mut row = starting_row;
        for line in messages {
            // Erase-to-end also clears column zero, which clear_from_anchor
            // deliberately skips on row zero to avoid tmux scroll-on-clear.
            self.stdout
                .queue(Print("\r"))?
                .queue(Clear(ClearType::UntilNewLine))?;
            // Note: we don't use `print_line` here because we don't want to
            // flush right now. The subsequent repaint of the prompt will cause
            // immediate flush anyways. And if we flush here, every external
            // print causes visible flicker.
            self.stdout.queue(Print(line))?.queue(Print("\r\n"))?;
            row = row.saturating_add(1).min(max_row);
        }
        // The lines above are only *queued*, so the terminal's cursor has not
        // moved yet: a row counted forward from `starting_row` names a position
        // the terminal has not reached. Recorded as `Stale`, the next paint
        // re-verifies it against the real, still-earlier cursor, reads that as
        // the prompt having scrolled off the top, and re-anchors by printing a
        // whole screen of newlines -- wiping the display (#1005).
        //
        // Counting was also only as good as its assumption that a message
        // occupies exactly one row, which fails as soon as one wraps or carries
        // its own control sequences. Flush and ask instead: one round-trip per
        // batch of messages, not per message, so the flicker the comment above
        // guards against is unaffected.
        self.stdout.flush()?;
        self.prompt_start_row = match cursor::position() {
            // Measured, so later paints can skip the drift check.
            Ok((_, actual)) => PromptStartRow::Verified(actual),
            // No answer, so all that is left is the count this function stopped
            // trusting. `Stale` at least keeps the next paint checking it;
            // `Verified` would skip the check and paint against a row the
            // terminal may never have reached.
            Err(_) => PromptStartRow::Stale(row),
        };
        Ok(())
    }

    /// Queue scroll of `num` lines to `self.stdout`.
    ///
    /// On some platforms and terminals (e.g. windows terminal, alacritty on windows and linux)
    /// using special escape sequence '\[e<num>S' (provided by [`ScrollUp`]) does not put lines
    /// that go offscreen in scrollback history. This method prints newlines near the edge of screen
    /// (which always works) instead. See [here](https://github.com/nushell/nushell/issues/9166)
    /// for more info on subject.
    ///
    /// ## Note
    /// This method does not return cursor to the original position and leaves it at the first
    /// column of last line. **Be sure to use [`MoveTo`] afterwards if this is not the desired
    /// location**
    fn queue_universal_scroll(&mut self, num: u16) -> Result<()> {
        // If cursor is not near end of screen printing new will not scroll terminal.
        // Move it to the last line to ensure that every newline results in scroll
        self.stdout.queue(MoveTo(0, self.screen_height() - 1))?;
        for _ in 0..num {
            self.stdout.queue(Print(&coerce_crlf("\n")))?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn force_prompt_anchored_for_test(&mut self, row: u16) {
        self.prompt_start_row = PromptStartRow::Verified(row);
    }

    /// Whether the cached anchor is still trusted, so a test can pin which events cost
    /// a re-verify and which keep #1090's query-free path.
    #[cfg(test)]
    pub(crate) fn prompt_anchor_is_verified_for_test(&self) -> bool {
        matches!(self.prompt_start_row, PromptStartRow::Verified(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu::MenuEvent;
    use crate::{Color, Completer, Editor, PromptHistorySearch, Suggestion};
    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use std::borrow::Cow;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MarkerCall {
        PromptPrimary,
        PromptRight,
        CommandInput,
    }

    struct RecordingMarkers {
        calls: Arc<Mutex<Vec<MarkerCall>>>,
    }

    impl SemanticPromptMarkers for RecordingMarkers {
        fn prompt_start(&self, kind: PromptKind) -> Cow<'_, str> {
            let mut calls = self.calls.lock().expect("marker lock poisoned");
            match kind {
                PromptKind::Primary => calls.push(MarkerCall::PromptPrimary),
                PromptKind::Right => calls.push(MarkerCall::PromptRight),
                PromptKind::Secondary => {}
            }
            Cow::Borrowed("")
        }

        fn command_input_start(&self) -> Cow<'_, str> {
            let mut calls = self.calls.lock().expect("marker lock poisoned");
            calls.push(MarkerCall::CommandInput);
            Cow::Borrowed("")
        }
    }

    struct TestPrompt;

    impl Prompt for TestPrompt {
        fn supports_indicator_row_updates(&self) -> bool {
            true
        }

        fn render_prompt_left(&self) -> Cow<'_, str> {
            "> ".into()
        }

        fn render_prompt_right(&self) -> Cow<'_, str> {
            "RP".into()
        }

        fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
            "".into()
        }

        fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
            "".into()
        }

        fn render_prompt_history_search_indicator(
            &self,
            _history_search: PromptHistorySearch,
        ) -> Cow<'_, str> {
            "".into()
        }
    }

    #[test]
    fn test_skip_lines() {
        let string = "sentence1\nsentence2\nsentence3\n";

        assert_eq!(skip_buffer_lines(string, 1, None), "sentence2\nsentence3");
        assert_eq!(skip_buffer_lines(string, 2, None), "sentence3");
        assert_eq!(skip_buffer_lines(string, 3, None), "");
        assert_eq!(skip_buffer_lines(string, 4, None), "");
    }

    #[test]
    fn test_skip_lines_no_newline() {
        let string = "sentence1";

        assert_eq!(skip_buffer_lines(string, 0, None), "sentence1");
        assert_eq!(skip_buffer_lines(string, 1, None), "");
    }

    #[test]
    fn test_skip_lines_with_limit() {
        let string = "sentence1\nsentence2\nsentence3\nsentence4\nsentence5";

        assert_eq!(
            skip_buffer_lines(string, 1, Some(1)),
            "sentence2\nsentence3",
        );

        assert_eq!(
            skip_buffer_lines(string, 1, Some(2)),
            "sentence2\nsentence3\nsentence4",
        );

        assert_eq!(
            skip_buffer_lines(string, 2, Some(1)),
            "sentence3\nsentence4",
        );

        assert_eq!(
            skip_buffer_lines(string, 1, Some(10)),
            "sentence2\nsentence3\nsentence4\nsentence5",
        );

        assert_eq!(
            skip_buffer_lines(string, 0, Some(1)),
            "sentence1\nsentence2",
        );

        assert_eq!(skip_buffer_lines(string, 0, Some(0)), "sentence1",);
        assert_eq!(skip_buffer_lines(string, 1, Some(0)), "sentence2",);
    }

    #[test]
    fn test_select_new_prompt_with_no_state_no_output() {
        assert_eq!(
            select_prompt_row(None, (0, 12)),
            PromptRowSelector::MakeNewPrompt { new_row: 12 }
        );
    }

    #[test]
    fn test_select_new_prompt_with_no_state_but_output() {
        assert_eq!(
            select_prompt_row(None, (3, 12)),
            PromptRowSelector::MakeNewPrompt { new_row: 13 }
        );
    }

    #[test]
    fn test_select_existing_prompt() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 11..=13,
            bottom_row: 23,
        };
        assert_eq!(
            select_prompt_row(Some(&state), (0, 12)),
            PromptRowSelector::UseExistingPrompt { start_row: 11 }
        );
        assert_eq!(
            select_prompt_row(Some(&state), (3, 12)),
            PromptRowSelector::UseExistingPrompt { start_row: 11 }
        );
    }

    // Regression test for nushell/reedline#1130.
    //
    // A multi-line prompt flush against the bottom of the screen is suspended
    // for an fzf-style keybinding. The program scrolls the terminal and returns
    // with the cursor pinned on the bottom row, still inside the stored range.
    // Re-using the old anchor would redraw the prompt over the scrolled-up
    // output, so the ambiguous bottom case must make a fresh prompt instead.
    #[test]
    fn test_select_prompt_row_does_not_reuse_when_flush_at_bottom() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 5..=7,
            bottom_row: 7,
        };
        assert_eq!(
            select_prompt_row(Some(&state), (0, 7)),
            PromptRowSelector::MakeNewPrompt { new_row: 7 }
        );
    }

    // The bottom row is captured against the screen the prompt was suspended
    // on, since whatever runs in between may resize the terminal.
    #[rstest]
    #[case::well_above_bottom(2, 3, (2, 3), true)]
    // A two-row prompt with an empty row below it: the cursor came back on its
    // last row, so nothing scrolled.
    #[case::one_row_above_bottom(5, 2, (2, 6), true)]
    // A prompt at the very bottom pushes `final_row` past the last visible row.
    #[case::cursor_pinned_on_bottom(5, 3, (0, 7), false)]
    // The empty row below a prompt is in the stored range, but a cursor there
    // may be a scroll that pinned it to the bottom.
    #[case::cursor_on_empty_bottom_row(5, 2, (0, 7), false)]
    fn test_resume_reuses_prompt_unless_cursor_is_on_bottom_row(
        #[case] start_row: u16,
        #[case] required_lines: u16,
        #[case] cursor: (u16, u16),
        #[case] reused: bool,
    ) {
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(80, 8); // rows 0..=7
        painter.prompt_start_row.mark_verified(start_row);
        painter.last_required_lines = required_lines;
        let state = painter.state_before_suspension();

        let selected = select_prompt_row(Some(&state), cursor);
        assert_eq!(
            selected == (PromptRowSelector::UseExistingPrompt { start_row }),
            reused,
            "{selected:?}"
        );
    }

    fn base_snapshot() -> RenderSnapshot {
        RenderSnapshot {
            screen_width: 20,
            screen_height: 10,
            prompt_start_row: 0,
            prompt_height: 1,
            large_buffer: false,
            prompt_str_left: "> ".to_string(),
            prompt_indicator: "".to_string(),
            before_cursor: "".to_string(),
            after_cursor: "".to_string(),
            first_buffer_col: 2,
            menu_active: false,
            menu_start_row: None,
            large_buffer_extra_rows_after_prompt: None,
            large_buffer_offset: None,
            right_prompt: None,
        }
    }

    #[test]
    fn test_screen_to_buffer_simple() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "hello world".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 2, 0), Some(0));
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 3, 0), Some(1));
    }

    #[test]
    fn test_clicks_past_eol_clamps() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "hi".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 10, 0), Some(2));
    }

    #[test]
    fn test_wrapped_line_mapping() {
        let mut snapshot = base_snapshot();
        snapshot.screen_width = 5;
        snapshot.before_cursor = "abcdef".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 1, 1), Some(4));
    }

    #[test]
    fn test_multiline_mapping() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "ab\ncd".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 1, 1), Some(4));
    }

    #[test]
    fn test_large_buffer_skips_lines() {
        let mut snapshot = base_snapshot();
        snapshot.large_buffer = true;
        snapshot.first_buffer_col = 0;
        snapshot.before_cursor = "line1\nline2\nline3".to_string();
        snapshot.large_buffer_extra_rows_after_prompt = Some(1);

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 0, 0), Some(6));
    }

    #[test]
    fn test_click_in_right_prompt_ignored() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "hello".to_string();
        snapshot.right_prompt = Some(RightPromptBounds {
            row: 0,
            start_col: 10,
            end_col: 12,
        });

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 10, 0), None);
    }

    #[test]
    fn test_click_in_menu_ignored() {
        let mut snapshot = base_snapshot();
        snapshot.menu_active = true;
        snapshot.menu_start_row = Some(2);

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 0, 2), None);
    }

    fn make_painter(width: u16, height: u16, large_buffer: bool) -> Painter {
        let mut p = Painter::new(W::sink());
        p.terminal_size = (width, height);
        p.prompt_start_row.mark_verified(0);
        p.prompt_height = 1;
        p.large_buffer = large_buffer;
        p
    }

    fn make_lines<'a>(
        left: &'a str,
        indicator: &'a str,
        right: &'a str,
        before: &'a str,
        after: &'a str,
    ) -> PromptLines<'a> {
        PromptLines {
            prompt_str_left: Cow::Borrowed(left),
            prompt_str_right: Cow::Borrowed(right),
            prompt_indicator: Cow::Borrowed(indicator),
            before_cursor: Cow::Borrowed(before),
            after_cursor: Cow::Borrowed(after),
            hint: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            bottom_padding: 0,
            right_prompt_on_last_line: false,
        }
    }

    /// Paint once into a capture buffer, returning the bytes emitted, the rows
    /// the paint reserved, and whether it took the large-buffer path.
    ///
    /// `anchor_row` is marked verified so the painter takes the no-drift path
    /// and never queries the real terminal. `large_buffer` comes back so a case
    /// can assert it exercised the path it meant to, since it turns on at
    /// `required_lines >= screen_height` rather than at anything stated here.
    fn capture_repaint(lines: &PromptLines, anchor_row: u16) -> (String, u16, bool) {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        p.prompt_start_row.mark_verified(anchor_row);
        p.prompt_height = 1;
        p.repaint_buffer(
            &TestPrompt,
            lines,
            PromptEditMode::Default,
            None,
            false,
            &None,
        )
        .expect("repaint_buffer failed");
        (
            String::from_utf8_lossy(p.stdout.captured()).into_owned(),
            p.last_required_lines,
            p.large_buffer,
        )
    }

    /// What a terminal ends up in after a byte stream.
    #[derive(Debug)]
    struct Replayed {
        /// Row, column, and whether a wrap is deferred. Compared as a unit,
        /// since a cursor that agrees on two of the three is still ambiguous.
        cursor: (u16, u16, bool),
        /// The highest row a glyph reached, to check against the rows reserved.
        max_written: u16,
        /// Rows right-trimmed and concatenated with no separator, so a case can
        /// state the text it expects without also stating where it wrapped.
        screen: String,
    }

    /// Replay `bytes` into a character grid.
    ///
    /// `save_carries_pending` picks which way DECSC/DECRC treat a deferred wrap,
    /// so the same stream can be read as either kind of terminal would.
    fn replay(bytes: &str, width: u16, save_carries_pending: bool) -> Replayed {
        fn put(r: u16, c: u16, ch: char, width: u16, g: &mut Vec<Vec<char>>) {
            while g.len() <= r as usize {
                g.push(vec![' '; width as usize]);
            }
            g[r as usize][c as usize] = ch;
        }

        let (mut row, mut col, mut pending) = (0u16, 0u16, false);
        let (mut srow, mut scol, mut spend) = (0u16, 0u16, false);
        let mut max_written = 0u16;
        let mut grid: Vec<Vec<char>> = vec![];
        let b: Vec<char> = bytes.chars().collect();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                '\x1b' if i + 1 < b.len() && b[i + 1] == '7' => {
                    (srow, scol, spend) = (row, col, pending && save_carries_pending);
                    i += 2;
                }
                '\x1b' if i + 1 < b.len() && b[i + 1] == '8' => {
                    (row, col, pending) = (srow, scol, spend);
                    i += 2;
                }
                '\x1b' if i + 1 < b.len() && b[i + 1] == '[' => {
                    let mut j = i + 2;
                    while j < b.len() && !('\x40'..='\x7e').contains(&b[j]) {
                        j += 1;
                    }
                    let params: String = b[i + 2..j.min(b.len())].iter().collect();
                    if j < b.len() && b[j] == 'H' {
                        let mut it = params.split(';');
                        row = it
                            .next()
                            .unwrap_or("1")
                            .parse::<u16>()
                            .unwrap_or(1)
                            .saturating_sub(1);
                        col = it
                            .next()
                            .unwrap_or("1")
                            .parse::<u16>()
                            .unwrap_or(1)
                            .saturating_sub(1);
                        pending = false;
                    } else if j < b.len() && b[j] == 'G' {
                        col = params.parse::<u16>().unwrap_or(1).saturating_sub(1);
                        pending = false;
                    } else if j < b.len() && b[j] == 'J' && matches!(params.as_str(), "" | "0") {
                        // Erase-below (`ED(0)`): rest of this row, then every row
                        // under it. Cells only, so cursor and `max_written` stay
                        // put; `screen` is the one field an erase can move.
                        if let Some(line) = grid.get_mut(row as usize) {
                            for cell in line.iter_mut().skip(col as usize) {
                                *cell = ' ';
                            }
                        }
                        grid.truncate(row as usize + 1);
                    }
                    i = j + 1;
                }
                '\n' => {
                    row += 1;
                    col = 0;
                    pending = false;
                    i += 1;
                }
                '\r' => {
                    col = 0;
                    pending = false;
                    i += 1;
                }
                ch => {
                    if pending {
                        row += 1;
                        col = 0;
                        pending = false;
                    }
                    put(row, col, ch, width, &mut grid);
                    max_written = max_written.max(row);
                    if col + 1 >= width {
                        pending = true;
                    } else {
                        col += 1;
                    }
                    i += 1;
                }
            }
        }
        let screen = grid
            .iter()
            .map(|r| r.iter().collect::<String>().trim_end().to_string())
            .collect();
        Replayed {
            cursor: (row, col, pending),
            max_written,
            screen,
        }
    }

    /// The three assertions below must hold *together*: two earlier fixes for
    /// this bug each satisfied some and broke another, so any one of them alone
    /// passes a broken painter.
    ///
    /// `"> "` is 2 columns of a 20-column terminal, so `n == 18` and `n == 38`
    /// land the cursor exactly on a margin.
    #[rstest]
    #[case(17, "")]
    #[case(18, "")]
    #[case(19, "")]
    #[case(37, "")]
    #[case(38, "")]
    #[case(17, "XYZ")]
    #[case(18, "XYZ")]
    #[case(19, "XYZ")]
    #[case(38, "XYZ")]
    fn a_paint_pins_the_cursor_without_disturbing_the_screen(
        #[case] n: usize,
        #[case] after: &str,
    ) {
        let before = "a".repeat(n);
        let lines = make_lines("> ", "", "", &before, after);
        let (out, reserved, _) = capture_repaint(&lines, 0);

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));

        assert_eq!(
            first.cursor, second.cursor,
            "n={n} after={after:?}: cursor depends on how DECSC treats the \
             pending-wrap flag; emitted {out:?}"
        );
        let written = first.max_written.max(second.max_written);
        assert!(
            written < reserved,
            "n={n} after={after:?}: wrote to row {written} with only {reserved} \
             row(s) reserved; the next erase-below would leave it on screen"
        );
        let expected = format!("> {before}{after}");
        assert_eq!(
            first.screen, expected,
            "n={n} after={after:?}: screen was corrupted"
        );
        assert_eq!(
            second.screen, expected,
            "n={n} after={after:?}: screen was corrupted"
        );
    }

    /// The large-buffer path prints line-skipped text, so the margin has to be
    /// judged from what was emitted rather than from the whole buffer.
    ///
    /// The bulk sits *after* the cursor deliberately: on this 20x10 terminal the
    /// ~200 columns that turn `large_buffer` on would, placed before the cursor,
    /// also fill the screen and put the margin out of reach (see
    /// [`a_paint_that_fills_the_screen_does_not_move_off_it`]). `n == 37` is the
    /// off-margin control.
    #[rstest]
    #[case(38)]
    #[case(58)]
    #[case(78)]
    #[case(37)]
    fn a_large_buffer_paint_pins_the_cursor_too(#[case] n: usize) {
        let before = "a".repeat(n);
        let after = "y".repeat(220);
        let lines = make_lines("> ", "", "", &before, &after);
        let (out, _reserved, large) = capture_repaint(&lines, 0);
        assert!(large, "n={n}: meant to exercise the large-buffer path");

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));
        assert_eq!(
            first.cursor, second.cursor,
            "n={n}: cursor depends on how DECSC treats the pending-wrap flag; \
             emitted {out:?}"
        );
    }

    /// Regression: `skip_buffer_lines` trimmed the prompt's trailing newline, so
    /// a two-line prompt collapsed onto one row and the input painted over it.
    ///
    /// Content after the cursor stands in for the tall completion menu that
    /// reaches this in practice: both turn `large_buffer` on without adding rows
    /// before the cursor, so `extra_rows` stays 0 and the whole prompt is still
    /// meant to be drawn.
    #[test]
    fn a_large_buffer_keeps_the_prompts_trailing_newline() {
        let after = "y".repeat(200);
        let lines = make_lines("ab\n", "> ", "", "Z", &after);
        let (out, _reserved, large) = capture_repaint(&lines, 0);
        assert!(large, "meant to exercise the large-buffer path");

        assert!(
            out.contains("ab\r\n> Z"),
            "indicator and input landed on the prompt's row; emitted {out:?}"
        );
    }

    /// The right prompt saves and restores around its own `MoveTo`, and that
    /// save is a second place a deferred wrap can be recorded ambiguously.
    ///
    /// Reaching it needs a *multi-line* left prompt. Placement is judged by
    /// `estimate_right_prompt_line_width`, which for a one-row prompt adds the
    /// indicator and input width and so overflows the margin case out of
    /// existence; past one row it counts only the first line. A short first line
    /// therefore leaves room for the right prompt while the last line still
    /// fills the width, which is exactly when the save happens on the margin.
    #[test]
    fn a_right_prompt_paint_pins_the_cursor_too() {
        // 20 columns: a 2-column first line, a second that fills the width.
        let left = format!("ab\n{}", "x".repeat(20));
        let lines = make_lines(&left, "", "R", "Z", "");
        let (out, reserved, large) = capture_repaint(&lines, 0);
        assert!(!large, "meant to exercise the small-buffer path");

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));

        assert_eq!(
            first.cursor, second.cursor,
            "cursor depends on how DECSC treats the pending-wrap flag across the \
             right prompt's save/restore; emitted {out:?}"
        );
        let written = first.max_written.max(second.max_written);
        assert!(
            written < reserved,
            "wrote to row {written} with only {reserved} row(s) reserved"
        );
        // Row 0 is the prompt's first line with `R` in the last cell, row 1 the
        // filled line, row 2 the input. `replay` concatenates right-trimmed rows.
        let expected = format!("ab{}R{}Z", " ".repeat(17), "x".repeat(20));
        assert_eq!(first.screen, expected, "screen was corrupted");
        assert_eq!(second.screen, expected, "screen was corrupted");
    }

    /// The same save, on the large-buffer path, which prints a *skipped* prompt
    /// and so has to judge the margin from that rather than from `lines`.
    ///
    /// The two flags look mutually exclusive and are not: `large_buffer` is
    /// `required_lines >= screen_height` over the whole content, while
    /// `extra_rows` counts only what precedes the cursor. Content after the
    /// cursor therefore turns the large-buffer path on while leaving the prompt
    /// unscrolled, which is the one combination that still paints a right
    /// prompt (`extra_rows > 0` suppresses it).
    #[test]
    fn a_large_buffer_right_prompt_paint_pins_the_cursor_too() {
        let left = format!("ab\n{}", "x".repeat(20));
        // 20x10 terminal: the trailing content pushes `required_lines` past the
        // height without adding rows before the cursor.
        let after = "y".repeat(200);
        let lines = make_lines(&left, "", "R", "Z", &after);
        let (out, _reserved, large) = capture_repaint(&lines, 0);
        assert!(large, "meant to exercise the large-buffer path");

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));

        assert_eq!(
            first.cursor, second.cursor,
            "cursor depends on how DECSC treats the pending-wrap flag across the \
             right prompt's save/restore; emitted {out:?}"
        );
        // Asserted against each other rather than a literal: what a large buffer
        // puts on screen is a trimmed window, but it must not differ by terminal.
        assert_eq!(
            first.screen, second.screen,
            "screen depends on the DECSC convention"
        );
    }

    /// Content that fills the screen exactly puts the deferred wrap on a row the
    /// terminal has not scrolled into existence, so there is no row to move to.
    /// Emitting the move anyway gets it clamped to the bottom row's first
    /// column, which is further from the text than the save already was.
    ///
    /// 20x10 terminal, `"> "` is 2 columns, so `n == 198` fills all ten rows.
    #[rstest]
    #[case(198)]
    #[case(218)]
    #[case(238)]
    fn a_paint_that_fills_the_screen_does_not_move_off_it(#[case] n: usize) {
        let before = "a".repeat(n);
        let lines = make_lines("> ", "", "", &before, "");
        let (out, ..) = capture_repaint(&lines, 0);

        // crossterm encodes MoveTo(0, row) as "\x1b[{row+1};1H"; rows 10 and up
        // are off a ten-row screen.
        for row in 10..=40u16 {
            let escape = format!("\x1b[{};1H", row + 1);
            assert!(
                !out.contains(&escape),
                "n={n}: moved the cursor to row {row} on a ten-row screen; \
                 emitted {out:?}"
            );
        }
    }

    // Catches: a long composer redraw exposes an erased or partially reprinted
    // screen between stderr buffer flushes. The protocol bytes are the oracle.
    #[test]
    fn composer_redraw_is_one_synchronized_update() {
        for text in [
            "short".to_owned(),
            "wrapped ".repeat(600),
            "line\n".repeat(30),
        ] {
            let (out, _, _) = capture_repaint(&make_lines("> ", "", "", &text, ""), 0);
            assert_synchronized_frame(out.as_bytes());
            assert!(out.contains("\x1b[J"), "must exercise full erasure");
        }
    }

    // Catches: an I/O failure leaves DEC 2026 active or a failed frame cached,
    // causing later repaint requests to skip recovery.
    #[test]
    fn failed_composer_redraw_releases_sync_and_repaints_on_retry() {
        let lines = make_lines("> ", "", "", "draft", "");
        let (complete, _, _) = capture_repaint(&lines, 0);
        // Fail at begin, body, end, and final flush. The captured length only
        // locates the injection; protocol literals remain the output oracle.
        for budget in [0, 32, complete.len() - b"\x1b[?2026l".len(), complete.len()] {
            let mut painter = Painter::new(W::FailOnce {
                bytes: Vec::new(),
                remaining: budget,
                failed: false,
            });
            painter.terminal_size = (20, 10);
            painter.prompt_start_row.mark_verified(0);
            painter.prompt_height = 1;
            let error = painter
                .repaint_buffer_if_changed(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Default,
                    None,
                    false,
                    &None,
                )
                .unwrap_err();
            let expected = if budget == complete.len() {
                "injected paint flush failure"
            } else {
                "injected paint write failure"
            };
            assert_eq!(error.to_string(), expected, "budget={budget}");
            // On end-write failure that same attempt cannot complete the marker.
            if budget != complete.len() - b"\x1b[?2026l".len() {
                assert!(painter.stdout.captured().ends_with(b"\x1b[?2026l"));
            }
            let mark = painter.stdout.captured().len();
            painter
                .repaint_buffer_if_changed(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Default,
                    None,
                    false,
                    &None,
                )
                .unwrap();
            assert_synchronized_frame(&painter.stdout.captured()[mark..]);
        }
    }

    fn assert_synchronized_frame(bytes: &[u8]) {
        let out = std::str::from_utf8(bytes).unwrap();
        assert!(
            out.starts_with("\x1b[?2026h"),
            "mutation before begin: {out:?}"
        );
        assert!(
            out.ends_with("\x1b[?25h\x1b[?2026l"),
            "cursor/frame not settled: {out:?}"
        );
        assert_eq!(out.matches("\x1b[?2026h").count(), 1);
        assert_eq!(out.matches("\x1b[?2026l").count(), 1);
    }

    #[test]
    fn repaint_at_row_0_does_not_erase_from_home_cell() {
        // tmux `scroll-on-clear` (default on) copies the whole screen into
        // scrollback when an erase-below is issued at the home cell (0,0).
        // crossterm encodes MoveTo(0,0) as "\x1b[1;1H" and Clear(FromCursorDown)
        // as "\x1b[J", so that contiguous pair is exactly the bug (#1062).
        // Deliberately coupled to crossterm's escape encoding — it's the
        // byte-level contract we care about.
        let (out, ..) = capture_repaint(&make_lines("> ", "", "RP", "hello", ""), 0);
        assert!(
            !out.contains("\x1b[1;1H\x1b[J"),
            "erase-below at home cell (0,0) would make tmux snapshot the prompt to history; emitted: {out:?}"
        );
    }

    #[test]
    fn repaint_below_row_0_still_clears_from_anchor() {
        // Sanity: away from the home cell the plain MoveTo + erase-below is
        // correct (tmux is not triggered), so the workaround must not apply
        // there. MoveTo(0,3) == "\x1b[4;1H".
        let (out, ..) = capture_repaint(&make_lines("> ", "", "RP", "hello", ""), 3);
        assert!(
            out.contains("\x1b[4;1H\x1b[J"),
            "expected an erase-below from the anchor row; emitted: {out:?}"
        );
    }

    /// Minimal `Menu` reporting a fixed block of rows. `menu_string` draws them,
    /// `menu_required_lines` books them, and both derive from the same string so
    /// a test cannot describe a menu that draws more rows than it reserved.
    /// Everything else is unreachable in these tests.
    struct TestMenu(String);

    impl Menu for TestMenu {
        fn menu_string(&self, _available_lines: u16, _use_ansi_coloring: bool) -> String {
            self.0.clone()
        }
        fn is_active(&self) -> bool {
            true
        }
        fn set_active(&mut self, _active: bool) {}
        fn clear_input(&mut self) {}
        fn menu_event(&mut self, _event: MenuEvent) {
            unimplemented!()
        }
        fn can_quick_complete(&self) -> bool {
            unimplemented!()
        }
        fn can_partially_complete(
            &mut self,
            _values_updated: bool,
            _editor: &mut Editor,
            _completer: &mut dyn Completer,
        ) -> bool {
            unimplemented!()
        }
        fn update_values(&mut self, _editor: &mut Editor, _completer: &mut dyn Completer) {
            unimplemented!()
        }
        fn reset_position(&mut self) {
            unimplemented!()
        }
        fn update_working_details(
            &mut self,
            _editor: &mut Editor,
            _completer: &mut dyn Completer,
            _painter: &Painter,
        ) {
            unimplemented!()
        }
        fn replace_in_buffer(&self, _editor: &mut Editor) {
            unimplemented!()
        }
        fn menu_required_lines(&self, _terminal_columns: u16) -> u16 {
            self.0.lines().count() as u16
        }
        fn min_rows(&self) -> u16 {
            unimplemented!()
        }
        fn get_values(&self) -> &[Suggestion] {
            unimplemented!()
        }
    }

    /// Paint a menu into a capture buffer and return the emitted bytes, with the
    /// menu starting at `menu_start_row` (None exercises the `unwrap_or(0)`).
    fn capture_print_menu(menu: &dyn Menu, menu_start_row: Option<u16>) -> String {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        let layout = PromptLayout {
            extra_rows: 0,
            extra_rows_after_prompt: 0,
            large_buffer_offset: None,
            right_prompt: None,
            menu_start_row,
            first_buffer_col: 0,
        };
        p.print_menu(menu, false, &layout, 0)
            .expect("print_menu failed");
        String::from_utf8_lossy(p.stdout.captured()).into_owned()
    }

    /// Paint, then leave through the exit path, replaying the whole stream.
    /// Same setup as `capture_repaint`, so the two stay comparable.
    fn capture_repaint_then_exit(lines: &PromptLines, menu: Option<&ReedlineMenu>) -> Replayed {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        p.prompt_start_row.mark_verified(0);
        p.prompt_height = 1;
        p.repaint_buffer(
            &TestPrompt,
            lines,
            PromptEditMode::Default,
            menu,
            false,
            &None,
        )
        .expect("repaint_buffer failed");
        p.move_cursor_to_end().expect("move_cursor_to_end failed");

        replay(&String::from_utf8_lossy(p.stdout.captured()), 20, false)
    }

    /// Regression test for nushell/reedline#1143.
    ///
    /// The exit path is the last thing to touch the screen, so what it leaves
    /// below the cursor is what the host prints over. A menu and a hint both sit
    /// there and neither is user input, so both go; the command stays, as the
    /// record of what was rejected. One bug, two symptoms: `print_small_buffer`
    /// draws menu or hint from the same branch, and the erase used to be gated
    /// on after-cursor text, which is unrelated to either.
    ///
    /// Every case types `pwd`, so the surviving screen is always `"> pwd"`.
    #[rstest]
    #[case::menu_is_erased(Some("item1\nitem2\nitem3"), "pwd", "", "")]
    #[case::hint_is_erased(None, "pwd", "", " --help")]
    // Mid-buffer the erase takes the trailing "d" with it, so this also pins
    // that the after-cursor text is put back afterwards.
    #[case::after_cursor_text_survives(Some("item1\nitem2\nitem3"), "pw", "d", "")]
    #[case::nothing_below_the_cursor_at_all(None, "pwd", "", "")]
    fn exit_erases_below_the_cursor_but_keeps_the_command(
        #[case] menu_rows: Option<&str>,
        #[case] before: &str,
        #[case] after: &str,
        #[case] hint: &str,
    ) {
        let menu = menu_rows
            .map(|rows| ReedlineMenu::EngineCompleter(Box::new(TestMenu(rows.to_string()))));
        let mut lines = make_lines("> ", "", "", before, after);
        lines.hint = Cow::Borrowed(hint);

        let replayed = capture_repaint_then_exit(&lines, menu.as_ref());

        assert_eq!(
            replayed.screen, "> pwd",
            "exit left content below the cursor for the host to print over, or \
             dropped the command it should have kept"
        );
        // Prompt and command occupy row 0 alone once everything below is gone.
        assert_eq!(
            replayed.cursor.0, 1,
            "exit parked the cursor on row {}, not on the first free row",
            replayed.cursor.0
        );
    }

    #[test]
    fn print_menu_at_row_0_does_not_erase_from_home_cell() {
        // Same tmux trigger as the prompt path, latent in print_menu via
        // `menu_start_row.unwrap_or(0)`: a menu drawn at row 0 must not emit the
        // home-cell erase-below (#1062).
        let menu = TestMenu("item1\nitem2".to_string());
        let out = capture_print_menu(&menu, Some(0));
        assert!(
            !out.contains("\x1b[1;1H\x1b[J"),
            "erase-below at home cell (0,0) would make tmux snapshot to history; emitted: {out:?}"
        );
    }

    #[test]
    fn print_menu_none_start_row_treated_as_row_0() {
        // `unwrap_or(0)` makes a None start row clear from row 0, so it must
        // honour the same guard.
        let menu = TestMenu("item1".to_string());
        let out = capture_print_menu(&menu, None);
        assert!(
            !out.contains("\x1b[1;1H\x1b[J"),
            "None start row falls back to row 0 and must not erase from home cell; emitted: {out:?}"
        );
    }

    #[test]
    fn test_layout_small_buffer_defaults() {
        let painter = make_painter(20, 10, false);
        let lines = make_lines("> ", "", "", "hello", "");
        let layout = painter.compute_layout(&lines, None);

        assert_eq!(layout.extra_rows, 0);
        assert_eq!(layout.extra_rows_after_prompt, 0);
        assert_eq!(layout.large_buffer_offset, None);
        assert_eq!(layout.first_buffer_col, 2); // "> " is 2 chars wide
        assert_eq!(layout.menu_start_row, None);
    }

    #[test]
    fn test_layout_right_prompt_rendered() {
        let painter = make_painter(40, 10, false);
        let lines = make_lines("> ", "", "RP", "hi", "");
        let layout = painter.compute_layout(&lines, None);

        let rp = layout
            .right_prompt
            .expect("right prompt should be rendered");
        assert_eq!(rp.row, 0);
        assert_eq!(rp.start_col, 38); // 40 - 2
        assert_eq!(rp.end_col, 40);
    }

    #[test]
    fn test_layout_right_prompt_hidden_when_input_too_wide() {
        let painter = make_painter(10, 10, false);
        // Prompt "> " (2) + before "12345678" (8) = 10 which equals start_position (10-2=8)
        // input_width(10) > start_position(8) so right prompt should not render
        let lines = make_lines("> ", "", "RP", "12345678", "");
        let layout = painter.compute_layout(&lines, None);

        assert!(layout.right_prompt.is_none());
    }

    #[test]
    fn test_layout_large_buffer_extra_rows() {
        // Screen is 5 lines tall, buffer content exceeds it.
        // prompt_lines_with_wrap(""> ") = 0
        // prompt_indicator_lines("") = 0
        // before_cursor has 7 lines
        // total_lines_before = 0 + 0 + 7 - 1 = 6
        // extra_rows = 6 - 5 = 1
        // extra_rows_after_prompt = 1 - 0 = 1
        let painter = make_painter(20, 5, true);
        let lines = make_lines("> ", "", "", "l1\nl2\nl3\nl4\nl5\nl6\nl7", "");
        let layout = painter.compute_layout(&lines, None);

        assert_eq!(layout.extra_rows, 1);
        assert_eq!(layout.extra_rows_after_prompt, 1);
        assert_eq!(layout.first_buffer_col, 0); // scrolled, so col 0
    }

    #[test]
    fn test_layout_right_prompt_suppressed_in_large_buffer() {
        // When extra_rows > 0 the prompt has scrolled off, so right prompt
        // should not be rendered — this was a bug in the old render_snapshot.
        let painter = make_painter(20, 5, true);
        let lines = make_lines("> ", "", "RP", "l1\nl2\nl3\nl4\nl5\nl6\nl7", "");
        let layout = painter.compute_layout(&lines, None);

        assert!(layout.extra_rows > 0);
        assert!(layout.right_prompt.is_none());
    }

    #[test]
    fn test_layout_large_buffer_no_scroll_keeps_right_prompt() {
        // Large buffer flag set but content fits — extra_rows == 0
        // Right prompt should still render
        let painter = make_painter(20, 10, true);
        let lines = make_lines("> ", "", "RP", "short", "");
        let layout = painter.compute_layout(&lines, None);

        assert_eq!(layout.extra_rows, 0);
        assert!(layout.right_prompt.is_some());
    }

    #[test]
    fn test_layout_first_buffer_col_with_multiline_prompt() {
        let painter = make_painter(20, 10, false);
        // Multi-line prompt: last line is "$ " (2 chars)
        let lines = make_lines("line1\n$ ", "", "", "hello", "");
        let layout = painter.compute_layout(&lines, None);

        assert_eq!(layout.first_buffer_col, 2);
    }

    #[test]
    fn test_prompt_marker_order_in_small_buffer() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let markers = RecordingMarkers {
            calls: Arc::clone(&calls),
        };

        let mut painter = Painter::new(W::sink());
        painter.terminal_size = (20, 10);
        painter.prompt_start_row.mark_verified(0);
        painter.prompt_height = 1;
        painter.set_semantic_markers(Some(Box::new(markers)));

        let prompt = TestPrompt;
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "", "", "");
        let layout = painter.compute_layout(&lines, None);

        painter
            .print_small_buffer(&prompt, &lines, None, false, &layout)
            .expect("print_small_buffer failed");

        let recorded = calls.lock().expect("marker lock poisoned").clone();
        assert_eq!(
            recorded,
            vec![
                MarkerCall::PromptPrimary,
                MarkerCall::PromptRight,
                MarkerCall::CommandInput
            ]
        );
    }

    const SGR_GREEN: &str = "\x1b[92m"; // DEFAULT_PROMPT_COLOR (LightGreen, palette 10)
    const SGR_CYAN: &str = "\x1b[96m"; // DEFAULT_INDICATOR_COLOR (LightCyan, palette 14)
    const SGR_PURPLE: &str = "\x1b[35m"; // DEFAULT_PROMPT_RIGHT_COLOR (Purple, palette 5)
    const SGR_DEFAULT_FG: &str = "\x1b[39m"; // Color::Default — "terminal foreground"

    /// A prompt whose color methods are set per-test. Rendering is inherited from
    /// `TestPrompt` since these tests only care about the emitted escapes.
    struct ColoredPrompt {
        prompt: Color,
        indicator: Color,
        right: Color,
    }

    impl Prompt for ColoredPrompt {
        fn render_prompt_left(&self) -> Cow<'_, str> {
            TestPrompt.render_prompt_left()
        }
        fn render_prompt_right(&self) -> Cow<'_, str> {
            TestPrompt.render_prompt_right()
        }
        fn render_prompt_indicator(&self, mode: PromptEditMode) -> Cow<'_, str> {
            TestPrompt.render_prompt_indicator(mode)
        }
        fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
            TestPrompt.render_prompt_multiline_indicator()
        }
        fn render_prompt_history_search_indicator(
            &self,
            search: PromptHistorySearch,
        ) -> Cow<'_, str> {
            TestPrompt.render_prompt_history_search_indicator(search)
        }

        fn get_prompt_color(&self) -> Color {
            self.prompt
        }
        fn get_indicator_color(&self) -> Color {
            self.indicator
        }
        fn get_prompt_right_color(&self) -> Color {
            self.right
        }
    }
    /// Like `capture_repaint`, but with configurable ANSI coloring. Also returns
    /// whether the paint took the large-buffer branch, since `repaint_buffer`
    /// recomputes that field and a caller cannot force it.
    fn capture_repaint_ansi(
        prompt: &dyn Prompt,
        lines: &PromptLines,
        use_ansi_coloring: bool,
    ) -> (String, bool) {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        p.prompt_start_row.mark_verified(0);
        p.prompt_height = 1;
        p.repaint_buffer(
            prompt,
            lines,
            PromptEditMode::Default,
            None,
            use_ansi_coloring,
            &None,
        )
        .expect("repaint_buffer failed");
        let large = p.large_buffer;
        (
            String::from_utf8_lossy(p.stdout.captured()).into_owned(),
            large,
        )
    }

    /// Records which palette entries crossterm's `SetForegroundColor` selected
    /// for the pre-migration defaults. crossterm's `Green`/`Cyan` are the
    /// *bright* entries (10/14) — `DarkGreen`/`DarkCyan` are 2/6 — so the
    /// nu-ansi-term replacements have to be the `Light*` variants to keep the
    /// prompt looking the same.
    ///
    /// Green and cyan intentionally re-encode from the 256-color form
    /// (`38;5;10`) to the aixterm form (`92`); both select palette entry 10.
    #[test]
    fn crossterm_defaults_were_the_bright_palette_entries() {
        use crossterm::{
            style::{Color as CtColor, SetForegroundColor},
            Command,
        };

        fn crossterm_sgr(color: CtColor) -> String {
            let mut buf = String::new();
            SetForegroundColor(color)
                .write_ansi(&mut buf)
                .expect("write_ansi failed");
            buf
        }

        for (name, crossterm, palette) in [
            ("prompt", CtColor::Green, 10),
            ("indicator", CtColor::Cyan, 14),
            ("right prompt", CtColor::AnsiValue(5), 5),
        ] {
            assert_eq!(
                crossterm_sgr(crossterm),
                Color::Fixed(palette).prefix().to_string(),
                "{name} default selected a different palette entry than assumed"
            );
        }

        // "Unstyled" has no palette entry; both spellings are SGR 39.
        assert_eq!(
            Color::Default.prefix().to_string(),
            crossterm_sgr(CtColor::Reset)
        );
    }

    /// The trait's default colors reach the terminal as the expected SGR
    /// sequences, on the small-buffer path.
    #[test]
    fn default_prompt_colors_emit_expected_sgr() {
        let (out, _) =
            capture_repaint_ansi(&TestPrompt, &make_lines("> ", "", "RP", "hi", ""), true);

        assert!(
            out.contains(SGR_GREEN),
            "left prompt color missing: {out:?}"
        );
        assert!(out.contains(SGR_CYAN), "indicator color missing: {out:?}");
        assert!(
            out.contains(SGR_PURPLE),
            "right prompt color missing: {out:?}"
        );
    }

    /// `Color::Default` must emit an explicit SGR 39, never an empty prefix —
    /// an empty one would let the active color bleed into an unstyled prompt,
    /// which is the starship bug (#1046).
    #[test]
    fn default_color_emits_explicit_foreground_reset() {
        let prompt = ColoredPrompt {
            prompt: Color::Default,
            indicator: Color::Default,
            right: Color::Default,
        };
        let (out, _) = capture_repaint_ansi(&prompt, &make_lines("> ", "", "RP", "hi", ""), true);

        assert!(
            out.contains(SGR_DEFAULT_FG),
            "Color::Default must emit an explicit SGR 39, not nothing: {out:?}"
        );
        assert!(
            !out.contains(SGR_GREEN),
            "no default color should leak through: {out:?}"
        );
    }

    /// `print_large_buffer` has its own three color call sites that the other
    /// capture tests never reach.
    ///
    /// The bulk sits in `after_cursor` so `extra_rows` stays 0 and the right
    /// prompt is still drawn; a tall `before_cursor` would suppress it (see
    /// `test_layout_right_prompt_suppressed_in_large_buffer`).
    #[test]
    fn large_buffer_path_emits_prompt_colors() {
        let tall = "line\n".repeat(15);
        let (out, large) =
            capture_repaint_ansi(&TestPrompt, &make_lines("> ", "", "RP", "hi", &tall), true);

        assert!(large, "expected the large-buffer path to be taken");
        assert!(
            out.contains(SGR_GREEN),
            "left prompt color missing: {out:?}"
        );
        assert!(out.contains(SGR_CYAN), "indicator color missing: {out:?}");
        assert!(
            out.contains(SGR_PURPLE),
            "right prompt color missing: {out:?}"
        );
    }

    /// Every color write stays inside its `use_ansi_coloring` guard. Checks the
    /// color sequences only — `repaint_buffer` always emits a leading `\x1b[0m`.
    #[test]
    fn no_prompt_colors_when_ansi_coloring_disabled() {
        let (out, _) =
            capture_repaint_ansi(&TestPrompt, &make_lines("> ", "", "RP", "hi", ""), false);

        for sgr in [SGR_GREEN, SGR_CYAN, SGR_PURPLE] {
            assert!(
                !out.contains(sgr),
                "emitted {sgr:?} with coloring disabled: {out:?}"
            );
        }
    }

    // Catches: an identical asynchronous projection still emits a full redraw.
    #[test]
    fn unchanged_requested_frame_emits_no_bytes() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(4);
        let lines = make_lines("Working", "> ", "", "draft", "");
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        let length = painter.stdout.captured().len();
        painter
            .repaint_buffer_if_changed(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        assert_eq!(painter.stdout.captured().len(), length);
        // Editor events must retain the full path even with identical text.
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        assert!(painter.stdout.captured().len() > length);
    }

    // Catches: a resize right after a host-accepted line treats the cursor of
    // the unpainted next prompt as a cursor inside a frame and walks the origin
    // up by the status row, so the repaint erases the last receipt row (story
    // 814). The cursor report of that resize is the origin itself.
    #[test]
    fn resize_after_accept_repaints_at_the_cursor_row() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(10);
        let mut lines = make_lines("", "status\n> ", "", "", "");
        lines.footer = Cow::Borrowed("footer");
        let paint = |painter: &mut Painter| {
            painter
                .repaint_buffer(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Emacs,
                    None,
                    true,
                    &None,
                )
                .unwrap();
        };
        paint(&mut painter);
        painter.finish_submission().unwrap();
        let origin = painter.prompt_start_row.last_known_row();

        // Test builds skip the cursor query: this is its answered path.
        painter.handle_resize(100, 40);
        painter.anchor_resized_cursor(origin, 1);
        let mark = painter.stdout.captured().len();
        paint(&mut painter);

        let repaint = String::from_utf8_lossy(&painter.stdout.captured()[mark..]).into_owned();
        let at_origin = format!("\x1b[{};1H\x1b[J", origin + 1);
        assert!(
            repaint.contains(&at_origin),
            "repaint did not start at the accepted prompt's row {origin}: {repaint:?}"
        );
    }

    // Catches: the fresh-origin exemption leaks into a painted frame, so a
    // resize inside an editing frame no longer walks back to its origin.
    #[test]
    fn resize_inside_a_painted_frame_still_walks_back_to_the_origin() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(10);
        let mut lines = make_lines("", "status\n> ", "", "", "");
        lines.footer = Cow::Borrowed("footer");
        let paint = |painter: &mut Painter| {
            painter
                .repaint_buffer(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Emacs,
                    None,
                    true,
                    &None,
                )
                .unwrap();
        };
        paint(&mut painter);
        painter.finish_submission().unwrap();
        paint(&mut painter);
        painter.handle_resize(100, 40);
        // The cursor is on the prompt row, one below the frame origin.
        painter.anchor_resized_cursor(11, 1);
        let mark = painter.stdout.captured().len();
        paint(&mut painter);

        let repaint = String::from_utf8_lossy(&painter.stdout.captured()[mark..]).into_owned();
        assert!(
            repaint.contains("\x1b[11;1H\x1b[J"),
            "frame origin was not recovered from the cursor row: {repaint:?}"
        );
    }

    // Catches: a shrink whose cursor report does not arrive keeps the old
    // origin below the new bottom row. The repaint then scrolls blank rows
    // under the unerased old frame and paints a second copy below them
    // (story 808: native capture painted `CSI 35;1H` in a 24-row PTY).
    // A terminal that shrinks keeps its cursor on screen by moving the
    // bottom rows up, so the old three-row frame now starts at row 21.
    #[test]
    fn shrink_without_cursor_report_repaints_over_the_bottom_frame() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(37);
        let mut lines = make_lines("", "status\n> ", "", "", "");
        lines.footer = Cow::Borrowed("footer");
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        assert_eq!(painter.last_required_lines, 3);
        let mark = painter.stdout.captured().len();

        // Test builds skip the resize query: this is its failed path.
        painter.handle_resize(120, 24);
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        let repaint = String::from_utf8_lossy(&painter.stdout.captured()[mark..]).into_owned();
        let erase = repaint
            .find("\x1b[22;1H\x1b[J")
            .unwrap_or_else(|| panic!("old frame at row 21 is not erased: {repaint:?}"));
        assert!(
            !repaint[..erase].contains('\n'),
            "blank rows scrolled above the repaint: {repaint:?}"
        );
        for row in 25..=40 {
            assert!(
                !repaint.contains(&format!("\x1b[{row};")),
                "row {row} is outside the 24-row screen: {repaint:?}"
            );
        }
    }

    // Catches: the grow after an unanswered shrink keeps the clamped origin,
    // so the repaint lands in the middle of the screen, erases the transcript
    // rows the host restored from history, and leaves a blank gap below the
    // frame. The TUIC grid (patched alacritty `grow_lines`) pulls the 16 rows
    // the shrink pushed into history back and moves the cursor down 16 rows;
    // the native capture confirms it: the late grow replies were `CSI 40;3R`.
    #[test]
    fn grow_after_unanswered_shrink_repaints_over_the_restored_bottom_frame() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(37);
        let mut lines = make_lines("", "status\n> ", "", "", "");
        lines.footer = Cow::Borrowed("footer");
        let paint = |painter: &mut Painter| {
            painter
                .repaint_buffer(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Emacs,
                    None,
                    true,
                    &None,
                )
                .unwrap();
        };
        paint(&mut painter);

        // Test builds skip the resize query: both resizes go unanswered.
        painter.handle_resize(120, 24);
        paint(&mut painter);
        let mark = painter.stdout.captured().len();
        painter.handle_resize(120, 40);
        paint(&mut painter);

        let repaint = String::from_utf8_lossy(&painter.stdout.captured()[mark..]).into_owned();
        assert!(
            repaint.contains("\x1b[38;1H\x1b[J"),
            "restored frame at row 37 is not erased in place: {repaint:?}"
        );
        assert!(
            !repaint.contains("\x1b[22;1H"),
            "repaint landed on the restored transcript at row 21: {repaint:?}"
        );
    }

    // Catches: an unanswered resize clamps a frame that is not on the bottom
    // row instead of moving it with the screen. The TUIC grid scrolls every
    // row up by the full height change on shrink (live: a frame at row 23 of
    // 40 replied `CSI 9;3R` after 40->24), so the clamp repaints at row 21,
    // leaves the old footer at row 7 and erases transcript rows; the grow
    // brings the frame back to row 23.
    #[test]
    fn unanswered_resize_moves_a_mid_screen_frame_with_the_screen() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(23);
        let mut lines = make_lines("", "status\n> ", "", "", "");
        lines.footer = Cow::Borrowed("footer");
        let paint = |painter: &mut Painter| {
            painter
                .repaint_buffer(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Emacs,
                    None,
                    true,
                    &None,
                )
                .unwrap();
        };
        paint(&mut painter);

        // Test builds skip the resize query: both resizes go unanswered.
        let mark = painter.stdout.captured().len();
        painter.handle_resize(120, 24);
        paint(&mut painter);
        let shrink = String::from_utf8_lossy(&painter.stdout.captured()[mark..]).into_owned();
        assert!(
            shrink.contains("\x1b[8;1H\x1b[J"),
            "frame moved to row 7 is not erased in place: {shrink:?}"
        );

        let mark = painter.stdout.captured().len();
        painter.handle_resize(120, 40);
        paint(&mut painter);
        let grow = String::from_utf8_lossy(&painter.stdout.captured()[mark..]).into_owned();
        assert!(
            grow.contains("\x1b[24;1H\x1b[J"),
            "frame restored to row 23 is not erased in place: {grow:?}"
        );
    }

    // Catches: a timer-only status change erases and redraws the unchanged draft.
    #[test]
    fn indicator_tick_preserves_composer_and_unchanged_plan_rows() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(4);
        let lines = make_lines("", "plan stays\nWorking 1s\n> ", "", "draft", "");
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        let mark = painter.stdout.captured().len();
        let lines = make_lines("", "plan stays\nWorking 2s\n> ", "", "draft", "");
        painter
            .repaint_buffer_if_changed(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        let patch = String::from_utf8_lossy(&painter.stdout.captured()[mark..]);
        assert_synchronized_frame(&painter.stdout.captured()[mark..]);
        assert!(patch.contains("Working 2s"));
        for unchanged in ["plan stays", "draft", "> ", "\x1b[J"] {
            assert!(!patch.contains(unchanged), "{patch:?}");
        }
    }

    // Catches: a newly wrapped indicator or cursor-control row is patched into
    // the editor instead of falling back to the full geometry owner.
    #[test]
    fn indicator_patch_refuses_wrapping_and_cursor_controls() {
        for indicator in ["Working 2s with wrapping\n> ", "Working \x1b[2J2s\n> "] {
            let mut painter = Painter::new(W::capture());
            painter.terminal_size = (20, 10);
            painter.prompt_start_row.mark_verified(2);
            let lines = make_lines("", "Working 1s\n> ", "", "draft", "");
            painter
                .repaint_buffer(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Emacs,
                    None,
                    true,
                    &None,
                )
                .unwrap();
            let mark = painter.stdout.captured().len();
            let lines = make_lines("", indicator, "", "draft", "");
            painter
                .repaint_buffer_if_changed(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Emacs,
                    None,
                    true,
                    &None,
                )
                .unwrap();
            let patch = String::from_utf8_lossy(&painter.stdout.captured()[mark..]);
            assert!(
                patch.contains("draft") && patch.contains("\x1b[J"),
                "{patch:?}"
            );
        }
    }

    // Catches: comparing only the status hides a changed footer or draft cursor.
    #[test]
    fn changed_requested_frame_repaints_footer_and_cursor() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 40);
        painter.prompt_start_row.mark_verified(4);
        let mut lines = make_lines("Working", "> ", "", "draft", "");
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Emacs,
                None,
                true,
                &None,
            )
            .unwrap();
        for change in 0..3 {
            match change {
                0 => lines.footer = Cow::Borrowed("new footer"),
                1 => {
                    lines.before_cursor = Cow::Borrowed("draf");
                    lines.after_cursor = Cow::Borrowed("t");
                }
                _ => lines.prompt_str_left = Cow::Borrowed("notice"),
            }
            let length = painter.stdout.captured().len();
            painter
                .repaint_buffer_if_changed(
                    &TestPrompt,
                    &lines,
                    PromptEditMode::Emacs,
                    None,
                    true,
                    &None,
                )
                .unwrap();
            assert!(painter.stdout.captured().len() > length);
        }
    }

    // Catches: replacing padding leaves the skipped home cell dirty or triggers
    // tmux scroll-on-clear by erasing below at home.
    #[cfg(feature = "external_printer")]
    #[test]
    fn external_empty_row_at_zero_erases_home_without_clear_down_at_home() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (120, 8);
        painter.prompt_start_row.mark_verified(0);
        painter
            .print_external_message(vec![String::new()], &LineBuffer::new(), &TestPrompt)
            .unwrap();
        let bytes = painter.stdout.captured();
        assert!(bytes
            .windows(b"\r\x1b[K\r\n".len())
            .any(|window| window == b"\r\x1b[K\r\n"));
        assert!(!bytes
            .windows(b"\x1b[1;1H\x1b[J".len())
            .any(|window| window == b"\x1b[1;1H\x1b[J"));
        assert!(!bytes.windows(120).any(|window| window == [b' '; 120]));
    }

    #[cfg(feature = "external_printer")]
    #[test]
    fn external_print_uses_absolute_verified_anchor_for_wrapped_unicode() {
        for (width, text) in [
            (1, "e\u{301}"),
            (2, "界"),
            (3, "👩‍💻"),
            (0, "wide 👩‍💻\ncombining e\u{301}"),
        ] {
            let mut painter = Painter::new(W::capture());
            painter.terminal_size = (width, 8);
            painter.prompt_start_row.mark_verified(4);
            let mut buffer = LineBuffer::new();
            buffer.set_buffer(text.to_string());
            painter
                .print_external_message(vec!["event".into()], &buffer, &TestPrompt)
                .unwrap();
            let bytes = painter.stdout.captured();
            let anchor = bytes
                .windows(b"\x1b[5;1H".len())
                .position(|window| window == b"\x1b[5;1H")
                .expect("missing MoveTo(0, 4) anchor");
            let event = bytes
                .windows(b"event".len())
                .position(|window| window == b"event")
                .expect("external event was not printed");
            assert!(anchor < event, "anchor must precede event: {bytes:?}");
            assert!(
                bytes[anchor..event]
                    .windows(b"\x1b[J".len())
                    .any(|window| window == b"\x1b[J"),
                "the entire old prompt must be erased before a message can wrap: {bytes:?}"
            );

            let mut index = 0;
            while index + 2 < bytes.len() {
                if bytes[index] != 0x1b || bytes[index + 1] != b'[' {
                    index += 1;
                    continue;
                }
                let mut end = index + 2;
                while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b';') {
                    end += 1;
                }
                assert!(
                    end >= bytes.len() || bytes[end] != b'A',
                    "unexpected relative cursor movement: {bytes:?}"
                );
                index = end.max(index + 1);
            }
        }
    }
}

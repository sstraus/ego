//! Everything that reaches a terminal or a pipe: the three `--output` modes
//! of `CLI.md` , and the rule that stdout is protocol-clean.
//!
//! §4.5: "stdout is protocol-clean in json/jsonl/acp modes, all diagnostics on
//! stderr". That is enforced here by there being exactly one type that can
//! write to stdout at all — [`Stdout`] — and by the diagnostic path
//! ([`note`]) not being able to reach it.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ego_core::cost::{CumulativeCost, RateSource};
use ego_core::event::domain::{CancelCause, OccupancyProvenance};
use ego_core::event::id::{ItemId, SessionId, TurnId};
use ego_core::permit::Authority;
use ego_core::public::{CeilingEffect, ItemKind, MeteringKind, PUBLIC_EVENT_VERSION, PublicEvent};
use ego_core::run::{DeniedBy, RunTermination};
use ego_core::sink::EventSink;
use ego_core::state::SessionState;
use ego_core::turn::CancelToken;
use serde::Serialize;

use crate::DISPLAY_NAME;
use crate::render::tool_row::{self, Finished};
use crate::render::{Answer, Capabilities};
use crate::repl::SurfaceOutput;

/// The CLI-owned output boundary used by text rendering and diagnostics.
/// Headless output keeps stdout/stderr split; an interactive implementation
/// frames both through Reedline's sole terminal writer.
pub trait Diagnostics: Send + Sync {
    fn note(&self, message: &str);

    /// Side-branch output is distinct on a terminal and plain on other adapters.
    fn side_notice(&self, message: &str) {
        self.note(message);
    }

    fn terminal_capabilities(&self) -> Capabilities {
        Capabilities::plain()
    }

    fn error(&self, message: &str) {
        self.note(message);
    }

    fn skill_safety(
        &self,
        status: ego_core::public::SkillSafetyStatus,
        location: &str,
        reason: &str,
    ) {
        use crate::render::style::{Palette, Style};
        use ego_core::public::SkillSafetyStatus::*;
        let (label, color) = match status {
            Validated => ("Skill validated", Palette::TOOL),
            Warning => ("Skill safety warning", Palette::WARNING),
            Blocked => ("Skill blocked by safety check", Palette::ERROR),
        };
        let label = Style::fg(color).paint(self.terminal_capabilities().depth, label);
        self.note(&format!("{label}: {location}: {reason}"));
    }

    /// A local policy notice, without an assistant item or instruction.
    fn filter_notice(&self, message: &str) {
        self.note(&format!("εgo filter: {message}"));
    }

    /// One already-laid-out diagnostic block, with no spacing between its rows.
    fn notice_block(&self, message: &str) {
        self.note(message);
    }

    /// Startup rows already carry their labels and terminal-width layout.
    fn startup_block(&self, message: &str) {
        self.notice_block(message);
    }

    /// Append-only callers report grants immediately; a terminal groups them
    /// after admission, using the same resolved authority as its status view.
    fn startup_detail(&self, message: &str) {
        self.note(message);
    }

    /// A finished tool call: its rows, and the full detail the expand key
    /// shows later. A headless run has no expand key, so the rows are a
    /// diagnostic and the detail is dropped; a terminal surface commits the
    /// rows to the transcript and keeps the detail.
    fn tool_row(&self, rows: &str, _detail: String) {
        self.notice_block(rows);
    }

    /// A replaceable successful shell row; append-only adapters keep the row.
    fn shell_row(&self, rows: &str, detail: String, _live: crate::render::Line) {
        self.tool_row(rows, detail);
    }

    /// Print the detail of the most recent tool call, if this surface kept
    /// one.
    fn expand_last_tool(&self) {}
}

pub trait TextOutput: Diagnostics {
    fn write(&self, text: &str);
    fn answer(&self, text: &str) {
        self.write(text);
    }
    fn line(&self, text: &str);
    /// Publish nonprinting host control bytes without committing a text row.
    fn signal(&self, sequence: &str) {
        self.write(sequence);
    }
    fn live_retry(&self) -> bool {
        false
    }
    /// Replace a live retry row; ordinary outputs remain append-only.
    fn retry_status(&self, _message: Option<(&str, u64)>) {}
    /// Refresh the active goal counter without writing a transcript row.
    fn goal_status(&self, _goal: Option<(String, u32, Option<u32>)>) {}
    /// Replace the interactive plan; false retains append-only output.
    fn plan_status(&self, _plan: &ego_core::plan::Plan) -> bool {
        false
    }
    fn finish_plan(&self, _caps: Capabilities) {}
    fn begin_block(&self) {}
    fn settle_shell(&self) {}
    fn start_tool(&self, _item: ItemId, line: crate::render::Line) {
        self.note(&line.text());
    }
    fn update_tool(&self, _item: ItemId, _preview: Vec<crate::render::Line>) {}
    fn finish_tool(&self, _item: ItemId) {}
    fn clear_tools(&self) {}
    fn finish(&self) {}
}

/// The unchanged diagnostic adapter for non-interactive callers.
pub struct Stderr;

impl Diagnostics for Stderr {
    fn filter_notice(&self, message: &str) {
        let mut err = std::io::stderr();
        let raw = stderr_is_raw(&err);
        write_notice(
            &mut err,
            &format!("εgo filter: {message}"),
            None,
            raw,
            false,
        );
    }

    fn note(&self, message: &str) {
        note(message);
    }

    fn error(&self, message: &str) {
        stderr_error(message, false);
    }

    fn notice_block(&self, message: &str) {
        let mut err = std::io::stderr();
        let raw = stderr_is_raw(&err);
        write_note(&mut err, message, None, raw);
    }
}

/// The exclusive owner of the process's standard output.
///
/// One type, holding one lock, so "stdout is protocol-clean" is a property of
/// the program rather than a rule every call site has to remember. Diagnostics
/// cannot get here — [`note`] writes to stderr and takes no `Stdout`.
///
/// ## What happens when the reader walks away
///
/// `ego … --output jsonl | head -1` closes the read end of the pipe. Rust
/// ignores `SIGPIPE`, so the write comes back `EPIPE` rather than killing the
/// process, and [`EventSink::publish`] is infallible by design — `sink.rs`
/// says the CLI owns stdout and owns `RunTermination`, so this is the layer
/// that has to have an opinion.
///
/// The opinion is: **stop the run**. The first error is recorded, nothing
/// further is written (a broken pipe is not retried once per event for the
/// rest of the session), the turn is cancelled with [`CancelCause::Host`], and
/// the reason goes to stderr. The run ends as `Signalled(Term)` → exit 143.
///
/// The two alternatives were both worse. Restoring the default `SIGPIPE`
/// disposition — so `ego | head -1` dies the way `cat | head -1` does — kills
/// the process *between two writes*: the attempt in flight never settles, the
/// turn never records how it ended, and the session on disk stops mid-sentence
/// for a reason no reader can recover. And absorbing the error to keep running
/// bills somebody for a generation nobody will read, while being precisely the
/// "swallows both the transport error and the event" that `sink.rs` names as
/// the failure it avoids.
pub struct Stdout {
    inner: Mutex<Option<std::io::Stdout>>,
    no_color: bool,
    /// The first write that failed, kept so the run can report *why* it
    /// stopped rather than merely that it did.
    broken: Mutex<Option<String>>,
    last_diagnostic: Mutex<Option<String>>,
    cancel: CancelToken,
}

impl Stdout {
    pub fn new(cancel: CancelToken) -> Self {
        Self::with_no_color(cancel, false)
    }

    pub fn with_no_color(cancel: CancelToken, no_color: bool) -> Self {
        Stdout {
            inner: Mutex::new(Some(std::io::stdout())),
            no_color,
            broken: Mutex::new(None),
            last_diagnostic: Mutex::new(None),
            cancel,
        }
    }

    /// Write one line, or notice that the far end is gone.
    pub fn line(&self, text: &str) {
        self.emit(|out| writeln!(out, "{text}"));
    }

    /// Write without a newline, for streamed text — and for text that already
    /// ends in one, which is what clap's rendered help is.
    pub fn write(&self, text: &str) {
        self.emit(|out| write!(out, "{text}"));
    }

    /// The one place a write to stdout happens, and therefore the one place
    /// the reader walking away is noticed. Written once rather than at each
    /// call site: two copies of this would be two chances for one of them to
    /// keep writing after the pipe broke.
    fn emit(&self, write: impl FnOnce(&mut std::io::Stdout) -> std::io::Result<()>) {
        let mut held = self
            .inner
            .lock()
            .expect("a poisoned lock means a writer panicked mid-line");
        let Some(out) = held.as_mut() else {
            return;
        };
        let Err(err) = write(out).and_then(|()| out.flush()) else {
            return;
        };
        // Dropped, so no later write can be attempted: "stopped writing" is
        // enforced by no longer holding the handle.
        *held = None;
        let message = if err.kind() == ErrorKind::BrokenPipe {
            "stdout was closed by the reader".to_string()
        } else {
            format!("stdout could not be written: {err}")
        };
        note(&message);
        *self
            .broken
            .lock()
            .expect("a poisoned lock means a writer panicked mid-line") = Some(message);
        self.cancel.cancel(CancelCause::Host);
    }

    /// Report termination unless the event stream just printed the same cause.
    pub fn final_note(&self, message: &str, error: bool) {
        if self
            .last_diagnostic
            .lock()
            .expect("diagnostic lock")
            .as_deref()
            != Some(message)
        {
            if error {
                self.error(message);
            } else {
                self.note(message);
            }
        }
    }

    /// Why stdout stopped accepting writes, if it did.
    pub fn broken(&self) -> Option<String> {
        self.broken
            .lock()
            .expect("a poisoned lock means a writer panicked mid-line")
            .clone()
    }
}

impl Diagnostics for Stdout {
    fn startup_block(&self, message: &str) {
        let mut err = std::io::stderr();
        let raw = stderr_is_raw(&err);
        write_notice(&mut err, message, None, raw, false);
    }

    fn filter_notice(&self, message: &str) {
        Stderr.filter_notice(message);
    }

    fn note(&self, message: &str) {
        note(message);
        *self.last_diagnostic.lock().expect("diagnostic lock") = Some(message.to_owned());
    }

    fn error(&self, message: &str) {
        stderr_error(message, self.no_color);
        *self.last_diagnostic.lock().expect("diagnostic lock") = Some(message.to_owned());
    }

    fn notice_block(&self, message: &str) {
        Stderr.notice_block(message);
    }
}

impl TextOutput for Stdout {
    fn write(&self, text: &str) {
        Stdout::write(self, text);
    }

    fn line(&self, text: &str) {
        Stdout::line(self, text);
    }
}

/// How many finished tool calls the expand key retains.
const EXPANDABLE_CALLS: usize = 16;

/// Tool output shared with the terminal owner for nonblocking expansion.
#[derive(Default)]
pub(crate) struct ExpansionHistory(Mutex<VecDeque<String>>);

impl ExpansionHistory {
    pub(crate) fn remember(&self, detail: String) {
        let mut entries = self.0.lock().expect("expansion detail lock");
        if entries.len() == EXPANDABLE_CALLS {
            entries.pop_front();
        }
        entries.push_back(detail);
    }

    pub(crate) fn latest(&self) -> Option<String> {
        self.0
            .lock()
            .expect("expansion detail lock")
            .back()
            .cloned()
    }
}

/// Interactive text and diagnostics serialized into complete logical rows.
pub struct InteractiveOutput {
    inner: Mutex<SurfaceOutput>,
    /// Shared with the terminal owner's tool expansion action.
    details: Arc<ExpansionHistory>,
    caps: Capabilities,
}

impl InteractiveOutput {
    pub fn new(output: SurfaceOutput) -> Self {
        Self::with_capabilities(output, Capabilities::plain())
    }

    pub fn with_capabilities(output: SurfaceOutput, caps: Capabilities) -> Self {
        Self {
            details: Arc::clone(&output.details),
            inner: Mutex::new(output),
            caps,
        }
    }
}

impl Diagnostics for InteractiveOutput {
    fn terminal_capabilities(&self) -> Capabilities {
        self.caps
    }

    fn startup_detail(&self, _message: &str) {}

    fn startup_block(&self, message: &str) {
        self.line(message);
    }

    fn filter_notice(&self, message: &str) {
        let text = format!("εgo filter: {message}");
        let width = terminal_size::terminal_size().map(|(width, _)| usize::from(width.0));
        self.line(&wrap_notice(&text, width));
    }

    fn note(&self, message: &str) {
        let text = format!("{DISPLAY_NAME}: {message}");
        let width = terminal_size::terminal_size().map(|(width, _)| usize::from(width.0));
        self.line(&wrap_notice(&text, width));
    }

    fn error(&self, message: &str) {
        let width = terminal_size::terminal_size().map(|(width, _)| usize::from(width.0));
        let text = wrap_notice(&format!("{DISPLAY_NAME}: {message}"), width);
        self.line(&paint_error(&text, self.caps.coloured()));
    }

    fn side_notice(&self, message: &str) {
        let width = terminal_size::terminal_size().map(|(width, _)| usize::from(width.0));
        let text = wrap_notice(&format!("{DISPLAY_NAME}: {message}"), width);
        if self.caps.coloured() {
            self.line(&format!("\x1b[33m{text}\x1b[0m"));
        } else {
            self.line(&text);
        }
    }

    fn notice_block(&self, message: &str) {
        self.line(&format!("{DISPLAY_NAME}: {message}"));
    }

    fn tool_row(&self, rows: &str, detail: String) {
        {
            let mut output = self.inner.lock().expect("surface output lock");
            let _ = output.write_tool(rows);
        }
        self.details.remember(detail);
    }

    fn shell_row(&self, rows: &str, detail: String, live: crate::render::Line) {
        let _ = self
            .inner
            .lock()
            .expect("surface output lock")
            .write_shell(rows, live);
        self.details.remember(detail);
    }

    fn expand_last_tool(&self) {
        let detail = self.details.latest();
        match detail {
            Some(detail) => self.line(&detail),
            None => self.note("no tool call to expand yet"),
        }
    }
}

impl TextOutput for InteractiveOutput {
    fn write(&self, text: &str) {
        let _ = self.inner.lock().expect("surface output lock").write(text);
    }

    fn answer(&self, text: &str) {
        let mut output = self.inner.lock().expect("surface output lock");
        let _ = output.write_answer(text);
    }

    fn line(&self, text: &str) {
        let mut output = self.inner.lock().expect("surface output lock");
        let _ = output.begin_block();
        let _ = output.write(text);
        let _ = output.write("\n");
    }

    fn signal(&self, sequence: &str) {
        let _ = self
            .inner
            .lock()
            .expect("surface output lock")
            .signal(sequence);
    }

    fn live_retry(&self) -> bool {
        true
    }

    fn retry_status(&self, message: Option<(&str, u64)>) {
        self.inner
            .lock()
            .expect("surface output lock")
            .retry_status(message);
    }

    fn goal_status(&self, goal: Option<(String, u32, Option<u32>)>) {
        self.inner
            .lock()
            .expect("surface output lock")
            .goal_status(goal);
    }

    fn plan_status(&self, plan: &ego_core::plan::Plan) -> bool {
        self.inner
            .lock()
            .expect("surface output lock")
            .plan_status(plan)
    }

    fn finish_plan(&self, caps: Capabilities) {
        let plan = self.inner.lock().expect("surface output lock").take_plan();
        if let Some(plan) = plan {
            self.notice_block(&plan_block(&plan, caps));
        }
    }

    fn begin_block(&self) {
        let _ = self
            .inner
            .lock()
            .expect("surface output lock")
            .begin_block();
    }

    fn settle_shell(&self) {
        let _ = self
            .inner
            .lock()
            .expect("surface output lock")
            .settle_shell();
    }

    fn start_tool(&self, item: ItemId, line: crate::render::Line) {
        self.inner
            .lock()
            .expect("surface output lock")
            .start_tool(item, line);
    }

    fn update_tool(&self, item: ItemId, preview: Vec<crate::render::Line>) {
        self.inner
            .lock()
            .expect("surface output lock")
            .update_tool(item, preview);
    }

    fn finish_tool(&self, item: ItemId) {
        self.inner
            .lock()
            .expect("surface output lock")
            .finish_tool(item);
    }

    fn clear_tools(&self) {
        self.inner
            .lock()
            .expect("surface output lock")
            .clear_tools();
    }

    fn finish(&self) {
        let _ = self.inner.lock().expect("surface output lock").finish();
    }
}

/// A diagnostic. Always stderr, in every mode, with no exception — which is
/// why it does not take a [`Stdout`] and could not use one if it wanted to.
pub fn note(message: &str) {
    let mut err = std::io::stderr();
    let width = err
        .is_terminal()
        .then(terminal_size::terminal_size)
        .flatten()
        .map(|(width, _)| usize::from(width.0));
    let raw = stderr_is_raw(&err);
    write_note(&mut err, message, width, raw);
}

/// Plain human notices share the answer renderer's word and cell layout.
/// A missing terminal width keeps redirected diagnostics byte-for-byte intact.
pub(crate) fn wrap_notice(text: &str, width: Option<usize>) -> String {
    // Zero is an unmeasured surface width, not a one-cell terminal.
    let Some(width) = width.filter(|width| *width > 0) else {
        return text.to_owned();
    };
    text.split('\n')
        .flat_map(|line| {
            let indent = line.bytes().take_while(|byte| *byte == b' ').count();
            let prefix = " ".repeat(indent.min(width.saturating_sub(1)));
            crate::render::Line::plain(&line[indent..])
                .wrap(width.saturating_sub(prefix.len()).max(1))
                .into_iter()
                .map(move |row| format!("{prefix}{}", row.text()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Layout before painting: ANSI bytes must never participate in notice wrapping.
pub(crate) fn plan_block(plan: &ego_core::plan::Plan, caps: Capabilities) -> String {
    use crate::render::Line;
    use crate::render::style::{Palette, Style};
    use ego_core::plan::StepStatus;

    if plan.steps.is_empty() {
        return "Worklist cleared".into();
    }
    let completed = plan
        .steps
        .iter()
        .filter(|step| step.status == StepStatus::Completed)
        .count();
    let mut rows = vec![format!("Worklist {completed}/{}", plan.steps.len())];
    for step in &plan.steps {
        let (symbol, colour) = match step.status {
            StepStatus::Completed => ("✓", Palette::ADDED_FG),
            StepStatus::InProgress => ("▶", Palette::CODE),
            StepStatus::Pending => ("○", Palette::GUTTER_FG),
            StepStatus::Blocked => ("!", Palette::ERROR),
            StepStatus::Waiting => ("…", Palette::GUTTER_FG),
            StepStatus::Cancelled => ("×", Palette::GUTTER_FG),
        };
        // A step is one logical row even when its text contains line breaks.
        let text = ego_core::permit::terminal_safe(
            &step.text.split_whitespace().collect::<Vec<_>>().join(" "),
        );
        let mut row = Line::styled(symbol, Style::fg(colour));
        row.push(crate::render::Span::plain(format!(" {text}")));
        if matches!(step.status, StepStatus::Waiting | StepStatus::Blocked)
            && let Some(reason) = &step.reason
        {
            let reason = ego_core::permit::terminal_safe(
                &reason.split_whitespace().collect::<Vec<_>>().join(" "),
            );
            row.push(crate::render::Span::plain(format!(" — {reason}")));
        }
        rows.extend(
            row.wrap_hanging(caps.width, 2)
                .into_iter()
                .map(|row| row.render(caps.depth)),
        );
    }
    rows.join("\n")
}

fn stderr_error(message: &str, no_color: bool) {
    let mut err = std::io::stderr();
    let environment = crate::render::caps::Environment::read();
    let terminal = crate::render::caps::Terminal {
        stdout_is_terminal: err.is_terminal(),
        ..crate::render::caps::Terminal::from_process(no_color, &environment)
    };
    let caps = Capabilities::of(&terminal);
    let width = err
        .is_terminal()
        .then(terminal_size::terminal_size)
        .flatten()
        .map(|(width, _)| usize::from(width.0));
    let raw = stderr_is_raw(&err);
    write_diagnostic(&mut err, message, width, raw, caps.coloured());
}

fn stderr_is_raw(err: &std::io::Stderr) -> bool {
    err.is_terminal() && crossterm::terminal::is_raw_mode_enabled().unwrap_or(false)
}

fn write_note(err: impl Write, message: &str, width: Option<usize>, raw: bool) {
    write_diagnostic(err, message, width, raw, false);
}

fn paint_error(text: &str, coloured: bool) -> String {
    if coloured {
        format!("\x1b[31m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn write_diagnostic(
    err: impl Write,
    message: &str,
    width: Option<usize>,
    raw: bool,
    coloured: bool,
) {
    write_notice(
        err,
        &format!("{DISPLAY_NAME}: {message}"),
        width,
        raw,
        coloured,
    );
}

fn write_notice(
    mut err: impl Write,
    message: &str,
    width: Option<usize>,
    raw: bool,
    coloured: bool,
) {
    // A closed diagnostic channel must not replace a report with a crash.
    let text = paint_error(&wrap_notice(message, width), coloured);
    if raw {
        // Raw mode disables the tty's LF-to-CRLF translation, including wrapped rows.
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        let _ = write!(err, "{text}\r\n");
    } else {
        let _ = writeln!(err, "{text}");
    }
}

/// The one sentence every empty listing says: what is missing, and the command
/// that would add the first entry.
///
/// A listing that exits 0 having written nothing at all is indistinguishable,
/// to the person who ran it, from one that is broken. It is a *diagnostic*
/// rather than a row because stdout belongs to the row contracts — `config ls`
/// and `rules ls` have their empty text output fixed by their ADRs, and a
/// prose line on stdout would corrupt every reader of the tab-separated shape.
pub fn empty_listing(missing: &str, add_with: &str) -> String {
    format!("{missing}; see '{add_with} --help' to add an entry")
}

/// Human completion notice. The model and evidence store retain full output.
/// Keep one turn's outcome block short even when many processes finish at once.
pub(crate) fn background_exec_notice(
    snapshots: &[&ego_core::permit::DetachedExecSnapshot],
) -> String {
    use ego_core::permit::DetachedExecOutcome;

    let failures = snapshots
        .iter()
        .filter(|snapshot| {
            !matches!(
                snapshot.outcome,
                Some(DetachedExecOutcome::Exited { code: 0, .. })
            )
        })
        .count();
    format!(
        "Background commands: {} settled, {failures} not successful.",
        snapshots.len()
    )
}

pub(crate) struct JsonDiagnosticSink;

impl EventSink for JsonDiagnosticSink {
    fn publish(&self, event: &PublicEvent, _state: &SessionState) {
        match event {
            PublicEvent::FilterNotice { text, .. } => Stderr.filter_notice(text),
            PublicEvent::SkillSafety {
                status,
                location,
                reason,
                ..
            } => Stderr.skill_safety(*status, location, reason),
            _ => {}
        }
    }
}

/// The live view of a run: one `PublicEvent` per line, as it happens.
///
/// `CLI.md`  says *live*, and the only way a sink can be live is to write
/// on `publish` — which is what this does, flushing every line, so a consumer
/// reading a pipe sees an event before the turn that produced it has ended.
pub struct JsonlSink<'a> {
    out: &'a Stdout,
}

impl<'a> JsonlSink<'a> {
    pub fn new(out: &'a Stdout) -> Self {
        JsonlSink { out }
    }
}

impl EventSink for JsonlSink<'_> {
    fn publish(&self, event: &PublicEvent, _state: &SessionState) {
        match serde_json::to_string(event) {
            Ok(line) => self.out.line(&line),
            // An event that cannot be serialised is a defect in the schema,
            // not in the pipe, and it is reported rather than dropped —
            // `sink.rs`: absorbing a transport error is not the same as
            // discarding the event that hit it.
            Err(err) => note(&format!("an event could not be serialised: {err}")),
        }
    }
}

/// The two terminal consumers share one failure/continuation contract. Keep the
/// diagnostic scoped to its turn: session-wide error history can name a prior
/// failure after a later stream ends without an error event.
#[derive(Default)]
pub(crate) struct ProviderTurnNotices(Mutex<HashMap<TurnId, String>>);

/// How a failed turn ended, and the last error it published.
pub(crate) struct TurnFailure {
    exit_reason: ego_core::event::domain::ExitReason,
    cause: Option<String>,
}

impl TurnFailure {
    pub(crate) fn provider_notice(&self) -> Option<String> {
        (self.exit_reason == ego_core::event::domain::ExitReason::Provider).then(|| {
            format!(
                "{}; send a new prompt to continue",
                self.cause
                    .as_deref()
                    .unwrap_or("the provider response failed")
            )
        })
    }

    /// The message of a refused turn: a retry of the same request repeats it.
    pub(crate) fn refusal(&self) -> Option<String> {
        refused(false, self.exit_reason).then(|| {
            self.cause
                .clone()
                .unwrap_or_else(|| "the turn was refused".to_owned())
        })
    }
}

/// A turn that the request itself made fail (preflight gap, invalid request,
/// policy). Unlike a provider failure, waking the session again repeats it.
pub(crate) fn refused(ok: bool, exit_reason: ego_core::event::domain::ExitReason) -> bool {
    use ego_core::event::domain::ExitReason;
    !ok && matches!(exit_reason, ExitReason::Usage | ExitReason::AuthExpired)
}

impl ProviderTurnNotices {
    /// The failure of a turn, once, at its completion.
    pub(crate) fn failure(&self, event: &PublicEvent) -> Option<TurnFailure> {
        observe_turn_failure(&mut self.0.lock().expect("turn diagnostic lock"), event)
    }
}

fn observe_turn_failure(
    causes: &mut HashMap<TurnId, String>,
    event: &PublicEvent,
) -> Option<TurnFailure> {
    match event {
        PublicEvent::Error { turn, message, .. } => {
            causes.insert(*turn, ego_core::permit::terminal_safe(message));
            None
        }
        PublicEvent::ProviderRetrying { turn, .. } => {
            causes.remove(turn);
            None
        }
        PublicEvent::TurnCompleted {
            turn,
            ok,
            exit_reason,
        } => {
            let cause = causes.remove(turn);
            (!*ok).then_some(TurnFailure {
                exit_reason: *exit_reason,
                cause,
            })
        }
        _ => None,
    }
}

/// The default text mode: line-oriented, closer to a Unix tool than a TUI
/// (`SPEC.md` , `ARCHITECTURE.md` ).
///
/// Assistant text is written as it streams, with no line of its own, so
/// `ego run "…" > answer.txt` contains the answer and nothing else. Everything
/// that is *about* the run rather than *of* it — tool calls, errors — goes to
/// stderr, for the same reason a progress bar does.
pub struct TextSink<'a> {
    out: &'a dyn TextOutput,
    quiet: bool,
    text: Mutex<Streaming>,
    capabilities: Capabilities,
    /// Remembers which MCP attention notes earlier launches already showed.
    attention: Option<crate::mcp_attention::AttentionLedger>,
}

struct StartedCall {
    name: String,
    args: String,
}

/// The state of the answer currently being written.
struct Streaming {
    answer: Answer,
    tools: tool_row::ToolRows,
    open: bool,
    provider_causes: HashMap<TurnId, String>,
    ceiling: Option<(CeilingEffect, RateSource)>,
    calls: HashMap<ItemId, StartedCall>,
    retry_cause: Option<String>,
    goal: Option<ego_core::goal::GoalRecord>,
    turn_started: HashMap<TurnId, Instant>,
    edited_lines: HashMap<TurnId, ego_core::permit::LineChange>,
    last_cache: Option<(ego_core::generator::attempt::CachePrefix, bool)>,
}

impl<'a> TextSink<'a> {
    pub fn set_workspace(&self, workspace: Option<&std::path::Path>) {
        let mut text = self.text.lock().expect("text sink lock");
        text.answer.set_workspace(workspace);
        text.tools.set_workspace(workspace);
    }

    pub fn new(
        out: &'a dyn TextOutput,
        quiet: bool,
        capabilities: Capabilities,
        workspace: Option<&std::path::Path>,
    ) -> Self {
        TextSink {
            out,
            quiet,
            text: Mutex::new(Streaming {
                answer: Answer::new(capabilities, workspace),
                tools: tool_row::ToolRows::new(workspace),
                open: false,
                provider_causes: HashMap::new(),
                ceiling: None,
                calls: HashMap::new(),
                retry_cause: None,
                goal: None,
                turn_started: HashMap::new(),
                edited_lines: HashMap::new(),
                last_cache: None,
            }),
            capabilities,
            attention: None,
        }
    }

    /// Show each MCP attention note once per server instead of at every launch.
    #[must_use]
    pub(crate) fn with_attention_ledger(
        mut self,
        ledger: crate::mcp_attention::AttentionLedger,
    ) -> Self {
        self.attention = Some(ledger);
        self
    }

    /// Compare reduced goal facts, not provider prose, at the live output boundary.
    /// One path renders set/update, admitted continuation and stop receipts.
    fn goal_receipts(&self, output: &mut Streaming, event: &PublicEvent, state: &SessionState) {
        use ego_core::goal::{GoalOwner, GoalState};
        let previous = &output.goal;
        let current = state.goal.as_ref();
        let updated_by_tool = matches!(event, PublicEvent::ItemCompleted {
            item, kind: ItemKind::Tool, ok: true, ..
        } if state.items.get(item)
            .is_some_and(|item| item.tool_name.as_deref() == Some("goal")));
        if previous.as_ref() == current && !updated_by_tool {
            return;
        }
        self.out.goal_status(
            current
                .filter(|goal| goal.state == GoalState::Active)
                .map(|goal| {
                    (
                        goal.objective.clone(),
                        goal.continuation_turns,
                        goal.continuation_budget,
                    )
                }),
        );
        if let Some(goal) = current {
            let prior = previous.as_ref().filter(|prior| prior.id == goal.id);
            let mut receipts = Vec::new();
            if prior
                .is_none_or(|prior| prior.objective != goal.objective || prior.owner != goal.owner)
                || updated_by_tool
            {
                let owner = match goal.owner {
                    GoalOwner::Operator => "operator",
                    GoalOwner::Automated => "automated",
                    GoalOwner::Check => "check",
                };
                receipts.push(format!("Goal ({owner}): {}", goal.objective));
            }
            let allowance = goal.continuation_budget.map(|n| n.to_string());
            if prior.is_some_and(|prior| prior.continuation_turns < goal.continuation_turns) {
                let turn = allowance.as_ref().map_or_else(
                    || format!("Goal turn {}", goal.continuation_turns),
                    |limit| format!("Goal turn {} of {limit}", goal.continuation_turns),
                );
                receipts.push(turn);
            }
            if let Some(dependency) = &goal.waiting_on
                && prior.and_then(|prior| prior.waiting_on.as_ref()) != Some(dependency)
            {
                receipts.push(format!("Goal waiting: {} — {dependency}. It continues when new input or completion evidence arrives.", goal.objective));
            }
            if goal.state == GoalState::Blocked
                && prior.is_some_and(|prior| prior.state == GoalState::Active)
                && let Some(reason) = &goal.blocker_reason
                && goal.check_stop.is_none()
            {
                receipts.push(format!("Goal stopped: {} — needs operator: {reason}. Inspect the goal with '/goal show'.", goal.objective));
            }
            if goal.state == GoalState::Achieved
                && prior.is_some_and(|prior| prior.state == GoalState::Active)
            {
                receipts.push(format!("Goal achieved: {}", goal.objective));
            }
            if let Some(reason) = &goal.check_stop
                && prior.is_none_or(|prior| prior.check_stop.as_ref() != Some(reason))
            {
                if goal.state == GoalState::Active
                    && reason == "waiting for user after blocked progress"
                {
                    receipts.push(format!(
                        "Goal paused, waiting for you: {}. It continues after your reply.",
                        goal.objective
                    ));
                } else if let Some(dependency) = goal_wait_reason(goal) {
                    if prior.and_then(goal_wait_reason).is_none() {
                        receipts.push(format!(
                            "Goal waiting: {} — {dependency}. It continues when new input or completion evidence arrives.",
                            goal.objective
                        ));
                    }
                } else {
                    let mut receipt = format!("Goal stopped: {} — {reason}", goal.objective);
                    if goal.continuation_turns > 0 {
                        receipt.push_str(&allowance.as_ref().map_or_else(
                            || format!("; turns {}", goal.continuation_turns),
                            |limit| format!("; turns {}/{limit}", goal.continuation_turns),
                        ));
                    }
                    if let Some(condition) = &goal.blocker_reason {
                        receipt.push_str(&format!("; last unmet condition: {condition}"));
                    }
                    receipt.push_str(". Inspect the goal with '/goal show'.");
                    if goal.owner == ego_core::goal::GoalOwner::Automated
                        && goal.state == GoalState::Active
                        && goal
                            .continuation_budget
                            .is_some_and(|limit| goal.continuation_turns >= limit)
                    {
                        receipt.push_str(" Resume with '/goal resume' or 'ego resume ID --goal-operation resume', then submit a work prompt.");
                    }
                    receipts.push(receipt);
                }
            }
            for receipt in receipts {
                self.finish_output(output);
                self.out.note(&receipt);
            }
        }
        output.goal = current.cloned();
    }

    /// What an operator has to be told about the ceiling they asked for, and
    /// `None` when the flag does exactly what its spelling says.
    ///
    /// Two of [`CeilingEffect`]'s three values are a flag that behaves
    /// differently from how it reads, and `CLI.md`  spells `--budget` as a
    /// **hard cap**: `Inapplicable` is not a cap at all, and a clamped `Binds`
    /// caps at a figure nobody typed. Both are already on
    /// [`PublicEvent::MeteringSelected`] for `--output json/jsonl`; this is the
    /// same fact for the operator who did not ask for a machine-readable
    /// stream, and without it the default mode is exactly the "silently vacuous
    /// flag" that event's own doc says is not acceptable.
    ///
    /// Money is rendered `{amount}{currency}` — the spelling `--budget` itself
    /// accepts — so the figure quoted back can be retyped.
    fn ceiling_note(effect: &CeilingEffect, rates: &RateSource) -> Option<String> {
        let table_risk = match (effect, rates) {
            (CeilingEffect::Binds { .. }, RateSource::Table { revision }) => Some(format!(
                "this budget is enforced using a cached third-party pricing table ({revision}); \
                 stale rates can make the ceiling too low or let the real provider charge exceed it",
                revision = revision.0
            )),
            _ => None,
        };
        match effect {
            CeilingEffect::None => None,
            CeilingEffect::Binds {
                clamped_from: None, ..
            } => table_risk,
            CeilingEffect::Binds {
                limit,
                clamped_from: Some(asked),
            } => {
                let clamp = format!(
                    "the budget of {}{} was reduced to {}{} by a system ceiling",
                    asked.amount, asked.currency, limit.amount, limit.currency
                );
                Some(match table_risk {
                    Some(risk) => format!("{clamp}; {risk}"),
                    None => clamp,
                })
            }
            // A token budget is unaffected and constrains such a row exactly as
            // it constrains any other, which is what the operator should reach
            // for — so the note says so rather than only reporting the loss.
            CeilingEffect::Inapplicable { limit, metering } => Some(format!(
                "the budget of {}{} does not bind this model: it is {}, so no \
                 monetary ceiling can reach it and the run continues until the \
                 provider refuses. A token budget such as `--budget 400k` still \
                 applies",
                limit.amount,
                limit.currency,
                match metering {
                    MeteringKind::Subscription => "paid for by a subscription",
                    MeteringKind::Unmetered => "not metered — a daemon serving its own weights",
                    // Unreachable as the gate builds it, and phrased rather
                    // than panicked: a diagnostic that aborts the run it was
                    // meant to explain is worse than a vague diagnostic.
                    MeteringKind::Currency => "metered in a currency this ceiling cannot bind",
                }
            )),
        }
    }

    /// Draw whatever is still held back, and end the line if one is open.
    ///
    /// Called at the end of a run and before every diagnostic. On a screen the
    /// first half matters as much as the second: a tool note is about to appear
    /// on stderr, and prose the model finished before calling that tool should
    /// be on the screen *above* the note rather than after it.
    pub fn finish(&self) {
        let mut text = self
            .text
            .lock()
            .expect("a poisoned lock means a writer panicked mid-line");
        self.finish_output(&mut text);
    }

    fn finish_output(&self, text: &mut Streaming) {
        self.finish_text(text);
        text.tools.separate();
        self.out.settle_shell();
    }

    fn finish_text(&self, text: &mut Streaming) {
        text.answer
            .resize(self.capabilities.with_current_width().width);
        let rest = text.answer.finish();
        if !rest.is_empty() {
            text.tools.separate();
            self.out.answer(&rest);
            text.open = !rest.ends_with('\n');
        }
        if text.open {
            self.out.line("");
            text.open = false;
        }
    }

    fn stream(&self, text: &mut Streaming, delta: &str) {
        text.answer
            .resize(self.capabilities.with_current_width().width);
        let ready = text.answer.push(delta);
        if ready.is_empty() {
            return;
        }
        text.tools.separate();
        self.out.answer(&ready);
        text.open = !ready.ends_with('\n');
    }
}

impl EventSink for TextSink<'_> {
    fn wants_exec_progress(&self) -> bool {
        self.capabilities.on_screen() && !self.quiet
    }

    fn exec_progress(&self, item: ItemId, _elapsed: std::time::Duration, output: &[u8]) {
        let text = String::from_utf8_lossy(output);
        let mut preview: Vec<_> = text
            .lines()
            .rev()
            .take(tool_row::PREVIEW_LINES)
            .map(|row| crate::render::Line::plain(ego_core::permit::terminal_safe(row)))
            .collect();
        preview.reverse();
        self.out.update_tool(item, preview);
    }

    fn cache_observed(
        &self,
        prefix: &ego_core::generator::attempt::CachePrefix,
        usage: Option<ego_core::state::Usage>,
    ) {
        if !self.capabilities.on_screen() || self.quiet {
            return;
        }
        let mut output = self.text.lock().expect("text sink lock");
        let last = &mut output.last_cache;
        let Some(usage) = usage.filter(|usage| {
            usage.cache_read_tokens > 0
                || usage.uncached_input_tokens > 0
                || usage.cache_write_tokens > 0
                || usage.cache_write_extended_tokens > 0
        }) else {
            if last
                .as_ref()
                .is_some_and(|(previous, _)| previous != prefix)
            {
                *last = None;
            }
            return;
        };
        let hit = usage.cache_read_tokens > 0;
        let probable_loss = last
            .as_ref()
            .is_some_and(|(previous, hit_before)| previous == prefix && *hit_before && !hit);
        *last = Some((prefix.clone(), hit));
        if probable_loss {
            self.finish_output(&mut output);
            self.out.note("cache reuse was reported on an earlier request with the same marked input, but not this one; cached entries may have expired or changed at the provider");
        }
    }

    fn publish(&self, event: &PublicEvent, state: &SessionState) {
        let mut output = self.text.lock().expect("text sink lock");
        let provider_notice = observe_turn_failure(&mut output.provider_causes, event)
            .and_then(|failure| failure.provider_notice());
        if matches!(event, PublicEvent::TurnCompleted { .. }) {
            self.out.clear_tools();
        }
        self.goal_receipts(&mut output, event, state);
        if matches!(event, PublicEvent::TurnCompleted { .. }) {
            self.finish_output(&mut output);
            if !self.quiet {
                self.out.finish_plan(self.capabilities.with_current_width());
            }
        }
        // Only adjacent completed top-level exec calls share the live row.
        // Prose settles through write_answer/begin_block when it becomes visible;
        // do not acquire the surface lock a second time for every streamed delta.
        if matches!(
            event,
            PublicEvent::TurnStarted { .. } | PublicEvent::TurnCompleted { .. }
        ) || matches!(event, PublicEvent::ItemStarted { kind: ItemKind::Tool, name: Some(name), .. } if name != "exec")
        {
            self.out.settle_shell();
        }
        if self.capabilities.on_screen()
            && self.out.live_retry()
            && matches!(
                event,
                PublicEvent::ItemStarted { .. }
                    | PublicEvent::ItemDelta { .. }
                    | PublicEvent::TurnCompleted { .. }
            )
        {
            self.out.retry_status(None);
            if let Some(cause) = output.retry_cause.take()
                && provider_notice.is_none()
            {
                self.finish_output(&mut output);
                let failed = matches!(event, PublicEvent::TurnCompleted { ok: false, .. });
                let cancelled = matches!(
                    event,
                    PublicEvent::TurnCompleted {
                        exit_reason: ego_core::event::domain::ExitReason::Cancelled(_),
                        ..
                    }
                );
                let colour = if failed {
                    crate::render::style::Palette::ERROR
                } else {
                    crate::render::style::Palette::ADDED_FG
                };
                let style = crate::render::style::Style::fg(colour);
                let capabilities = self.capabilities.with_current_width();
                let mut receipt = crate::render::Line::of(vec![crate::render::Span::new(
                    format!("{DISPLAY_NAME}: "),
                    style,
                )]);
                if !cancelled {
                    receipt.push(crate::render::Span::new(
                        cause,
                        if failed { style } else { style.strike() },
                    ));
                    receipt.push(crate::render::Span::new(" — ", style));
                }
                receipt.push(crate::render::Span::new(
                    if cancelled {
                        "retry cancelled"
                    } else if failed {
                        "retry failed"
                    } else {
                        "retry succeeded"
                    },
                    style,
                ));
                let receipt = receipt
                    .wrap(capabilities.width)
                    .into_iter()
                    .map(|line| line.render(capabilities.depth))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.out.line(&receipt);
            }
        }
        if matches!(
            event,
            PublicEvent::TurnStarted { .. }
                | PublicEvent::ItemCompleted {
                    kind: ItemKind::AgentMessage,
                    ..
                }
        ) {
            self.finish_output(&mut output);
        }
        match event {
            PublicEvent::TurnStarted { turn } if self.capabilities.on_screen() => {
                output.turn_started.insert(*turn, Instant::now());
            }
            PublicEvent::TurnCompleted {
                turn,
                ok,
                exit_reason,
            } if self.capabilities.on_screen() => {
                let started = output.turn_started.remove(turn);
                let lines = output.edited_lines.remove(turn);
                if let Some(started) = started
                    && state.turns.contains_key(turn)
                    && (!self.quiet || provider_notice.is_some())
                    && (*exit_reason != ego_core::event::domain::ExitReason::ContextOverflow
                        || provider_notice.is_some())
                {
                    self.finish_output(&mut output);
                    let elapsed = tool_row::duration(started.elapsed());
                    let clock = jiff::Zoned::now().strftime("%-I:%M %p").to_string();
                    let outcome = if *ok { "done" } else { "stopped" };
                    use crate::render::{Line, Palette, Span, Style};
                    let mut row =
                        Line::plain(format!("Turn elapsed {elapsed} · {outcome} {clock}"));
                    if let Some(lines) = lines {
                        row.push(Span::plain(" · tracked edits "));
                        row.push(Span::new(
                            format!("+{}", lines.added),
                            Style::fg(Palette::ADDED_FG),
                        ));
                        row.push(Span::plain(" "));
                        row.push(Span::new(
                            format!("-{}", lines.removed),
                            Style::fg(Palette::REMOVED_FG),
                        ));
                    }
                    if let Some(notice) = provider_notice {
                        let capabilities = self.capabilities.with_current_width();
                        let mut diagnostic = Line::plain(format!("{DISPLAY_NAME}: "));
                        for span in row.spans {
                            diagnostic.push(span);
                        }
                        diagnostic.push(Span::plain(" · "));
                        diagnostic.push(Span::new(notice, Style::fg(Palette::ERROR)));
                        let rendered = diagnostic
                            .wrap(capabilities.width)
                            .into_iter()
                            .map(|line| line.render(capabilities.depth))
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.out.line(&rendered);
                    } else {
                        self.out.note(&row.render(self.capabilities.depth));
                    }
                }
            }
            PublicEvent::PlanUpdated { .. } if !self.quiet => {
                self.finish_output(&mut output);
                if !self.out.plan_status(&state.plan) {
                    self.out.notice_block(&plan_block(
                        &state.plan,
                        self.capabilities.with_current_width(),
                    ));
                }
            }
            PublicEvent::SessionStarted { mcp_errors, .. } => {
                if mcp_errors.is_empty() {
                    if let Some(ledger) = &self.attention {
                        ledger.unseen(&[]);
                    }
                } else {
                    self.finish_output(&mut output);
                    if self.capabilities.on_screen() {
                        let fresh = match &self.attention {
                            Some(ledger) => ledger.unseen(mcp_errors),
                            None => mcp_errors.clone(),
                        };
                        if !fresh.is_empty() {
                            self.out
                                .startup_block(&crate::mcp_attention::startup_notice(
                                    mcp_errors,
                                    self.capabilities.with_current_width().width,
                                ));
                        }
                    } else {
                        for error in mcp_errors {
                            self.out.note(error);
                        }
                    }
                }
            }
            // `AgentMessage` and not "either message kind": stdout is the
            // answer, and a user prompt is what the caller already typed. It
            // never arrives as a delta anyway — `UserPrompt` projects to one
            // `ItemCompleted` — so this narrowing describes the stream rather
            // than filtering it.
            PublicEvent::ItemDelta {
                kind: ItemKind::AgentMessage,
                text,
                ..
            } => self.stream(&mut output, text),
            // The terminal owner already printed this command and its output.
            PublicEvent::ItemStarted {
                kind: ItemKind::Tool,
                name: Some(name),
                ..
            } if name == "owner_shell" => {}
            PublicEvent::ItemStarted {
                kind: ItemKind::Tool,
                name,
                ..
            } if self.quiet || name.as_deref() == Some(ego_core::question::ASK_QUESTION_TOOL) => {
                self.finish_text(&mut output);
            }
            // Show the unresolved request without inventing an outcome; completion
            // replaces it with the existing compact receipt.
            // `ask_question` gets none: the selector already shows the
            // question as prompt and options, and a row would repeat the call's
            // JSON after the answer.
            PublicEvent::ItemStarted {
                kind: ItemKind::Tool,
                item,
                name: Some(name),
                text,
                ..
            } if !self.quiet && name != ego_core::question::ASK_QUESTION_TOOL => {
                {
                    self.finish_text(&mut output);
                }
                if (self.capabilities.on_screen() || name == "exec")
                    && tool_row::can_show_request(name, text.as_deref().unwrap_or(""))
                {
                    self.out.start_tool(
                        *item,
                        tool_row::running(
                            name,
                            text.as_deref().unwrap_or(""),
                            self.capabilities.with_current_width(),
                        ),
                    );
                }
                output.calls.insert(
                    *item,
                    StartedCall {
                        name: name.clone(),
                        args: text.clone().unwrap_or_default(),
                    },
                );
            }
            PublicEvent::ItemCompleted {
                kind: ItemKind::Tool,
                turn,
                item,
                ok,
                text,
            } if !self.quiet => {
                if *ok
                    && self.capabilities.on_screen()
                    && let Some(change) = state
                        .items
                        .get(item)
                        .and_then(|item| item.tool_result.as_ref())
                        .and_then(|result| result.line_change())
                {
                    let lines = &mut output.edited_lines;
                    let total = lines.entry(*turn).or_insert(ego_core::permit::LineChange {
                        added: 0,
                        removed: 0,
                    });
                    total.added = total.added.saturating_add(change.added);
                    total.removed = total.removed.saturating_add(change.removed);
                }
                let started = output.calls.remove(item);
                if let Some(started) = started {
                    self.out.finish_tool(*item);
                    self.finish_text(&mut output);
                    let reissue = state
                        .items
                        .get(item)
                        .and_then(|item| item.tool_result.as_ref())
                        .is_some_and(|result| result.reissue_after_grant());
                    let write_result = state
                        .items
                        .get(item)
                        .and_then(|item| item.tool_result.as_ref())
                        .filter(|_| {
                            !reissue
                                && matches!(
                                    started.name.rsplit(" › ").next(),
                                    Some("write" | "edit")
                                )
                        });
                    if let Some(result) = write_result {
                        let result_text = result.model_text();
                        let call = Finished {
                            name: &started.name,
                            args: &started.args,
                            ok: *ok,
                            result: &result_text,
                            result_blocks: Some(&result.content),
                            timing: state.items.get(item).and_then(|item| item.tool_timing),
                            before_image: None,
                        };
                        for record in output.tools.record_writes(
                            &call,
                            result.file_writes(),
                            self.capabilities.with_current_width(),
                        ) {
                            self.out.tool_row(&record.rows, record.detail);
                        }
                    } else {
                        let record = if reissue {
                            tool_row::ToolRows::record_reissue
                        } else {
                            tool_row::ToolRows::record
                        };
                        let record = record(
                            &mut output.tools,
                            &Finished {
                                name: &started.name,
                                args: &started.args,
                                ok: *ok,
                                result: text.as_deref().unwrap_or(""),
                                result_blocks: state
                                    .items
                                    .get(item)
                                    .and_then(|item| item.tool_result.as_ref())
                                    .map(|result| result.content.as_slice()),
                                timing: state.items.get(item).and_then(|item| item.tool_timing),
                                before_image: None,
                            },
                            self.capabilities.with_current_width(),
                        );
                        if self.capabilities.on_screen()
                            && let Some(live) = record.shell_progress
                        {
                            self.out.shell_row(&record.rows, record.detail, live);
                        } else {
                            self.out.tool_row(&record.rows, record.detail);
                        }
                    }
                }
            }
            // The durable anomaly still records unknown cost. Only a known
            // absence of a monetary ceiling makes its cap warning irrelevant.
            // An unknown ceiling keeps the warning; quiet mode does not hide
            // a configured cap that cannot protect the owner.
            PublicEvent::SkillSafety {
                status,
                location,
                reason,
                ..
            } => {
                self.finish_output(&mut output);
                self.out.skill_safety(*status, location, reason);
            }
            PublicEvent::FilterNotice { text, .. } => {
                self.finish_output(&mut output);
                self.out.filter_notice(text);
            }
            PublicEvent::CostAnomaly {
                model,
                estimated_upper_bound,
                cause,
                ..
            } => {
                let uncapped = matches!(output.ceiling.as_ref(), Some((CeilingEffect::None, _)));
                if !uncapped {
                    self.finish_output(&mut output);
                    self.out.note(&ego_core::public::cost_anomaly_message(
                        model,
                        estimated_upper_bound.as_ref(),
                        *cause,
                    ));
                }
            }
            PublicEvent::MeteringSelected { ceiling, rates, .. } => {
                let last = &mut output.ceiling;
                // Announced on *change*, not once: the event is per-generation
                // because a fallback chain can switch rows mid-turn, and a
                // switch from a metered row to an unmetered one changes whether
                // the budget binds. Repeating the identical warning for every
                // generation of a long run would be noise; dropping the second
                // one when it says something new would be the original bug.
                if last.as_ref() == Some(&(ceiling.clone(), rates.clone())) {
                    return;
                }
                let message = Self::ceiling_note(ceiling, rates);
                *last = Some((ceiling.clone(), rates.clone()));

                if let Some(message) = message {
                    self.finish_output(&mut output);
                    self.out.note(&message);
                }
            }
            PublicEvent::ProviderRetry {
                attempt,
                limit,
                delay_ms,
                capacity,
                cause,
                recovery_remaining_ms,
                ..
            } if !self.quiet || recovery_remaining_ms.is_some() => {
                self.finish_output(&mut output);
                let counter = if let Some(remaining) = recovery_remaining_ms {
                    format!(
                        "attempt {attempt}, recovery horizon {:.0}s; retry now: /retry or Meta-r",
                        *remaining as f64 / 1_000.0
                    )
                } else {
                    format!("attempt {attempt}/{limit}")
                };
                let (problem, at) = if *capacity {
                    let next =
                        jiff::Zoned::now().saturating_add(jiff::SignedDuration::from_millis(
                            i64::try_from(*delay_ms).unwrap_or(i64::MAX),
                        ));
                    (
                        "provider at capacity",
                        format!(" at {}", next.strftime("%-I:%M:%S %p")),
                    )
                } else {
                    ("connection problem", String::new())
                };
                let message = format!(
                    "{cause} — {problem}, retrying in {:.1}s{at} ({counter})",
                    *delay_ms as f64 / 1_000.0
                );
                if self.capabilities.on_screen() && self.out.live_retry() {
                    output.retry_cause = Some(cause.clone());
                    self.out.retry_status(Some((&message, *delay_ms)));
                } else {
                    self.out.note(&message);
                }
            }
            PublicEvent::Error { message, .. }
                if state
                    .goal
                    .as_ref()
                    .and_then(|goal| goal.check_stop.as_deref())
                    == Some(message.as_str()) => {}
            PublicEvent::Error { message, kind, .. } => {
                self.finish_output(&mut output);
                if self.capabilities.on_screen()
                    && self.out.live_retry()
                    && *kind == ego_core::generator::types::ErrorKind::Transient
                {
                    output.retry_cause = Some(message.clone());
                    self.out.retry_status(Some((message, 0)));
                } else {
                    self.out.error(message);
                }
            }
            _ => {}
        }
    }
}

/// The occupancy half of §4.1's result, present only when something reported
/// it. An absent key says "nobody has told us"; a zero would say the context
/// is empty.
#[derive(Debug, Serialize)]
pub struct ContextReport {
    pub used_tokens: u64,
    pub provenance: OccupancyProvenance,
}

/// The single object `--output json` writes at completion (`CLI.md` ).
///
/// `ok` and `exit_reason` are both read off one [`RunTermination`], so they
/// cannot disagree — §4.2's "one error field" rule, and the Claude
/// `subtype:"success"` + `is_error:true` contradiction it was written against.
/// `usage` and `cost` are `SessionState`'s own values, serialised rather than
/// rebuilt: the four priced categories and the `unstarted|known|unknown` state
/// are contracts core already owns.
#[derive(Debug, Serialize)]
pub struct Report {
    pub v: u32,
    pub session: SessionId,
    pub result: serde_json::Value,
    pub ok: bool,
    pub exit_reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalReport>,
    /// Stable sanitized MCP startup diagnostics, absent when every selected
    /// server was admitted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_errors: Vec<String>,
    /// The action a permission-refused run was denied. §4.4 requires it: a
    /// script handed exit 3 and no subject has been told nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denied: Option<String>,
    /// Who refused it, when somebody did.
    ///
    /// Beside [`denied`](Self::denied) rather than replacing it: the action
    /// and the authority are two facts, and folding one into the other would
    /// break every consumer of a documented §4.4 field for no gain.
    ///
    /// Absent means **nobody answered** — §6's evaluation order was exhausted
    /// — which is unambiguous alongside `exit_reason: "permission"`. That is
    /// the one place [`DeniedBy`](ego_core::run::DeniedBy)'s explicit `Nobody`
    /// arm becomes an `Option`, and the one place the `Option` earns its keep.
    ///
    /// A new key and no version bump. §4.2 already ratifies presence as this
    /// format's detection mechanism — error arrays "present only when
    /// non-empty — a CI gate is a presence check" — so a key that appears only
    /// on exit 3 is additive under a rule that was written down rather than
    /// under one asserted here. See
    /// `CLI.md`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denied_by: Option<Authority>,
    pub turns: usize,
    pub usage: ego_core::state::Usage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextReport>,
    pub cost: CumulativeCost,
}

/// Goal outcome is separate from whether the invocation completed successfully.
#[derive(Debug, Serialize)]
pub struct GoalReport {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// Existing journal receipts encode the wait category in the reason. Keep the
// terminal and JSON projections on the same durable interpretation.
fn goal_wait_reason(goal: &ego_core::goal::GoalRecord) -> Option<&str> {
    if goal.state != ego_core::goal::GoalState::Active {
        return None;
    }
    if let Some(dependency) = &goal.waiting_on {
        return Some(dependency);
    }
    let reason = goal.check_stop.as_deref()?;
    reason
        .strip_prefix("goal waiting: ")
        .or_else(|| reason.strip_prefix("waiting for an inbound event: "))
}

impl GoalReport {
    fn of(goal: &ego_core::goal::GoalRecord) -> Self {
        use ego_core::goal::GoalState;
        let reason = goal
            .waiting_on
            .clone()
            .or_else(|| goal.check_stop.clone())
            .or_else(|| goal.blocker_reason.clone());
        // The durable stop event carries a reason, not a typed stop category.
        let exhausted = goal.check_stop.as_deref().is_some_and(|reason| {
            reason == "goal check token budget reached"
                || reason
                    == format!(
                        "goal continuation budget exhausted ({})",
                        goal.continuation_turns
                    )
        });
        let status = match goal.state {
            GoalState::Achieved => "achieved",
            _ if exhausted => "exhausted",
            GoalState::Blocked => "stopped",
            GoalState::Cancelled => "cancelled",
            GoalState::Active if goal_wait_reason(goal).is_some() => "waiting",
            GoalState::Active if goal.check_stop.is_some() => "stopped",
            GoalState::Active => "active",
        };
        Self {
            status,
            reason: if goal.state == GoalState::Achieved {
                None
            } else {
                reason
            },
        }
    }
}

impl Report {
    pub fn of(
        session: SessionId,
        state: &SessionState,
        termination: &RunTermination,
        result: serde_json::Value,
    ) -> Self {
        // Both read off the one `RunTermination`, in one match, for the same
        // reason `ok` and `exit_reason` are: two keys about one ending that
        // were derived separately are two keys that can disagree.
        let (denied, denied_by) = match termination {
            RunTermination::PermissionRequired { action, by } => (
                Some(action.clone()),
                match by {
                    DeniedBy::Decided(authority) => Some(authority.clone()),
                    DeniedBy::Nobody => None,
                },
            ),
            _ => (None, None),
        };
        Report {
            v: PUBLIC_EVENT_VERSION,
            session,
            result,
            ok: matches!(termination, RunTermination::Done),
            exit_reason: termination.exit_reason(),
            goal: state.goal.as_ref().map(GoalReport::of),
            mcp_errors: Vec::new(),
            denied,
            denied_by,
            turns: state.turns.len(),
            usage: state.usage,
            context: state.context.used_tokens.zip(state.context.provenance).map(
                |(used_tokens, provenance)| ContextReport {
                    used_tokens,
                    provenance,
                },
            ),
            cost: state.cost.clone(),
        }
    }
}

/// The one arm of §4.1's denial mapping the binary cannot reach.
///
/// `DeniedBy::Nobody` needs a call the mode declines to auto-approve, and
/// `ModeApprover` declines only mutating operations (`approver.rs`: "a read
/// inside the workspace that stopped the run to ask would be the prompt
/// fatigue `ARCHITECTURE.md:238` counts as a security bug"). This build's
/// `builtins()` are `read`, `glob` and `grep` — every one of them
/// non-mutating — so no argv reaches it, and a test that spawned `ego` could
/// not produce one. It arrives with the write tool.
///
/// That is exactly why the arm is asserted here rather than left to the
/// process tests: a mapping nothing exercises is an assumption with a match
/// arm's syntax, and the change that first exercises it — the write tool — is
/// the one that must not discover it was wrong.
#[cfg(test)]
mod tests {
    fn settled(
        outcome: ego_core::permit::DetachedExecOutcome,
        stdout: &str,
        stderr: &str,
    ) -> ego_core::permit::DetachedExecSnapshot {
        ego_core::permit::DetachedExecSnapshot {
            id: ego_core::event::id::DetachedExecId::new(),
            outcome: Some(outcome),
            stdout_tail: stdout.as_bytes().to_vec(),
            stderr_tail: stderr.as_bytes().to_vec(),
            stdout_omitted: 0,
            stderr_omitted: 0,
        }
    }

    // Catches: output replay or a failed process omitted from the aggregate outcome.
    #[test]
    fn settled_background_commands_become_one_bounded_outcome_block() {
        use ego_core::permit::{DetachedExecOutcome as Outcome, ToolResult};
        let exited = |code| Outcome::Exited {
            code,
            result: ToolResult::new(Vec::new()),
        };
        let ok = settled(exited(0), "monitored progress", "");
        let failed = settled(exited(2), "", "compile error");
        let text = background_exec_notice(&[&ok, &failed]);
        assert!(
            !text.contains("monitored progress") && !text.contains("compile error"),
            "{text}"
        );
        assert_eq!(text, "Background commands: 2 settled, 1 not successful.");
    }

    // Catches: per-process identities expanding a simultaneous settlement into noisy rows.
    #[test]
    fn simultaneous_background_commands_share_one_summary_without_process_ids() {
        use ego_core::permit::{DetachedExecOutcome as Outcome, ToolResult};
        let exited = |code| Outcome::Exited {
            code,
            result: ToolResult::new(Vec::new()),
        };
        let first = settled(exited(0), "a", "");
        let second = settled(exited(1), "", "boom");
        let text = background_exec_notice(&[&first, &second]);
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(
            !text.contains(&first.id.to_string()) && !text.contains(&second.id.to_string()),
            "{text}"
        );
    }

    use ego_core::event::id::SessionId;
    use ego_core::state::SessionState;

    use super::*;

    fn report(termination: &RunTermination) -> serde_json::Value {
        let report = Report::of(
            SessionId::new(),
            &SessionState::default(),
            termination,
            serde_json::Value::String(String::new()),
        );
        serde_json::to_value(report).expect("§4.1's object serialises")
    }

    /// Read a PTY to its end while answering cursor-position requests: a
    /// Windows pseudoconsole blocks its child until the host replies.
    fn read_answering_cursor_reports(
        reader: &mut dyn std::io::Read,
        writer: &mut dyn std::io::Write,
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut answered = 0;
        while let Ok(length) = reader.read(&mut chunk) {
            if length == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..length]);
            let requests = bytes.windows(4).filter(|w| w == b"\x1b[6n").count();
            for _ in answered..requests {
                if writer
                    .write_all(b"\x1b[2;1R")
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    return bytes;
                }
            }
            answered = requests;
        }
        bytes
    }

    // Catches: resume's stderr adapter emits LF without CR while the seat owns raw mode.
    #[test]
    fn raw_mode_stderr_diagnostics_restore_column_zero() {
        const CHILD: &str = "EGO_TEST_RAW_STDERR_CHILD";
        if std::env::var_os(CHILD).is_some() {
            crossterm::terminal::enable_raw_mode().expect("raw PTY");
            Stderr.note("raw-one\nraw-two");
            Stderr.notice_block("raw-block-one\nraw-block-two");
            crossterm::terminal::disable_raw_mode().expect("restore PTY");
            return;
        }

        use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
        let pair = NativePtySystem::default()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("PTY");
        let mut command = CommandBuilder::new(std::env::current_exe().expect("test executable"));
        command.args([
            "--exact",
            "output::tests::raw_mode_stderr_diagnostics_restore_column_zero",
            "--nocapture",
        ]);
        command.env(CHILD, "1");
        let mut child = pair.slave.spawn_command(command).expect("child");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut writer = pair.master.take_writer().expect("writer");
        let reading = std::thread::spawn(move || {
            let bytes = read_answering_cursor_reports(&mut reader, &mut writer);
            let _ = sender.send(bytes);
        });
        // Wait for the child, then close the master: a Windows pseudoconsole
        // reaches end of output only when it is closed, not when the child exits.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().expect("child status") {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("raw diagnostic child did not finish: timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(status.success());
        drop(pair.master);
        let bytes = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|error| {
                panic!("raw diagnostic child did not finish: output did not end: {error}")
            });
        reading.join().expect("reader thread");
        // A Windows pseudoconsole repaints modes between rows, so compare the
        // rows with the control sequences removed.
        let lossy = String::from_utf8_lossy(&bytes);
        let mut text = String::new();
        let mut chars = lossy.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' && chars.peek() == Some(&'[') {
                chars
                    .by_ref()
                    .find(|c| ('\u{40}'..='\u{7e}').contains(c) && *c != '[');
            } else {
                text.push(ch);
            }
        }
        assert!(
            text.contains("εgo: raw-one\r\nraw-two\r\n")
                && text.contains("εgo: raw-block-one\r\nraw-block-two\r\n"),
            "raw diagnostics must use CRLF for every row: {text:?}"
        );
    }

    // Catches: ANSI styling bytes make already-laid-out headless tool rows wrap early.
    #[test]
    fn headless_tool_rows_keep_painted_line_boundaries() {
        const CHILD: &str = "EGO_TEST_PAINTED_TOOL_ROWS_CHILD";
        const ROW: &str = "\x1b[38;2;123;123;123m1234567890\x1b[0m\x1b[38;2;123;123;123m1234567890\x1b[0m\x1b[38;2;123;123;123m1234567890\x1b[0m";
        if std::env::var_os(CHILD).is_some() {
            Stderr.tool_row(ROW, String::new());
            Stdout::new(CancelToken::new()).tool_row(ROW, String::new());
            return;
        }

        use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
        let pair = NativePtySystem::default()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("PTY");
        let mut command = CommandBuilder::new(std::env::current_exe().expect("test executable"));
        command.args([
            "--exact",
            "output::tests::headless_tool_rows_keep_painted_line_boundaries",
            "--nocapture",
        ]);
        command.env(CHILD, "1");
        let mut child = pair.slave.spawn_command(command).expect("child");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut writer = pair.master.take_writer().expect("writer");
        let reading = std::thread::spawn(move || {
            let bytes = read_answering_cursor_reports(&mut reader, &mut writer);
            let _ = sender.send(bytes);
        });
        // Wait for the child, then close the master: a Windows pseudoconsole
        // reaches end of output only when it is closed, not when the child exits.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().expect("child status") {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("painted tool row child did not finish: timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(status.success());
        drop(pair.master);
        let bytes = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|error| {
                panic!("painted tool row child did not finish: output did not end: {error}")
            });
        reading.join().expect("reader thread");
        let text = String::from_utf8_lossy(&bytes);
        // A pseudoconsole may re-encode colour sequences, so compare the layout.
        let mut plain = String::new();
        let mut rest = &*text;
        while let Some(at) = rest.find("\x1b[") {
            plain.push_str(&rest[..at]);
            let tail = &rest[at + 2..];
            let end = tail
                .find(|c: char| c.is_ascii_alphabetic())
                .map_or(tail.len(), |i| i + 1);
            rest = &tail[end..];
        }
        plain.push_str(rest);
        assert_eq!(
            plain
                .matches("εgo: 123456789012345678901234567890\r\n")
                .count(),
            2,
            "painted rows must remain intact: {text:?}"
        );
    }

    // Catches: a turn error is rendered as an uncoloured informational note.
    #[test]
    fn turn_error_is_red_on_a_coloured_surface() {
        use super::*;
        use ego_core::generator::types::ErrorKind;

        let (sender, received) = crossbeam::channel::unbounded();
        let caps = Capabilities {
            depth: crate::render::Depth::TrueColor,
            ..Capabilities::plain()
        };
        let output = InteractiveOutput::with_capabilities(
            SurfaceOutput::new(sender, CancelToken::new()),
            caps,
        );
        let sink = TextSink::new(&output, false, caps, None);
        sink.publish(
            &PublicEvent::Error {
                turn: TurnId::new(),
                item: None,
                message: "protocol_filter requires a committed user turn".into(),
                kind: ErrorKind::Invalid,
            },
            &SessionState::default(),
        );
        output.finish();
        let rows = received.try_iter().collect::<String>();
        assert!(
            rows.contains("\x1b[31mεgo: protocol_filter requires a committed user turn\x1b[0m"),
            "{rows:?}"
        );
    }

    // Catches: redirected or NO_COLOR diagnostics receive terminal escape bytes.
    #[test]
    fn error_diagnostic_obeys_stderr_terminal_and_no_color() {
        use super::*;
        use crate::render::caps::Terminal;
        for (tty, no_color, expected) in [
            (true, None, "\x1b[31mεgo: failure\x1b[0m\n"),
            (false, None, "εgo: failure\n"),
            (true, Some("1"), "εgo: failure\n"),
        ] {
            let terminal = Terminal {
                flag_no_color: false,
                flag_plain: false,
                stdout_is_terminal: tty,
                columns: None,
                no_color,
                term: Some("xterm"),
                colorterm: None,
                term_program: None,
                term_program_version: None,
                tuic_socket: None,
            };
            let mut bytes = Vec::new();
            write_diagnostic(
                &mut bytes,
                "failure",
                None,
                false,
                Capabilities::of(&terminal).coloured(),
            );
            assert_eq!(String::from_utf8(bytes).unwrap(), expected);
        }
    }

    #[test]
    fn a_diagnostic_uses_the_human_facing_product_name_byte_for_byte() {
        let mut err = Vec::new();
        write_note(&mut err, "something failed", None, false);

        assert_eq!(err, "εgo: something failed\n".as_bytes());
    }

    // Catches: a terminal width leaks into redirected diagnostic bytes.
    #[test]
    fn redirected_diagnostics_keep_long_lines_and_whitespace() {
        let message =
            "a long diagnostic with instructions that must stay on one logical line\n  next line";
        let mut err = Vec::new();
        write_note(&mut err, message, None, false);
        assert_eq!(String::from_utf8(err).unwrap(), format!("εgo: {message}\n"));
    }

    // Catches: unmeasured surface geometry splits a permission receipt into characters.
    #[test]
    fn unmeasured_notice_width_preserves_receipt_bytes() {
        let receipt = "Allowed run seq 1 3\n  next receipt";
        assert_eq!(wrap_notice(receipt, Some(0)), receipt);
        assert_eq!(wrap_notice(receipt, None), receipt);
    }

    // Catches: multiline notice wrapping drops blank rows or measures Unicode in bytes.
    #[test]
    fn notices_preserve_blank_rows_and_wrap_unicode_in_cells() {
        assert_eq!(
            wrap_notice("\n  hint\nεgo: 日本語 café text continues\n", Some(20)),
            "\n  hint\nεgo: 日本語 café\ntext continues\n"
        );
    }

    // Catches: wrapping long key hints strips their header-alignment indentation.
    #[test]
    fn wrapped_notices_keep_leading_indent_on_every_row() {
        assert_eq!(
            wrap_notice("     Ctrl+B backgrounds · Esc interrupts", Some(25)),
            "     Ctrl+B backgrounds ·\n     Esc interrupts"
        );
    }

    // Catches: an oversized diagnostic token bypasses the shared bounded fallback.
    #[test]
    fn diagnostic_tokens_wider_than_the_terminal_still_fit() {
        let mut err = Vec::new();
        write_note(&mut err, "abcdefghijklmnopqrstuvwxyz", Some(20), false);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "εgo:\nabcdefghijklmnopqrst\nuvwxyz\n"
        );
    }

    #[test]
    fn a_question_nobody_answered_names_the_action_and_no_authority() {
        let object = report(&RunTermination::PermissionRequired {
            action: "edit may not write /ws/x".to_string(),
            by: DeniedBy::Nobody,
        });
        let object = object.as_object().expect("§4.1 publishes an object");

        assert!(
            !object.contains_key("goal"),
            "no goal must not acquire an outcome"
        );
        assert_eq!(object["exit_reason"], "permission");
        assert_eq!(object["denied"], "edit may not write /ws/x");
        // Absent, not null. §4.2 ratifies presence as this format's detection
        // mechanism — error arrays "present only when non-empty — a CI gate is
        // a presence check" — and a null would be a value every consumer has
        // to special-case in order to learn the same thing.
        assert!(
            !object.contains_key("denied_by"),
            "nobody decided, so there is no authority to name"
        );
    }

    /// The other half, at the same level: absence means *nobody answered* and
    /// nothing else. If a decided refusal could also drop the key, absence
    /// would be ambiguous and the whole field would say nothing.
    #[test]
    fn a_refusal_somebody_made_always_names_them() {
        let object = report(&RunTermination::PermissionRequired {
            action: "read may not read /etc/hosts".to_string(),
            by: DeniedBy::Decided(Authority::Boundary),
        });

        assert_eq!(object["denied_by"], serde_json::json!({ "by": "boundary" }));
    }

    /// Everything a sink asked its output to draw.
    #[derive(Default)]
    struct Recorded {
        notes: Mutex<Vec<String>>,
        rows: Mutex<Vec<(String, String)>>,
    }

    impl Diagnostics for Recorded {
        fn note(&self, message: &str) {
            self.notes.lock().unwrap().push(message.to_owned());
        }

        fn tool_row(&self, rows: &str, detail: String) {
            self.rows.lock().unwrap().push((rows.to_owned(), detail));
        }
    }

    impl TextOutput for Recorded {
        fn write(&self, _text: &str) {}
        fn line(&self, _text: &str) {}
    }

    // Catches: the text UI drops or obscures a skill verdict in monochrome output.
    #[test]
    fn skill_safety_verdicts_use_plain_actionable_diagnostics() {
        use ego_core::public::SkillSafetyStatus::*;

        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let turn = TurnId::new();
        let location = "skills/example/SKILL.md";
        for (status, reason) in [
            (Validated, "No obvious risk found."),
            (Warning, "Inspect before approving related effects."),
            (Blocked, "Inspect and correct the file before retrying."),
        ] {
            sink.publish(
                &PublicEvent::SkillSafety {
                    turn,
                    status,
                    location: location.into(),
                    reason: reason.into(),
                },
                &SessionState::default(),
            );
        }
        assert_eq!(
            *out.notes.lock().unwrap(),
            [
                "Skill validated: skills/example/SKILL.md: No obvious risk found.",
                "Skill safety warning: skills/example/SKILL.md: Inspect before approving related effects.",
                "Skill blocked by safety check: skills/example/SKILL.md: Inspect and correct the file before retrying.",
            ]
        );
    }

    // Catches: local policy text becoming streamed answer content instead of a
    // renderer-owned diagnostic while an answer is in progress.
    #[test]
    fn filter_notice_finishes_answer_and_uses_local_diagnostics() {
        #[derive(Default)]
        struct Output {
            answer: Mutex<String>,
            notices: Mutex<Vec<String>>,
        }
        impl Diagnostics for Output {
            fn note(&self, text: &str) {
                self.notices.lock().unwrap().push(text.into());
            }
        }
        impl TextOutput for Output {
            fn write(&self, text: &str) {
                self.answer.lock().unwrap().push_str(text);
            }
            fn line(&self, text: &str) {
                self.write(text);
            }
        }
        let out = Output::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        sink.stream(&mut sink.text.lock().unwrap(), "Before notice.");
        sink.publish(
            &PublicEvent::FilterNotice {
                turn: TurnId::new(),
                text: "Local policy is active".into(),
            },
            &SessionState::default(),
        );
        sink.stream(&mut sink.text.lock().unwrap(), "After notice.");
        sink.finish();
        let answer = out.answer.lock().unwrap();
        assert!(answer.contains("Before notice."));
        assert!(answer.contains("After notice."));
        assert!(!answer.contains("Local policy"));
        assert_eq!(
            *out.notices.lock().unwrap(),
            ["εgo filter: Local policy is active"]
        );
    }

    // Catches: blocked progress labels an active goal as stopped and prints empty audit fields.
    #[test]
    fn blocked_progress_receipt_says_paused() {
        use ego_core::event::domain::{DomainEvent, Envelope, EventKind, ExitReason};
        use ego_core::event::id::{EventId, GoalId, Producer, Seq};
        use ego_core::event::time::Timestamp;
        use ego_core::goal::{GoalOwner, GoalState};

        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let turn = TurnId::new();
        let id = GoalId::new();
        let mut state = SessionState::default();
        let mut seq = Seq::ZERO;
        for kind in [
            EventKind::GoalSet {
                id,
                objective: "Verify the artifact".into(),
                owner: GoalOwner::Operator,
                ceilings: Default::default(),
                derived_from: None,
            },
            EventKind::GoalCheckStopped {
                id,
                reason: "waiting for user after blocked progress".into(),
            },
        ] {
            state.apply(&DomainEvent {
                env: Envelope {
                    seq: seq.next(),
                    id: EventId::new(),
                    turn,
                    item: None,
                    parent: None,
                    ts: Timestamp::EPOCH,
                    producer: Producer::Main,
                },
                kind,
            });
            sink.publish(
                &PublicEvent::TurnCompleted {
                    turn,
                    ok: true,
                    exit_reason: ExitReason::Completed,
                },
                &state,
            );
        }
        assert_eq!(state.goal.as_ref().unwrap().state, GoalState::Active);
        let notes = out.notes.lock().unwrap();
        assert_eq!(
            notes.as_slice(),
            [
                "Goal (operator): Verify the artifact",
                "Goal paused, waiting for you: Verify the artifact. It continues after your reply.",
            ]
        );
    }

    // Catches: active waits render as terminal stops, paraphrases spam receipts,
    // or coalescing hides a real resume/wait transition or budget/provider stop.
    #[test]
    fn goal_wait_receipts_and_json_follow_durable_transitions() {
        use ego_core::event::domain::{DomainEvent, Envelope, EventKind, ExitReason};
        use ego_core::event::id::{EventId, GoalId, Producer, Seq};
        use ego_core::event::time::Timestamp;
        use ego_core::goal::GoalOwner;

        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let turn = TurnId::new();
        let id = GoalId::new();
        let mut state = SessionState::default();
        let mut seq = Seq::ZERO;
        for (kind, status, waits) in [
            (
                EventKind::GoalSet {
                    id,
                    objective: "Verify artifact".into(),
                    owner: GoalOwner::Operator,
                    ceilings: Default::default(),
                    derived_from: None,
                },
                "active",
                0,
            ),
            (
                EventKind::GoalCheckStopped {
                    id,
                    reason: "goal waiting: child is running".into(),
                },
                "waiting",
                1,
            ),
            (
                EventKind::GoalCheckStopped {
                    id,
                    reason: "goal waiting: child has not finished".into(),
                },
                "waiting",
                1,
            ),
            (
                EventKind::GoalContinuation {
                    id,
                    text: "inspect completion".into(),
                },
                "active",
                1,
            ),
            (
                EventKind::GoalCheckStopped {
                    id,
                    reason: "waiting for an inbound event: no progress".into(),
                },
                "waiting",
                2,
            ),
            (
                EventKind::GoalCheckStopped {
                    id,
                    reason: "goal check failed: provider unavailable".into(),
                },
                "stopped",
                2,
            ),
            (
                EventKind::GoalCheckStopped {
                    id,
                    reason: "goal check token budget reached".into(),
                },
                "exhausted",
                2,
            ),
        ] {
            state.apply(&DomainEvent {
                env: Envelope {
                    seq: seq.next(),
                    id: EventId::new(),
                    turn,
                    item: None,
                    parent: None,
                    ts: Timestamp::EPOCH,
                    producer: Producer::Main,
                },
                kind,
            });
            sink.publish(
                &PublicEvent::TurnCompleted {
                    turn,
                    ok: true,
                    exit_reason: ExitReason::Completed,
                },
                &state,
            );
            let report =
                serde_json::to_value(GoalReport::of(state.goal.as_ref().unwrap())).unwrap();
            assert_eq!(report["status"], status);
            let notes = out.notes.lock().unwrap();
            assert_eq!(
                notes
                    .iter()
                    .filter(|note| note.starts_with("Goal waiting:"))
                    .count(),
                waits
            );
            if status == "waiting" {
                assert!(!notes.iter().any(|note| note.starts_with("Goal stopped:")));
                assert!(report["reason"].as_str().unwrap().contains("waiting"));
            }
        }
        let notes = out.notes.lock().unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.contains("Goal waiting: Verify artifact — child is running"))
        );
        assert_eq!(
            notes
                .iter()
                .filter(|note| note.starts_with("Goal stopped:"))
                .count(),
            2
        );
    }

    // Catches: receipts advertise a removed extension operation for saved goals.
    #[test]
    fn goal_stop_receipts_never_advertise_removed_extension() {
        use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
        use ego_core::event::id::{EventId, GoalId, Producer, Seq};
        use ego_core::event::time::Timestamp;
        use ego_core::goal::{GoalOwner, GoalState, GoalTransition};

        for owner in [GoalOwner::Operator, GoalOwner::Automated] {
            for (terminal, reason) in [
                (false, "goal check failed: provider unavailable"),
                (true, "goal continuation budget exhausted"),
                (false, "goal continuation budget exhausted"),
                (true, "goal check failed: provider unavailable"),
            ] {
                let out = Recorded::default();
                let sink = TextSink::new(&out, false, Capabilities::plain(), None);
                let turn = TurnId::new();
                let id = GoalId::new();
                let mut state = SessionState::default();
                let mut seq = Seq::ZERO;
                let mut events = vec![EventKind::GoalSet {
                    id,
                    objective: "Verify the artifact".into(),
                    owner,
                    ceilings: Default::default(),
                    derived_from: None,
                }];
                if owner == GoalOwner::Automated {
                    for _ in 0..20 {
                        events.push(EventKind::GoalContinuation {
                            id,
                            text: "continue".into(),
                        });
                    }
                }
                if terminal {
                    events.push(EventKind::GoalTransitioned {
                        id,
                        transition: GoalTransition::Blocked {
                            reason: "operator action required".into(),
                        },
                    });
                }
                events.push(EventKind::GoalCheckStopped {
                    id,
                    reason: reason.into(),
                });
                for kind in events {
                    state.apply(&DomainEvent {
                        env: Envelope {
                            seq: seq.next(),
                            id: EventId::new(),
                            turn,
                            item: None,
                            parent: None,
                            ts: Timestamp::EPOCH,
                            producer: Producer::Main,
                        },
                        kind,
                    });
                    sink.publish(&PublicEvent::TurnStarted { turn }, &state);
                }
                assert_eq!(
                    state.goal.as_ref().unwrap().state,
                    if terminal {
                        GoalState::Blocked
                    } else {
                        GoalState::Active
                    }
                );
                let notes = out.notes.lock().unwrap();
                let receipt = notes
                    .iter()
                    .rev()
                    .find(|note| note.starts_with("Goal stopped:"))
                    .expect("the stop must remain visible");
                assert!(receipt.contains(reason), "{receipt}");
                assert!(receipt.contains("/goal show"), "{receipt}");
                assert_eq!(
                    receipt.contains("/goal resume"),
                    owner == GoalOwner::Automated && !terminal,
                    "{receipt}"
                );
                for hint in ["/goal extend N", "ego resume ID --goal-operation extend=N"] {
                    assert!(!receipt.contains(hint), "{receipt}");
                }
            }
        }
    }

    // Catches: ambiguous recovery receipts and stale provider errors blamed for cancellation.
    #[test]
    fn retry_receipts_distinguish_recovery_failure_and_cancellation() {
        #[derive(Default)]
        struct LiveRows(Mutex<Vec<String>>);
        impl Diagnostics for LiveRows {
            fn note(&self, _: &str) {}
        }
        impl TextOutput for LiveRows {
            fn write(&self, _: &str) {}
            fn line(&self, text: &str) {
                self.0.lock().unwrap().push(text.to_owned());
            }
            fn live_retry(&self) -> bool {
                true
            }
        }

        let cause = "the provider is temporarily unavailable or the network failed";
        let screen = Capabilities::of(&crate::render::caps::Terminal {
            stdout_is_terminal: true,
            columns: Some(160),
            colorterm: Some("truecolor"),
            term: Some("xterm-256color"),
            ..Default::default()
        });
        use ego_core::event::domain::{CancelCause, ExitReason};
        for (ending, suffix) in [
            (None, "retry succeeded"),
            (Some((true, ExitReason::Completed)), "retry succeeded"),
            (Some((false, ExitReason::Usage)), "retry failed"),
            (
                Some((false, ExitReason::Cancelled(CancelCause::User))),
                "retry cancelled",
            ),
            (
                Some((false, ExitReason::Cancelled(CancelCause::Host))),
                "retry cancelled",
            ),
            (
                Some((false, ExitReason::Cancelled(CancelCause::Timeout))),
                "retry cancelled",
            ),
        ] {
            let success = suffix == "retry succeeded";
            let cancelled = suffix == "retry cancelled";
            let out = LiveRows::default();
            let sink = TextSink::new(&out, false, screen, None);
            let turn = TurnId::new();
            sink.publish(
                &PublicEvent::ProviderRetry {
                    turn,
                    attempt: 1,
                    limit: 3,
                    delay_ms: 100,
                    kind: ego_core::generator::types::ErrorKind::Transient,
                    capacity: false,
                    cause: cause.into(),
                    recovery_remaining_ms: None,
                },
                &SessionState::default(),
            );
            let settled = if let Some((ok, exit_reason)) = ending {
                PublicEvent::TurnCompleted {
                    turn,
                    ok,
                    exit_reason,
                }
            } else {
                PublicEvent::ItemStarted {
                    turn,
                    item: ItemId::new(),
                    kind: ItemKind::AgentMessage,
                    name: None,
                    text: None,
                }
            };
            sink.publish(&settled, &SessionState::default());
            let rows = out.0.lock().unwrap();
            let receipt = rows.iter().find(|row| row.contains(suffix)).unwrap();
            assert_eq!(receipt.contains(cause), !cancelled, "{receipt:?}");
            assert_eq!(
                receipt.matches("\x1b[9;").count(),
                usize::from(success),
                "{receipt:?}"
            );
            assert!(!receipt.contains("retry finished"), "{receipt:?}");
            if success {
                assert!(receipt.contains(&format!("m{cause}\x1b[0m")), "{receipt:?}");
            }
        }
    }

    fn started(item: ItemId, name: &str, args: &str) -> PublicEvent {
        PublicEvent::ItemStarted {
            turn: ego_core::event::id::TurnId::new(),
            item,
            kind: ItemKind::Tool,
            name: Some(name.to_owned()),
            text: Some(args.to_owned()),
        }
    }

    /// Catches: one failed MCP connection emitting a separate alarming row per server.
    #[test]
    fn startup_mcp_failures_are_one_actionable_notice() {
        let out = Recorded::default();
        let screen = Capabilities::of(&crate::render::caps::Terminal {
            stdout_is_terminal: true,
            term: Some("xterm"),
            ..Default::default()
        });
        let sink = TextSink::new(&out, false, screen, None);
        sink.publish(
            &PublicEvent::SessionStarted {
                v: PUBLIC_EVENT_VERSION,
                session: SessionId::new(),
                capabilities: vec![],
                mcp_errors: vec![
                    "MCP server 'a': invalid".into(),
                    "MCP server 'b': offline".into(),
                ],
                hook_errors: vec![],
                instructions: vec![],
            },
            &SessionState::default(),
        );
        let notes = out.notes.lock().unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("2 servers need attention"));
        assert!(notes[0].contains("/mcp"));
        assert!(!notes[0].contains("invalid"));
    }

    /// Catches: one failed server showing an ungrammatical plural warning.
    #[test]
    fn startup_one_mcp_failure_uses_singular_notice() {
        let out = Recorded::default();
        let screen = Capabilities::of(&crate::render::caps::Terminal {
            stdout_is_terminal: true,
            term: Some("xterm"),
            ..Default::default()
        });
        let sink = TextSink::new(&out, false, screen, None);
        sink.publish(
            &PublicEvent::SessionStarted {
                v: PUBLIC_EVENT_VERSION,
                session: SessionId::new(),
                capabilities: vec![],
                mcp_errors: vec!["MCP server 'a': offline".into()],
                hook_errors: vec![],
                instructions: vec![],
            },
            &SessionState::default(),
        );
        assert!(out.notes.lock().unwrap()[0].contains("1 server needs attention"));
    }

    /// Story 957-0130. Catches: an unused broken server repeating the note at every
    /// launch, or the note omitting the route to server controls.
    #[test]
    fn attention_note_names_the_details_route_and_shows_once() {
        let home = tempfile::tempdir().unwrap();
        let event = PublicEvent::SessionStarted {
            v: PUBLIC_EVENT_VERSION,
            session: SessionId::new(),
            capabilities: vec![],
            mcp_errors: vec!["MCP server 'fx': offline".into()],
            hook_errors: vec![],
            instructions: vec![],
        };
        let launch = || {
            let out = Recorded::default();
            let screen = Capabilities::of(&crate::render::caps::Terminal {
                stdout_is_terminal: true,
                term: Some("xterm"),
                ..Default::default()
            });
            let sink = TextSink::new(&out, false, screen, None).with_attention_ledger(
                crate::mcp_attention::AttentionLedger::in_home(Some(home.path().to_path_buf())),
            );
            sink.publish(&event, &SessionState::default());
            out.notes.lock().unwrap().clone()
        };
        let first = launch();
        assert_eq!(first.len(), 1);
        assert!(
            first[0].contains("fx") && first[0].contains("/mcp"),
            "{first:?}"
        );
        assert!(launch().is_empty());
    }

    /// Catches: interactive grouping silently deleting headless per-server diagnostics.
    #[test]
    fn headless_startup_keeps_each_mcp_error() {
        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let errors = ["MCP server 'a': invalid", "MCP server 'b': offline"];
        sink.publish(
            &PublicEvent::SessionStarted {
                v: PUBLIC_EVENT_VERSION,
                session: SessionId::new(),
                capabilities: vec![],
                mcp_errors: errors.iter().map(|error| (*error).into()).collect(),
                hook_errors: vec![],
                instructions: vec![],
            },
            &SessionState::default(),
        );
        assert_eq!(*out.notes.lock().unwrap(), errors);
    }

    // Catches: an unpriced generation interrupts a live turn when no money cap exists,
    // or a later capped generation loses its warning after an uncapped one.
    #[test]
    fn cost_anomaly_warns_only_when_a_monetary_ceiling_is_configured() {
        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let mut state = SessionState::default();
        let turn = ego_core::event::id::TurnId::new();
        state.turns.insert(turn, Default::default());
        let anomaly = PublicEvent::CostAnomaly {
            turn,
            model: "anthropic/fixture".into(),
            estimated_upper_bound: None,
            cause: None,
        };
        sink.publish(
            &PublicEvent::MeteringSelected {
                turn,
                metering: ego_core::public::MeteringKind::Currency,
                ceiling: CeilingEffect::None,
                rates: RateSource::None,
            },
            &state,
        );
        sink.publish(&anomaly, &state);
        assert!(out.notes.lock().unwrap().is_empty());

        sink.publish(
            &PublicEvent::MeteringSelected {
                turn,
                metering: ego_core::public::MeteringKind::Currency,
                ceiling: CeilingEffect::Binds {
                    limit: ego_core::cost::Money {
                        amount: "1".parse().unwrap(),
                        currency: ego_core::cost::CurrencyCode::new("USD").unwrap(),
                    },
                    clamped_from: None,
                },
                rates: RateSource::None,
            },
            &state,
        );
        sink.publish(&anomaly, &state);
        assert_eq!(out.notes.lock().unwrap().len(), 1);
    }

    /// Catches: quiet mode hiding missing cost or estimates being called actual cost.
    #[test]
    fn cost_anomaly_remains_visible_in_quiet_mode_without_fabricating_actual_cost() {
        let out = Recorded::default();
        let sink = TextSink::new(&out, true, Capabilities::plain(), None);
        let mut state = SessionState::default();
        let turn = ego_core::event::id::TurnId::new();
        state.turns.insert(turn, Default::default());
        for bound in [
            None,
            Some(ego_core::cost::Money {
                amount: "0.25".parse().unwrap(),
                currency: ego_core::cost::CurrencyCode::new("USD").unwrap(),
            }),
        ] {
            sink.publish(
                &PublicEvent::CostAnomaly {
                    turn,
                    model: "openrouter/fixture".into(),
                    estimated_upper_bound: bound,
                    cause: bound
                        .is_none()
                        .then_some(ego_core::cost::PricingUnavailable::OfflineNoCache),
                },
                &state,
            );
        }
        let notes = out.notes.lock().unwrap();
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("cap cannot cover this unpriced spend"));
        assert!(notes[0].contains("offline with no cached price table"));
        assert!(notes[1].contains("reserved upper bound of 0.25 USD"));
        assert!(notes[1].contains("actual cost remains unknown"));
    }

    /// Catches: successful cache hits adding a notice for every generation.
    #[test]
    fn interactive_usage_keeps_successful_cache_hits_silent() {
        let out = Recorded::default();
        let mut caps = Capabilities::plain();
        caps.osc = crate::render::caps::OscProfile::Standard;
        let sink = TextSink::new(&out, false, caps, None);
        let mut state = SessionState::default();
        let turn = ego_core::event::id::TurnId::new();
        state.turns.insert(turn, Default::default());
        for cached in [0, 18_400] {
            sink.publish(
                &PublicEvent::UsageUpdated {
                    turn,
                    item: None,
                    usage_delta: ego_core::state::Usage {
                        cache_read_tokens: cached,
                        ..ego_core::state::Usage::IDENTITY
                    },
                    cost_delta: ego_core::cost::CostDelta::Unknown(
                        ego_core::cost::UnknownCost::NoPricingQuote,
                    ),
                },
                &state,
            );
        }
        assert!(out.notes.lock().unwrap().is_empty());
    }

    /// Catches: treating a first miss or a different cache prefix as a reset,
    /// and repeating the warning for every miss after one prior hit.
    #[test]
    fn cache_warning_requires_a_prior_hit_on_the_same_marked_prefix() {
        use ego_core::generator::attempt::CachePrefix;
        let out = Recorded::default();
        let mut caps = Capabilities::plain();
        caps.osc = crate::render::caps::OscProfile::Standard;
        let sink = TextSink::new(&out, false, caps, None);
        let original = CachePrefix {
            session: SessionId::new(),
            provider: "anthropic".into(),
            model: "model-a".into(),
            digest: "marked-a".into(),
        };
        let different = CachePrefix {
            model: "model-b".into(),
            ..original.clone()
        };
        let usage = |read, uncached| ego_core::state::Usage {
            cache_read_tokens: read,
            uncached_input_tokens: uncached,
            ..ego_core::state::Usage::IDENTITY
        };
        sink.cache_observed(&original, Some(usage(0, 800)));
        sink.cache_observed(&original, Some(usage(400, 0)));
        sink.cache_observed(&different, Some(usage(0, 800)));
        sink.cache_observed(&original, Some(usage(0, 800)));
        assert!(out.notes.lock().unwrap().is_empty());
        sink.cache_observed(&original, Some(usage(400, 0)));
        sink.cache_observed(&original, Some(usage(0, 800)));
        sink.cache_observed(&original, Some(usage(0, 800)));
        sink.cache_observed(&original, Some(usage(400, 0)));
        sink.cache_observed(
            &original,
            Some(ego_core::state::Usage {
                cache_write_tokens: 800,
                ..ego_core::state::Usage::IDENTITY
            }),
        );
        let notes = out.notes.lock().unwrap();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("may have expired"), "{notes:?}");
    }

    /// Catches: a missing usage report being read as a zero-token miss, or a
    /// cache warning entering a headless or quiet transcript.
    #[test]
    fn cache_warning_needs_reported_input_and_an_interactive_loud_surface() {
        use ego_core::generator::attempt::CachePrefix;
        let prefix = CachePrefix {
            session: SessionId::new(),
            provider: "anthropic".into(),
            model: "model-a".into(),
            digest: "same".into(),
        };
        let hit = ego_core::state::Usage {
            cache_read_tokens: 500,
            ..ego_core::state::Usage::IDENTITY
        };
        let miss = ego_core::state::Usage {
            uncached_input_tokens: 500,
            ..ego_core::state::Usage::IDENTITY
        };
        for (quiet, interactive) in [(false, true), (true, true), (false, false)] {
            let out = Recorded::default();
            let mut caps = Capabilities::plain();
            if interactive {
                caps.osc = crate::render::caps::OscProfile::Standard;
            }
            let sink = TextSink::new(&out, quiet, caps, None);
            sink.cache_observed(&prefix, Some(hit));
            sink.cache_observed(&prefix, None);
            sink.cache_observed(&prefix, Some(ego_core::state::Usage::IDENTITY));
            assert!(out.notes.lock().unwrap().is_empty());
            sink.cache_observed(&prefix, Some(miss));
            sink.cache_observed(&prefix, Some(hit));
            sink.cache_observed(&prefix, Some(miss));
            assert_eq!(
                out.notes.lock().unwrap().len(),
                2 * usize::from(!quiet && interactive)
            );
        }
    }

    /// Catches: a finished turn disappearing without a visible receipt, or
    /// a headless answer receiving terminal-only status text.
    #[test]
    fn interactive_turn_completion_prints_elapsed_receipt_without_changing_headless_output() {
        let out = Recorded::default();
        let mut caps = Capabilities::plain();
        caps.osc = crate::render::caps::OscProfile::Standard;
        let interactive = TextSink::new(&out, false, caps, None);
        let headless = TextSink::new(&out, false, Capabilities::plain(), None);
        let mut state = SessionState::default();
        let turn = ego_core::event::id::TurnId::new();
        state.turns.insert(turn, Default::default());
        let start = PublicEvent::TurnStarted { turn };
        let end = PublicEvent::TurnCompleted {
            turn,
            ok: true,
            exit_reason: ego_core::event::domain::ExitReason::Completed,
        };
        interactive.publish(&start, &state);
        interactive.publish(&end, &state);
        headless.publish(&start, &state);
        headless.publish(&end, &state);
        let notes = out.notes.lock().unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("Turn elapsed "), "{notes:?}");
        assert!(notes[0].contains(" · done "), "{notes:?}");
    }

    // Catches: private checkpoint preparation or recoverable pressure adding turn receipts.
    #[test]
    fn compaction_turns_do_not_print_elapsed_receipts() {
        for private in [true, false] {
            let out = Recorded::default();
            let mut caps = Capabilities::plain();
            caps.osc = crate::render::caps::OscProfile::Standard;
            let sink = TextSink::new(&out, false, caps, None);
            let mut state = SessionState::default();
            let turn = TurnId::new();
            if !private {
                state.turns.insert(turn, Default::default());
            }
            sink.publish(&PublicEvent::TurnStarted { turn }, &state);
            sink.publish(
                &PublicEvent::TurnCompleted {
                    turn,
                    ok: private,
                    exit_reason: if private {
                        ego_core::event::domain::ExitReason::Completed
                    } else {
                        ego_core::event::domain::ExitReason::ContextOverflow
                    },
                },
                &state,
            );
            assert!(out.notes.lock().unwrap().is_empty());
        }
    }

    /// Catches: a terminal receipt loses the diff-like signs or leaks ANSI
    /// sequences when colour was disabled.
    #[test]
    fn turn_receipt_colours_only_observed_edit_counts() {
        for colour in [false, true] {
            let out = Recorded::default();
            let mut caps = Capabilities::plain();
            caps.osc = crate::render::caps::OscProfile::Standard;
            if colour {
                caps.depth = crate::render::caps::Depth::Ansi16;
            }
            let sink = TextSink::new(&out, false, caps, None);
            let mut state = SessionState::default();
            let turn = TurnId::new();
            state.turns.insert(turn, Default::default());
            sink.publish(&PublicEvent::TurnStarted { turn }, &state);
            sink.text.lock().unwrap().edited_lines.insert(
                turn,
                ego_core::permit::LineChange {
                    added: 3,
                    removed: 1,
                },
            );
            sink.publish(
                &PublicEvent::TurnCompleted {
                    turn,
                    ok: true,
                    exit_reason: ego_core::event::domain::ExitReason::Completed,
                },
                &state,
            );
            let notes = out.notes.lock().unwrap();
            let receipt = &notes[0];
            let plain = receipt.split('\x1b').enumerate().fold(
                String::new(),
                |mut plain, (index, part)| {
                    plain.push_str(if index == 0 {
                        part
                    } else {
                        part.split_once('m').unwrap().1
                    });
                    plain
                },
            );
            assert!(plain.contains("tracked edits +3 -1"), "{notes:?}");
            assert_eq!(receipt.contains('\x1b'), colour, "{notes:?}");
        }
    }

    /// Catches: counting metadata from a failed call, or showing a measured
    /// zero for a successful write whose line changes were never observed.
    #[test]
    fn receipt_reads_only_successful_measured_tool_results_from_reduced_state() {
        use ego_core::event::domain::{DomainEvent, Envelope, EventKind, ExitReason};
        use ego_core::event::id::{EventId, Producer, Seq};
        use ego_core::event::time::Timestamp;
        use ego_core::permit::{LineChange, ToolResult};

        let out = Recorded::default();
        let mut caps = Capabilities::plain();
        caps.osc = crate::render::caps::OscProfile::Standard;
        let sink = TextSink::new(&out, false, caps, None);
        let turn = TurnId::new();
        let mut state = SessionState::default();
        let mut seq = Seq::ZERO;
        state.apply(&DomainEvent {
            env: Envelope {
                seq: seq.next(),
                id: EventId::new(),
                turn,
                item: Some(ItemId::new()),
                parent: None,
                ts: Timestamp::from_millis(0),
                producer: Producer::Main,
            },
            kind: EventKind::UserPrompt {
                text: "Measure tracked edits.".to_owned(),
                images: Vec::new(),
                audio: Vec::new(),
                queued_prompt: None,
            },
        });
        sink.publish(&PublicEvent::TurnStarted { turn }, &state);
        for (ok, change) in [
            (
                true,
                Some(LineChange {
                    added: 3,
                    removed: 1,
                }),
            ),
            (
                false,
                Some(LineChange {
                    added: 9,
                    removed: 9,
                }),
            ),
            (true, None),
        ] {
            let item = ItemId::new();
            let result = match change {
                Some(change) => ToolResult::builtin("done").with_line_change(change),
                None => ToolResult::builtin("done"),
            };
            let event = DomainEvent {
                env: Envelope {
                    seq: seq.next(),
                    id: EventId::new(),
                    turn,
                    item: Some(item),
                    parent: None,
                    ts: Timestamp::from_millis(0),
                    producer: Producer::Main,
                },
                kind: EventKind::ToolCallCompleted { ok, result },
            };
            state.apply(&event);
            sink.publish(&ego_core::public::project_public(&event).unwrap(), &state);
        }
        let completed = DomainEvent {
            env: Envelope {
                seq: seq.next(),
                id: EventId::new(),
                turn,
                item: None,
                parent: None,
                ts: Timestamp::from_millis(0),
                producer: Producer::Main,
            },
            kind: EventKind::TurnCompleted {
                ok: true,
                exit_reason: ExitReason::Completed,
            },
        };
        state.apply(&completed);
        sink.publish(
            &ego_core::public::project_public(&completed).unwrap(),
            &state,
        );
        let notes = out.notes.lock().unwrap();
        assert!(notes[0].contains("tracked edits +3 -1"), "{notes:?}");
        assert!(!notes[0].contains("+12"), "{notes:?}");
    }

    #[test]
    fn quiet_interactive_turn_does_not_print_progress_receipt() {
        let out = Recorded::default();
        let mut caps = Capabilities::plain();
        caps.osc = crate::render::caps::OscProfile::Standard;
        let sink = TextSink::new(&out, true, caps, None);
        let mut state = SessionState::default();
        let turn = TurnId::new();
        state.turns.insert(turn, Default::default());
        sink.publish(&PublicEvent::TurnStarted { turn }, &state);
        sink.publish(
            &PublicEvent::TurnCompleted {
                turn,
                ok: true,
                exit_reason: ego_core::event::domain::ExitReason::Completed,
            },
            &state,
        );
        assert!(out.notes.lock().unwrap().is_empty());
    }

    fn completed(item: ItemId, ok: bool, result: &str) -> PublicEvent {
        PublicEvent::ItemCompleted {
            turn: ego_core::event::id::TurnId::new(),
            item,
            kind: ItemKind::Tool,
            ok,
            text: Some(result.to_owned()),
        }
    }

    fn plan_fixture() -> SessionState {
        use ego_core::plan::{PlanStep, StepStatus};
        let mut state = SessionState::default();
        state.plan.steps = [
            (StepStatus::Completed, "Read the current output path"),
            (
                StepStatus::InProgress,
                "Render the plan as one compact block with readable status symbols",
            ),
            (StepStatus::Pending, "Verify narrow output"),
            (StepStatus::Blocked, "Wait for review"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (status, text))| PlanStep {
            id: index.to_string(),
            text: text.into(),
            status,
            reason: None,
        })
        .collect();
        state
    }

    #[test]
    #[ignore = "writes the plan goldens; run deliberately after reading the diff"]
    fn regenerate_plan_goldens() {
        for width in [40, 80, 120] {
            for (depth, extension) in [
                (crate::render::Depth::None, "txt"),
                (crate::render::Depth::TrueColor, "ansi"),
            ] {
                let mut caps = Capabilities::plain();
                caps.width = width;
                caps.depth = depth;
                let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("tests/goldens/plan/{width}.{extension}"));
                std::fs::write(
                    path,
                    format!(
                        "{DISPLAY_NAME}: {}\n",
                        plan_block(&plan_fixture().plan, caps)
                    ),
                )
                .unwrap();
            }
        }
    }

    // Catches: separate notes insert blank lines and expose Debug status names.
    #[test]
    fn plan_block_compact() {
        use ego_core::plan::PlanUpdate;
        let state = plan_fixture();
        let event = PublicEvent::PlanUpdated {
            turn: TurnId::new(),
            update: PlanUpdate::Replace { steps: vec![] },
        };
        for (width, plain, coloured) in [
            (
                40,
                include_str!("../tests/goldens/plan/40.txt"),
                include_str!("../tests/goldens/plan/40.ansi"),
            ),
            (
                80,
                include_str!("../tests/goldens/plan/80.txt"),
                include_str!("../tests/goldens/plan/80.ansi"),
            ),
            (
                120,
                include_str!("../tests/goldens/plan/120.txt"),
                include_str!("../tests/goldens/plan/120.ansi"),
            ),
        ] {
            for (depth, expected) in [
                (crate::render::Depth::None, plain),
                (crate::render::Depth::TrueColor, coloured),
            ] {
                let out = Recorded::default();
                let mut caps = Capabilities::plain();
                caps.width = width;
                caps.depth = depth;
                TextSink::new(&out, false, caps, None).publish(&event, &state);
                let notes = out.notes.lock().unwrap();
                assert_eq!(notes.len(), 1, "one update must be one block");
                assert_eq!(
                    format!("{DISPLAY_NAME}: {}\n", notes[0]),
                    expected,
                    "width {width}, {depth:?}"
                );
            }
        }
    }

    // Catches: same-status suspension updates repaint an identical row because
    // the consumer drops the durable reason, including its wrapped continuation.
    #[test]
    fn worklist_reason_updates_reach_the_cli() {
        use ego_core::plan::{PlanStep, PlanUpdate, StepStatus};
        let mut state = SessionState::default();
        let out = Recorded::default();
        let mut caps = Capabilities::plain();
        caps.width = 80;
        let sink = TextSink::new(&out, false, caps, None);
        let updates = [
            PlanUpdate::Replace {
                steps: vec![PlanStep {
                    id: "verify".into(),
                    text: "Verify".into(),
                    status: StepStatus::Waiting,
                    reason: Some("receipt pending".into()),
                }],
            },
            PlanUpdate::Step {
                id: "verify".into(),
                status: StepStatus::Waiting,
                reason: Some("receipt arrived;\n review\tneeded".into()),
            },
            PlanUpdate::Step {
                id: "verify".into(),
                status: StepStatus::Blocked,
                reason: Some("operator approval needed".into()),
            },
            PlanUpdate::Step {
                id: "verify".into(),
                status: StepStatus::Completed,
                reason: None,
            },
        ];
        for update in updates {
            state.plan.apply(&update).unwrap();
            sink.publish(
                &PublicEvent::PlanUpdated {
                    turn: TurnId::new(),
                    update,
                },
                &state,
            );
        }
        assert_eq!(
            *out.notes.lock().unwrap(),
            [
                "Worklist 0/1\n… Verify — receipt pending",
                "Worklist 0/1\n… Verify — receipt arrived; review needed",
                "Worklist 0/1\n! Verify — operator approval needed",
                "Worklist 1/1\n✓ Verify",
            ]
        );
    }

    // Catches: embedded newlines split a step into blank blocks, or narrow
    // output truncates unbreakable Unicode text instead of retaining every cell.
    #[test]
    fn plan_block_preserves_multiline_and_long_unicode_text() {
        use ego_core::plan::{PlanStep, PlanUpdate, StepStatus};
        let mut state = SessionState::default();
        state
            .plan
            .apply(&PlanUpdate::Replace {
                steps: vec![PlanStep {
                    id: "unicode".into(),
                    text: "Read\n\n界界界界界界界界界界界界界界界界界界界界界界\tthen verify"
                        .into(),
                    status: StepStatus::Pending,
                    reason: None,
                }],
            })
            .unwrap();
        let event = PublicEvent::PlanUpdated {
            turn: TurnId::new(),
            update: PlanUpdate::Step {
                id: "unicode".into(),
                status: StepStatus::Pending,
                reason: None,
            },
        };
        let out = Recorded::default();
        let mut caps = Capabilities::plain();
        caps.width = 40;
        TextSink::new(&out, false, caps, None).publish(&event, &state);
        let notes = out.notes.lock().unwrap();
        assert_eq!(notes.len(), 1);
        assert!(!notes[0].contains("\n\n"));
        let rows: Vec<_> = notes[0].lines().collect();
        assert!(rows[2..].iter().all(|row| row.starts_with("  ")));
        assert!(
            rows.iter()
                .all(|row| crate::render::Line::plain(*row).width() <= 40)
        );
        assert_eq!(
            rows[1..]
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace(' ', ""),
            "○Read界界界界界界界界界界界界界界界界界界界界界界thenverify"
        );
    }

    #[test]
    fn terminal_plan_rows_use_reduced_state_and_respect_quiet_progress() {
        // Catches: terminal renders stale operation payloads instead of the authoritative plan.
        use ego_core::plan::{PlanStep, PlanUpdate, StepStatus};
        let mut state = SessionState::default();
        let event = PublicEvent::PlanUpdated {
            turn: ego_core::event::id::TurnId::new(),
            update: PlanUpdate::Step {
                id: "stable".into(),
                status: StepStatus::Pending,
                reason: None,
            },
        };
        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        for (status, symbol) in [
            (StepStatus::Blocked, "!"),
            (StepStatus::Waiting, "…"),
            (StepStatus::Cancelled, "×"),
        ] {
            state
                .plan
                .apply(&PlanUpdate::Replace {
                    steps: vec![PlanStep {
                        id: "stable".into(),
                        text: "Verify output".into(),
                        status,
                        reason: None,
                    }],
                })
                .unwrap();
            sink.publish(&event, &state);
            assert_eq!(
                out.notes.lock().unwrap().last().unwrap(),
                &format!("Worklist 0/1\n{symbol} Verify output")
            );
        }
        state
            .plan
            .apply(&PlanUpdate::Replace { steps: vec![] })
            .unwrap();
        sink.publish(&event, &state);
        assert_eq!(
            out.notes.lock().unwrap().last().unwrap(),
            "Worklist cleared"
        );
        let quiet_out = Recorded::default();
        TextSink::new(&quiet_out, true, Capabilities::plain(), None).publish(&event, &state);
        assert!(quiet_out.notes.lock().unwrap().is_empty());
    }

    #[derive(Default)]
    struct Visible(Mutex<String>);

    impl Diagnostics for Visible {
        fn note(&self, text: &str) {
            self.line(text);
        }
    }

    impl TextOutput for Visible {
        fn write(&self, text: &str) {
            self.0.lock().unwrap().push_str(text);
        }
        fn line(&self, text: &str) {
            self.write(&format!("{text}\n"));
        }
    }

    // Catches: compact file labels use the launch directory after an in-process workspace switch.
    #[test]
    fn tool_paths_follow_the_text_sink_workspace_on_switch() {
        let root = std::env::temp_dir().join("ego-tool-row-workspaces");
        let first = root.join("one");
        let second = root.join("two");
        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), Some(&first));
        let state = SessionState::default();
        for (workspace, path) in [
            (None, first.join("a.rs")),
            (Some(&second), second.join("b.rs")),
        ] {
            if let Some(workspace) = workspace {
                sink.set_workspace(Some(workspace));
            }
            let item = ItemId::new();
            let args = serde_json::json!({"files":[{"path":path}]}).to_string();
            sink.publish(&started(item, "read", &args), &state);
            sink.publish(&completed(item, true, "line"), &state);
        }
        let rows = out.rows.lock().unwrap();
        assert!(rows[0].0.starts_with("✓ read a.rs ·"), "{:?}", rows[0]);
        assert!(rows[1].0.starts_with("✓ read b.rs ·"), "{:?}", rows[1]);
    }

    // Catches: buffered prose and the command appear only after a slow tool finishes.
    #[test]
    fn running_tool_snapshot_contains_preceding_prose_and_active_command() {
        let out = Visible::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let state = SessionState::default();
        sink.stream(&mut sink.text.lock().unwrap(), "Starting the resume now.");
        let item = ItemId::new();
        sink.publish(
            &started(item, "exec", r#"{"argv":["coord-resume.sh"]}"#),
            &state,
        );
        let snapshot = out.0.lock().unwrap().clone();
        assert!(
            snapshot.starts_with("Starting the resume now.\n"),
            "{snapshot:?}"
        );
        assert!(snapshot.contains("$ coord-resume.sh"), "{snapshot:?}");
        assert!(
            !snapshot.contains("exit 0"),
            "unfinished command cannot claim success"
        );
        sink.publish(&completed(item, true, ""), &state);
        assert!(out.0.lock().unwrap().contains("exit 0"));
    }

    // Catches: incomplete or malformed exec arguments invent a command or lose its eventual receipt.
    #[test]
    fn unrenderable_exec_request_keeps_completion_without_inventing_command() {
        for args in [
            r#"{"argv":["python3","/Users/st"#,
            r#"{"argv":[]}"#,
            r#"{"argv":["echo",42]}"#,
        ] {
            for quiet in [false, true] {
                let out = Visible::default();
                let sink = TextSink::new(&out, quiet, Capabilities::plain(), None);
                let state = SessionState::default();
                let item = ItemId::new();
                sink.publish(&started(item, "exec", args), &state);
                assert!(out.0.lock().unwrap().is_empty(), "{args}");
                sink.publish(&completed(item, false, "interrupted: not run"), &state);
                let snapshot = out.0.lock().unwrap().clone();
                if quiet {
                    assert!(snapshot.is_empty(), "{args}: {snapshot:?}");
                } else {
                    assert!(
                        snapshot.contains("interrupted: not run"),
                        "{args}: {snapshot:?}"
                    );
                }
            }
        }
    }

    // Catches: consecutive assistant messages join when neither supplies a newline,
    // including results arriving after queued input, failed tools or cancellation.
    #[test]
    fn answer_boundaries_close_without_relying_on_the_next_tool_result() {
        for quiet in [false, true] {
            for boundary in ["message", "turn", "cancel", "failure", "tool"] {
                let out = Visible::default();
                let sink = TextSink::new(&out, quiet, Capabilities::plain(), None);
                let state = SessionState::default();
                let turn = TurnId::new();
                let item = ItemId::new();
                sink.stream(&mut sink.text.lock().unwrap(), "Previous answer.");
                let event = match boundary {
                    "message" => PublicEvent::ItemCompleted {
                        turn,
                        item,
                        kind: ItemKind::AgentMessage,
                        ok: true,
                        text: None,
                    },
                    "turn" => PublicEvent::TurnStarted { turn },
                    "cancel" => PublicEvent::TurnCompleted {
                        turn,
                        ok: false,
                        exit_reason: ego_core::event::domain::ExitReason::Cancelled(
                            CancelCause::User,
                        ),
                    },
                    "failure" => PublicEvent::Error {
                        turn,
                        item: None,
                        message: "tool failed".into(),
                        kind: ego_core::generator::types::ErrorKind::Invalid,
                    },
                    _ => started(item, "read", r#"{"path":"a.rs"}"#),
                };
                sink.publish(&event, &state);
                sink.stream(&mut sink.text.lock().unwrap(), "intent: Next answer.");
                sink.finish();
                let snapshot = out.0.lock().unwrap().clone();
                assert!(
                    snapshot.starts_with("Previous answer.\n"),
                    "{boundary}: {snapshot:?}"
                );
                assert!(
                    !snapshot.contains("Previous answer.intent:"),
                    "{boundary}: {snapshot:?}"
                );
                assert!(
                    snapshot.ends_with("intent: Next answer.\n"),
                    "{boundary}: {snapshot:?}"
                );
            }
        }
    }

    #[test]
    fn a_tool_call_is_drawn_once_when_it_finishes_and_never_as_raw_json() {
        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let state = SessionState::default();
        let item = ItemId::new();

        sink.publish(
            &started(item, "read", r#"{"files":[{"path":"a.rs"}]}"#),
            &state,
        );
        assert!(
            out.rows.lock().unwrap().is_empty(),
            "a row needs an outcome"
        );
        sink.publish(&completed(item, true, "one\ntwo\n"), &state);

        let rows = out.rows.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].0 == "✓ read a.rs · 2 lines\n  … 2 more lines · Option+O or /expand",
            "{:?}",
            rows[0].0
        );
        assert!(!rows[0].0.contains('{'), "{:?}", rows[0].0);
        assert!(out.notes.lock().unwrap().is_empty());
    }

    /// Two calls in flight finish in the opposite order: each row carries its
    /// own call's name, matched by item and not by arrival.
    #[test]
    fn overlapping_calls_are_matched_to_their_own_start() {
        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let state = SessionState::default();
        let (first, second) = (ItemId::new(), ItemId::new());

        sink.publish(
            &started(first, "read", r#"{"files":[{"path":"first.rs"}]}"#),
            &state,
        );
        sink.publish(
            &started(second, "read", r#"{"files":[{"path":"second.rs"}]}"#),
            &state,
        );
        sink.publish(&completed(second, true, "x"), &state);
        sink.publish(&completed(first, false, "denied"), &state);

        let rows = out.rows.lock().unwrap();
        assert!(rows[0].0.starts_with("✓ read second.rs"), "{:?}", rows[0].0);
        assert!(rows[1].0.starts_with("✗ read first.rs"), "{:?}", rows[1].0);
    }

    // Catches: child groups lose ownership after task/parent/prose interleaving,
    // or expand detail depends on an earlier task header still being visible.
    #[test]
    fn child_tool_groups_keep_ownership_across_interleaved_output() {
        let out = Recorded::default();
        let sink = TextSink::new(&out, false, Capabilities::plain(), None);
        let state = SessionState::default();
        for name in [
            "alpha › exec",
            "alpha › read",
            "beta › read",
            "alpha › read",
            "read",
            "alpha › read",
        ] {
            let item = ItemId::new();
            sink.publish(
                &started(
                    item,
                    name,
                    r#"{"files":[{"path":"a.rs"}],"argv":["printf","one"]}"#,
                ),
                &state,
            );
            sink.publish(&completed(item, true, "one\ntwo\nthree"), &state);
        }
        sink.stream(&mut sink.text.lock().unwrap(), "parent prose\n\n");
        let item = ItemId::new();
        sink.publish(
            &started(item, "alpha › read", r#"{"files":[{"path":"b.rs"}]}"#),
            &state,
        );
        sink.publish(&completed(item, true, "hello"), &state);
        let rows = out.rows.lock().unwrap();
        let shown = rows
            .iter()
            .map(|(rows, _)| rows.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let headers: Vec<_> = shown.lines().filter(|line| line.contains('↳')).collect();
        assert_eq!(
            headers,
            [
                "  ↳ task alpha",
                "  ↳ task beta",
                "  ↳ task alpha",
                "  ↳ task alpha",
                "  ↳ task alpha"
            ]
        );
        assert!(!shown.contains("duration unavailable"));
        assert!(
            rows[1].1.starts_with("  ↳ task alpha\n    ✓ read a.rs"),
            "expand detail must be self-contained: {:?}",
            rows[1].1
        );
        assert!(
            !rows[1].0.contains("alpha"),
            "same-task continuation repeats header"
        );
    }

    #[test]
    fn quiet_draws_no_tool_rows_and_a_stray_completion_draws_none() {
        let out = Recorded::default();
        let quiet = TextSink::new(&out, true, Capabilities::plain(), None);
        let state = SessionState::default();
        let item = ItemId::new();
        quiet.publish(
            &started(item, "read", r#"{"files":[{"path":"a.rs"}]}"#),
            &state,
        );
        quiet.publish(&completed(item, true, "x"), &state);

        let loud = TextSink::new(&out, false, Capabilities::plain(), None);
        loud.publish(&completed(ItemId::new(), true, "x"), &state);
        assert!(out.rows.lock().unwrap().is_empty());
    }

    fn interactive() -> (InteractiveOutput, crossbeam::channel::Receiver<String>) {
        let (sender, receiver) = crossbeam::channel::unbounded();
        let output = InteractiveOutput::new(SurfaceOutput::new(sender, CancelToken::new()));
        (output, receiver)
    }

    fn expand_recorded_exec() -> String {
        let events: Vec<ego_core::event::domain::DomainEvent> =
            serde_json::from_str(include_str!("../tests/fixtures/expand-664.json")).unwrap();
        let (output, rows) = interactive();
        let sink = TextSink::new(&output, false, Capabilities::plain(), None);
        let mut state = SessionState::default();
        for event in &events {
            state.apply(event);
            if let Some(public) = ego_core::public::project_public(event) {
                sink.publish(&public, &state);
            }
        }
        rows.try_iter().for_each(drop);
        output.expand_last_tool();
        rows.try_iter().collect::<String>()
    }

    // Catches: an empty stderr stream adding a dangling label to expanded output.
    #[test]
    fn recorded_stdout_only_exec_omits_empty_stderr() {
        let expanded = expand_recorded_exec();
        assert_eq!(
            expanded,
            include_str!("../tests/fixtures/expand-664.expected.txt")
        );
    }

    #[test]
    fn expand_shows_the_latest_call_and_not_an_earlier_one() {
        let (output, rows) = interactive();
        output.tool_row("row one", "detail one".to_owned());
        output.tool_row("row two", "detail two".to_owned());
        assert_eq!(
            rows.try_iter().collect::<Vec<_>>(),
            ["\n", "row one\n", "\n", "row two\n"]
        );

        output.expand_last_tool();
        assert_eq!(rows.try_iter().collect::<Vec<_>>(), ["\n", "detail two\n"]);
    }

    #[test]
    fn expand_with_nothing_kept_says_so_instead_of_printing_nothing() {
        let (output, rows) = interactive();
        output.expand_last_tool();
        assert_eq!(
            rows.try_iter().collect::<Vec<_>>(),
            ["εgo: no tool call to expand yet\n"]
        );
    }

    /// Detail is a bounded log: a long session does not grow it without limit.
    #[test]
    fn only_the_most_recent_calls_keep_their_detail() {
        let (output, _rows) = interactive();
        for call in 0..(EXPANDABLE_CALLS + 5) {
            output.tool_row("row", format!("detail {call}"));
        }
        assert_eq!(output.details.0.lock().unwrap().len(), EXPANDABLE_CALLS);
        assert_eq!(
            output.details.0.lock().unwrap().front().unwrap(),
            "detail 5"
        );
    }
}

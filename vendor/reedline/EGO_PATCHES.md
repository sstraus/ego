# Reedline 0.51.0 source pin

Baseline is the published crates.io package from tag `v0.51.0`, VCS revision
`1a9a8d5512ba59b75a5f55e6322f3c2a2abb640e`. The [MIT license](LICENSE) is
included. Line endings were normalized. The issue templates and
`CONTRIBUTING.md` also have whitespace-only edits.

Story #043 selected Reedline's host-command, break, repaint, and bounded
external-printer APIs so one editor could own the tty while external output
arrives. The upstream painter calculated how far to move before printing
from UTF-8 byte lengths divided by screen width. That miscounted combining
and wide graphemes and could divide by zero. The initial local patch moved
directly to the painter's tracked anchor (`3d8c7be7b`).

## Public API and behavior

| Surface | Local change and reason |
| --- | --- |
| `Reedline::with_break_signal` | Takes the new crate-exported `BreakSignal` in place of `Arc<AtomicBool>`. `BreakSignal::request_break` publishes a request and wakes the editor, which consumes the request and returns the current buffer as `Signal::ExternalBreak` (#1020-f0b1). |
| `RepaintSignal` | Re-exported at the crate root so the host can name the handle (`9bcb71bc5`, story #043). `request_repaint` now wakes the input owner (#1020-f0b1). |
| `ExternalPrinter::sender` | Returns the exported `ExternalPrinterSender<T>` in place of a Crossbeam sender. The wrapper implements `From<Sender<T>>` and offers `send`, `try_send`, and `capacity`. A successful send wakes the editor. Zero-capacity printers still use periodic polling so a rendezvous can complete (#1020-f0b1). |
| `Reedline::with_geometry_idle_callback` | With `idle_callback`, adds a wake-driven callback returning a Boolean. True invalidates the painter anchor after terminal geometry changes. The existing `with_idle_callback` remains periodic and always invalidates. Completion also uses the poll interval while work is in flight. Both manifests enable Crossterm's `event-stream` for interruptible input (#1020-f0b1). |
| `ReedlineEvent::ExecuteHostCommandIfFirstLine(String)` | Returns a host command when the editing cursor is on the first logical buffer line. Otherwise the event is inapplicable so a fallback binding can still navigate a multiline draft (#614-7595). |
| `Menu::submit_on_accept` and `Reedline::accept_menu_selection` | The default-off opt-in is forwarded by the menu wrapper. Enter on an opted-in menu replaces the selection, closes the menu, and continues through submission. Automatic quick completion only replaces the selection. The host can resolve that same selection before inspecting a suspended buffer, without submitting or writing history (#526-2eff, #537-5340). |
| `Reedline::accept_buffer` and `Prompt::render_prompt_submission` | Host acceptance commits the buffer to history and the transcript without sending it to the host again. The default `None` keeps ordinary echo. A supplied receipt replaces the live footprint and is printed in full, even beyond the editing viewport. The original buffer is returned and saved. See the shared query notes for placement (#156-133b, #502-fa41, #809-12f4, #807-9774). |
| `Reedline::erase_last_prompt` and `Reedline::invalidate_prompt_position` | The former consumes the last read's saved footprint and clears it when the terminal size still matches. Call it before another writer moves the screen. It returns false when the footprint is absent or the terminal resized. The latter clears the owned resume path and forces rediscovery when an external process had the tty (#338-75da, #807-9774, #1028-e0ae). |
| `Prompt::render_prompt_footer` and `Prompt::bottom_padding` | Default to empty content and zero rows. The painter measures and retires the footer and blank padding with the editor, reduces menu and large-buffer space accordingly, and keeps at least one editable row. Footer clipping keeps complete lines and counts wide grapheme wraps (#525-7399, #737-7a70). |
| `Prompt::supports_indicator_row_updates` and `CursorConfig` | The default-off hook allows limited asynchronous indicator redraws. `CursorConfig` adds `Clone`, `PartialEq`, and `Eq` so cached frames account for cursor styles (#601-34ec). |

The internal `painting` module re-exports `PromptFootprint` in place of
`PainterSuspendedState`. Neither type is re-exported at the crate root.
The exposed `Painter::state_before_suspension` still returns the latter,
whose private state now records the captured bottom row (#340-e862,
#598-8a03).

## Editor ownership and painting

- Host commands and external breaks keep raw mode until a completed read
  or drop. Parsed events after a host command stay queued for the resumed
  read. This preserves keystrokes that arrived in the same read as a
  suspension and prevents cooked-mode control characters during the pause
  (#464-670d).
- The painter's suspended-position selector treats only the captured bottom
  row as ambiguous when a cursor reply falls inside the old footprint, since
  external scrolling can pin the cursor there (#340-e862). The current
  `read_line` ownership path retains its existing painter across a host
  pause, including bottom-row pauses, and checks for resize on resume
  (#598-8a03).
- External output clears the full owned footprint before printing so wrapped
  messages cannot leave stale prompt suffixes. Per-message clears use
  erase-to-end, including at the home cell, in place of padding with spaces.
  This avoids a full-screen erase from home on terminals that scroll on
  clear (#043, #543-f7d2, #601-34ec).
- Asynchronous repaint skips an identical non-menu frame with a verified
  anchor. An opted-in frame can patch only changed complete indicator rows
  when their count, tail, and editor layout still match. Cursor controls,
  wrapping, menus, editor events, and geometry or mode transitions use the
  full repaint. A completion menu that closes during an edit restores the
  normal prompt indicator in the same frame (#601-34ec, #1025-998d).
- Full composer repaint and indicator row patches use one DEC 2026
  synchronized update each. An I/O failure still attempts to end the
  update, preserves the first error, and invalidates the cached frame.
  External printing and its following repaint still span separate writes
  (#1049-25be).

The [shared terminal query notes](../crossterm/EGO-PATCH.md#terminal-query-deadlines-and-editor-recovery)
cover cursor-position reply handling across both crates, including startup,
resize, and receipt anchors.

## Removing the pin

Keep this pin until a released replacement supplies the host-facing
contracts above or the host can use equivalent upstream interfaces. Verify
the replacement against the terminal regressions for wake and input
ordering, prompt ownership, completion, Unicode geometry, receipts, and
redraw. Check its Crossterm dependency against the query and wake contract
at the same time. See [Terminal editor dependency](../../docs/architecture.md#terminal-editor-dependency)
in `docs/architecture.md` for the workspace policy.

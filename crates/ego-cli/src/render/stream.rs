//! Rendering an answer that has not finished arriving.
//!
//! A model streams tokens; markdown is a block language. The first two cells
//! of a table say nothing about how wide its columns will be, and a fence is
//! not code until it closes. So a renderer has exactly three choices, and two
//! of them are wrong:
//!
//! - **Render each delta.** Cheap and incoherent: `| a | b |` is a paragraph
//!   until the delimiter row arrives, and by then it has been printed.
//! - **Buffer the whole message.** Correct and dead: `CLI.md`  makes text
//!   mode *live*, and a run that shows nothing for ninety seconds and then
//!   everything is a progress bar that only draws at 100%.
//! - **Flush at block boundaries.** A markdown block ends at a blank line
//!   outside a fence — a rule the source states, not one a renderer guesses.
//!   Everything before the last such boundary is final and can be rendered;
//!   everything after it is still arriving.
//!
//! The third is what this does. It is also why the non-TTY path does none of
//! it: `CLI.md`
//! rules that a redirected run is a *different* rendering, and for a pipe the
//! right rendering of the model's markdown is the model's markdown — byte for
//! byte, so `ego run … > answer.md` is a markdown file and not a transcript of
//! one being drawn.

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

use super::caps::Capabilities;
use super::{block_with, markdown};
use std::path::Path;

/// Buffers a streaming answer and hands back whatever is finished.
pub struct Answer {
    capabilities: Capabilities,
    link_base: Option<url::Url>,
    /// Text received and not yet rendered.
    pending: String,
    /// Whether anything has been emitted, so a run can know it has to close
    /// the last line.
    started: bool,
    /// Set while the pending text ends inside an unterminated top-level fence.
    open_fence: Option<OpenFence>,
    /// Bytes handed to the parser, so a test can bound the work per answer.
    #[cfg(test)]
    parsed: usize,
}

/// A top-level fence that only a closing line can end. Nothing before it can
/// become a safe boundary either, so no parse is needed until that line comes.
struct OpenFence {
    marker: u8,
    /// Offset in `pending` up to which complete lines were inspected.
    scanned: usize,
}

impl Answer {
    pub fn new(capabilities: Capabilities, workspace: Option<&Path>) -> Self {
        Answer {
            capabilities,
            link_base: workspace.and_then(|path| url::Url::from_directory_path(path).ok()),
            pending: String::new(),
            started: false,
            open_fence: None,
            #[cfg(test)]
            parsed: 0,
        }
    }

    /// Refresh the link base after the owner activates another workspace.
    pub fn set_workspace(&mut self, workspace: Option<&Path>) {
        self.link_base = workspace.and_then(|path| url::Url::from_directory_path(path).ok());
    }

    /// Update the geometry before rendering the next buffered block.
    pub fn resize(&mut self, width: usize) {
        self.capabilities.width = width;
    }

    /// Whether this answer is being drawn rather than piped.
    fn rendering(&self) -> bool {
        self.capabilities.on_screen()
    }

    pub fn started(&self) -> bool {
        self.started
    }

    /// Take a delta; return the bytes that are ready to be written.
    pub fn push(&mut self, delta: &str) -> String {
        if !self.rendering() {
            self.started = true;
            return delta.to_string();
        }
        self.pending.push_str(delta);
        if self.fence_stays_open() {
            return String::new();
        }
        match self.split() {
            Some(at) => {
                let finished: String = self.pending.drain(..at).collect();
                self.render(&finished)
            }
            None => String::new(),
        }
    }

    /// End of message: render whatever is left.
    pub fn finish(&mut self) -> String {
        if !self.rendering() {
            return String::new();
        }
        self.open_fence = None;
        let rest = std::mem::take(&mut self.pending);
        self.render(&rest)
    }

    fn render(&mut self, source: &str) -> String {
        if source.trim().is_empty() {
            return String::new();
        }
        let lines = markdown::render(source, self.capabilities, self.link_base.as_ref());
        if lines.is_empty() {
            return String::new();
        }
        // A blank line between blocks, but never one before the first: the
        // separation belongs *between* what was flushed and what comes next,
        // and only the writer knows it has written before.
        let separator = if self.started { "\n" } else { "" };
        self.started = true;
        format!("{separator}{}", block_with(&lines, self.capabilities))
    }

    /// The offset just past the last block boundary that is safe to render.
    ///
    /// Two conditions, and the first is the one a lexical scan gets wrong.
    ///
    /// **The block must be at the top level.** A blank line inside a list
    /// separates two items of one list; inside a blockquote it separates two
    /// of its paragraphs. Flushing there does not split the output early, it
    /// renders it *differently* — the first half becomes a finished list and
    /// the continuation becomes an indented paragraph that has lost its
    /// bullet. So the boundary is not "a blank line" but "a blank line that
    /// nothing is inside", and the only thing that knows what we are inside is
    /// the parser. Depth is counted over its own events, which is also why
    /// [`markdown::options`] is shared: two parsers configured differently
    /// would disagree about where a block ends.
    ///
    /// **The block must be finished.** The parser closes every open construct
    /// at end of input, so the last block always *looks* complete — a
    /// paragraph still arriving one word at a time ends, on paper, after every
    /// word. So a boundary counts only when the source proves the block is
    /// over: a blank line after it, or content that has already started the
    /// next block.
    ///
    /// ## What this still cannot see
    ///
    /// A link reference definition (`[x]: https://…`) changes how an earlier
    /// `[x]` renders, and it can arrive after that paragraph was frozen. No
    /// checkpoint rule fixes that — the fix is to not freeze at all, which is
    /// the dead-renderer option §1 of this module rejects. It is rare enough,
    /// and wrong in a small enough way (a link renders as literal text), to be
    /// worth the trade rather than worth blocking a live stream over.
    fn split(&mut self) -> Option<usize> {
        #[cfg(test)]
        {
            self.parsed += self.pending.len();
        }
        let mut depth = 0usize;
        let mut last_safe = None;
        // The last top-level block, and whether it is a fenced code block.
        let mut last_block: Option<(bool, usize, usize)> = None;
        let mut fence_start = None;
        for (event, range) in Parser::new_ext(&self.pending, markdown::options()).into_offset_iter()
        {
            match event {
                Event::Start(tag) => {
                    if depth == 0 {
                        fence_start = matches!(tag, Tag::CodeBlock(CodeBlockKind::Fenced(_)))
                            .then_some(range.start);
                    }
                    depth += 1;
                }
                Event::End(end) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let fenced = matches!(end, TagEnd::CodeBlock) && fence_start.is_some();
                        last_block = Some((fenced, range.start, range.end));
                        if self.settled(range.end) {
                            last_safe = Some(range.end);
                        }
                    }
                }
                _ => {}
            }
        }
        self.open_fence = match last_block {
            Some((true, start, end)) if last_safe.is_none() => self.unterminated(start, end),
            _ => None,
        };
        last_safe
    }

    /// The fence in `start..end`, when no line after its opening line could
    /// close it. The parser closes every construct at end of input, so an
    /// unterminated fence looks like a finished block here.
    fn unterminated(&self, start: usize, end: usize) -> Option<OpenFence> {
        let block = &self.pending[start..end];
        let marker = *block.trim_start_matches(' ').as_bytes().first()?;
        if !matches!(marker, b'`' | b'~') {
            return None;
        }
        let opening = block.find('\n')? + 1;
        let closes = block[opening..]
            .lines()
            .any(|line| line.trim_start_matches([' ', '\t']).as_bytes().first() == Some(&marker));
        (!closes).then_some(OpenFence {
            marker,
            scanned: end.max(start + opening),
        })
    }

    /// Whether the new text leaves an unterminated fence unterminated. A line
    /// that starts with the fence character may close it, so it ends the wait;
    /// the check is deliberately wider than a real closing fence.
    fn fence_stays_open(&mut self) -> bool {
        let Some(fence) = self.open_fence.as_mut() else {
            return false;
        };
        while let Some(newline) = self.pending[fence.scanned..].find('\n') {
            let line = &self.pending[fence.scanned..fence.scanned + newline];
            fence.scanned += newline + 1;
            if line.trim_start_matches([' ', '\t']).as_bytes().first() == Some(&fence.marker) {
                self.open_fence = None;
                return false;
            }
        }
        true
    }

    /// Whether the source after `offset` proves the block before it is closed.
    ///
    /// **A blank line, and nothing weaker.** "Some text follows it" is not
    /// proof and was the first thing tried: a table whose delimiter row had
    /// arrived but whose first data row had not parses as a complete
    /// header-only table with a `|` after it, and flushing there printed the
    /// header and threw every row away. The same shape catches a lazy
    /// paragraph continuation, a setext underline and the next item of a list
    /// — in each case the parser will fold the following text back into the
    /// block once enough of it arrives.
    ///
    /// A blank line cannot be folded back into anything. It is the one
    /// separator CommonMark treats as terminal, which is exactly why it is the
    /// one this asks for.
    fn settled(&self, offset: usize) -> bool {
        self.pending[offset..]
            .trim_start_matches([' ', '\t'])
            .starts_with('\n')
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::caps::{Depth, OscProfile};

    fn screen() -> Capabilities {
        Capabilities {
            depth: Depth::TrueColor,
            width: 40,
            hyperlinks: true,
            progress: true,
            osc: OscProfile::Standard,
        }
    }

    /// A line with its SGR removed, so a test can measure what is displayed.
    fn bare(line: &str) -> String {
        let mut out = String::new();
        let mut rest = line;
        while let Some(at) = rest.find('\x1b') {
            out.push_str(&rest[..at]);
            match rest[at..].find('m') {
                Some(end) => rest = &rest[at + end + 1..],
                None => return out,
            }
        }
        out.push_str(rest);
        out
    }

    fn drain(capabilities: Capabilities, deltas: &[&str]) -> String {
        let mut answer = Answer::new(capabilities, Some(&std::env::current_dir().unwrap()));
        let mut out = String::new();
        for delta in deltas {
            out.push_str(&answer.push(delta));
        }
        out.push_str(&answer.finish());
        out
    }

    // Catches: a long fence delivered in tiny chunks is parsed again on every
    // chunk, so the work grows with the square of its length.
    #[test]
    fn a_long_fence_in_tiny_chunks_is_parsed_a_bounded_number_of_times() {
        let code: String = (0..300)
            .map(|n| format!("let value_{n} = {n};\n"))
            .collect();
        let source = format!("before\n\n```rust\n{code}```\n\nafter\n");
        let whole = drain(screen(), &[&source]);
        let mut answer = Answer::new(screen(), Some(&std::env::current_dir().unwrap()));
        let mut out = String::new();
        for ch in source.chars() {
            out.push_str(&answer.push(&ch.to_string()));
        }
        out.push_str(&answer.finish());
        assert_eq!(out, whole);
        assert!(
            answer.parsed < 4 * source.len(),
            "parsed {} bytes of {}",
            answer.parsed,
            source.len()
        );
    }

    // Catches: split citation controls leak, code literals change, or source URLs are discarded.
    #[test]
    fn citation_controls_survive_stream_boundaries_without_changing_pipes_or_links() {
        let marker = "\u{e200}cite\u{e202}turn368169search1\u{e201}";
        let source = format!(
            "appena creato. {marker}\n\n`{marker}`\n\n```\n{marker}\n```\n\n[Source](https://example.com/source)"
        );
        let chunks: Vec<String> = source.chars().map(|ch| ch.to_string()).collect();
        let deltas: Vec<&str> = chunks.iter().map(String::as_str).collect();
        let whole = drain(screen(), &[&source]);
        assert_eq!(drain(screen(), &deltas), whole);
        assert!(whole.starts_with("appena creato. [source]\n"), "{whole:?}");
        assert_eq!(
            whole.matches(marker).count(),
            2,
            "code stays literal: {whole:?}"
        );
        assert!(whole.contains("\x1b]8;;https://example.com/source\x07"));
        assert_eq!(drain(Capabilities::plain(), &deltas), source);
        let truncated = "before \u{e200}cite\u{e202}turn368169search1";
        let chunks: Vec<String> = truncated.chars().map(|ch| ch.to_string()).collect();
        let deltas: Vec<&str> = chunks.iter().map(String::as_str).collect();
        assert_eq!(bare(&drain(screen(), &deltas)), "before [source]\n");
    }

    // Catches: TUIC marker rules split ordinary Markdown on non-TUIC terminals.
    #[test]
    fn outside_tuic_suggest_is_plain_markdown() {
        let source = "before\nsuggest: **try this**\nafter";
        let chars: Vec<String> = source.chars().map(|ch| ch.to_string()).collect();
        let deltas: Vec<&str> = chars.iter().map(String::as_str).collect();
        assert_eq!(
            bare(&drain(screen(), &[source])),
            "before suggest: try this after\n"
        );
        assert_eq!(
            bare(&drain(screen(), &deltas)),
            "before suggest: try this after\n"
        );
    }

    // Catches: connection, intent and answer prefixes retain host-only soft-break rules.
    #[test]
    fn outside_tuic_all_marker_prefixes_are_plain_markdown() {
        for prefix in [
            "intent: task",
            "TUICommander v2.0.0 is connected.",
            "💬 answer",
        ] {
            let source = format!("before\n{prefix}\nafter");
            assert_eq!(
                bare(&drain(screen(), &[&source])),
                format!("before {prefix} after\n")
            );
        }
    }

    // Catches: delta boundaries or pipe rendering alter host marker line boundaries.
    #[test]
    fn rendered_host_markers_survive_split_deltas_and_pipes() {
        let source = "TUICommander v1.8.0 is connected.\nintent: Checking **output** (Output check)\n\nordinary\nprose\nsuggest: [ A | B | C ]\n";
        let expected = "TUICommander v1.8.0 is connected.\nintent: Checking output (Output check)\n\nordinary prose\nsuggest: [ A | B | C ]\n";
        let chars: Vec<String> = source.chars().map(|ch| ch.to_string()).collect();
        let deltas: Vec<&str> = chars.iter().map(String::as_str).collect();
        for width in [80, 120, 200] {
            let caps = Capabilities {
                width,
                osc: OscProfile::Tuic,
                ..screen()
            };
            assert_eq!(bare(&drain(caps, &[source])), expected);
            assert_eq!(bare(&drain(caps, &deltas)), expected);
        }
        assert_eq!(drain(Capabilities::plain(), &deltas), source);
    }

    // Catches: real PTY output inserts hard row boundaries in a marker's tail.
    #[cfg(unix)]
    #[test]
    fn rendered_host_markers_keep_pty_soft_wraps() {
        let source = format!(
            "TUICommander v1.8.0 is connected.\nintent: {} (PTY check)\nsuggest: [ A | B | C ]\n",
            "long marker text ".repeat(30)
        );
        let chars: Vec<String> = source.chars().map(|ch| ch.to_string()).collect();
        let deltas: Vec<&str> = chars.iter().map(String::as_str).collect();
        for width in [80, 120, 200] {
            for (mode, chunks) in [("whole", vec![source.as_str()]), ("split", deltas.clone())] {
                let rendered = drain(
                    Capabilities {
                        width,
                        osc: OscProfile::Tuic,
                        ..screen()
                    },
                    &chunks,
                );
                let bytes = pty_bytes(&rendered, width);
                let mut terminal = vt100::Parser::new(24, width as u16, 0);
                terminal.process(&bytes);
                let grid = terminal.screen();
                assert_eq!(
                    grid.contents().lines().next(),
                    Some("TUICommander v1.8.0 is connected.")
                );
                assert!(
                    grid.contents()
                        .lines()
                        .nth(1)
                        .unwrap()
                        .starts_with("intent: ")
                );
                assert!(
                    grid.row_wrapped(1),
                    "marker tail must be a terminal soft wrap"
                );
                assert!(
                    grid.contents()
                        .lines()
                        .any(|row| row == "suggest: [ A | B | C ]")
                );
                println!(
                    "PTY {mode} width={width} bytes={bytes:?} grid={:?}",
                    grid.contents()
                );
            }
        }
    }

    #[cfg(unix)]
    fn pty_bytes(rendered: &str, width: usize) -> Vec<u8> {
        use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
        use std::io::Read;

        let pair = NativePtySystem::default()
            .openpty(PtySize {
                rows: 24,
                cols: width as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "printf '%s' \"$1\"", "answer-capture", rendered]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&buffer[..n]),
                Err(error) if error.raw_os_error() == Some(5) => break,
                Err(error) => panic!("PTY read: {error}"),
            }
        }
        assert!(child.wait().unwrap().success());
        bytes
    }

    // Catches: PTY-width paragraph hard breaks and hanging indents survive narrower viewers.
    #[cfg(unix)]
    #[test]
    fn answer_paragraphs_leave_wrapping_to_the_viewer_at_221_columns() {
        let mut errors = Vec::new();
        for prefix in ["", "💬 "] {
            let source = format!(
                "{prefix}{}END-582",
                "L’eseguibile è stato rimosso perché il collegamento è rimasto sul percorso precedente. ".repeat(8)
            );
            let chars: Vec<String> = source.chars().map(|ch| ch.to_string()).collect();
            let split: Vec<&str> = chars.iter().map(String::as_str).collect();
            for chunks in [vec![source.as_str()], split] {
                let rendered = drain(
                    Capabilities {
                        width: 221,
                        ..screen()
                    },
                    &chunks,
                );
                let bytes = pty_bytes(&rendered, 221);
                eprintln!(
                    "PTY-582 prefix={prefix:?} bytes={:?}",
                    String::from_utf8_lossy(&bytes)
                );
                let actual = bare(&String::from_utf8(bytes).unwrap());
                if actual != format!("{source}\r\n") {
                    errors.push(format!("paragraph has renderer hard breaks: {actual:?}"));
                }
            }
        }
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    /// §2's promise about redirection, and the one that must not regress:
    /// `ego run … > answer.md` is unchanged from before any of this existed.
    #[test]
    fn a_pipe_receives_the_models_markdown_byte_for_byte() {
        let source = "# Title\n\nSome **bold** text.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        let deltas: Vec<&str> = source.split_inclusive(' ').collect();
        assert_eq!(drain(Capabilities::plain(), &deltas), source);
    }

    // Catches: styled Markdown labels discard actionable local-link destinations.
    #[test]
    fn answer_links_resolve_local_paths_and_emit_osc8() {
        let source = "[Rapporto](docs/report.md) e [web](https://example.com/guide).\n";
        let root = std::env::current_dir().unwrap();
        let expected = url::Url::from_file_path(root.join("docs/report.md")).unwrap();
        let out = drain(screen(), &[source]);
        assert!(out.contains(&format!("\x1b]8;;{expected}\x07")), "{out:?}");
        assert!(
            out.contains("\x1b]8;;https://example.com/guide\x07"),
            "{out:?}"
        );
        let mut unsupported = screen();
        unsupported.hyperlinks = false;
        let fallback = bare(&drain(unsupported, &[source]));
        assert!(
            fallback.contains("docs/report.md"),
            "fallback retains a copyable relative destination: {fallback}"
        );
        assert!(!fallback.contains("\x1b]8;"));
        assert_eq!(drain(Capabilities::plain(), &[source]), source);
    }

    // Catches: code-styled labels lose their URI, or a workspace switch retargets links to the old root.
    #[test]
    fn code_links_follow_the_selected_workspace_without_expanding_the_label() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let source = "[`docs/guida.md`](<docs/guida è.md#part>)\n";
        let mut caps = screen();
        caps.depth = Depth::None;
        let mut answer = Answer::new(caps, Some(first.path()));
        answer.push(source);
        let first_out = answer.finish();
        let first_base = url::Url::from_directory_path(first.path()).unwrap();
        assert!(
            first_out.contains(&format!(
                "\x1b]8;;{first_base}docs/guida%20%C3%A8.md#part\x07"
            )),
            "{first_out:?}"
        );
        assert!(first_out.contains("docs/guida.md"));
        assert!(
            !first_out.contains("(docs/"),
            "supported links retain the short code label"
        );
        answer.set_workspace(Some(second.path()));
        answer.push(source);
        let second_out = answer.finish();
        let second_base = url::Url::from_directory_path(second.path()).unwrap();
        assert!(second_out.contains(&format!(
            "\x1b]8;;{second_base}docs/guida%20%C3%A8.md#part\x07"
        )));
        assert!(!second_out.contains(first_base.as_str()));

        caps.hyperlinks = false;
        let mut fallback = Answer::new(caps, Some(second.path()));
        fallback.push("[**Rapporto** completo](docs/report.md)\n");
        let text = fallback.finish();
        assert_eq!(
            text.matches("docs/report.md").count(),
            1,
            "one fallback destination per link"
        );
        assert!(!text.contains('\x1b'));
    }

    #[test]
    fn a_screen_receives_a_rendering() {
        let out = drain(screen(), &["Some **bold** text.\n"]);
        assert!(out.contains("\x1b[1mbold\x1b[0m"), "{out:?}");
        assert!(!out.contains("**"));
    }

    /// The point of splitting at all: a finished paragraph is drawn while the
    /// next one is still arriving.
    #[test]
    fn a_finished_block_is_drawn_before_the_next_one_arrives() {
        let mut answer = Answer::new(screen(), None);
        assert_eq!(answer.push("First paragraph."), "");
        let flushed = answer.push("\n\nSecond para");
        assert!(flushed.contains("First paragraph."), "{flushed:?}");
        assert!(
            !flushed.contains("Second"),
            "the unfinished block waits: {flushed:?}"
        );
        assert!(answer.finish().contains("Second para"));
    }

    /// The case that makes a naive "flush on blank line" wrong. A blank line
    /// *inside* a fence is not a block boundary, and flushing there renders
    /// half a code block as prose.
    #[test]
    fn a_blank_line_inside_a_fence_is_not_a_boundary() {
        let mut answer = Answer::new(screen(), None);
        answer.push("```rust\nfn a() {}\n");
        let flushed = answer.push("\nfn b() {}\n");
        assert_eq!(flushed, "", "still inside the fence: {flushed:?}");
        let out = answer.push("```\n\n");
        assert!(out.contains("fn a()") && out.contains("fn b()"), "{out:?}");
        assert!(!out.contains("```"));
    }

    /// A table cannot be laid out until its widest cell has arrived. It must
    /// therefore never be flushed halfway.
    #[test]
    fn a_table_is_rendered_once_and_whole() {
        let source =
            "| provider | endpoint |\n|---|---|\n| a | one |\n| bb | a much longer one |\n\n";
        let out = drain(screen(), &source.split_inclusive('|').collect::<Vec<_>>());
        let rows: Vec<&str> = out.lines().filter(|line| line.contains('│')).collect();
        assert_eq!(rows.len(), 3, "header and two rows, drawn once: {out}");
        // Every rule and every row is the same width, which is only true if the
        // whole table was laid out together.
        let widths: Vec<usize> = out
            .lines()
            .map(|line| crate::render::line::cells(&bare(line)))
            .collect();
        assert_eq!(widths.len(), 6, "{out}");
        assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{out}");
    }

    /// However the deltas are cut up, the rendering is the same. A boundary
    /// that depended on where the provider chunked its SSE would be a
    /// rendering that changed with the network.
    #[test]
    fn the_result_does_not_depend_on_where_the_stream_was_cut() {
        let source = "# H\n\nOne **two** three.\n\n- a\n- b\n\n```rs\nlet x = 1;\n```\n\nEnd.\n";
        let whole = drain(screen(), &[source]);
        let by_char: Vec<String> = source.chars().map(|c| c.to_string()).collect();
        let by_char: Vec<&str> = by_char.iter().map(String::as_str).collect();
        assert_eq!(drain(screen(), &by_char), whole);
        let by_line: Vec<&str> = source.split_inclusive('\n').collect();
        assert_eq!(drain(screen(), &by_line), whole);
    }

    /// A blank line is only a block boundary at the **top level**. Inside a
    /// list it separates two items of one list, and flushing there renders the
    /// first half as a finished list and the continuation as something else
    /// entirely — an indented paragraph that has lost its bullet, or an ordered
    /// list that starts counting again.
    ///
    /// The rule is not "a blank line ends a block". It is "a blank line ends a
    /// block that nothing is inside".
    #[test]
    fn a_blank_line_inside_a_list_is_not_a_boundary() {
        let loose = "- first item\n\n- second item\n\n  a continuation of the second\n\n";
        let out = drain(screen(), &[loose]);
        assert_eq!(out.matches('•').count(), 2, "one list, two bullets: {out}");

        // And the same document cut into deltas renders identically, which is
        // the property a mid-list flush destroys.
        let by_line: Vec<&str> = loose.split_inclusive('\n').collect();
        assert_eq!(drain(screen(), &by_line), out);
    }

    /// The same rule for the other containers: a table row is not a block, and
    /// a blockquote that continues after a blank line is one quote.
    #[test]
    fn no_container_is_flushed_before_it_closes() {
        let quote = "> first paragraph of the quote\n>\n> second paragraph\n\nAfter.\n";
        let out = drain(screen(), &quote.split_inclusive('\n').collect::<Vec<_>>());
        let bars = out.lines().filter(|line| line.contains('▌')).count();
        assert_eq!(bars, 3, "one quote, three lines of it: {out}");
    }

    #[test]
    fn an_empty_answer_writes_nothing() {
        assert_eq!(drain(screen(), &[]), "");
        assert_eq!(drain(screen(), &["   \n\n  "]), "");
        assert_eq!(drain(Capabilities::plain(), &[]), "");
    }

    #[test]
    fn blocks_are_separated_by_one_blank_line_and_none_leads() {
        let out = drain(screen(), &["one\n\n", "two\n\n", "three\n"]);
        assert!(!out.starts_with('\n'), "{out:?}");
        assert!(!out.contains("\n\n\n"), "{out:?}");
        assert_eq!(out.matches("\n\n").count(), 2, "{out:?}");
    }
}

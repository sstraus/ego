//! Recognize completed composer redraws in PTY transcripts.

#[cfg(windows)]
use super::pty::DSR_QUERY;

pub const HIDE_CURSOR: &[u8] = b"\x1b[?25l";
const SHOW_CURSOR: &[u8] = b"\x1b[?25h";
#[cfg(windows)]
const WORKING: &[u8] = b"working \xe2\x80\x94 Esc cancels";
#[cfg(windows)]
const CANCELLING: &[u8] = b"cancelling active work";

pub fn ready_prompt_count(output: &[u8]) -> usize {
    ready_prompt_count_at(output, (24, 120))
}

pub fn composer_prompt_count(output: &[u8]) -> usize {
    composer_prompt_count_at(output, (24, 120))
}

pub fn ready_prompt_count_at(output: &[u8], size: (u16, u16)) -> usize {
    prompt_count(output, size, false)
}

pub fn composer_prompt_count_at(output: &[u8], size: (u16, u16)) -> usize {
    prompt_count(output, size, true)
}

/// A completed, idle composer. Only empty frames authorize scripted input
/// and EOF. Tests that expect a retained draft can also observe a typed frame.
#[cfg(not(windows))]
fn prompt_count(output: &[u8], size: (u16, u16), allow_draft: bool) -> usize {
    framed_prompt_count(output, size, allow_draft)
}

fn framed_prompt_count(output: &[u8], (rows, cols): (u16, u16), allow_draft: bool) -> usize {
    output
        .windows(HIDE_CURSOR.len())
        .enumerate()
        .filter(|(_, window)| *window == HIDE_CURSOR)
        .filter(|(start, _)| {
            let frame = &output[start + HIDE_CURSOR.len()..];
            let Some(end) = frame
                .windows(SHOW_CURSOR.len())
                .position(|window| window == SHOW_CURSOR)
            else {
                return false;
            };
            let mut parser = vt100::Parser::new(rows, cols, 0);
            parser.process(&frame[..end]);
            let contents = parser.screen().contents();
            let last_row = contents
                .trim_end()
                .lines()
                .last()
                .unwrap_or_default()
                .trim_start();
            #[cfg(windows)]
            {
                // ConPTY can clear more rows than this independent frame's
                // parser grid, scrolling the prompt out of that model. Keep
                // the strict completed empty-tail check for those frames.
                let native = &frame[..end + SHOW_CURSOR.len()];
                let busy = contents.contains("Esc to interrupt")
                    || [b"Esc to interrupt".as_slice(), WORKING, CANCELLING]
                        .iter()
                        .any(|needle| native.windows(needle.len()).any(|bytes| bytes == *needle));
                if !busy
                    && native.iter().enumerate().any(|(position, byte)| {
                        *byte == b'>' && windows_empty_repaint(&native[position..], (rows, cols))
                    })
                {
                    return true;
                }
            }
            !contents.contains("Esc to interrupt")
                && (last_row == ">"
                    || last_row.ends_with(" | >")
                    || (allow_draft && last_row.starts_with("> ")))
        })
        .count()
}

#[cfg(windows)]
fn prompt_count(output: &[u8], size: (u16, u16), allow_draft: bool) -> usize {
    if output
        .windows(HIDE_CURSOR.len())
        .any(|bytes| bytes == HIDE_CURSOR)
    {
        return framed_prompt_count(output, size, allow_draft);
    }
    let is_busy = |position: usize| {
        let line_start = output[..position]
            .iter()
            .rposition(|byte| matches!(byte, b'\r' | b'\n'))
            .map_or(0, |position| position + 1);
        let prefix = &output[line_start..position];
        prefix
            .windows(WORKING.len())
            .any(|window| window == WORKING)
            || prefix
                .windows(CANCELLING.len())
                .any(|window| window == CANCELLING)
    };
    let after_dsr = output
        .windows(DSR_QUERY.len())
        .rposition(|window| window == DSR_QUERY)
        .map_or(0, |position| position + DSR_QUERY.len());
    output
        .iter()
        .enumerate()
        .filter(|(position, byte)| {
            if **byte != b'>' || is_busy(*position) {
                return false;
            }
            if !allow_draft {
                return *position >= after_dsr && windows_empty_repaint(&output[*position..], size);
            }
            let is_status_prompt = output
                .get(position.saturating_sub(2)..*position)
                .is_some_and(|prefix| prefix == b"| ");
            // ConPTY may pad the empty composer row with spaces instead of
            // erasing it, and then reset the status colour the row was drawn in.
            let tail = &output[position + 1..];
            let tail = &tail[tail.iter().take_while(|byte| **byte == b' ').count()..];
            let tail = tail.strip_prefix(b"\x1b[m").unwrap_or(tail);
            is_status_prompt
                || tail.is_empty()
                || tail.starts_with(b"\x1b[K")
                || tail.starts_with(b"\x1b[1C")
                || tail.starts_with(b"\r")
                || tail.starts_with(b"\n")
        })
        .count()
}

// ConPTY may omit cursor-hide and pad the row or erase its tail. Do not let a
// show from another line or repaint certify the candidate prompt.
#[cfg(any(windows, test))]
fn windows_empty_repaint(tail: &[u8], (rows, cols): (u16, u16)) -> bool {
    let Some(end) = tail
        .windows(SHOW_CURSOR.len())
        .position(|w| w == SHOW_CURSOR)
    else {
        return false;
    };
    let frame = &tail[..end];
    // ConPTY can erase the rows below the prompt before restoring its cursor.
    // The row may also be padded, with a direct cursor move after the newline.
    let frame = if let Some(newline) = frame.iter().position(|byte| matches!(byte, b'\r' | b'\n')) {
        let Some(mut remainder) = frame[newline..].strip_prefix(b"\r\n") else {
            return false;
        };
        // ConPTY can alternate EL and space-filled rows within one clear.
        // Consume only blank rows; visible text must still fail before CUP.
        loop {
            if let Some(next) = remainder.strip_prefix(b"\x1b[K") {
                remainder = next;
            } else {
                let padding = remainder.iter().take_while(|byte| **byte == b' ').count();
                if padding > 0 {
                    let Some(next) = remainder[padding..].strip_prefix(b"\r\n") else {
                        return false;
                    };
                    remainder = next;
                    continue;
                }
            }
            let Some(next) = remainder.strip_prefix(b"\r\n") else {
                break;
            };
            remainder = next;
        }
        let Some(position) = remainder
            .strip_prefix(b"\x1b[")
            .and_then(|bytes| bytes.strip_suffix(b"H"))
        else {
            return false;
        };
        let Some(separator) = position.iter().position(|byte| *byte == b';') else {
            return false;
        };
        if ![&position[..separator], &position[separator + 1..]]
            .iter()
            .all(|coordinate| !coordinate.is_empty() && coordinate.iter().all(u8::is_ascii_digit))
        {
            return false;
        }
        &frame[..newline]
    } else {
        frame
    };
    if !(frame.starts_with(b"> ") || frame.starts_with(b">\x1b[K"))
        || frame.windows(HIDE_CURSOR.len()).any(|w| w == HIDE_CURSOR)
    {
        return false;
    }
    let mut parser = vt100::Parser::new(rows, cols, 0);
    parser.process(frame);
    parser.screen().contents().trim_end() == ">"
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: the empty row below a busy ConPTY footer authorizes the next
    // input before settlement, or authorizes /quit while work is still active.
    #[cfg(windows)]
    #[test]
    fn conpty_busy_repaint_does_not_authorize_input() {
        // Final redraw from public gate 51314752954, Windows PTY job 158522812882.
        let busy = "\x1b[?25l\x1b[100C\r\n\x1b[100C\x1b[?2026l\r\n\x1b[22;1H◐ Working 0s · ↓ ~6 tokens \x1b[2m· Esc to interrupt\x1b[22m                                                       \r\n>                                                                                                   \r\n\x1b[23;3H\x1b[?25h";
        assert_eq!(ready_prompt_count_at(busy.as_bytes(), (24, 100)), 0);
        let idle = b"\x1b[?25l\x1b[22;1H\x1b[K\r\n>\x1b[K\r\n\x1b[K\x1b[23;3H\x1b[?25h";
        assert_eq!(ready_prompt_count_at(idle, (24, 100)), 1);
    }

    #[test]
    fn prompt_oracle_keeps_distinct_rows_and_rejects_a_conpty_draft() {
        // Inject two valid CUP writes whose rows collide on the old 24-row grid.
        #[cfg(not(windows))]
        {
            let frame = b"\x1b[?25l\x1b[26;1H> \x1b[25;1Hstatus\x1b[?25h";
            assert_eq!(ready_prompt_count_at(frame, (40, 160)), 1);
            assert_eq!(ready_prompt_count_at(frame, (24, 120)), 0);
        }
        // Inject a draft (not claimed as a native capture), including a split
        // cursor-show and a cursor-show from a different line.
        for tail in [
            b"> /fork\x1b[?25h".as_slice(),
            b"> \x1b[?25",
            b"> \r\n\x1b[?25h",
        ] {
            assert!(!windows_empty_repaint(tail, (24, 80)));
        }
        assert!(windows_empty_repaint(b">   \x1b[m\x1b[?25h", (24, 80)));
    }

    #[test]
    fn conpty_empty_repaint_accepts_padded_usage_prompt_only_after_cursor_move() {
        // Suffix from the native /usage wait; padding shortened for readability.
        assert!(windows_empty_repaint(
            b">   \r\n\x1b[39;3H\x1b[?25h",
            (40, 100)
        ));
        assert!(!windows_empty_repaint(b">   \r\n\x1b[?25h", (40, 100)));
        assert!(!windows_empty_repaint(
            b"> /usage\r\n\x1b[39;3H\x1b[?25h",
            (40, 100)
        ));
    }

    #[test]
    fn conpty_empty_repaint_accepts_recorded_space_rows_but_rejects_text() {
        // Exact final prompt suffix from wave-six up-recall on native Windows.
        // Catches rejection of space-filled blank rows before CUP + SHOW.
        let captured = b">                                                                               \r\n                                                                                \r\n\x1b[22;3H\x1b[?25h";
        assert!(windows_empty_repaint(captured, (24, 80)));
        #[cfg(windows)]
        assert_eq!(ready_prompt_count_at(captured, (24, 80)), 1);

        let mut visible_row = captured.to_vec();
        let row_start = captured
            .windows(2)
            .position(|bytes| bytes == b"\r\n")
            .unwrap()
            + 2;
        visible_row[row_start] = b'x';
        assert!(!windows_empty_repaint(&visible_row, (24, 80)));
        #[cfg(windows)]
        assert_eq!(ready_prompt_count_at(&visible_row, (24, 80)), 0);
    }

    // Catches: rejecting a real empty composer when ConPTY alternates EL,
    // padding, then EL again, without admitting visible text on either row.
    #[test]
    fn conpty_empty_repaint_accepts_recorded_mixed_blank_rows_not_text() {
        // Exact catalogue cancellation suffix, native 9c9989dd5, 45x100.
        let captured = b">\x1b[K\x1b[m\r\n\x1b[K\r\n                                                                                                    \r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\r\n\x1b[K\x1b[20;3H\x1b[?25h";
        assert!(windows_empty_repaint(captured, (45, 100)));
        #[cfg(windows)]
        assert_eq!(ready_prompt_count_at(captured, (45, 100)), 1);

        let padding = captured.iter().position(|byte| *byte == b' ').unwrap();
        let cleared = captured
            .windows(b"\r\n\x1b[K".len())
            .position(|bytes| bytes == b"\r\n\x1b[K")
            .unwrap()
            + b"\r\n\x1b[K".len();
        for position in [padding, cleared] {
            let mut visible = captured.to_vec();
            visible.insert(position, b'x');
            assert!(!windows_empty_repaint(&visible, (45, 100)));
            #[cfg(windows)]
            assert_eq!(ready_prompt_count_at(&visible, (45, 100)), 0);
        }
    }

    #[test]
    fn conpty_empty_repaint_accepts_cleared_rows_but_not_visible_text() {
        // Suffix from the native Windows cancelled_stream_usage gate failure,
        // shortened to two identical row erases.
        let captured = b">\x1b[K\r\n\x1b[K\r\n\x1b[K\x1b[25;3H\x1b[?25h";
        assert!(windows_empty_repaint(captured, (40, 120)));
        assert!(!windows_empty_repaint(
            b">\x1b[K\r\n\x1b[Kother output\x1b[25;3H\x1b[?25h",
            (40, 120)
        ));
    }
}

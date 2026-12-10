use super::*;

// Catches: raw provider errors and retry notes accumulate instead of replacing
// the live row, or recovery drops the cause instead of settling one receipt.
#[test]
fn three_provider_retries_replace_one_row_and_recovery_keeps_one_receipt() {
    retry_contract("xterm-256color", false, true);
}

// Catches: explicit plain output still replaces retry diagnostics.
#[test]
fn plain_retry_notices_are_appended() {
    retry_contract("xterm-256color", true, false);
}

// Catches: a dumb terminal receives live retry repaint state.
#[test]
fn dumb_retry_notices_are_appended() {
    retry_contract("dumb", false, false);
}

fn retry_contract(term: &str, plain: bool, live: bool) {
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Status(503),
            Reply::Status(503),
            Reply::StatusRetryAfter {
                status: 503,
                seconds: 3,
            },
            Reply::Sse(text("RETRY-RECOVERED")),
        ],
        ..Plan::default()
    });
    let ego = Ego::against(&stub)
        .conversing()
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--retry",
            "3",
        ])
        .env("TERM", term);
    let ego = if plain { ego.arg("--plain") } else { ego };
    ego.file("AGENTS.md", "# retry surface fixture\n");
    let (session, mut input, reader) = PtySession::start(&ego, 40, 180, Some((40, 180)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, 0);
    input.write_all(b"retry line\r").unwrap();
    input.flush().unwrap();
    for attempt in 1..3 {
        until_normalized(&reader, &mut output, 0, &format!("attempt {attempt}/3"));
        force_retry(&mut input);
    }
    until_normalized(&reader, &mut output, 0, "attempt 3/3");
    settle_for_absence(&reader, &mut output);
    let before = screen_rows(&output, 40, 180).join("\n");
    if !live {
        assert!(
            cause_colours(&output)
                .iter()
                .all(|colour| *colour == vt100::Color::Default)
        );
    }
    let live_count = cause_colours(&output).len();
    let start = output.len();
    force_retry(&mut input);
    until_normalized(&reader, &mut output, start, "RETRY-RECOVERED");
    until_prompt_from(&reader, &mut output, start);
    settle_for_absence(&reader, &mut output);
    let after = screen_rows(&output, 40, 180).join("\n");
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    eprintln!("BEFORE SCREEN:\n{before}\nAFTER SCREEN:\n{after}");
    if !live {
        assert!(live_count >= 3, "plain notices must append: {before}");
        return;
    }
    assert_eq!(live_count, 1, "one live cause row: {before}");
    assert_eq!(
        cause_colours(&output).len(),
        1,
        "one settled cause: {after}"
    );
    assert!(!after.contains("retrying in"), "stale retry row: {after}");
}

// Catches: retry and recovery both use the neutral diagnostic style.
#[test]
fn overload_retry_is_red_and_recovery_receipt_is_green() {
    retry_colour_contract(true, false);
}

// Catches: settling an exhausted retry applies success colour unconditionally.
#[test]
fn exhausted_retry_receipt_stays_red_without_green() {
    retry_colour_contract(false, false);
}

// Catches: live retry painting bypasses NO_COLOR on an interactive terminal.
#[test]
fn no_color_retry_and_recovery_remain_uncoloured() {
    retry_colour_contract(true, true);
}

fn retry_colour_contract(recovers: bool, no_color: bool) {
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Status(503),
            Reply::StatusRetryAfter {
                status: 503,
                seconds: 3,
            },
            if recovers {
                Reply::Sse(text("RETRY-RECOVERED"))
            } else {
                Reply::Status(503)
            },
        ],
        ..Plan::default()
    });
    let ego = Ego::against(&stub)
        .conversing()
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--retry",
            "2",
        ])
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor");
    let ego = if no_color {
        ego.env("NO_COLOR", "1")
    } else {
        ego
    };
    ego.file("AGENTS.md", "# retry colour fixture\n");
    let (session, mut input, reader) = PtySession::start(&ego, 40, 180, Some((40, 180)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, 0);
    input.write_all(b"retry colours\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, 0, "attempt 1/2");
    force_retry(&mut input);
    until_normalized(&reader, &mut output, 0, "attempt 2/2");
    settle_for_absence(&reader, &mut output);
    let before = output.clone();
    let start = output.len();
    force_retry(&mut input);
    // The force notice repaints the prompt at once, so wait for the outcome
    // itself before the prompt that follows it.
    until_normalized(
        &reader,
        &mut output,
        start,
        if recovers {
            "RETRY-RECOVERED"
        } else {
            "stopped"
        },
    );
    until_prompt_from(&reader, &mut output, start);
    settle_for_absence(&reader, &mut output);
    let after = output.clone();
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    let red = vt100::Color::Rgb(221, 151, 158); // Palette::ERROR
    let green = vt100::Color::Rgb(151, 207, 167); // Palette::ADDED_FG (successful tool rows)
    let expected_live = if no_color { vt100::Color::Default } else { red };
    let expected_receipt = if no_color {
        vt100::Color::Default
    } else if recovers {
        green
    } else {
        red
    };
    let live = cause_colours(&before);
    let settled = cause_colours(&after);
    assert_eq!(live, vec![expected_live], "one red live cause row");
    assert_eq!(
        settled,
        vec![expected_receipt],
        "one outcome-coloured receipt; screen={:?}",
        screen_rows(&after, 40, 180)
    );
    if !recovers {
        let receipt = screen_rows(&after, 40, 180).join(" ");
        assert!(receipt.contains("stopped"), "{receipt}");
        assert!(
            receipt.contains("send a new prompt to continue"),
            "{receipt}"
        );
        assert!(!receipt.contains("review the output"), "{receipt}");
        assert!(
            !String::from_utf8_lossy(&after).contains("\x1b[38;2;151;207;167m"),
            "failed turn emitted success colour"
        );
    }
}

/// A 503 is a capacity refusal that waits minutes (#855-9071); Meta-r ends
/// the wait through the same control a person uses.
fn force_retry(input: &mut impl std::io::Write) {
    input.write_all(b"\x1br").expect("Meta-r");
    input.flush().unwrap();
}

/// Colours of the rendered rows that name the provider cause. Matching the
/// whole `HTTP 503` cause keeps unrelated digits out of the count: a turn
/// that took 503 ms renders `Turn elapsed 503ms` on its own row.
fn cause_colours(output: &[u8]) -> Vec<vt100::Color> {
    const CAUSE: &str = "HTTP 503";
    let mut parser = vt100::Parser::new(40, 180, 0);
    parser.process(output);
    let screen = parser.screen();
    let mut colours = Vec::new();
    for row in 0..40 {
        for col in 0..=(180 - CAUSE.len() as u16) {
            let text: String = (col..col + CAUSE.len() as u16)
                .map(|column| screen.cell(row, column).unwrap().contents())
                .collect();
            if text == CAUSE {
                // The colour of the status code itself, as before.
                colours.push(screen.cell(row, col + 5).unwrap().fgcolor());
                // A detailed cause can repeat the status code on one receipt.
                // Count rendered rows, not occurrences within the same row.
                break;
            }
        }
    }
    colours
}

// Catches: one receipt containing HTTP 503 and the provider's own 503 detail
// is mistaken for two separately rendered receipts.
#[test]
fn cause_colours_counts_receipt_rows_not_repeated_status_codes() {
    let red = vt100::Color::Rgb(221, 151, 158);
    let one = b"\x1b[38;2;221;151;158mHTTP 503: provider detail also says 503\x1b[0m";
    assert_eq!(cause_colours(one), vec![red]);
    let mut two = one.to_vec();
    two.extend_from_slice(b"\r\n");
    two.extend_from_slice(one);
    assert_eq!(cause_colours(&two), vec![red, red]);
}

// Catches: a turn that took 503 ms renders `Turn elapsed 503ms`, and the
// oracle counts that elapsed row as a second settled receipt (wave on
// f251be73d7: `one settled cause` left 2, right 1).
#[test]
fn cause_colours_ignores_503_outside_the_provider_cause() {
    let green = vt100::Color::Rgb(151, 207, 167);
    let screen = b"\x1b[38;2;151;207;167m\xce\xb5go: the provider returned HTTP 503 \xe2\x80\x94 retry succeeded\x1b[0m\r\n\r\nRETRY-RECOVERED\r\n\r\n\xce\xb5go: Turn elapsed 503ms \xc2\xb7 done 6:20 AM\r\n";
    assert_eq!(cause_colours(screen), vec![green]);
}

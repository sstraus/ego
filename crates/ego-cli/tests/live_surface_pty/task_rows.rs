use super::*;

// Catches: an attached child's accepted prompt clears the composer without
// restoring the Ctrl+S draft from that child's session stash.
#[test]
fn attached_child_submission_restores_parked_prompt_without_another_ctrl_s() {
    let (reply, gate) = gated_paced_line("CHILD-PARKED-READY");
    struct ReleaseOnDrop(Arc<ReleaseGate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(Arc::clone(&gate));
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "task-parked",
                "task",
                r#"{"name":"Parked child","prompt":"CHILD-PARKED","background":true}"#,
            )),
            Reply::Sse(text("PARENT-PARKED-DONE")),
        ],
        prompt_completions: vec![("CHILD-PARKED".into(), vec![reply])],
        ..Plan::default()
    });
    let ego = Ego::against(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--sandbox",
        "off",
        "--mode",
        "yolo",
    ]);
    ego.file("AGENTS.md", "# parked child fixture\n");
    let (session, mut input, reader) = PtySession::start(&ego, 24, 100, Some((24, 100)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, 0);
    let start = output.len();
    input.write_all(b"launch parked child\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "PARENT-PARKED-DONE");
    let attach_start = output.len();
    input.write_all(b"/tasks t1\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, attach_start, "Attached to t1");
    let stash_start = output.len();
    input.write_all(b"parked child prompt\x13").unwrap();
    input.flush().unwrap();
    until_draft_ready(&reader, &mut output, stash_start);
    let submit_start = output.len();
    input.write_all(b"send child prompt\r").unwrap();
    input.flush().unwrap();
    until_from(&reader, &mut output, submit_start, b"parked child prompt");
    let visible = screen_rows(&output, 24, 100).join("\n");
    assert!(visible.contains("> parked child prompt"), "{visible}");
    gate.release();
    input.write_all(b"\x15/tasks /detach\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, submit_start, "Returned to parent");
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
}

// Catches: each child row repeats the task label instead of sharing one header.
#[test]
fn child_tool_calls_share_one_task_header_and_keep_output_width() {
    let label = "Inspect diff accounting seam";
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("task1", "task", &serde_json::json!({"name": label, "prompt": "Read calc.py then print three progress lines"}).to_string())),
            Reply::Sse(tool_call("read1", "read", r#"{"files":[{"path":"calc.py"}]}"#)),
            Reply::Sse(tool_call("exec1", "exec", r#"{"argv":["printf","TASK-535-one\\nTASK-535-two\\nTASK-535-three\\n"]}"#)),
            Reply::Sse(text("child final")),
            Reply::Sse(text("TASK-535-DONE")),
        ],
        ..Plan::default()
    });
    let ego = Ego::against(&stub)
        .conversing()
        .env("TERM", "xterm-256color")
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--mode",
            "yolo",
        ]);
    ego.file("AGENTS.md", "# task rows fixture\n");
    ego.file("calc.py", "print('hello')\n");
    let (session, mut input, reader) = PtySession::start(&ego, 40, 80, Some((40, 80)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, 0);
    let start = output.len();
    input.write_all(b"inspect with a task\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "TASK-535-DONE");
    until_prompt_from(&reader, &mut output, start);
    until_screen(&reader, &mut output, (40, 80), |screen| {
        screen.contains(&format!("↳ task {label}"))
            && screen.contains("✓ $ printf")
            && ["TASK-535-one", "TASK-535-two", "TASK-535-three"]
                .iter()
                .all(|tail| screen.contains(tail))
    });
    let rows = screen_rows(&output, 40, 80);
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    assert_eq!(
        rows.iter()
            .filter(|row| row.contains('↳') && row.contains(label))
            .count(),
        1,
        "task label repeated across child rows: {rows:?}"
    );
    let header = rows
        .iter()
        .position(|row| row.trim() == format!("↳ task {label}"))
        .expect("explicit task header");
    let read = rows
        .iter()
        .position(|row| row.trim_start().starts_with("✓ read calc.py"))
        .expect("child read row");
    let exec = rows
        .iter()
        .position(|row| row.trim_start().starts_with("✓ $ printf"))
        .expect("child exec row");
    assert!(header < read && read < exec);
    assert!(rows[read].starts_with("    ") && rows[exec].starts_with("    "));
    for tail in ["TASK-535-one", "TASK-535-two", "TASK-535-three"] {
        assert!(
            rows.iter()
                .any(|row| row.trim() == tail && row.starts_with("      ")),
            "lost output tail: {rows:?}"
        );
    }
    assert!(!rows.join("\n").contains("duration unavailable"));
}

// Catches: real task progress never reaches the seat, includes parent tokens,
// or remains on screen after the child settles.
#[test]
fn running_child_activity_is_cyan_and_retires_without_corrupting_the_composer() {
    let (reply, gate) = gated_paced_line("CHILD-643-STREAM");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "task643",
                "task",
                r#"{"name":"Inspect ledger","prompt":"Read ledger.txt then respond"}"#,
            )),
            Reply::Sse(tool_call(
                "read643",
                "read",
                r#"{"files":[{"path":"ledger.txt"}]}"#,
            )),
            reply,
            Reply::Sse(text("PARENT-643-DONE")),
        ],
        ..Plan::default()
    });
    let ego = Ego::against(&stub)
        .conversing()
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--mode",
            "yolo",
        ]);
    ego.file("AGENTS.md", "# child activity fixture\n");
    ego.file("ledger.txt", "usage ledger\n");
    let command = ego.pty_command();
    let (session, mut input, reader) = PtySession::start_command(command, 24, 80, Some((24, 80)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, 0);
    let start = output.len();
    input.write_all(b"inspect with a child\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "Responding");
    until_screen(&reader, &mut output, (24, 80), |screen| {
        screen.contains("requested: task")
            && screen.contains("Working")
            && screen.contains("○ Inspect ledger")
            && screen.contains("· ↓ 4 tokens")
    });
    let live = output.clone();
    gate.release();
    until_normalized(&reader, &mut output, start, "PARENT-643-DONE");
    until_prompt_from(&reader, &mut output, start);
    until_screen(&reader, &mut output, (24, 80), |screen| {
        screen.contains("PARENT-643-DONE") && !screen.contains("○ Inspect ledger")
    });
    let settled = output.clone();
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.finish(input, PROGRESS_DEADLINE, &output).success());
    let mut screen = vt100::Parser::new(24, 80, 0);
    screen.process(&live);
    let visible = screen.screen().contents();
    let rows: Vec<_> = visible.lines().collect();
    let index = rows
        .iter()
        .position(|row| row.contains("○ Inspect ledger"))
        .expect(&visible);
    assert!(
        rows[index].contains("Responding") && rows[index].trim_end().ends_with("· ↓ 4 tokens"),
        "{visible}"
    );
    // The running task tool keeps its own command row under Working.
    assert!(rows[index - 1].contains("requested: task"), "{visible}");
    assert!(rows[index - 2].contains("Working"), "{visible}");
    assert_eq!(rows[index + 1].trim(), ">");
    // `contents().lines()` joins soft-wrapped rows. Locate the physical row
    // independently before reading its colour cell.
    let physical_row = screen
        .screen()
        .rows(0, screen.screen().size().1)
        .position(|row| row.contains('○'))
        .expect("child activity row");
    assert_eq!(
        screen
            .screen()
            .cell(physical_row as u16, 0)
            .unwrap()
            .fgcolor(),
        vt100::Color::Rgb(0, 255, 255),
        "child colour; raw: {:?}",
        String::from_utf8_lossy(&live)
    );
    screen.process(&settled[live.len()..]);
    assert!(
        !screen.screen().contents().contains("○ Inspect ledger"),
        "{}",
        screen.screen().contents()
    );
}

// Catches: the durable runtime has no seat relay, or parent idle clears its child row.
#[test]
fn durable_child_activity_survives_parent_idle_and_retires_in_the_real_pty() {
    let (reply, gate) = gated_paced_line("BACKGROUND-644-STREAM");
    struct ReleaseOnDrop(Arc<ReleaseGate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(Arc::clone(&gate));
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "task644",
                "task",
                r#"{"name":"Inspect durable","prompt":"BACKGROUND-644","background":true}"#,
            )),
            Reply::Sse(text("PARENT-644-DONE")),
        ],
        prompt_completions: vec![(
            "BACKGROUND-644".into(),
            vec![
                Reply::Sse(tool_call(
                    "read644",
                    "read",
                    r#"{"files":[{"path":"ledger.txt"}]}"#,
                )),
                reply,
            ],
        )],
        ..Plan::default()
    });
    let ego = Ego::against(&stub)
        .conversing()
        .env("TERM", "xterm-256color")
        .env("TUIC_SOCKET", "owned-background-fixture")
        .env("COLORTERM", "truecolor")
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--mode",
            "yolo",
        ]);
    ego.file("AGENTS.md", "# durable activity fixture\n");
    ego.file("ledger.txt", "usage ledger\n");
    let command = ego.pty_command();
    let (session, mut input, reader) = PtySession::start_command(command, 24, 100, Some((24, 100)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, 0);
    let start = output.len();
    input.write_all(b"launch durable task\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "PARENT-644-DONE");
    until_normalized(&reader, &mut output, start, "qwen3 · off · yolo");
    // Idle replaces Working with the status row via an indicator-only paint,
    // not necessarily a full composer redraw. Inspect the complete screen
    // after each cursor-restoring paint following the answer. A received child
    // request does not prove its gated response head has reached the screen;
    // wait for that row too, rather than capturing its preceding Working state.
    let deadline = Instant::now() + PROGRESS_DEADLINE;
    loop {
        let rows = screen_rows(&output, 24, 100);
        let complete = if cfg!(windows) {
            // Native captures restore the cursor before an optional SGR reset;
            // the host does not preserve the Unix synchronized-update suffix.
            output.ends_with(b"\x1b[?25h") || output.ends_with(b"\x1b[?25h\x1b[m")
        } else {
            output.ends_with(b"\x1b[?25h\x1b[?2026l")
        };
        if complete
            && rows.iter().any(|row| row.contains("qwen3 · off · yolo"))
            && !rows.iter().any(|row| row.contains("Working"))
            && rows.iter().any(|row| row.trim() == ">")
            && rows.iter().any(|row| {
                row.contains("○ Inspect durable")
                    && row.contains("Responding")
                    && row.contains("↓ 4 tokens")
            })
        {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let chunk = reader.recv_timeout(remaining).unwrap_or_else(|error| {
            panic!(
                "idle status paint: {error}; rows: {rows:?}; raw: {:?}",
                String::from_utf8_lossy(&output)
            )
        });
        output.extend(chunk);
    }
    // Child progress is deliberately not parent transcript. Probe with editing input
    // to obtain the latest owner-painted frame without depending on provider order.
    let composer_cycle = output.len();
    input.write_all(b"\r").unwrap();
    input.flush().unwrap();
    settle_for_absence(&reader, &mut output);
    input.write_all(b"DRAFT-644").unwrap();
    input.flush().unwrap();
    // A quiet window alone can close before the draft echo under load.
    until_screen(&reader, &mut output, (24, 100), |screen| {
        screen.contains("> DRAFT-644")
            && screen.contains("○ Inspect durable")
            && !screen.contains("Working")
    });
    let live = output.clone();
    // Native idle can arrive before the composer is repainted. Wait for both
    // the retirement signal and the restored draft on the current screen.
    gate.release();
    let deadline = Instant::now() + PROGRESS_DEADLINE;
    loop {
        let visible = screen_rows(&output, 24, 100).join("\n");
        if !visible.contains("○ Inspect durable")
            && visible.contains("> DRAFT-644")
            && String::from_utf8_lossy(&output[live.len()..]).contains("7770;state=idle")
        {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let chunk = reader.recv_timeout(remaining).unwrap_or_else(|error| {
            panic!("waiting for child retirement and draft restoration: {error}: {visible}")
        });
        output.extend(chunk);
    }
    let settled = output.clone();
    input.write_all(b"\x15/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.finish(input, PROGRESS_DEADLINE, &output).success());
    // Catches: empty Enter republishes native idle while the gated child is owned.
    assert!(
        !String::from_utf8_lossy(&live[composer_cycle..]).contains("7770;state=idle"),
        "empty composer retracted owned background busy"
    );
    assert!(String::from_utf8_lossy(&live).contains("7770;state=busy"));
    assert!(
        String::from_utf8_lossy(&settled[live.len()..]).contains("7770;state=idle"),
        "collected child must release native busy"
    );
    let mut screen = vt100::Parser::new(24, 100, 0);
    screen.process(&live);
    let visible = screen.screen().contents();
    let rows: Vec<_> = visible.lines().collect();
    let index = rows
        .iter()
        .position(|row| row.contains("○ Inspect durable"))
        .expect(&visible);
    assert!(
        rows[index].contains("Responding") && rows[index].contains("↓ 4 tokens"),
        "{visible}"
    );
    assert!(
        rows[index].contains('[') && rows[index].contains(']'),
        "missing child identity: {visible}"
    );
    assert!(visible.contains("> DRAFT-644"), "{visible}");
    assert!(
        !visible.contains("Working"),
        "parent must be idle: {visible}"
    );
    // `contents().lines()` joins soft-wrapped rows. Locate the physical row
    // independently before reading its colour cell.
    let physical_row = screen
        .screen()
        .rows(0, screen.screen().size().1)
        .position(|row| row.contains('○'))
        .expect("child activity row");
    assert_eq!(
        screen
            .screen()
            .cell(physical_row as u16, 0)
            .unwrap()
            .fgcolor(),
        vt100::Color::Rgb(0, 255, 255),
        "child colour; raw: {:?}",
        String::from_utf8_lossy(&live)
    );
    screen.process(&settled[live.len()..]);
    assert!(
        !screen.screen().contents().contains("○ Inspect durable"),
        "{}",
        screen.screen().contents()
    );
    assert!(screen.screen().contents().contains("> DRAFT-644"));
}

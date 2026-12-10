//! Native event-boundary probes for the whitespace-draft investigation.

// Catches: the console transport loses the character before event decoding.
#[test]
fn native_whitespace_raw_records() {
    let mut command = portable_pty::CommandBuilder::new(mcp_python());
    command.args([
        "-u",
        "-c",
        include_str!("../fixtures/windows-input-records.py"),
    ]);
    let (session, mut input, reader) =
        PtySession::spawn(command, (24, 120), None, None, |reader, _| reader);
    let mut output = Vec::new();
    until(&reader, &mut output, b"RAW-PROBE-READY");
    input
        .write_all("\x1b[200~  \t\n\n\u{2003}\x1b[201~Z".as_bytes())
        .unwrap();
    input.flush().unwrap();
    until(&reader, &mut output, b"RAW-PROBE-DONE");
    let status = session.finish(input, Duration::from_secs(15), &output);
    let visible = normalized(&output);
    println!("{visible}");
    assert!(status.success(), "{visible}");
    assert!(
        visible.contains("\"char\": 8195"),
        "native console lost U+2003: {visible}"
    );
}

use super::*;
use support::pty::DSR_QUERY;

// Catches: Alt-code text is discarded as a release, or all physical releases become presses.
#[test]
fn native_whitespace_event_boundary() {
    const CHILD: &str = "EGO_TEST_WINDOWS_INPUT_PROBE";
    if std::env::var_os(CHILD).is_some() {
        crossterm::terminal::enable_raw_mode().unwrap();
        crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste).unwrap();
        println!("INPUT-PROBE-READY");
        std::io::stdout().flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut text_events = Vec::new();
        while Instant::now() < deadline {
            if crossterm::event::poll(Duration::from_millis(100)).unwrap() {
                let event = crossterm::event::read().unwrap();
                println!("INPUT-PROBE-EVENT {event:?}");
                if let crossterm::event::Event::Key(key) = &event
                    && let crossterm::event::KeyCode::Char(character @ (' ' | '\u{2003}')) =
                        key.code
                {
                    text_events.push((character, key.kind));
                }
                if matches!(event, crossterm::event::Event::Key(key) if key.code == crossterm::event::KeyCode::Char('Z'))
                {
                    break;
                }
            }
        }
        crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste).unwrap();
        crossterm::terminal::disable_raw_mode().unwrap();
        use crossterm::event::KeyEventKind::{Press, Release};
        assert_eq!(
            text_events,
            [
                (' ', Press),
                (' ', Release),
                (' ', Press),
                (' ', Release),
                ('\u{2003}', Press)
            ],
            "composed text must be input once; physical key releases must remain releases"
        );
        return;
    }
    let mut command = portable_pty::CommandBuilder::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "windows_input_probe::native_whitespace_event_boundary",
        "--nocapture",
    ]);
    command.env(CHILD, "1");
    let (session, mut input, reader) =
        PtySession::spawn(command, (24, 100), None, None, |reader, _| reader);
    let mut output = Vec::new();
    until(&reader, &mut output, b"INPUT-PROBE-READY");
    input
        .write_all("\x1b[200~  \t\n\n\u{2003}\x1b[201~Z".as_bytes())
        .unwrap();
    input.flush().unwrap();
    until(&reader, &mut output, b"Char('Z')");
    let status = session.finish(input, Duration::from_secs(15), &output);
    let visible = normalized(&output);
    println!("{visible}");
    assert!(status.success(), "{visible}");
}

// Catches: the host startup CPR lies about the emulated cursor origin or hangs a short PTY.
#[test]
fn native_host_accepts_first_row_cursor_origin() {
    let mut failures = Vec::new();
    for height in [1, 4, 24] {
        let pair = NativePtySystem::default()
            .openpty(PtySize {
                rows: height,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new(mcp_python());
        command.args(["-u", "-c", "print('FIRST-ROW-PRODUCER', flush=True)"]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut input = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (sender, receiver) = mpsc::channel();
        let reader_join = thread::spawn(move || {
            let mut chunk = [0; 1024];
            while let Ok(length) = reader.read(&mut chunk) {
                if length == 0 || sender.send(chunk[..length].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut output = Vec::new();
        let result = support::pty::wait_for_output(
            &receiver,
            &mut output,
            Duration::from_secs(5),
            |bytes| bytes.windows(DSR_QUERY.len()).any(|part| part == DSR_QUERY),
        );
        let mut started = false;
        if result.is_ok() {
            input.write_all(b"\x1b[1;1R").unwrap();
            input.flush().unwrap();
            started = support::pty::wait_for_output(
                &receiver,
                &mut output,
                Duration::from_secs(5),
                |bytes| {
                    bytes
                        .windows(b"FIRST-ROW-PRODUCER".len())
                        .any(|part| part == b"FIRST-ROW-PRODUCER")
                },
            )
            .is_ok();
        }
        if !started {
            child.kill().unwrap();
            failures.push(format!(
                "height={height}: {:?}",
                String::from_utf8_lossy(&output)
            ));
        }
        let status = child.wait().unwrap();
        println!(
            "height={height}, started={started}, status={status:?}, raw={:?}",
            String::from_utf8_lossy(&output)
        );
        drop(input);
        drop(pair.master);
        reader_join.join().unwrap();
        if started && !status.success() {
            failures.push(format!("height={height}: producer exit {status:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

use super::*;

// Catches: logo bytes/colours drift, duplicate, wrap on narrow screens, or precede identity incorrectly.
#[test]
fn startup_name_precedes_notices() {
    let mut failures = Vec::new();
    for (rows, cols, colour) in [
        (24, 80, "colour"),
        (40, 120, "colour"),
        (24, 80, "no_color"),
        (24, 80, "dumb"),
        (24, 25, "colour"),
        (24, 24, "colour"),
    ] {
        for (name, flags) in [
            ("bare", vec!["--bare"]),
            ("declined", vec![]),
            ("trusted", vec!["--trust-workspace"]),
        ] {
            let stub = Stub::start(Plan::default());
            let places = support::Places::new();
            places.file("AGENTS.md", "# startup ordering fixture\n");
            places.file(".ego/config.toml", "model='ollama/qwen3'\n");
            let mut ego = places
                .ego(&stub)
                .conversing()
                .env(
                    "TERM",
                    if colour == "dumb" {
                        "dumb"
                    } else {
                        "xterm-256color"
                    },
                )
                .args([
                    "--model",
                    "ollama/qwen3",
                    "--mode",
                    "yolo",
                    "--sandbox",
                    "off",
                ]);
            if colour == "no_color" {
                ego = ego.env("NO_COLOR", "1");
            }
            for flag in flags {
                ego = ego.arg(flag);
            }
            let (session, mut input, reader) =
                PtySession::start(&ego, rows, cols, Some((rows, cols)));
            let mut output = Vec::new();
            if name == "declined" {
                until(&reader, &mut output, b"[y/N]");
                input.write_all(b"no\r").expect("decline trust");
                input.flush().expect("trust flush");
            }
            until_prompt_from(&reader, &mut output, 0);
            settle_for_absence(&reader, &mut output);
            let shown = normalized(&output);
            let mut terminal = vt100::Parser::new(rows, cols, 100);
            terminal.process(&output);
            input.write_all(b"\x04").expect("EOF");
            input.flush().expect("EOF flush");
            assert!(session.quit(input).success());
            let logo = [
                "⠠⠀⠠⠀⠤⠀⠤⠄⠤⢤⡴⠋⠉⠉⠀⣴⠋⠉⣷⠀⢠⡞⠉⢳⡄",
                "⠂⠀⠂⠐⠂⠐⠒⠐⠒⢶⡋⠉⠁⠀⠀⠻⣄⣀⣿⠀⠸⣇⠀⣸⠇",
                "⠈⠀⠈⠀⠉⠀⠉⠁⠉⠉⠉⠉⠉⠀⠀⠲⣄⣠⠟⠀⠀⠈⠉⠁⠀",
            ];
            let identity = concat!("ego ", env!("CARGO_PKG_VERSION"));
            let raw = String::from_utf8_lossy(&output);
            let raw = startup_payload(&raw);
            // Native capture has one leading cursor-hide control even with
            // NO_COLOR. Cursor visibility is not logo styling; retain every
            // rendition control in the payload checked below.
            #[cfg(windows)]
            let raw = raw.strip_prefix("\x1b[?25l").unwrap_or(raw);
            let identity_at = raw.find(identity).expect("identity line");
            let prefix = &raw[..identity_at];
            let mut header = vt100::Parser::new(rows, cols, 0);
            header.process(prefix.as_bytes());
            if cols >= 25 {
                let mut expected = String::new();
                for (row, text) in logo.iter().enumerate() {
                    expected.push_str(&format!("{text}\r\n"));
                    let mut colours = Vec::new();
                    for (column, glyph) in text.chars().enumerate() {
                        let cell = header
                            .screen()
                            .cell(row as u16, column as u16)
                            .expect("logo cell");
                        assert_eq!(cell.contents(), glyph.to_string(), "{name} {cols} {colour}");
                        assert!(!cell.bold());
                        if colour == "colour" {
                            assert_ne!(cell.fgcolor(), vt100::Color::Default);
                        } else {
                            assert_eq!(cell.fgcolor(), vt100::Color::Default);
                        }
                        colours.push(cell.fgcolor());
                    }
                    if colour == "colour" {
                        // Trail, ε and go must not collapse into one colour.
                        assert_ne!(colours[0], colours[12], "{name} {cols}: trail vs ε");
                        assert_ne!(colours[12], colours[23], "{name} {cols}: ε vs go");
                    }
                }
                let prefix = String::from_utf8_lossy(&strip_csi(prefix.as_bytes())).into_owned();
                if colour != "colour" {
                    let unstyled_prefix = &raw[..identity_at];
                    // ConPTY can hide the cursor between the logo and identity.
                    // Exclude only visibility controls, never rendition bytes.
                    #[cfg(windows)]
                    let unstyled_prefix = unstyled_prefix
                        .replace("\x1b[?25l", "")
                        .replace("\x1b[?25h", "");
                    assert!(
                        !unstyled_prefix.contains("\x1b["),
                        "{name} {colour}: SGR leaked in startup prefix: {:?}",
                        &raw[..identity_at]
                    );
                }
                if prefix != expected {
                    failures.push(format!("{name} {cols}x{rows} {colour}: logo bytes before identity differ: {prefix:?}"));
                }
                assert_eq!(
                    raw.matches(logo[0]).count(),
                    usize::from(colour != "colour")
                );
                assert_eq!(
                    shown.matches(logo[0]).count(),
                    1,
                    "logo printed more than once"
                );
            } else {
                assert!(
                    prefix.is_empty(),
                    "narrow terminal printed logo: {prefix:?}"
                );
                assert!(!shown.contains(logo[0]));
            }
            if name != "trusted" {
                assert!(
                    support::notice_prose(&shown).contains("not applied in the bare posture"),
                    "bare notice retained: {shown}"
                );
            }
            assert!(
                shown
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains("mode yolo (flags)"),
                "posture retained: {shown}"
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// Catches: decorative startup bytes leak into headless output or stdio protocols.
#[test]
fn startup_logo_stays_out_of_non_tty_and_protocol_output() {
    for mode in ["conversation", "run", "acp", "mcp-server"] {
        let stub = Stub::start(Plan {
            completions: vec![Reply::Sse(text("HEADLESS-LOGO-ANSWER"))],
            ..Plan::default()
        });
        let places = support::Places::new();
        let ego = places.ego(&stub).env("TERM", "xterm-256color");
        let ego = if mode == "conversation" {
            ego.conversing()
                .args(["--model", "ollama/qwen3", "--sandbox", "off"])
        } else if mode == "run" {
            ego.args(["--model", "ollama/qwen3", "--sandbox", "off", "hello"])
        } else {
            ego.without_fixture_thinking().subcommand(mode)
        };
        let result = ego.run();
        assert!(!result.stdout.contains("⢤⡴"), "{mode}: {}", result.stdout);
        assert!(!result.stderr.contains("⢤⡴"), "{mode}: {}", result.stderr);
    }
}

// Catches: interactive stdin alone decorates redirected stdout with the logo.
#[cfg(unix)]
#[test]
fn startup_logo_skips_piped_stdout_with_tty_stdin() {
    let stub = Stub::start(Plan::default());
    let places = support::Places::new();
    let ego = places
        .ego(&stub)
        .conversing()
        .env("TERM", "xterm-256color")
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--trust-workspace",
        ]);
    let ego_command = ego.pty_command();
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.env_clear();
    for (key, value) in ego_command.iter_full_env_as_str() {
        command.env(key, value);
    }
    if let Some(cwd) = ego_command.get_cwd() {
        command.cwd(cwd);
    }
    command.args(["-c", "exec \"$@\" > piped-output.txt", "startup-pipe"]);
    command.args(ego_command.get_argv());
    let (session, mut input, reader) = PtySession::start_command(command, 24, 80, None);
    let mut output = Vec::new();
    until(
        &reader,
        &mut output,
        concat!("ego ", env!("CARGO_PKG_VERSION")).as_bytes(),
    );
    input.write_all(b"\x04").expect("EOF");
    input.flush().expect("EOF flush");
    session.quit(input);
    let piped = std::fs::read_to_string(places.workspace_path().join("piped-output.txt"))
        .expect("piped stdout");
    assert!(!piped.contains("⢤⡴"), "{piped}");
    assert!(!normalized(&output).contains("⢤⡴"));
}

// Catches: the startup line names only the version, so a long-running session cannot be
// traced to the binary that hosts it and an old build looks like the current one.
#[test]
fn startup_identity_names_the_build_commit_and_profile() {
    let result = startup_gate_refusal().arg("--plain").run_pty_to_exit();
    assert_eq!(result.code, Some(2), "{}", result.stdout);
    let visible = normalized(result.stdout.as_bytes());
    let line = visible
        .lines()
        .find(|line| line.contains(concat!("ego ", env!("CARGO_PKG_VERSION"))))
        .unwrap_or_else(|| panic!("no identity line: {}", result.stdout));
    let words: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',' || c == '\u{b7}')
        .filter(|word| !word.is_empty())
        .collect();
    // `unknown` is the answer of a build outside a git checkout.
    assert!(
        words.iter().any(
            |word| (word.len() == 9 && word.chars().all(|c| c.is_ascii_hexdigit()))
                || *word == "unknown"
        ),
        "no commit in the identity line: {line:?}"
    );
    assert!(
        words
            .iter()
            .any(|word| matches!(*word, "debug" | "release")),
        "no build profile in the identity line: {line:?}"
    );
}

// Catches: replacing the startup quiet/TTY conjunction with OR prints identity and logo.
#[test]
fn quiet_tty_start_prints_no_identity_or_logo() {
    let ego = startup_gate_refusal().arg("--quiet");
    let result = ego.run_pty_to_exit();
    assert_eq!(result.code, Some(2), "{}", result.stdout);
    assert!(result.stdout.contains("config.toml"), "{}", result.stdout);
    assert!(
        !result
            .stdout
            .contains(concat!("ego ", env!("CARGO_PKG_VERSION"))),
        "{}",
        result.stdout
    );
    assert!(
        !normalized(result.stdout.as_bytes()).contains("⢤⡴"),
        "{}",
        result.stdout
    );
}

// Catches: the same OR mutation prints startup identity with piped stdin.
#[test]
fn piped_stdin_start_prints_no_identity_or_logo() {
    let result = startup_gate_refusal().stdin("").run();
    assert_eq!(result.code, Some(2), "{} {}", result.stdout, result.stderr);
    let shown = format!("{}{}", result.stdout, result.stderr);
    assert!(shown.contains("config.toml"), "{shown}");
    assert!(
        !shown.contains(concat!("ego ", env!("CARGO_PKG_VERSION"))),
        "{shown}"
    );
    assert!(!shown.contains("⢤⡴"), "{shown}");
}

// Catches: deleting interactive_process's flag_plain initializer styles the logo.
#[test]
fn plain_flag_start_has_no_sgr() {
    let result = startup_gate_refusal().arg("--plain").run_pty_to_exit();
    assert_eq!(result.code, Some(2), "{}", result.stdout);
    assert!(result.stdout.contains("config.toml"), "{}", result.stdout);
    let (startup, _) = result
        .stdout
        .split_once(concat!("ego ", env!("CARGO_PKG_VERSION")))
        .expect("startup identity proves the interactive driver ran");
    let startup = startup_payload(startup);
    assert!(
        !startup.contains("\x1b["),
        "plain startup contains terminal styling: {startup:?}"
    );
    assert!(startup.contains("⠠⠀⠠⠀⠤⠀⠤⠄⠤⢤⡴⠋⠉⠉⠀⣴⠋⠉⣷⠀⢠⡞⠉⢳⡄"), "{startup:?}");
}

// Only the exact initial host envelope observed in the native gate is removed.
// Styling anywhere in the application payload remains subject to the assertions.
fn startup_payload(raw: &str) -> &str {
    #[cfg(windows)]
    if let Some(title) = raw.strip_prefix("\x1b[6n\x1b[?9001h\x1b[?1004h\x1b[m\x1b]0;")
        && let Some((_, rest)) = title.split_once('\x07')
        && let Some(payload) = rest.strip_prefix("\x1b[?25h")
    {
        return payload;
    }
    raw
}

// Catches: attributing the console host's initial controls to a plain producer.
#[cfg(windows)]
#[test]
fn plain_producer_records_the_conpty_startup_envelope() {
    let mut command = portable_pty::CommandBuilder::new(mcp_python());
    command.args([
        "-u",
        "-c",
        "import sys; sys.stdout.write('CONPTY-PLAIN-PRODUCER\\n'); sys.stdout.flush()",
    ]);
    // A native host handshake must still finish when application cursor
    // reports are disabled. The plain process emits no terminal queries.
    let replies = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (session, input, reader) =
        PtySession::spawn(command, (24, 80), None, Some(replies), |reader, _| reader);
    let mut output = Vec::new();
    until(&reader, &mut output, b"CONPTY-PLAIN-PRODUCER");
    assert!(session.finish(input, PROGRESS_DEADLINE, &output).success());
    drain(&reader, &mut output);
    let raw = String::from_utf8_lossy(&output);
    println!("plain producer raw: {raw:?}");
    let payload = startup_payload(&raw);
    assert_ne!(payload, raw, "native host envelope was not observed");
    assert!(payload.starts_with("CONPTY-PLAIN-PRODUCER"), "{raw:?}");
}

// Refuse immediately after the real startup block, before terminal-editor or
// provider output can hide which stage emitted an escape sequence. The malformed
// user file is read by keyboard admission, not a mocked driver state.
fn startup_gate_refusal() -> Ego {
    let ego = Ego::nowhere().conversing().env("TERM", "xterm-256color");
    ego.home_file("config.toml", "model = [\n");
    ego
}

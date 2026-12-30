#[cfg(unix)]
use super::*;

// Catches: a settled sandbox grant is hidden by the compact terminal preview
// or missing from the failed command result delivered to the model.
#[cfg(target_os = "macos")]
#[test]
fn interactive_workspace_denial_asks_and_keeps_a_session_grant() {
    let outside = tempfile::tempdir().unwrap();
    let path = outside.path().join("sandbox-620-input");
    std::fs::write(&path, "READ-620-SUCCESS").unwrap();
    let path = std::fs::canonicalize(path).unwrap();
    let args = serde_json::json!({"argv": ["/bin/cat", path], "timeout_ms": 5000}).to_string();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("first-read", "exec", &args)),
            Reply::Sse(tool_call("second-read", "exec", &args)),
            Reply::Sse(text("SANDBOX-620-DONE")),
        ],
        ..Plan::default()
    });
    let places = support::Places::new();
    places.file("AGENTS.md", "# Sandbox grant fixture\n");
    let ego = places.ego(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--sandbox",
        "workspace",
        "--mode",
        "default",
    ]);
    let (session, mut input, reader) = PtySession::start(&ego, 40, 160, None);
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    let trust_start = output.len();
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_prompt_at(&reader, &mut output, trust_start, (40, 160));
    let start = output.len();
    input.write_all(b"read the input twice\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "[y] yes");
    let prompt = normalized(&output[start..]);
    assert!(prompt.contains("Allow sandbox read"), "{prompt}");
    assert!(prompt.contains(path.to_str().unwrap()), "{prompt}");
    // This banner is already the sandbox approval; answering it twice can
    // leave the second `y` in the composer and hide the empty-ready prompt.
    input.write_all(b"y").unwrap();
    input.flush().unwrap();
    // The command's exact session approval also covers the second call.
    // A post-answer composer can still paint Working while the core settles.
    // Catches: /quit enters the busy-turn confirmation instead of exiting.
    until(&reader, &mut output, b"SANDBOX-620-DONE");
    until_prompt_after(&reader, &mut output, start, (40, 160));
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    let requests = stub.generations();
    assert_eq!(requests.len(), 3);
    let settlement = "Sandbox access granted. Original command failed. No command was retried.";
    let terminal = normalized(&output[start..]);
    assert!(terminal.contains(settlement), "{terminal}");
    let first_result = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .and_then(|message| message["content"].as_str())
        .expect("the original call's tool result");
    assert!(first_result.contains(settlement), "{first_result}");
    assert!(first_result.contains("exited unsuccessfully with code 1"));
    assert!(
        !first_result.contains("READ-620-SUCCESS"),
        "owner approval replayed the first command"
    );
    for request in &requests[2..] {
        assert!(
            request.to_string().contains("READ-620-SUCCESS"),
            "{request}"
        );
    }
}

// Catches: Ctrl+B leaves an outstanding sandbox question attached to detached
// work, so the composer never returns and a stale answer can widen the session.
#[cfg(target_os = "macos")]
#[test]
fn promoting_exec_with_pending_sandbox_question_retires_the_modal() {
    promoted_denial_has_no_terminal_authority(true);
}

// Catches: a promoted child reaches its denial later and opens a new path modal.
#[cfg(target_os = "macos")]
#[test]
fn promoting_exec_before_sandbox_denial_does_not_ask() {
    promoted_denial_has_no_terminal_authority(false);
}

#[cfg(target_os = "macos")]
fn promoted_denial_has_no_terminal_authority(pending: bool) {
    let outside = tempfile::tempdir().unwrap();
    let path = outside.path().join("sandbox-620-promotion-input");
    std::fs::write(&path, "PROMOTED-READ-MUST-NOT-RUN").unwrap();
    let path = std::fs::canonicalize(path).unwrap();
    let args = if pending {
        serde_json::json!({"argv": ["/bin/cat", path], "timeout_ms": 10000})
    } else {
        serde_json::json!({"argv": ["/bin/sh", "-c",
            "printf ready > ready; while [ ! -f release ]; do sleep 0.05; done; /bin/cat \"$1\"",
            "promotion-fixture", path], "timeout_ms": 10000})
    }
    .to_string();
    // Story 648/654: a child denied after the turn ended settles later and starts
    // one automatic continuation. A pending question retires the denial inside
    // the turn, so the foreground turn consumes that outcome and no wake follows.
    let mut completions = vec![
        Reply::Sse(tool_call("promoted-read", "exec", &args)),
        Reply::Sse(text("PROMOTION-TURN-DONE")),
    ];
    if !pending {
        completions.push(Reply::Sse(text("SETTLEMENT-CONTINUATION-DONE")));
    }
    completions.push(Reply::Sse(text("NEXT-FOREGROUND-USABLE")));
    let stub = Stub::start(Plan {
        completions,
        ..Plan::default()
    });
    let places = support::Places::new();
    places.file("AGENTS.md", "# Sandbox promotion fixture\n");
    let ego = places.ego(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--sandbox",
        "workspace",
        "--mode",
        "default",
    ]);
    let (session, mut input, reader) = PtySession::start(&ego, 40, 160, None);
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    let trust = output.len();
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_prompt_from(&reader, &mut output, trust);
    let start = output.len();
    input.write_all(b"read outside\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "[y] yes");
    input.write_all(b"y").unwrap();
    input.flush().unwrap();
    if pending {
        until_screen_has(&reader, &mut output, (40, 160), "for this session");
    } else {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ego.workspace_path().join("ready").exists() {
            assert!(Instant::now() < deadline, "child never reached barrier");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let promotion = output.len();
    input.write_all(b"\x02").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, promotion, "PROMOTION-TURN-DONE");
    until_prompt_from(&reader, &mut output, promotion);
    let transcript = normalized(&output[promotion..]);
    let prefix = "background exec id: ";
    let offset = transcript.find(prefix).unwrap_or_else(|| {
        use std::os::unix::fs::MetadataExt;
        let identity = std::fs::metadata(&path)
            .map(|metadata| (metadata.dev(), metadata.ino(), metadata.len()))
            .map_err(|error| (error.raw_os_error(), error.to_string()));
        panic!(
            "promotion step=find handle; pending={pending}; expected_prefix={prefix:?}; \
             expected_path={path:?}; path_identity_dev_ino_len={identity:?}; \
             start={start}; promotion={promotion}; end={}; \
             normalized_promotion_slice={transcript:?}; raw_promotion_slice={:?}; \
             provider_requests_with_tool_results={:?}",
            output.len(),
            String::from_utf8_lossy(&output[promotion..])
                .escape_debug()
                .to_string(),
            stub.generations(),
        )
    }) + prefix.len();
    let id = &transcript[offset..offset + 36];
    if !pending {
        std::fs::write(ego.workspace_path().join("release"), "release").unwrap();
        until_normalized(
            &reader,
            &mut output,
            promotion,
            "SETTLEMENT-CONTINUATION-DONE",
        );
        until_prompt_from(&reader, &mut output, promotion);
    }
    // Inspect until the task settles; the real denied child must not be retried.
    let deadline = Instant::now() + PROGRESS_DEADLINE;
    loop {
        let inspection = output.len();
        input
            .write_all(format!("/tasks {id}\r").as_bytes())
            .unwrap();
        input.flush().unwrap();
        until_prompt_from(&reader, &mut output, inspection);
        if normalized(&output[inspection..]).contains("exited code 1") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "detached denial did not settle: {}",
            normalized(&output)
        );
    }
    let next = output.len();
    input.write_all(b"continue normally\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, next, "NEXT-FOREGROUND-USABLE");
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    let after = normalized(&output[promotion..]);
    assert!(!after.contains("Allow read "), "{after}");
    assert!(!after.contains("PROMOTED-READ-MUST-NOT-RUN"), "{after}");
    let requests = stub.generations();
    assert_eq!(requests.len(), if pending { 3 } else { 4 });
    if !pending {
        let settled =
            |request: &serde_json::Value| request.to_string().matches("exited code 1").count();
        assert_eq!(settled(&requests[2]), 1, "{}", requests[2]);
        assert_eq!(
            settled(&requests[3]),
            1,
            "settlement delivered more than once"
        );
    }
}

// Catches: an interactive shell exec refusal offers Read and then Write instead
// of explaining the executable authority the user actually needs to change.
// Windows has NullBackend, not workspace confinement: docs/guides/permissions.md.
#[cfg(unix)]
#[test]
fn interactive_shell_exec_refusal_offers_separate_owner_exec_grant() {
    interactive_exec_refusal(false);
}

// Catches: bad-interpreter exit 126 returns silently without exec recovery in
// the terminal, even though the command approval seat is interactive.
// Windows has NullBackend, not workspace confinement: docs/guides/permissions.md.
#[cfg(unix)]
#[test]
fn interactive_interpreter_refusal_offers_separate_owner_exec_grant() {
    interactive_exec_refusal(true);
}

#[cfg(unix)]
fn interactive_exec_refusal(bad_interpreter: bool) {
    let outside = tempfile::tempdir().unwrap();
    let tools = outside.path().canonicalize().unwrap();
    let program = tools.join("refused-program");
    std::fs::copy("/bin/echo", &program).unwrap();
    let places = support::Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "roots=[{{path='{}',access='read'}}]\nexec_paths=[]\n",
            tools.display()
        ),
    )
    .unwrap();
    // Replay Bash diagnostics recorded in usability round two, also retained
    // in ego-tools/src/exec/denial_tests.rs. Only the temporary program path is
    // substituted. This exercises real child stderr, not a mocked tool result;
    // it does not claim a real Seatbelt or Linux interpreter-chain denial.
    let diagnostic = if bad_interpreter {
        "/bin/bash: %s: /usr/bin/env: bad interpreter: Operation not permitted\\n"
    } else {
        "/bin/bash: %s: Operation not permitted\\n"
    };
    let shell = format!("printf '{diagnostic}' \"$1\" >&2; exit 126");
    let args = serde_json::json!({
        "argv": ["/bin/sh", "-c", shell, "recorded-exec-refusal", program],
        "timeout_ms": 5000,
    })
    .to_string();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("refused-exec", "exec", &args)),
            Reply::Sse(text(TOOL_TURN_DONE)),
        ],
        ..Plan::default()
    });
    let ego = places.ego(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--mode",
        "default",
        "--sandbox",
        "workspace",
    ]);
    let mut session = modal_session_on(ego, stub);
    session.press(b"run the recorded refusal\r");
    session.wait("[d] details");
    let approval = session.screen().join("\n");
    assert!(approval.contains("Allow run /bin/sh"), "{approval}");
    session.press(b"y");
    let after_approval = session.mark;
    // A broken implementation can stop at a path modal. Observe it and decline
    // it before asserting, so the RED replay also shuts its real child down.
    let deadline = Instant::now() + PROGRESS_DEADLINE;
    let offered_grant = loop {
        let shown = normalized(&session.output[after_approval..]);
        if shown.contains("for this session") {
            break true;
        }
        if shown.contains(TOOL_TURN_DONE) {
            break false;
        }
        let chunk = session
            .reader
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("exec refusal must reach recovery or a path modal");
        session.output.extend(chunk);
    };
    if offered_grant {
        session.press(b"n");
        session.wait("What should it do instead?");
        session.press(b"\r");
    }
    session.wait(TOOL_TURN_DONE);
    let transcript = normalized(&session.output[after_approval..]);
    let session_output = session.output.clone();
    let (generations, _) = session.finish();
    assert_eq!(offered_grant, cfg!(target_os = "macos"), "{transcript}");
    let retained = support::terminal_transcript(&session_output, MODAL_ROWS, MODAL_COLS);
    let visible: String = retained.chars().filter(|ch| !ch.is_whitespace()).collect();
    for expected in if cfg!(target_os = "macos") {
        vec![
            "sandbox exec",
            program.to_str().unwrap(),
            "No command will be retried",
        ]
    } else {
        vec!["sandbox denied exec", program.to_str().unwrap()]
    } {
        let expected_cells: String = expected.chars().filter(|ch| !ch.is_whitespace()).collect();
        assert!(
            visible.contains(&expected_cells),
            "missing {expected:?}: {retained}"
        );
    }
    assert_eq!(generations.len(), 2, "one approval, no command retry");
    let result = generations[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .and_then(|message| message["content"].as_str())
        .unwrap();
    assert!(result.contains("sandbox denied exec"), "{result}");
    assert!(
        result.contains(if cfg!(target_os = "macos") {
            "declined"
        } else {
            "cannot open extra paths"
        }),
        "{result}"
    );
}

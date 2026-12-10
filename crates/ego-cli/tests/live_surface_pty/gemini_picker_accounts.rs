use super::*;

mod background_task;
#[cfg(unix)]
mod external_login;

// Catches: a live picker guesses an account or exposes opaque connection IDs.
#[cfg(unix)]
#[test]
fn model_picker_offers_a_numbered_account_choice_for_a_second_gemini_login() {
    let stub = Stub::start(Plan {
        completions: vec![Reply::Status(400)],
        ..Plan::default()
    });
    let ego = Ego::against(&stub)
        .conversing()
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--mode",
            "yolo",
            "--session-id",
            support::FIXTURE_SESSION_ID,
        ])
        .env("TERM", "xterm-256color")
        .env("GEMINI_BASE_URL", &format!("http://{}", stub.address));
    ego.file("AGENTS.md", "# second account fixture\n");
    let config_path = ego.home_file("config.toml", "model = 'ollama/qwen3'\n");
    let (session, mut input, reader) = PtySession::start(&ego, 30, 140, Some((30, 140)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    let start = output.len();
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, start);

    // Two plain logins against the same provider always create two distinct,
    // numbered accounts; neither flag renews or targets the other.
    for key in ["first-account-key", "second-account-key"] {
        login_fixture_gemini_account(&ego, key);
    }

    let config_after_logins = std::fs::read_to_string(&config_path).unwrap();
    let config =
        ego_core::config::ConfigLayer::parse(ego_core::config::Source::User, &config_after_logins)
            .unwrap()
            .value;
    let gemini_ids = config
        .connections
        .iter()
        .filter(|(_, connection)| connection.vendor == "gemini")
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    assert_eq!(gemini_ids.len(), 2, "{config_after_logins}");

    // This session never generated with any gemini account: picking a
    // gemini model must ask which numbered account to use rather than
    // guess, and the two rows must never leak either connection ID.
    let start = output.len();
    input.write_all(b"/model\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "Select model");
    let start = output.len();
    input.write_all(b"gemini-3.8-flash\r").unwrap();
    input.flush().unwrap();
    until_normalized(
        &reader,
        &mut output,
        start,
        "Select account for gemini/gemini-3.8-flash",
    );
    let chooser = normalized(&output[start..]);
    assert!(chooser.contains("1. account 1"), "{chooser}");
    assert!(chooser.contains("2. account 2"), "{chooser}");
    for id in &gemini_ids {
        assert!(!chooser.contains(id.as_str()), "{chooser}");
    }

    let start = output.len();
    input.write_all(b"2\r").unwrap();
    input.flush().unwrap();
    until_normalized(
        &reader,
        &mut output,
        start,
        "Select reasoning for gemini/gemini-3.8-flash",
    );
    let start = output.len();
    input.write_all(b"s").unwrap();
    input.flush().unwrap();
    until_normalized(
        &reader,
        &mut output,
        start,
        "Model: gemini/gemini-3.8-flash",
    );
    until_post_trust_prompt(&reader, &mut output, start);
    let start = output.len();
    input.write_all(b"Check the chosen account.\r").unwrap();
    input.flush().unwrap();
    until_normalized(
        &reader,
        &mut output,
        start,
        "the provider returned HTTP 400",
    );
    until_post_trust_prompt(&reader, &mut output, start);
    input.write_all(b"\x15/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    // Do not pass either --account or --model: both must come from the
    // accepted picker selection, not the on-disk Ollama default or the
    // first of the two now-available Gemini accounts.
    let resumed = Ego::at(ego.home_path(), ego.workspace_path(), Some(&stub))
        .env("GEMINI_BASE_URL", &format!("http://{}", stub.address))
        .subcommand("resume")
        .args([
            support::FIXTURE_SESSION_ID,
            "--sandbox",
            "off",
            "--output",
            "json",
            "Verify the picker account survived resume.",
        ])
        .run();
    assert!(
        resumed.stderr.contains("the provider returned HTTP 400"),
        "{}",
        resumed.stderr
    );
    let requests = stub.requests();
    let sent: Vec<_> = requests
        .iter()
        .filter(|request| request.path.ends_with("/interactions"))
        .collect();
    assert_eq!(sent.len(), 2);
    for request in sent {
        assert_eq!(
            request.headers.get("x-goog-api-key").map(String::as_str),
            Some("second-account-key")
        );
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["model"], "gemini-3.8-flash");
    }
    assert_eq!(
        std::fs::read_to_string(config_path).unwrap(),
        config_after_logins
    );
}

// Catches: confirmation publishes an ambiguous route or sends the next turn there.
#[test]
fn model_picker_refuses_ambiguous_captured_accounts_and_keeps_wire_route() {
    let stub = Stub::start(Plan {
        completions: vec![Reply::Status(400)],
        ..Plan::default()
    });
    let ego = Ego::against(&stub)
        .conversing()
        .args([
            "--model",
            "anthropic/claude-opus-5-5",
            "--thinking",
            "low",
            "--sandbox",
            "off",
            "--mode",
            "yolo",
        ])
        .env("TERM", "xterm-256color")
        .env("ANTHROPIC_API_KEY", "synthetic-original-route-key")
        .env("GEMINI_API_KEY", "synthetic-ambiguous-route-key")
        .env("GEMINI_BASE_URL", &format!("http://{}", stub.address));
    ego.file("AGENTS.md", "# ambiguous account fixture\n");
    let configuration = "model='anthropic/claude-opus-5-5'\n[connections.a]\nname='A'\nvendor='gemini'\naccess='key'\nkey_env='FIRST_GEMINI_API_KEY'\n[connections.b]\nname='B'\nvendor='gemini'\naccess='key'\nkey_env='SECOND_GEMINI_API_KEY'\n";
    let path = ego.home_file("config.toml", configuration);
    let (session, mut input, reader) = PtySession::start(&ego, 30, 140, Some((30, 140)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    let start = output.len();
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, start);
    let start = output.len();
    input.write_all(b"/model\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "Select model");
    let start = output.len();
    // Slash starts a command in the modal; use the model's literal fragment.
    input.write_all(b"gemini-3.8-flash\r").unwrap();
    input.flush().unwrap();
    until_normalized(
        &reader,
        &mut output,
        start,
        "Select reasoning for gemini/gemini-3.8-flash",
    );
    let start = output.len();
    input.write_all(b"1\r").unwrap();
    input.flush().unwrap();
    until_normalized(
        &reader,
        &mut output,
        start,
        "multiple gemini accounts match",
    );
    // A model-modal repaint may contain a composer before the refusal.
    // Only the idle frame after the refusal permits the follow-up prompt.
    until_prompt_after_reply(&reader, &mut output, b"multiple gemini accounts match");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), configuration);
    let start = output.len();
    input.write_all(b"Confirm the original route.\r").unwrap();
    input.flush().unwrap();
    let deadline = Instant::now() + PROGRESS_DEADLINE;
    while !normalized(&output[start..]).contains("the provider returned HTTP 400") {
        let Ok(chunk) = reader.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        else {
            let paths: Vec<_> = stub
                .requests()
                .into_iter()
                .map(|request| request.path)
                .collect();
            panic!(
                "expected loopback refusal; paths={paths:?}, output={}",
                normalized(&output[start..])
            );
        };
        output.extend(chunk);
    }
    until_post_trust_prompt(&reader, &mut output, start);
    input.write_all(b"\x15/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    let requests = stub.requests();
    assert!(
        !requests
            .iter()
            .any(|request| request.path.ends_with("/interactions"))
    );
    let generations = stub.generations();
    assert_eq!(generations.len(), 1);
    assert_eq!(generations[0]["model"], "claude-opus-5-5");
}

fn login_fixture_gemini_account(ego: &Ego, key: &str) {
    let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_ego"));
    command.env_clear();
    command.env("HOME", ego.home_path());
    command.env("EGO_HOME", ego.home_path());
    command.cwd(ego.workspace_path());
    command.args(["auth", "login", "gemini"]);
    let (login, mut login_input, login_reader) = PtySession::start_command(command, 24, 120, None);
    let mut login_output = Vec::new();
    until(&login_reader, &mut login_output, b"(input hidden): ");
    login_input
        .write_all(format!("\x1b[200~{key}\x1b[201~\r").as_bytes())
        .unwrap();
    login_input.flush().unwrap();
    until(
        &login_reader,
        &mut login_output,
        b"logged in gemini account ",
    );
    assert!(login.quit(login_input).success());
    assert!(!normalized(&login_output).contains(key));
}

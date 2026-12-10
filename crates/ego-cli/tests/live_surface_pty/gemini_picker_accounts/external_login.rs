use super::*;

// Catches a saved key being left out of the already-running picker, a stale
// statusline or generation route after confirmation, and a rebind after cancelling a fork.
#[test]
fn model_picker_admits_external_gemini_login_and_routes_next_requests() {
    const KEY: &str = "synthetic-external-login-key";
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
        ])
        .env("TERM", "xterm-256color")
        .env("OPENAI_API_KEY", "fixture-openai-key")
        .env("GEMINI_BASE_URL", &format!("http://{}", stub.address));
    ego.file("AGENTS.md", "# external login fixture\n");
    let config_path = ego.home_file(
        "config.toml",
        "model = 'ollama/qwen3'\n[ui.statusline]\ntemplate = '''BOUND {{ model }}\n{{ prompt }}'''\n",
    );
    let (session, mut input, reader) = PtySession::start(&ego, 30, 140, Some((30, 140)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    let start = output.len();
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_post_trust_prompt(&reader, &mut output, start);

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
        .write_all(format!("\x1b[200~{KEY}\x1b[201~\r").as_bytes())
        .unwrap();
    login_input.flush().unwrap();
    until(
        &login_reader,
        &mut login_output,
        b"logged in gemini account ",
    );
    assert!(login.quit(login_input).success());
    assert!(!normalized(&login_output).contains(KEY));

    let config_after_login = std::fs::read_to_string(&config_path).unwrap();
    let config =
        ego_core::config::ConfigLayer::parse(ego_core::config::Source::User, &config_after_login)
            .unwrap()
            .value;
    let (id, account) = config.connections.iter().next().unwrap();
    assert_eq!(account.vendor, "gemini");
    assert!(config.connection.is_none());
    assert!(config_after_login.contains("ollama/qwen3"));

    for model in ["gemini-3.8-flash", "gemini-3.1-pro-preview"] {
        let start = output.len();
        input.write_all(b"/model\r").unwrap();
        input.flush().unwrap();
        until_normalized(&reader, &mut output, start, "Select model");
        let start = output.len();
        input.write_all(format!("{model}\r").as_bytes()).unwrap();
        input.flush().unwrap();
        until_normalized(
            &reader,
            &mut output,
            start,
            &format!("Select reasoning for gemini/{model}"),
        );
        let start = output.len();
        input.write_all(b"1s").unwrap();
        input.flush().unwrap();
        until_normalized(
            &reader,
            &mut output,
            start,
            &format!("BOUND gemini/{model}"),
        );
        until_post_trust_prompt(&reader, &mut output, start);
        let start = output.len();
        input.write_all(b"Verify the selected model.\r").unwrap();
        input.flush().unwrap();
        until_normalized(
            &reader,
            &mut output,
            start,
            "the provider returned HTTP 400",
        );
        until_normalized(&reader, &mut output, start, "Turn elapsed");
        until_post_trust_prompt(&reader, &mut output, start);
    }
    let start = output.len();
    input.write_all(b"/model openai/gpt-6-luna\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "Your next prompt will share");
    let start = output.len();
    input.write_all(b"no\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "provider switch cancelled");
    until_post_trust_prompt(&reader, &mut output, start);
    let start = output.len();
    input.write_all(b"\x0c").unwrap();
    input.flush().unwrap();
    until_normalized(
        &reader,
        &mut output,
        start,
        "BOUND gemini/gemini-3.1-pro-preview",
    );
    let start = output.len();
    input
        .write_all(b"Verify the cancelled switch did not change routing.\r")
        .unwrap();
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
    let transcript = normalized(&output);
    assert!(!transcript.contains(KEY));
    assert!(!transcript.contains(id));
    assert!(
        stub.generations().is_empty(),
        "a prompt reached Ollama or the cancelled OpenAI destination"
    );
    let requests = stub.requests();
    let sent: Vec<_> = requests
        .iter()
        .filter(|request| request.path.ends_with("/interactions"))
        .map(|request| {
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            assert_eq!(
                request.headers.get("x-goog-api-key").map(String::as_str),
                Some(KEY)
            );
            body["model"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(
        sent,
        [
            "gemini-3.8-flash",
            "gemini-3.1-pro-preview",
            "gemini-3.1-pro-preview"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(config_path).unwrap(),
        config_after_login
    );
}

use super::*;

// Catches: a fresh terminal losing a deliberate account choice, headless using it,
// or a stale remembered credential replacing the lowest-numbered default.
#[test]
fn fresh_interactive_launch_reuses_the_last_explicit_account() {
    use ego_cli::auth::{AuthEntry, AuthStore};

    let stub = Stub::start(Plan {
        completions: vec![Reply::Status(400); 5],
        ..Plan::default()
    });
    let fixture = Ego::against(&stub);
    let path = fixture.home_file(
        "config.toml",
        "connection = 'personal'\nmodel = 'anthropic/claude-opus-5-5'\nthinking = 'low'\nnetwork = 'on'\n\
         [connections.personal]\nname = 'Personal'\nvendor = 'anthropic'\naccess = 'oauth'\n\
         [connections.work]\nname = 'Work'\nvendor = 'anthropic'\naccess = 'oauth'\n\
         [account_numbers.anthropic]\npersonal = 1\nwork = 2\n",
    );
    let store = AuthStore::new(fixture.home_path());
    for (id, token) in [
        ("connection:personal", "sk-ant-oatTestPersonal"),
        ("connection:work", "sk-ant-oatTestWork"),
    ] {
        store
            .put(
                id,
                AuthEntry::OAuth {
                    access: token.to_owned().into(),
                    refresh: None,
                    expires: None,
                    scope_binding: None,
                },
            )
            .unwrap();
    }
    let command = || {
        Ego::at(fixture.home_path(), fixture.workspace_path(), Some(&stub))
            .conversing()
            .args(["--sandbox", "off", "--mode", "yolo", "--trust-workspace"])
            .env("TERM", "xterm-256color")
            .env("ANTHROPIC_API_KEY", "")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "")
    };
    for (index, (ego, token)) in [
        (
            command().args(["--account", "2"]),
            "Bearer sk-ant-oatTestWork",
        ),
        (command(), "Bearer sk-ant-oatTestPersonal"),
        (command(), "Bearer sk-ant-oatTestWork"),
    ]
    .into_iter()
    .enumerate()
    {
        let (session, mut input, reader) = PtySession::start(&ego, 30, 140, Some((30, 140)));
        let mut output = Vec::new();
        until_post_trust_prompt(&reader, &mut output, 0);
        input.write_all(b"Check the selected account.\r").unwrap();
        input.flush().unwrap();
        until_normalized(&reader, &mut output, 0, "the provider returned HTTP 400");
        input.write_all(b"\x15/quit\r").unwrap();
        input.flush().unwrap();
        assert!(session.quit(input).success());
        assert_eq!(last_authorization(&stub).as_deref(), Some(token));
        if index == 1 {
            let config = std::fs::read_to_string(&path).unwrap();
            let mut config: toml::Table = toml::from_str(&config).unwrap();
            assert_eq!(config["last_accounts"]["anthropic"].as_str(), Some("work"));
            config.remove("connection");
            std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
            let headless = command().args(["Check the selected account."]).run();
            assert!(
                headless.stderr.contains("the provider returned HTTP 400"),
                "{}",
                headless.stderr
            );
            assert_eq!(
                last_authorization(&stub).as_deref(),
                Some("Bearer sk-ant-oatTestPersonal")
            );
        }
    }
    store.remove("connection:work").unwrap();
    let (session, mut input, reader) = PtySession::start(&command(), 30, 140, Some((30, 140)));
    let mut output = Vec::new();
    until_post_trust_prompt(&reader, &mut output, 0);
    input.write_all(b"Check the selected account.\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, 0, "the provider returned HTTP 400");
    input.write_all(b"\x15/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    assert_eq!(
        last_authorization(&stub).as_deref(),
        Some("Bearer sk-ant-oatTestPersonal")
    );
}

fn last_authorization(stub: &Stub) -> Option<String> {
    stub.requests()
        .iter()
        .rev()
        .find(|request| request.path.ends_with("/messages"))
        .and_then(|request| request.headers.get("authorization").cloned())
}

use super::*;

// Catches: the standalone OAuth method menu waits for Enter after Ctrl-C.
#[test]
fn auth_login_ctrl_c_at_oauth_method_exits_without_enter() {
    let ego =
        Ego::nowhere()
            .subcommand("auth")
            .args(["login", "openai-codex", "--method", "oauth"]);
    let (session, mut input, reader) = PtySession::start(&ego, 24, 100, None);
    let mut output = Vec::new();
    until(&reader, &mut output, b"Choose login method");
    input.write_all(b"\x03").expect("send Ctrl-C");
    input.flush().expect("flush Ctrl-C");

    assert_eq!(session.quit(input).exit_code(), 130);
    assert!(!ego.home_path().join("auth.json").exists());
}

// Catches: the browser login stays alive after Ctrl-C until Enter unblocks stdin.
#[test]
fn direct_browser_oauth_exits_on_ctrl_c_without_enter() {
    let ego =
        Ego::nowhere()
            .subcommand("auth")
            .args(["login", "openai-codex", "--method", "oauth"]);
    let (session, mut input, reader) = PtySession::start(&ego, 24, 120, None);
    let mut output = Vec::new();
    until(&reader, &mut output, b"Choose login method");
    input.write_all(b"2\r").unwrap();
    input.flush().unwrap();
    until(&reader, &mut output, b"Waiting for the loopback callback");
    input.write_all(b"\x03").unwrap();
    input.flush().unwrap();
    assert_eq!(
        session
            .finish(input, std::time::Duration::from_secs(3), &output)
            .exit_code(),
        130
    );
    assert!(!ego.home_path().join("auth.json").exists());
}

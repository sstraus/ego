//! Public provider-capability contract; no credential, provider or installed-home prerequisites.

use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn invoke(root: &Path, home: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ego"))
        .args(["auth", "providers", "--json"])
        .args(extra)
        .env_clear()
        .env("HOME", root)
        .env("EGO_HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // Discovery must not parse endpoints or resolve an ambient credential.
        .env("OPENAI_BASE_URL", "not an endpoint")
        .env("OPENAI_API_KEY", "PRIVATE-ENV-CANARY")
        .env("NO_COLOR", "1")
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

// Inputs: no usable EGO_HOME, an ambient key and invalid endpoint, then exact
// account selectors. Expect all built-in families/method boundaries, including
// OpenRouter's browser-issued key and Anthropic's supported but opt-in browser.
// A selector is refused as JSON without touching the home or leaking its value.
// Catches: discovery falling through to account/config loading, omitting a supported
// method, offering non-renewable OpenAI token imports, confusing OpenRouter key
// issuance with OAuth storage, or leaking selectors.
#[test]
fn supported_provider_json_is_read_only_and_explicit_about_methods() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("not-a-directory");
    let before = b"PRIVATE-HOME-CANARY";
    std::fs::write(&home, before).unwrap();
    let output = invoke(root.path(), &home, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stderr, b"");
    assert_eq!(output.stdout.last(), Some(&b'\n'));
    assert_eq!(
        output.stdout.iter().filter(|&&byte| byte == b'\n').count(),
        1
    );
    let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        actual,
        json!({"v":1,"providers":[
            {"id":"anthropic","name":"Anthropic","methods":[
                {"id":"browser_oauth","kind":"oauth","route":"anthropic"},
                {"id":"oauth_token","kind":"oauth","route":"anthropic"},
                {"id":"api_key","kind":"api_key","route":"anthropic"}]},
            {"id":"github-copilot","name":"GitHub Copilot","methods":[
                {"id":"device_oauth","kind":"oauth","route":"github-copilot"}]},
            {"id":"kimi-coding","name":"Kimi Coding","methods":[
                {"id":"device_oauth","kind":"oauth","route":"kimi-coding"}]},
            {"id":"minimax","name":"MiniMax","methods":[
                {"id":"device_oauth","kind":"oauth","route":"minimax-oauth"}]},
            {"id":"nous","name":"Nous","methods":[
                {"id":"device_oauth","kind":"oauth","route":"nous"}]},
            {"id":"openai","name":"OpenAI","methods":[
                {"id":"device_oauth","kind":"oauth","route":"openai-codex"},
                {"id":"browser_oauth","kind":"oauth","route":"openai-codex"},
                {"id":"api_key","kind":"api_key","route":"openai"}]},
            {"id":"openrouter","name":"OpenRouter","methods":[
                {"id":"browser_oauth","kind":"api_key","route":"openrouter"},
                {"id":"api_key","kind":"api_key","route":"openrouter"}]},
            {"id":"xai","name":"xAI","methods":[
                {"id":"device_oauth","kind":"oauth","route":"xai-oauth"}]}
        ]})
    );
    for selection in [
        ["--account", "1"],
        ["--connection", "PRIVATE-SELECTION-CANARY"],
    ] {
        let output = invoke(root.path(), &home, &selection);
        assert!(!output.status.success());
        let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            actual,
            json!({"type":"error","error":{
                "code":"invalid_arguments",
                "message":"provider capabilities do not accept account or login selections"
            }})
        );
    }
    assert_eq!(std::fs::read(&home).unwrap(), before);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

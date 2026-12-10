use super::*;

// Catches: an unknown slash answer is consumed as a command and never reaches the tool.
#[test]
fn modal_unknown_slash_answer_reaches_question() {
    let call = serde_json::json!({
        "prompt": "Which absolute path?",
        "mode": "free_text",
        "options": [],
        "free_text": true,
    })
    .to_string();
    let (generations, _) = question_session(&call, |input, reader, output| {
        until_normalized(reader, output, 0, "Which absolute path?\n");
        // Registered aliases are commands, not free-text answers.
        let start = output.len();
        input.write_all(b"/history path\r").unwrap();
        input.flush().unwrap();
        until_normalized(reader, output, start, "unavailable while a question");
        input.write_all(b"/etc/hosts\r").unwrap();
        input.flush().unwrap();
    });
    let reply = generations[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "question")
        .expect("the question reply reaches the model");
    assert_eq!(reply["content"], "/etc/hosts");
}

// Catches: Enter on a prefilled absolute cwd is discarded instead of preserving the amendment.
#[test]
fn modal_prefilled_absolute_path_is_preserved() {
    // The read-only `pwd` command no longer asks; the env launcher still does.
    #[cfg(not(windows))]
    let arguments = r#"{"argv":["env","pwd"],"cwd":"/","timeout_ms":5000}"#.to_owned();
    #[cfg(windows)]
    let cwd = tempfile::tempdir().expect("absolute prefilled cwd fixture");
    // The POSIX launcher strips backslashes from a canonical native child path.
    // Use its ordinary PATH lookup, as the Unix env/pwd fixture does.
    #[cfg(windows)]
    let arguments = serde_json::json!({
        "argv": ["env", "python.exe", "-c",
            "import json, os; print('CWD-732:' + json.dumps(os.getcwd()))"],
        "cwd": cwd.path(),
        "timeout_ms": 5000,
    })
    .to_string();
    let mut session = modal_session(("exec", &arguments));
    session.press(b"use the tools\r");
    session.wait("[d] details");
    session.press(b"e");
    session.wait("argv:");
    session.press(b"\r");
    session.wait("cwd:");
    session.press(b"\r");
    session.wait("timeout_ms:");
    session.press(b"\r");
    session.wait("background:");
    session.press(b"false\r");
    session.wait("[d] details");
    assert_eq!(
        session.stub.generations().len(),
        1,
        "the amendment must ask again"
    );
    session.press(b"y");
    session.wait(TOOL_TURN_DONE);
    let (generations, _) = session.finish();
    let result = generations[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .and_then(|message| message["content"].as_str())
        .expect("the amended call result");
    #[cfg(not(windows))]
    assert!(result.contains("/\n"), "cwd was not preserved: {result}");
    #[cfg(windows)]
    {
        // A POSIX utility can display a native drive root as /c, not Unix /.
        // Compare native directory identity instead of accepting a display spelling.
        let observed = result
            .lines()
            .find_map(|line| line.strip_prefix("CWD-732:"))
            .unwrap_or_else(|| panic!("native cwd result is absent: {result}"));
        let observed: String = serde_json::from_str(observed).expect("JSON native cwd");
        assert_eq!(
            std::fs::canonicalize(&observed).expect("observed cwd exists"),
            std::fs::canonicalize(cwd.path()).expect("fixture cwd exists"),
            "cwd was not preserved: {result}",
        );
    }
}

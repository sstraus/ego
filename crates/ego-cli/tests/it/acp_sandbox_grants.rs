//! ACP sandbox denials through the real host: a command the sandbox refuses a
//! path outside the workspace becomes a question, and the answer decides
//! whether the command runs again (story 194-1024).

#![cfg(target_os = "macos")]

use crate::support;

use support::{
    AcpHost, Places, Plan, Reply, Stub, configure_permission_profile as configure,
    permission_host as host, text, tool_call,
};

const SECRET: &str = "outside-the-workspace-secret";

/// A file in a directory of its own, next to neither the workspace nor home.
fn outside_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("outside directory");
    let file = std::fs::canonicalize(dir.path())
        .expect("canonical outside directory")
        .join("notes.txt");
    std::fs::write(&file, format!("{SECRET}\n")).expect("outside file");
    (dir, file)
}

fn cat_call(id: &str, file: &std::path::Path) -> Reply {
    Reply::Sse(tool_call(
        id,
        "exec",
        &serde_json::json!({"argv": ["/bin/cat", file]}).to_string(),
    ))
}

fn send_prompt(host: &mut AcpHost, session: &str) -> u64 {
    host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session,
            "prompt": [{"type": "text", "text": "Read the file"}],
        }),
    )
}

fn open_session(host: &mut AcpHost, places: &Places) -> String {
    host.initialize();
    host.new_session(places.workspace_path().to_str().expect("UTF-8 root"))
}

fn title(frame: &serde_json::Value) -> String {
    frame["params"]["toolCall"]["title"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn next_permission(host: &mut AcpHost) -> serde_json::Value {
    loop {
        let frame = host.read_frame();
        if frame["method"] == "session/request_permission" {
            return frame;
        }
    }
}

fn select(host: &mut AcpHost, request: &serde_json::Value, option: &str) {
    host.write_frame(serde_json::json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": option}},
    }));
}

/// Answer the ordinary exec question, fail on any sandbox question, and return
/// the prompt's response.
fn settle_without_sandbox_question(host: &mut AcpHost, prompt_id: u64) -> serde_json::Value {
    loop {
        let frame = host.read_frame();
        if frame["method"] == "session/request_permission" {
            assert!(
                !title(&frame).contains("sandbox refused"),
                "a granted path was asked again: {frame}"
            );
            select(host, &frame, "allow-once");
        }
        if frame["id"].as_u64() == Some(prompt_id) {
            return frame;
        }
    }
}

fn finish(host: &mut AcpHost, prompt_id: u64) -> serde_json::Value {
    loop {
        let frame = host.read_frame();
        if frame["id"].as_u64() == Some(prompt_id) {
            return frame;
        }
    }
}

fn sandbox_question(host: &mut AcpHost, file: &std::path::Path) -> serde_json::Value {
    // Story 956 admits the read-only cat without a separate exec question.
    let question = next_permission(host);
    let text = title(&question);
    assert!(text.contains("sandbox refused"), "{question}");
    assert!(
        text.contains("/bin/cat"),
        "the question did not show the exact refused command: {question}"
    );
    assert!(
        text.contains(&file.display().to_string()) && text.contains("read"),
        "the question did not name the path and the operation: {question}"
    );
    question
}

fn model_saw(stub: &Stub, needle: &str) -> bool {
    stub.generations()
        .iter()
        .skip(1)
        .any(|generation| generation.to_string().contains(needle))
}

/// Catches: a non-native host is told to suspend for a readmission boundary
/// that only the native terminal can consume, losing the assistant answer.
#[test]
fn native_root_approval_does_not_suspend_an_acp_prompt() {
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "native-read",
                "read",
                &serde_json::json!({"files":[{"path":file}]}).to_string(),
            )),
            Reply::Sse(text("ACP-ROOT-ANSWER")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    let session = open_session(&mut host, &places);
    let prompt = send_prompt(&mut host, &session);
    let question = next_permission(&mut host);
    assert!(
        title(&question).contains(&file.display().to_string()),
        "{question}"
    );
    select(&mut host, &question, "session");
    let finished = finish(&mut host, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();
    assert_eq!(
        stub.generations().len(),
        2,
        "the assistant answer was stranded at root admission"
    );
    assert!(
        !model_saw(&stub, SECRET),
        "the old guard was widened in place"
    );
}

#[test]
fn session_answer_does_not_replay_and_covers_the_next_explicit_command() {
    // catches: an exec refusal with no way to widen the sandbox for this
    // session, a session answer that is asked again on the next prompt, and a
    // session answer that leaks into the user's stored grants.
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![
            cat_call("first", &file),
            Reply::Sse(text("first done")),
            cat_call("second", &file),
            Reply::Sse(text("second done")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    let session = open_session(&mut host, &places);

    let first = send_prompt(&mut host, &session);
    let question = sandbox_question(&mut host, &file);
    let ids: Vec<_> = question["params"]["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|option| option["optionId"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        ids,
        [
            "sandbox-session",
            "sandbox-always",
            "sandbox-deny-always",
            "sandbox-deny"
        ]
    );
    select(&mut host, &question, "sandbox-session");
    let finished = finish(&mut host, first);
    assert!(finished["result"].is_object(), "{finished}");
    assert!(
        !model_saw(&stub, SECRET),
        "owner approval replayed the refused command"
    );

    let second = send_prompt(&mut host, &session);
    let finished = settle_without_sandbox_question(&mut host, second);
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();
    assert!(
        model_saw(&stub, SECRET),
        "the next explicit command did not use its grant"
    );
    assert!(
        !places.home_path().join("sandbox-grants.json").exists(),
        "a session answer was stored for the workspace"
    );
}

#[test]
fn always_answer_is_stored_for_the_workspace_and_covers_the_next_session() {
    // catches: an "always for this workspace" answer that only lives in memory,
    // so the next ACP session asks about the same path again.
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let first_stub = Stub::start(Plan {
        completions: vec![cat_call("first", &file), Reply::Sse(text("first done"))],
        ..Plan::default()
    });
    let mut first = host(&places, &first_stub);
    let session = open_session(&mut first, &places);
    let prompt = send_prompt(&mut first, &session);
    let question = sandbox_question(&mut first, &file);
    select(&mut first, &question, "sandbox-always");
    let confirmation = next_permission(&mut first);
    assert!(
        title(&confirmation).contains(&file.display().to_string()),
        "{confirmation}"
    );
    select(&mut first, &confirmation, "permanent");
    let finished = finish(&mut first, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    first.finish();

    let stored = std::fs::read_to_string(places.home_path().join("config.toml"))
        .expect("the permanent root was stored");
    assert!(stored.contains(&file.display().to_string()), "{stored}");
    assert!(stored.contains("read"), "{stored}");

    let second_stub = Stub::start(Plan {
        completions: vec![cat_call("again", &file), Reply::Sse(text("again done"))],
        ..Plan::default()
    });
    let mut second = host(&places, &second_stub);
    let session = open_session(&mut second, &places);
    let prompt = send_prompt(&mut second, &session);
    let finished = settle_without_sandbox_question(&mut second, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    second.finish();
    assert!(
        model_saw(&second_stub, SECRET),
        "the stored grant did not reach the next session's command"
    );
}

#[test]
fn cancelled_root_confirmation_does_not_persist_or_read_the_path() {
    // Catches: treating the first always answer as sufficient after the owner cancels root confirmation.
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![cat_call("cancelled", &file), Reply::Sse(text("done"))],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    let session = open_session(&mut host, &places);
    let prompt = send_prompt(&mut host, &session);
    let question = sandbox_question(&mut host, &file);
    select(&mut host, &question, "sandbox-always");
    let confirmation = next_permission(&mut host);
    host.write_frame(serde_json::json!({
        "jsonrpc": "2.0", "id": confirmation["id"],
        "result": {"outcome": {"outcome": "cancelled"}},
    }));
    let finished = finish(&mut host, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();
    let config = std::fs::read_to_string(places.home_path().join("config.toml")).unwrap();
    assert!(!config.contains(&file.display().to_string()), "{config}");
    assert!(!model_saw(&stub, SECRET));
}

#[test]
fn denied_answer_tells_the_model_the_sandbox_refused_and_does_not_run_the_command_again() {
    // catches: a deny that is reported as a bare `Operation not permitted`, or
    // that runs the command again anyway.
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![cat_call("denied", &file), Reply::Sse(text("gave up"))],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    let session = open_session(&mut host, &places);
    let prompt = send_prompt(&mut host, &session);
    let question = sandbox_question(&mut host, &file);
    select(&mut host, &question, "sandbox-deny");
    let finished = finish(&mut host, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();

    assert!(
        model_saw(&stub, "sandbox denied read"),
        "the model was not told the sandbox refused the path"
    );
    assert!(!model_saw(&stub, SECRET), "a denied path was read anyway");
}

fn sandbox_question_until_prompt(host: &mut AcpHost, prompt_id: u64) -> Option<serde_json::Value> {
    loop {
        let frame = host.read_frame();
        if frame["method"] == "session/request_permission" {
            if title(&frame).contains("sandbox refused") {
                return Some(frame);
            }
            select(host, &frame, "allow-once");
        }
        if frame["id"].as_u64() == Some(prompt_id) {
            return None;
        }
    }
}

/// Catches: closing the host connection drops the durable owner receipt, so
/// same-ID load asks for an approval that was already explicitly granted.
#[test]
fn owner_answer_survives_same_id_load_after_fresh_admission() {
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![
            cat_call("first", &file),
            Reply::Sse(text("first done")),
            cat_call("second", &file),
            Reply::Sse(text("second done")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    host.initialize();
    let workspace = places.workspace_path().to_str().expect("UTF-8 root");
    let session = host.new_session(workspace);

    let first = send_prompt(&mut host, &session);
    let question =
        sandbox_question_until_prompt(&mut host, first).expect("the first read is refused");
    select(&mut host, &question, "sandbox-session");
    finish(&mut host, first);

    let closed = host.request("session/close", serde_json::json!({"sessionId": session}));
    assert!(closed["result"].is_object(), "{closed}");
    let loaded = host.request(
        "session/load",
        serde_json::json!({"sessionId": session, "cwd": workspace, "mcpServers": []}),
    );
    assert!(loaded["result"].is_object(), "{loaded}");

    let second = send_prompt(&mut host, &session);
    let asked_again = sandbox_question_until_prompt(&mut host, second);
    assert!(
        asked_again.is_none(),
        "the explicit owner grant was lost on same-ID load"
    );
}

/// Catches: a session answer given in one session covers a different session of
/// the same connection and workspace.
#[test]
fn a_session_answer_does_not_cover_another_session_of_the_same_connection() {
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![
            cat_call("first", &file),
            Reply::Sse(text("first done")),
            cat_call("other", &file),
            Reply::Sse(text("other done")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    host.initialize();
    let workspace = places.workspace_path().to_str().expect("UTF-8 root");
    let one = host.new_session(workspace);
    let two = host.new_session(workspace);

    let first = send_prompt(&mut host, &one);
    let question =
        sandbox_question_until_prompt(&mut host, first).expect("the first read is refused");
    select(&mut host, &question, "sandbox-session");
    finish(&mut host, first);

    let other = send_prompt(&mut host, &two);
    assert!(
        sandbox_question_until_prompt(&mut host, other).is_some(),
        "session two read a path that only session one was allowed"
    );
}

/// Catches: same-ID resume reconstructs command approval but drops the separate
/// durable sandbox grant before measured execution.
#[test]
fn owner_answer_survives_same_id_resume_after_fresh_admission() {
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![
            cat_call("first", &file),
            Reply::Sse(text("first done")),
            cat_call("second", &file),
            Reply::Sse(text("second done")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    host.initialize();
    let workspace = places.workspace_path().to_str().expect("UTF-8 root");
    let session = host.new_session(workspace);

    let first = send_prompt(&mut host, &session);
    let question =
        sandbox_question_until_prompt(&mut host, first).expect("the first read is refused");
    select(&mut host, &question, "sandbox-session");
    finish(&mut host, first);

    let closed = host.request("session/close", serde_json::json!({"sessionId": session}));
    assert!(closed["result"].is_object(), "{closed}");
    let resumed = host.request(
        "session/resume",
        serde_json::json!({"sessionId": session, "cwd": workspace, "mcpServers": []}),
    );
    assert!(resumed["result"].is_object(), "{resumed}");

    let second = send_prompt(&mut host, &session);
    assert!(
        sandbox_question_until_prompt(&mut host, second).is_none(),
        "the explicit owner grant was lost on same-ID resume"
    );
}

/// Catches: the grant question hides the exact refused argv or promises replay
/// of a command that may already have produced partial effects.
#[test]
fn the_question_shows_exact_refused_command_and_no_replay() {
    let places = Places::new();
    configure(&places);
    let (_keep, file) = outside_file();
    let stub = Stub::start(Plan {
        completions: vec![cat_call("first", &file), Reply::Sse(text("first done"))],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    host.initialize();
    let workspace = places.workspace_path().to_str().expect("UTF-8 root");
    let session = host.new_session(workspace);

    let first = send_prompt(&mut host, &session);
    let question =
        sandbox_question_until_prompt(&mut host, first).expect("the first read is refused");
    let shown = title(&question);
    assert!(
        shown.ends_with(&format!(
            "No command will be retried; prior effects may already have occurred:\n/bin/cat {}",
            file.display()
        )),
        "{shown}"
    );
    select(&mut host, &question, "sandbox-deny");
    finish(&mut host, first);
}

// N2/N3: capability acknowledgement and an empty-session fork must retain the ceiling.
#[test]
fn folder_write_scope_acp_acknowledges_and_survives_fork_before_first_prompt() {
    let places = Places::new();
    configure(&places);
    let root = places.workspace_path().canonicalize().unwrap();
    let scope = root.join("scope");
    std::fs::create_dir(&scope).unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "outside",
                "write",
                &serde_json::json!({"files":[{"path":root.join("blocked"),"contents":"BAD"}]})
                    .to_string(),
            )),
            Reply::Sse(text("Done.")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    let initialized = host.initialize();
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"]["it.straus.ego/writeScope"]["version"],
        1
    );
    for input in [
        serde_json::json!(null),
        serde_json::json!({"root":"relative"}),
        serde_json::json!({"root":root,"unknown":true}),
        serde_json::json!({"root":root.join("absent")}),
    ] {
        let refused = host.request("session/new", serde_json::json!({"cwd":root,"mcpServers":[],"_meta":{"it.straus.ego/writeScope":input}}));
        assert!(refused["error"].is_object(), "{refused}");
    }
    assert_eq!(stub.generations().len(), 0);
    let opened = host.request(
        "session/new",
        serde_json::json!({"cwd":root,"mcpServers":[],
        "_meta":{"it.straus.ego/writeScope":{"root":scope}}}),
    );
    assert_eq!(
        opened["result"]["_meta"]["it.straus.ego/writeScope"]["root"],
        serde_json::json!(scope),
        "{opened}"
    );
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let forked = host.request(
        "session/fork",
        serde_json::json!({"sessionId":session,"cwd":root,"mcpServers":[]}),
    );
    let fork = forked["result"]["sessionId"]
        .as_str()
        .expect("forked session id");
    let prompt = send_prompt(&mut host, fork);
    let result = settle_without_sandbox_question(&mut host, prompt);
    assert!(result["result"].is_object(), "{result}");
    host.finish();
    assert!(!root.join("blocked").exists());
    assert_eq!(stub.generations().len(), 2);
}

// N3: creation metadata must enforce the ceiling after a fresh host process,
// even before any source run has written SessionSelectionsSelected.
#[test]
fn folder_write_scope_acp_empty_session_survives_process_load() {
    let places = Places::new();
    configure(&places);
    let root = places.workspace_path().canonicalize().unwrap();
    let scope = root.join("scope");
    std::fs::create_dir(&scope).unwrap();
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=Scope",
        "-c",
        "user.email=scope@example.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "seed",
    ]);
    let late_owner = tempfile::tempdir().unwrap();
    let late = late_owner.path().canonicalize().unwrap().join("late");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("outside", "write", &serde_json::json!({"files":[{"path":root.join("blocked-resume"),"contents":"BAD"}]}).to_string())),
            Reply::Sse(tool_call("late-write", "exec", &serde_json::json!({"argv":["/bin/sh","-c","printf BAD > \"$1\"; cat \"$2\"","scope-test",late.join("blocked-late"),late.join("public")]}).to_string())),
            Reply::Sse(text("Done.")),
        ],
        ..Plan::default()
    });
    let mut first = host(&places, &stub);
    first.initialize();
    let created = first.request("session/new", serde_json::json!({"cwd":root,"mcpServers":[],"_meta":{"it.straus.ego/writeScope":{"root":scope}}}));
    let session = created["result"]["sessionId"]
        .as_str()
        .expect("created session")
        .to_owned();
    first.finish();
    // Created by the owner after scoped admission, not by a forbidden agent write.
    git(&["worktree", "add", "--detach", late.to_str().unwrap()]);
    std::fs::write(late.join("public"), "LATE-READ").unwrap();
    let mut second = host(&places, &stub);
    second.initialize();
    let loaded = second.request(
        "session/load",
        serde_json::json!({"sessionId":session,"cwd":root,"mcpServers":[]}),
    );
    assert!(loaded["result"].is_object(), "{loaded}");
    let prompt = send_prompt(&mut second, &session);
    let result = settle_without_sandbox_question(&mut second, prompt);
    assert!(result["result"].is_object(), "{result}");
    second.finish();
    assert!(!root.join("blocked-resume").exists());
    assert!(!late.join("blocked-late").exists());
    assert!(stub.generations()[2].to_string().contains("LATE-READ"));
    assert_eq!(stub.generations().len(), 3);
}

// N2/N3: v2 hosts must negotiate and acknowledge the narrower session input,
// even when the process itself launched with a broader ceiling.
#[test]
fn folder_write_scope_acp_v2_negotiates_process_and_session_intersection() {
    let places = Places::new();
    configure(&places);
    let root = places.workspace_path().canonicalize().unwrap();
    let scope = root.join("scope");
    std::fs::create_dir(&scope).unwrap();
    let stub = Stub::start(Plan::default());
    let mut host = AcpHost::adopt(
        support::Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp", "--write-scope", root.to_str().unwrap()])
            .spawn_conversing(),
    );
    let initialized = host.request("initialize", serde_json::json!({"protocolVersion":2,"info":{"name":"scope-test","version":"1"},"capabilities":{}}));
    assert_eq!(initialized["result"]["protocolVersion"], 2, "{initialized}");
    assert_eq!(
        initialized["result"]["capabilities"]["_meta"]["it.straus.ego/writeScope"],
        serde_json::json!({"version":1,"acknowledgement":"session/new"})
    );
    let refused = host.request(
        "session/new",
        serde_json::json!({"cwd":root,"_meta":{"it.straus.ego/writeScope":{"root":"relative"}}}),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let created = host.request(
        "session/new",
        serde_json::json!({"cwd":root,"_meta":{"it.straus.ego/writeScope":{"root":scope}}}),
    );
    assert_eq!(
        created["result"]["_meta"]["it.straus.ego/writeScope"],
        serde_json::json!({"root":scope}),
        "{created}"
    );
    let closed = host.request(
        "session/close",
        serde_json::json!({"sessionId":created["result"]["sessionId"]}),
    );
    assert!(closed["result"].is_object(), "{closed}");
    host.finish();
    assert_eq!(stub.generations().len(), 0);
}

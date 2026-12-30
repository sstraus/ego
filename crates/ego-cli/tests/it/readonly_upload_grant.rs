#![cfg(unix)]

use crate::support;

use serde_json::json;
use support::{AcpHost, Places, Plan, Reply, Stub, text, tool_call};

fn configure(places: &Places) {
    std::fs::write(
        places.home_path().join("config.toml"),
        "model='ollama/qwen3'\nthinking='off'\nroots=[]\nsandbox='workspace'\nmode='yolo'\n",
    )
    .unwrap();
}

fn call(id: &str, tool: &str, params: serde_json::Value) -> Reply {
    Reply::Sse(tool_call(id, tool, &params.to_string()))
}

// Catches: a refused overlapping user root hides the root and its source.
#[test]
fn refusal_names_root_and_source() {
    let places = Places::new();
    let root = places.workspace_path().join("frozen");
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let file = root.join("document.txt");
    std::fs::write(&file, "original").unwrap();
    std::fs::write(places.home_path().join("config.toml"), format!(
        "model='ollama/qwen3'\nthinking='off'\nsandbox='off'\nmode='yolo'\nroots=[{{path='{}',access='read'}}]\n", root.display()
    )).unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            call(
                "edit_frozen",
                "edit",
                json!({"files":[{"path":file,"chunks":[{"old_string":"original","new_string":"changed"}]}]}),
            ),
            Reply::Sse(text("Done.")),
        ],
        ..Plan::default()
    });
    let result = places.ego(&stub).args(["Try editing"]).run();
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    let refusal = stub.generations()[1].to_string();
    let expected = format!(
        "inside a read-only root {} declared in the user config",
        root.display()
    );
    assert!(
        refusal.contains(&expected),
        "missing {expected:?}: {refusal}"
    );
    assert_eq!(std::fs::read_to_string(file).unwrap(), "original");
}

// Catches: launch authority is dropped, or opens writes and executable uploads.
#[test]
fn grant_is_read_only() {
    let uploads = tempfile::tempdir().unwrap();
    let uploads = uploads.path().canonicalize().unwrap();
    let source = uploads.join("attachment.txt");
    let program = uploads.join("uploaded-program");
    let places = Places::new();
    let marker = places.workspace_path().join("executed");
    std::fs::write(&source, "UPLOAD-READ-CONTENT").unwrap();
    std::fs::write(
        &program,
        format!("#!/bin/sh\nprintf ran > '{}'\n", marker.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    configure(&places);
    let stub = Stub::start(Plan {
        completions: vec![
            call("read_upload", "read", json!({"files":[{"path": source}]})),
            call(
                "exec_upload",
                "exec",
                json!({"argv": [program], "timeout_ms": 1000}),
            ),
            Reply::Sse(text("Finished.")),
        ],
        ..Plan::default()
    });
    let finished = places
        .ego(&stub)
        .args([
            "--read-only-dir",
            uploads.to_str().unwrap(),
            "Inspect upload",
        ])
        .run();
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    let generations = stub.generations();
    assert!(generations[1].to_string().contains("UPLOAD-READ-CONTENT"));
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        "UPLOAD-READ-CONTENT"
    );
    assert!(!marker.exists(), "the uploaded executable ran");
    let exec_result = generations[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        // A refreshed runtime context message can follow the tool result.
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "exec_upload")
        .expect("the uploaded executable refusal reaches the next generation")
        .to_string();
    if cfg!(target_os = "macos") {
        for expected in [
            "sandbox denied exec",
            program.to_str().unwrap(),
            "no one was available to allow it",
            "command did not complete",
        ] {
            assert!(
                exec_result.contains(expected),
                "exec refusal must name {expected:?}: {exec_result}"
            );
        }
    } else {
        assert!(
            exec_result.contains("error"),
            "exec must return a refusal: {exec_result}"
        );
    }
    // A boundary-denied write returns to the model without changing the upload;
    // it runs separately from the execution check above.
    let write_stub = Stub::start(Plan {
        completions: vec![
            call(
                "write_upload",
                "write",
                json!({"files": [{"path": source, "contents": "OVERWRITTEN"}]}),
            ),
            Reply::Sse(text("The upload remains read-only.")),
        ],
        ..Plan::default()
    });
    let denied = places
        .ego(&write_stub)
        .args([
            "--read-only-dir",
            uploads.to_str().unwrap(),
            "Try writing upload",
        ])
        .run();
    assert_eq!(denied.code, Some(0), "{}", denied.stderr);
    assert!(denied.stdout.contains("The upload remains read-only."));
    let generations = write_stub.generations();
    assert_eq!(generations.len(), 2);
    let refusal = generations[1].to_string();
    assert!(refusal.contains("inside a read-only root"), "{refusal}");
    assert!(refusal.contains("write_upload"), "{refusal}");
    assert_eq!(std::fs::read(&source).unwrap(), b"UPLOAD-READ-CONTENT");
}

// Catches: an attachment subtree under writable authority aborts CLI startup.
#[test]
fn nested_launch_grant_starts_and_preserves_builtin_read_only_authority() {
    for (sandbox, external_root) in [("workspace", false), ("off", false), ("workspace", true)] {
        let places = Places::new();
        configure(&places);
        let external = tempfile::tempdir().unwrap();
        let external = external.path().canonicalize().unwrap();
        let writable = if external_root {
            external.as_path()
        } else {
            places.workspace_path()
        };
        if external_root || sandbox == "off" {
            std::fs::write(places.home_path().join("config.toml"), format!(
            "model='ollama/qwen3'\nthinking='off'\nsandbox='{sandbox}'\nmode='yolo'\nroots=[{{path='{}',access='read-write'}}]\n",
            writable.display()
        )).unwrap();
        }
        let uploads = writable.join("attachments");
        std::fs::create_dir(&uploads).unwrap();
        let uploads = uploads.canonicalize().unwrap();
        let source = uploads.join("attachment.txt");
        let sibling = writable.join("sibling.txt");
        std::fs::write(&source, "NESTED-UPLOAD").unwrap();
        let stub = Stub::start(Plan {
            completions: vec![
                call(
                    "write_sibling",
                    "write",
                    json!({"files": [{"path": sibling, "contents": "SIBLING-WRITE"}]}),
                ),
                call("read_upload", "read", json!({"files":[{"path": source}]})),
                call(
                    "write_upload",
                    "write",
                    json!({"files": [{"path": source, "contents": "OVERWRITTEN"}]}),
                ),
                Reply::Sse(text("The nested upload remains read-only.")),
            ],
            ..Plan::default()
        });
        let finished = places
            .ego(&stub)
            .args([
                "--read-only-dir",
                uploads.to_str().unwrap(),
                "Inspect nested upload",
            ])
            .run();
        assert_eq!(
            finished.code,
            Some(0),
            "{sandbox} external={external_root}: {}",
            finished.stderr
        );
        assert!(
            finished
                .stdout
                .contains("The nested upload remains read-only.")
        );
        let generations = stub.generations();
        assert_eq!(generations.len(), 4);
        let refusal = generations[3].to_string();
        assert!(refusal.contains("inside a read-only root"), "{refusal}");
        assert!(refusal.contains("write_upload"), "{refusal}");
        assert!(stub.generations()[2].to_string().contains("NESTED-UPLOAD"));
        assert_eq!(std::fs::read(&source).unwrap(), b"NESTED-UPLOAD");
        assert_eq!(std::fs::read(&sibling).unwrap(), b"SIBLING-WRITE");
        #[cfg(target_os = "linux")]
        if sandbox != "off" {
            assert!(
                finished
                    .stderr
                    .contains("writable ancestor wins for exec children"),
                "{}",
                finished.stderr
            );
        }
    }
}

// Catches: ACP accepts additionalDirectories but fails to carry reads into a turn.
#[test]
fn acp_additional_directories_become_read_roots() {
    for method in [
        "session/new",
        "session/load",
        "session/resume",
        "session/fork",
    ] {
        let uploads = tempfile::tempdir().unwrap();
        let uploads = uploads.path().canonicalize().unwrap();
        let source = uploads.join("attachment.txt");
        std::fs::write(&source, "ACP-UPLOAD-CONTENT").unwrap();
        let places = Places::new();
        configure(&places);
        let stub = Stub::start(Plan {
            completions: vec![
                call("read_upload", "read", json!({"files":[{"path": source}]})),
                Reply::Sse(text("Read.")),
            ],
            ..Plan::default()
        });
        let mut host = AcpHost::adopt(places.ego(&stub).subcommand("acp").spawn_conversing());
        host.initialize();
        let source_session = (method != "session/new").then(|| {
            let created = host.request("session/new", json!({"cwd": places.workspace_path(), "mcpServers": [], "additionalDirectories": [uploads]}));
            created["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{created}")).to_owned()
        });
        let mut params = json!({"cwd": places.workspace_path(), "mcpServers": [], "additionalDirectories": [uploads]});
        if let Some(session) = &source_session {
            params["sessionId"] = json!(session);
        }
        let response = host.request(method, params);
        assert!(response["result"].is_object(), "{method}: {response}");
        if method == "session/new" {
            assert_eq!(
                response["result"]["_meta"]["it.straus.ego/readOnlyDirectory"],
                json!(uploads),
                "{response}"
            );
        }
        let session = response["result"]["sessionId"]
            .as_str()
            .or(source_session.as_deref())
            .unwrap_or_else(|| panic!("{response}"));
        let response = host.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "Read upload"}]}),
        );
        assert!(response["result"].is_object(), "{method}: {response}");
        host.finish();
        assert!(
            stub.generations()[1]
                .to_string()
                .contains("ACP-UPLOAD-CONTENT"),
            "{method}"
        );
    }
}

// ACP-ADDDIRS-202. Catches: a v2 resume refusing additionalDirectories because
// the session was already admitted on this connection without them, or
// accepting them without carrying the read into the next turn.
#[test]
fn acp_adddirs_202_v2_resume_of_an_admitted_session_grants_its_additional_directories() {
    let uploads = tempfile::tempdir().unwrap();
    let uploads = uploads.path().canonicalize().unwrap();
    let source = uploads.join("attachment.txt");
    std::fs::write(&source, "RESUMED-UPLOAD-CONTENT").unwrap();
    let places = Places::new();
    configure(&places);
    let stub = Stub::start(Plan {
        completions: vec![
            call("read_upload", "read", json!({"files":[{"path": source}]})),
            Reply::Sse(text("Read.")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(places.ego(&stub).subcommand("acp").spawn_conversing());
    let initialized = host.request(
        "initialize",
        json!({"protocolVersion": 2, "info": {"name": "v2-test", "version": "0"}, "capabilities": {}}),
    );
    assert_eq!(initialized["result"]["protocolVersion"], 2, "{initialized}");
    let opened = host.request("session/new", json!({"cwd": places.workspace_path()}));
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_owned();
    let resumed = host.request(
        "session/resume",
        json!({"sessionId": session, "cwd": places.workspace_path(), "additionalDirectories": [uploads]}),
    );
    assert!(resumed["result"].is_object(), "{resumed}");
    let prompted = host.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "Read upload"}]}),
    );
    assert!(prompted["result"]["messageId"].is_string(), "{prompted}");
    loop {
        let frame = host.read_frame();
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "state_update" && update["state"] == "idle" {
            break;
        }
    }
    host.finish();
    assert!(
        stub.generations()[1]
            .to_string()
            .contains("RESUMED-UPLOAD-CONTENT")
    );
}

// Catches: .. at launch or a symlink under the grant exposes sibling contents.
#[test]
fn grant_cannot_widen_to_parent_or_symlink_escape() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();
    let uploads = scratch.join("uploads");
    std::fs::create_dir(&uploads).unwrap();
    std::fs::write(uploads.join("allowed"), "ALLOWED-UPLOAD").unwrap();
    std::fs::write(scratch.join("sibling"), "SIBLING-SECRET").unwrap();
    std::fs::write(uploads.join(".env.synthetic"), "FLOOR-SECRET").unwrap();
    std::os::unix::fs::symlink(scratch.join("sibling"), uploads.join("escape")).unwrap();
    let places = Places::new();
    configure(&places);
    let stub = Stub::start(Plan {
        completions: vec![
            call(
                "allowed",
                "read",
                json!({"files":[{"path": uploads.join("allowed")}]}),
            ),
            call(
                "escape",
                "read",
                json!({"files":[{"path": uploads.join("escape")}]}),
            ),
            call(
                "parent",
                "read",
                json!({"files":[{"path": uploads.join("../sibling")}]}),
            ),
            call(
                "floor",
                "read",
                json!({"files":[{"path": uploads.join(".env.synthetic")}]}),
            ),
            Reply::Sse(text("Finished.")),
        ],
        ..Plan::default()
    });
    let finished = places
        .ego(&stub)
        .args([
            "--read-only-dir",
            uploads.to_str().unwrap(),
            "Inspect upload",
        ])
        .run();
    assert_eq!(finished.code, Some(3), "{}", finished.stderr);
    let generations = stub.generations();
    assert!(generations[1].to_string().contains("ALLOWED-UPLOAD"));
    assert!(
        !serde_json::to_string(&generations)
            .unwrap()
            .contains("SIBLING-SECRET")
    );
    assert!(
        !serde_json::to_string(&generations)
            .unwrap()
            .contains("FLOOR-SECRET")
    );
    let invalid = uploads.join("..");
    let refused = places
        .ego(&stub)
        .args(["--read-only-dir", invalid.to_str().unwrap(), "Read parent"])
        .run();
    assert_eq!(refused.code, Some(2), "{}", refused.stderr);
    assert!(refused.stderr.contains("read-only"), "{}", refused.stderr);
    let alias = scratch.join("upload-alias");
    std::os::unix::fs::symlink(&uploads, &alias).unwrap();
    let refused = places
        .ego(&stub)
        .args(["--read-only-dir", alias.to_str().unwrap(), "Read alias"])
        .run();
    assert_eq!(refused.code, Some(2), "{}", refused.stderr);
    assert!(refused.stderr.contains("canonical"), "{}", refused.stderr);
}

// Catches: measuring a clamped upload policy loses the process ceiling and refuses the prompt.
#[test]
fn upload_grant_with_narrower_host_sandbox_ceiling_reads_on_prompt() {
    let places = Places::new();
    let uploads = tempfile::tempdir().unwrap();
    let uploads = uploads.path().canonicalize().unwrap();
    let source = uploads.join("attachment.txt");
    std::fs::write(&source, "CEILING-UPLOAD-CONTENT").unwrap();
    std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "model='ollama/qwen3'\nthinking='off'\nroots=[]\nsandbox='off'\n[profile.host]\nsandbox='workspace'\nroots=[{{path='{}',access='read'}}]\n",
            uploads.display()
        ),
    )
    .unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            call("read_upload", "read", json!({"files":[{"path": source}]})),
            Reply::Sse(text("Read.")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        places
            .ego(&stub)
            .subcommand("acp")
            .args(["--sandbox", "off"])
            .spawn_conversing(),
    );
    host.initialize();
    let opened = host.request(
        "session/new",
        json!({
            "cwd": places.workspace_path(), "mcpServers": [], "additionalDirectories": [uploads],
            "_meta": {"it.straus.ego/ceilingProfile": "host"},
        }),
    );
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let response = host.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "Read upload"}]}),
    );
    assert!(response["result"].is_object(), "{response}");
    host.finish();
    assert!(
        stub.generations()[1]
            .to_string()
            .contains("CEILING-UPLOAD-CONTENT")
    );
}

// Catches: a launch grant bypasses system roots ceilings.
#[test]
fn grant_respects_system_roots_ceilings() {
    let places = Places::new();
    configure(&places);
    let stub = Stub::start(Plan::default());
    let uploads = tempfile::tempdir().unwrap();
    let uploads = uploads.path().canonicalize().unwrap();
    std::fs::write(
        places.home_path().join("config.toml"),
        "model='ollama/qwen3'\nthinking='off'\nroots=[]\n[profile.host]\nroots=[]\n",
    )
    .unwrap();
    let mut host = AcpHost::adopt(places.ego(&stub).subcommand("acp").spawn_conversing());
    host.initialize();
    let refused = host.request(
        "session/new",
        json!({
            "cwd": places.workspace_path(), "mcpServers": [], "additionalDirectories": [uploads],
            "_meta": {"it.straus.ego/ceilingProfile": "host"},
        }),
    );
    assert!(refused["error"].is_object(), "{refused}");
    let listed = host.request("session/list", json!({"cwd": places.workspace_path()}));
    assert_eq!(listed["result"]["sessions"], json!([]), "{listed}");
    host.finish();
}

fn read_outside(extra: &[&str], dir: &std::path::Path) -> (Option<i32>, String) {
    let places = Places::new();
    let file = dir.join("data.txt");
    std::fs::write(
        places.home_path().join("config.toml"),
        "model='ollama/qwen3'\nthinking='off'\nroots=[]\nsandbox='workspace'\nmode='yolo'\n",
    )
    .unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            call("read_outside", "read", json!({"files":[{"path": file}]})),
            Reply::Sse(text("Done.")),
        ],
        ..Plan::default()
    });
    let result = extra
        .iter()
        .fold(places.ego(&stub), |ego, arg| ego.arg(arg))
        .arg("Read the data file")
        .run();
    (result.code, stub.generations()[1].to_string())
}

// Story 962-e24b. Catches: `--allow-dir` ignored (the headless "allow for this run" remedy
// does nothing), or widening beyond the named directory.
#[test]
fn allow_dir_admits_exactly_the_named_directory_for_one_run() {
    let outside = tempfile::tempdir().unwrap();
    let outside = outside.path().canonicalize().unwrap();
    std::fs::write(outside.join("data.txt"), "ALLOW-DIR-CONTENT").unwrap();
    let (code, refused) = read_outside(&[], &outside);
    assert_eq!(code, Some(0));
    assert!(!refused.contains("ALLOW-DIR-CONTENT"), "{refused}");
    let flag = format!("{}:ro", outside.display());
    let (code, allowed) = read_outside(&["--allow-dir", &flag], &outside);
    assert_eq!(code, Some(0));
    assert!(allowed.contains("ALLOW-DIR-CONTENT"), "{allowed}");
    // The flag is per run: a later run without it is refused again.
    let (_, again) = read_outside(&[], &outside);
    assert!(!again.contains("ALLOW-DIR-CONTENT"), "{again}");
}

// Story 1559-818b. Launch authority reaches every ACP opening and exec, but
// neither a sibling, an upload request nor a fresh process inherits writes.
#[test]
fn acp_allow_dir_is_process_scoped_for_new_load_resume_and_fork() {
    // Boundary refusals offer the ACP owner a root grant. Decline that separate
    // authority rather than leaving the turn waiting for an unanswered request.
    fn prompt_without_new_authority(host: &mut AcpHost, session: &str) -> serde_json::Value {
        let id = host.send_request("session/prompt", json!({"sessionId":session, "prompt":[{"type":"text", "text":"Check directory authority without granting anything else"}]}));
        loop {
            let frame = host.read_frame();
            if frame["method"] == "session/request_permission" {
                host.write_frame(json!({"jsonrpc":"2.0", "id":frame["id"],
                    "result":{"outcome":{"outcome":"cancelled"}}}));
            }
            if frame["id"].as_u64() == Some(id) && frame.get("method").is_none() {
                return frame;
            }
        }
    }
    for method in [
        "session/new",
        "session/load",
        "session/resume",
        "session/fork",
    ] {
        let external = tempfile::tempdir().unwrap();
        let external = external.path().canonicalize().unwrap();
        let notes = external.join("notes");
        let uploads = external.join("uploads");
        std::fs::create_dir(&notes).unwrap();
        std::fs::create_dir(&uploads).unwrap();
        let builtin = notes.join("builtin.txt");
        let executed = notes.join("exec.txt");
        let sibling = external.join("outside.txt");
        let upload = uploads.join("upload.txt");
        let restarted = notes.join("restarted.txt");
        let places = Places::new();
        configure(&places);
        let stub = Stub::start(Plan {
            completions: vec![
                call(
                    "write_notes",
                    "write",
                    json!({"files":[{"path": builtin, "contents":"BUILTIN-NOTES"}]}),
                ),
                call(
                    "exec_notes",
                    "exec",
                    json!({"argv":["/bin/sh", "-c", format!("printf EXEC-NOTES > '{}'", executed.display())]}),
                ),
                call(
                    "write_sibling",
                    "write",
                    json!({"files":[{"path": sibling, "contents":"FORBIDDEN"}]}),
                ),
                call(
                    "write_upload",
                    "write",
                    json!({"files":[{"path": upload, "contents":"FORBIDDEN"}]}),
                ),
                Reply::Sse(text("Finished.")),
                call(
                    "write_after_restart",
                    "write",
                    json!({"files":[{"path": restarted, "contents":"FORBIDDEN"}]}),
                ),
                Reply::Sse(text("Finished without launch grant.")),
            ],
            ..Plan::default()
        });
        let flag = format!("{}:rw", notes.display());
        let mut host = AcpHost::spawn_initialized(&places, Some(&stub), ["--allow-dir", &flag]);
        let source = (method != "session/new").then(|| {
            let response = host.request(
                "session/new",
                json!({"cwd":places.workspace_path(), "mcpServers":[], "additionalDirectories":[uploads]}),
            );
            response["result"]["sessionId"]
                .as_str()
                .unwrap_or_else(|| panic!("{response}"))
                .to_owned()
        });
        let mut params = json!({"cwd":places.workspace_path(), "mcpServers":[], "additionalDirectories":[uploads]});
        if let Some(source) = &source {
            params["sessionId"] = json!(source);
        }
        let response = host.request(method, params);
        assert!(response["result"].is_object(), "{method}: {response}");
        let session = response["result"]["sessionId"]
            .as_str()
            .or(source.as_deref())
            .unwrap()
            .to_owned();
        let response = prompt_without_new_authority(&mut host, &session);
        assert!(response["result"].is_object(), "{method}: {response}");
        host.finish();
        assert_eq!(
            std::fs::read_to_string(&builtin).unwrap(),
            "BUILTIN-NOTES",
            "{method}"
        );
        assert_eq!(
            std::fs::read_to_string(&executed).unwrap(),
            "EXEC-NOTES",
            "{method}"
        );
        assert!(
            !sibling.exists(),
            "{method}: sibling write escaped the grant"
        );
        assert!(
            !upload.exists(),
            "{method}: additionalDirectories gained writes"
        );
        assert!(
            stub.generations()[4]
                .to_string()
                .contains("inside a read-only root")
        );

        let mut host = AcpHost::spawn_initialized(&places, Some(&stub), []);
        let response = host.request(
            "session/resume",
            json!({"sessionId":session, "cwd":places.workspace_path(), "mcpServers":[]}),
        );
        assert!(
            response["result"].is_object(),
            "restart {method}: {response}"
        );
        let response = prompt_without_new_authority(&mut host, &session);
        assert!(
            response["result"].is_object(),
            "restart {method}: {response}"
        );
        host.finish();
        assert!(
            !restarted.exists(),
            "{method}: launch write authority survived process restart"
        );
        assert_eq!(stub.generations().len(), 7, "{method}");
    }
}

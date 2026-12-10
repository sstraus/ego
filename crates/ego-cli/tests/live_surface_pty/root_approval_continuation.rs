use super::*;

fn effect_shell() -> String {
    #[cfg(windows)]
    {
        mcp_windows_interpreter("sh.exe")
    }
    #[cfg(not(windows))]
    {
        "/bin/sh".to_owned()
    }
}

/// Catches: an approved read-only root stops at a new composer instead of
/// continuing the same request, or re-admission replays an earlier effect.
#[test]
fn approved_root_write_continues_the_same_turn_without_more_input() {
    for (sandbox, choice) in [("off", b'2'), ("off", b'3'), ("workspace", b'2')] {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("approved.txt");
        std::fs::write(&target, "original").unwrap();
        let target = std::fs::canonicalize(target).unwrap();
        let places = support::Places::new();
        places.file("AGENTS.md", "# Root continuation fixture\n");
        let marker = places.file("effect-count.txt", "");
        let write = |id: &str| {
            Reply::Sse(tool_call(
                id,
                "write",
                &serde_json::json!({"files":[{"path":target,"contents":"approved bytes"}]})
                    .to_string(),
            ))
        };
        let stub = Stub::start(Plan {
            completions: vec![
                Reply::Sse(tool_call("earlier-effect", "exec", &serde_json::json!({
                    "argv":[effect_shell(), "-c", "printf x >> effect-count.txt"], "timeout_ms":5000
                }).to_string())),
                write("needs-root"),
                write("after-readmission"),
                Reply::Sse(text("ROOT-CONTINUED-WITHOUT-INPUT")),
            ],
            ..Plan::default()
        });
        let ego = places.ego(&stub).conversing().args([
            "--model",
            "ollama/qwen3",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "--sandbox",
            sandbox,
            "--mode",
            "yolo",
        ]);
        ego.home_file(
            "config.toml",
            &format!("roots=[{{path='{}',access='read'}}]\n", target.display()),
        );
        let (session, mut input, reader) = PtySession::start(&ego, 40, 160, None);
        let mut output = Vec::new();
        until(&reader, &mut output, b"Trust project files");
        let trust = output.len();
        input.write_all(b"yes\r").unwrap();
        input.flush().unwrap();
        #[cfg(windows)]
        if sandbox == "workspace" {
            // No confinement backend exists on this platform. An explicit
            // confined launch must refuse before any provider or file effect.
            until(&reader, &mut output, b"no confinement backend");
            let status = session.quit(input);
            drain(&reader, &mut output);
            assert_eq!(status.exit_code(), 2, "{}", normalized(&output));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "");
            assert!(stub.generations().is_empty());
            let config = std::fs::read_to_string(places.home_path().join("config.toml")).unwrap();
            assert!(!config.contains("read-write"), "{config}");
            continue;
        }
        until_prompt_from(&reader, &mut output, trust);
        let start = output.len();
        input.write_all(b"write the approved file\r").unwrap();
        input.flush().unwrap();
        // Catches: identical measurements flood the prompt, or the compact
        // path hides a real execution-policy change under confinement.
        until_normalized(&reader, &mut output, start, "Esc cancels.");
        let question = normalized(&output[start..]);
        let prose = support::notice_prose(&question);
        for disclosed in [
            "Allow read and write access?",
            "Native execution authorization and exec_paths are unchanged.",
            "Saved roots do not grant reusable backend trust.",
        ] {
            assert!(prose.contains(disclosed), "missing {disclosed}: {question}");
        }
        // Terminal soft wraps may split a JSON key, not only prose words.
        let unwrapped = question.lines().collect::<String>();
        if sandbox == "off" {
            assert!(prose.contains("Measured execution policy is unchanged for both choices."));
            assert!(!unwrapped.contains("\"policy_digest\":"), "{question}");
        } else {
            for disclosed in ["Previous:", "Proposed: Session:", "Proposed: Permanent:"] {
                assert!(prose.contains(disclosed), "missing {disclosed}: {question}");
            }
            for field in ["\"capabilities\":[", "\"policy_digest\":"] {
                assert!(unwrapped.contains(field), "missing {field}: {question}");
            }
        }
        assert!(!question.contains("No execution permission is added"));
        if cfg!(target_os = "linux") {
            assert!(
                support::notice_prose(&question)
                    .contains("a read-write root also carries executable reach")
            );
        }
        input.write_all(&[choice]).unwrap();
        input.flush().unwrap();
        // No operator message follows the approval.
        until_prompt_after_reply(&reader, &mut output, b"ROOT-CONTINUED-WITHOUT-INPUT");
        // Catches: the call the owner just approved is drawn as a failure.
        let after = normalized(&output[start..]);
        assert!(after.contains("access granted, retrying"), "{after}");
        assert!(!after.contains("✗ write"), "{after}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "approved bytes",
            "{sandbox} {choice}"
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "x",
            "an earlier effect replayed"
        );
        input.write_all(b"/quit\r").unwrap();
        input.flush().unwrap();
        assert!(session.quit(input).success());
        let generations = stub.generations();
        assert_eq!(generations.len(), 4);
        let boundary = generations[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == "needs-root")
            .unwrap()["content"]
            .to_string();
        assert!(boundary.contains("did not run"), "{boundary}");
        let exported = places
            .ego(&stub)
            .subcommand("export")
            .args([support::FIXTURE_SESSION_ID, "--format", "json"])
            .run();
        assert_eq!(exported.code, Some(0), "{}", exported.stderr);
        let events: Vec<serde_json::Value> = serde_json::from_str(&exported.stdout).unwrap();
        // The public export omits TurnStarted. All conversation events must
        // belong to the original user turn. A backend change can also record
        // one separate permission item for the measured root approval.
        let original = events
            .iter()
            .find(|event| event["kind"] == "user_message")
            .and_then(|event| event["turn"].as_str())
            .expect("original user turn");
        let separate = events
            .iter()
            .filter(|event| event["turn"].as_str().is_some_and(|turn| turn != original))
            .collect::<Vec<_>>();
        match separate.as_slice() {
            [] => {}
            [requested, decided] => {
                assert_eq!(requested["type"], "item_started", "{separate:?}");
                assert_eq!(requested["kind"], "permission", "{separate:?}");
                assert!(
                    requested["name"]
                        .as_str()
                        .is_some_and(|name| name.starts_with("Re-admit execution policy:")),
                    "{separate:?}"
                );
                assert_eq!(decided["type"], "item_completed", "{separate:?}");
                assert_eq!(decided["kind"], "permission", "{separate:?}");
                assert_eq!(decided["ok"], true, "{separate:?}");
                assert!(requested["item"].is_string(), "{separate:?}");
                assert_eq!(requested["item"], decided["item"], "{separate:?}");
                assert_eq!(requested["turn"], decided["turn"], "{separate:?}");
            }
            _ => panic!("unexpected events outside the original turn: {separate:?}"),
        }
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "turn_completed")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["kind"] == "user_message")
                .count(),
            1
        );
        let config = std::fs::read_to_string(places.home_path().join("config.toml")).unwrap();
        assert_eq!(
            config.contains("read-write"),
            choice == b'3',
            "session grant changed saved roots: {config}"
        );
    }
}

/// One SSE transcript with several tool calls in one assistant message.
fn tool_batch(calls: &[(&str, &str, String)]) -> String {
    let calls = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            serde_json::json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments},
            })
        })
        .collect::<Vec<_>>();
    let delta = serde_json::json!({
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": calls}, "finish_reason": null}]
    });
    format!(
        "data: {delta}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
         data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14}}}}\n\n\
         data: [DONE]\n\n"
    )
}

fn outside_target() -> (tempfile::TempDir, std::path::PathBuf) {
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("approved.txt");
    std::fs::write(&target, "original").unwrap();
    let target = std::fs::canonicalize(target).unwrap();
    (outside, target)
}

fn write_call(target: &std::path::Path) -> String {
    serde_json::json!({"files":[{"path":target,"contents":"approved bytes"}]}).to_string()
}

fn tool_message(generation: &serde_json::Value, call_id: &str) -> Option<String> {
    generation["messages"]
        .as_array()?
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
        .map(|message| message["content"].to_string())
}

/// Catches: re-admission re-enters `execute` with the original CLI prompt
/// still in `args.prompt`, so the opening request is seeded a second time as a
/// new user message after the approved turn completes.
#[test]
fn readmission_does_not_resubmit_the_opening_prompt() {
    let (_outside, target) = outside_target();
    let places = support::Places::new();
    places.file("AGENTS.md", "# Root critic fixture\n");
    let image = places.file("opening.png", "");
    std::fs::write(&image, support::PNG_1X1).unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("needs-root", "write", &write_call(&target))),
            Reply::Sse(tool_call(
                "after-readmission",
                "write",
                &write_call(&target),
            )),
            Reply::Sse(text("CRITIC-OPENING-DONE")),
            Reply::Sse(text("CRITIC-FOLLOWUP-DONE")),
        ],
        tags_refusal: Some((
            200,
            serde_json::json!({
                "models": [{"name":"qwen3", "capabilities":["completion","tools","vision"]}]
            })
            .to_string(),
        )),
        ..Plan::default()
    });
    let opening = "CRITIC-OPENING-REQUEST write the approved file";
    let ego = places.ego(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--session-id",
        support::FIXTURE_SESSION_ID,
        "--sandbox",
        "off",
        "--mode",
        "yolo",
        "--trust-workspace",
        "--attach",
        image.to_str().unwrap(),
        opening,
    ]);
    ego.home_file(
        "config.toml",
        &format!("roots=[{{path='{}',access='read'}}]\n", target.display()),
    );
    let (session, mut input, reader) = PtySession::start(&ego, 40, 160, None);
    let mut output = Vec::new();
    until_normalized(&reader, &mut output, 0, "Permanent");
    let start = output.len();
    input.write_all(b"2").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "CRITIC-OPENING-DONE");
    until_prompt_from(&reader, &mut output, start);
    settle_for_absence(&reader, &mut output);
    assert_eq!(stub.generations().len(), 3, "opening prompt replayed");
    let followup = output.len();
    input.write_all(b"CRITIC-UNRELATED-FOLLOWUP\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, followup, "CRITIC-FOLLOWUP-DONE");
    until_prompt_from(&reader, &mut output, followup);
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());

    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved bytes");
    let generations = stub.generations();
    assert_eq!(
        generations.len(),
        4,
        "opening prompt replayed after re-admission: {}",
        String::from_utf8_lossy(&output)
    );
    let opening_messages = generations[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| {
            message["role"] == "user"
                && message["content"]
                    .to_string()
                    .contains("CRITIC-OPENING-REQUEST")
        })
        .count();
    assert_eq!(opening_messages, 1, "{:?}", generations[2]["messages"]);
    let followup = generations[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| {
            message["role"] == "user"
                && message["content"]
                    .to_string()
                    .contains("CRITIC-UNRELATED-FOLLOWUP")
        })
        .unwrap();
    assert!(
        !followup["content"].to_string().contains("image_url"),
        "opening attachment replayed: {followup}"
    );
    let opening = generations[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| {
            message["role"] == "user"
                && message["content"]
                    .to_string()
                    .contains("CRITIC-OPENING-REQUEST")
        })
        .unwrap();
    assert!(
        opening["content"].to_string().contains("image_url"),
        "opening attachment was not exercised: {opening}"
    );
}

/// Catches: a root boundary runs a later sibling under stale authority, drops
/// its result, or replays it when the model reissues the not-run batch.
#[test]
fn readmission_settles_unstarted_siblings_before_reissuing_effects() {
    let (_outside, target) = outside_target();
    let places = support::Places::new();
    places.file("AGENTS.md", "# Root critic sibling fixture\n");
    let marker = places.file("sibling-effect-count.txt", "");
    let mark = serde_json::json!({
        "argv": [effect_shell(), "-c", "printf x >> sibling-effect-count.txt"],
        "timeout_ms": 5000
    })
    .to_string();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_batch(&[
                ("needs-root", "write", write_call(&target)),
                ("unstarted-sibling", "exec", mark.clone()),
            ])),
            Reply::Sse(tool_batch(&[
                ("fresh-write", "write", write_call(&target)),
                ("fresh-sibling", "exec", mark),
            ])),
            Reply::Sse(text("CRITIC-PARENT-DONE")),
        ],
        ..Plan::default()
    });
    let ego = places.ego(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--session-id",
        support::FIXTURE_SESSION_ID,
        "--sandbox",
        "off",
        "--mode",
        "yolo",
        "--trust-workspace",
    ]);
    ego.home_file(
        "config.toml",
        &format!("roots=[{{path='{}',access='read'}}]\n", target.display()),
    );
    let (session, mut input, reader) = PtySession::start(&ego, 40, 160, None);
    let mut output = Vec::new();
    until_prompt_from(&reader, &mut output, 0);
    let start = output.len();
    input.write_all(b"run the batch\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "Permanent");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "");
    input.write_all(b"2").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "CRITIC-PARENT-DONE");
    until_prompt_from(&reader, &mut output, start);
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());

    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved bytes");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "x");
    let generations = stub.generations();
    assert_eq!(generations.len(), 3);
    let deferred = tool_message(&generations[1], "unstarted-sibling").unwrap();
    assert!(deferred.contains("not run"), "{deferred}");
    let completed = tool_message(&generations[2], "fresh-sibling").unwrap();
    assert!(!completed.contains("not run"), "{completed}");
}

/// Catches #1472: an external or nested configured read-only directory loses
/// the exact Session write receipt on the retry or a later user turn.
#[test]
fn readonly_directory_session_grant_writes_retry_and_later_turn() {
    for (sandbox, nested) in [
        ("off", false),
        ("workspace", false),
        ("off", true),
        ("workspace", true),
    ] {
        if cfg!(windows) && sandbox == "workspace" {
            continue;
        }
        let outside = tempfile::tempdir().unwrap();
        let places = support::Places::new();
        let root = if nested {
            let root = places.workspace_path().join("readonly");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::canonicalize(root).unwrap()
        } else {
            std::fs::canonicalize(outside.path()).unwrap()
        };
        let target = root.join("reports/tuicommander/new-report.md");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        places.file("AGENTS.md", "# External root incident fixture\n");
        let write = |id: &str, contents: &str| {
            Reply::Sse(tool_call(
                id,
                "write",
                &serde_json::json!({
                    "files": [{"path": target, "contents": contents}]
                })
                .to_string(),
            ))
        };
        let stub = Stub::start(Plan {
            completions: vec![
                write("initial-refusal", "retry bytes"),
                write("session-retry", "retry bytes"),
                Reply::Sse(text("EXTERNAL-ROOT-RETRY-DONE")),
                write("later-turn", "later turn bytes"),
                Reply::Sse(text("EXTERNAL-ROOT-LATER-DONE")),
            ],
            ..Plan::default()
        });
        let ego = places.ego(&stub).conversing().args([
            "--model",
            "ollama/qwen3",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "--sandbox",
            sandbox,
            "--mode",
            "yolo",
            "--trust-workspace",
        ]);
        let saved_config = format!("roots=[{{path='{}',access='read'}}]\n", root.display());
        ego.home_file("config.toml", &saved_config);
        let (session, mut input, reader) = PtySession::start(&ego, 40, 160, None);
        let mut output = Vec::new();
        until_prompt_from(&reader, &mut output, 0);
        let first = output.len();
        input.write_all(b"write the external report\r").unwrap();
        input.flush().unwrap();
        until_normalized(&reader, &mut output, first, "Esc cancels.");
        assert!(!target.exists(), "unapproved write ran");
        let question = normalized(&output[first..]);
        assert!(question.contains("Session"), "{question}");
        input.write_all(b"2").unwrap();
        input.flush().unwrap();
        until_prompt_after_reply(&reader, &mut output, b"EXTERNAL-ROOT-RETRY-DONE");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "retry bytes");
        let later = output.len();
        input
            .write_all(b"write it again in a later turn\r")
            .unwrap();
        input.flush().unwrap();
        until_prompt_after_reply(&reader, &mut output, b"EXTERNAL-ROOT-LATER-DONE");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "later turn bytes"
        );
        let later_output = normalized(&output[later..]);
        assert!(!later_output.contains("Esc cancels."), "{later_output}");
        input.write_all(b"/quit\r").unwrap();
        input.flush().unwrap();
        assert!(session.quit(input).success());
        let generations = stub.generations();
        assert_eq!(generations.len(), 5);
        let refused = tool_message(&generations[1], "initial-refusal").unwrap();
        assert!(refused.contains("did not run"), "{refused}");
        for (generation, id) in [(2, "session-retry"), (4, "later-turn")] {
            let result = tool_message(&generations[generation], id).unwrap();
            assert!(!result.contains("read-only root"), "{result}");
            assert!(!result.contains("did not run"), "{result}");
        }
        assert_eq!(
            std::fs::read_to_string(places.home_path().join("config.toml")).unwrap(),
            saved_config
        );
        eprintln!(
            "1472 reproduction sandbox={sandbox} nested={nested}: directory read root; new descendant file; Session retry wrote retry bytes; later user turn wrote later turn bytes; saved config unchanged"
        );
    }
}

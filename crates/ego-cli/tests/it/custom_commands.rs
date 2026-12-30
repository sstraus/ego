//! Offline process evidence: the built binary sends captured shell output, not markers.
use crate::support;

use support::{MODEL, Places, Plan, Reply, Stub};

fn plan() -> Plan {
    Plan {
        installed: vec![MODEL.to_owned()],
        completions: vec![Reply::Sse(support::text("review complete"))],
        ..Plan::default()
    }
    .clear_skill_reviews()
}

// Command expansion launches `/bin/sh -c`, which Windows does not have.
#[cfg(unix)]
#[test]
fn custom_commands_capture_shell_and_inline_files_before_provider_send() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.home_file("commands/review.md", "---\ndescription: Review changes\nargument-hint: '[file]'\n---\nReview $1\n@context.txt\n!`printf command-captured-output`");
    ego.file("context.txt", "FILE-CONTEXT !`this-is-data-not-a-command`");
    let result = places
        .ego(&stub)
        .args(["/review 'some file'", "--mode", "yolo", "--sandbox", "off"])
        .run();
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    let requests = stub.conversation_generations();
    assert_eq!(requests.len(), 1);
    let body = requests[0].to_string();
    assert!(body.contains("Review some file"), "{body}");
    assert!(body.contains("command-captured-output"), "{body}");
    assert!(!body.contains("!`printf"), "{body}");
    assert!(
        body.contains("FILE-CONTEXT !`this-is-data-not-a-command`"),
        "{body}"
    );
}

#[test]
fn custom_commands_import_escape_and_overflow_refuse_before_shell_effects() {
    for (reference, content) in [
        ("../outside.txt", "small".to_owned()),
        ("large.txt", "x".repeat(65537)),
    ] {
        let stub = Stub::start(plan());
        let places = Places::new();
        let ego = places.ego(&stub);
        ego.home_file(
            "config.toml",
            "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
        );
        ego.home_file(
            "commands/review.md",
            &format!("!`touch unexpected-effect`\n@{reference}"),
        );
        ego.file("large.txt", &content);
        let marker = ego.workspace_path().join("unexpected-effect");
        let result = places
            .ego(&stub)
            .args(["/review", "--mode", "yolo", "--sandbox", "off"])
            .run();
        assert_ne!(result.code, Some(0));
        assert!(!marker.exists());
        assert!(stub.conversation_generations().is_empty());
    }
}

#[test]
fn custom_commands_shell_failure_refuses_partial_provider_prompt() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    // cmd.exe on Windows, /bin/sh elsewhere; both leave the partial text and exit 7.
    let template = if cfg!(windows) {
        "Review !`echo partial& exit 7`"
    } else {
        "Review !`printf partial; exit 7`"
    };
    ego.home_file("commands/review.md", template);
    let result = places
        .ego(&stub)
        .args(["/review", "--mode", "yolo", "--sandbox", "off"])
        .run();
    assert_ne!(result.code, Some(0));
    let diagnostic = format!("{}{}", result.stdout, result.stderr);
    assert!(diagnostic.contains("command expansion failed"));
    assert!(diagnostic.contains("7"), "{diagnostic}");
    assert!(stub.conversation_generations().is_empty());
}

// Command expansion launches `/bin/sh -c`, which Windows does not have.
#[cfg(unix)]
#[test]
fn custom_commands_shell_arguments_are_data_not_source() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.home_file("commands/review.md", "!`printf '%s' \"$1\"`");
    let result = places
        .ego(&stub)
        .args([
            "/review '$(touch unexpected-effect)'",
            "--mode",
            "yolo",
            "--sandbox",
            "off",
        ])
        .run();
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    assert!(!ego.workspace_path().join("unexpected-effect").exists());
    assert!(
        stub.conversation_generations()[0]
            .to_string()
            .contains("$(touch unexpected-effect)")
    );
}

#[test]
fn custom_commands_shell_policy_refusal_never_contacts_provider() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.home_file("commands/review.md", "Review !`printf must-not-run`");
    let result = places
        .ego(&stub)
        .args(["/review", "--mode", "plan", "--sandbox", "off"])
        .run();
    assert_ne!(result.code, Some(0));
    assert!(stub.conversation_generations().is_empty());
}

#[test]
fn custom_commands_acp_catalogue_precedes_first_prompt_and_expands_same_body() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.home_file(
        "commands/review.md",
        "---\ndescription: ACP review\nargument-hint: '[file]'\n---\nACP-EXPANDED ${1:-default} ${@:2:1}",
    );
    let mut host = support::AcpHost::adopt(places.ego(&stub).subcommand("acp").spawn_conversing());
    host.initialize();
    let session = host.new_session(ego.workspace_path().to_str().unwrap());
    let catalogue = loop {
        let frame = host.read_frame();
        if frame["params"]["update"]["sessionUpdate"] == "available_commands_update" {
            break frame;
        }
    };
    let commands = catalogue["params"]["update"]["availableCommands"]
        .as_array()
        .expect("catalogue before first prompt");
    assert!(
        commands
            .iter()
            .any(|command| command["name"] == "review" && command["input"]["hint"] == "[file]"),
        "{catalogue}"
    );
    let response = host.request(
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"/review target"}]}),
    );
    let stderr = host.finish();
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "{response} {stderr}"
    );
    assert!(
        stub.conversation_generations()[0]
            .to_string()
            .contains("ACP-EXPANDED target")
    );
}

#[cfg(unix)]
#[test]
fn custom_commands_project_review_sends_real_git_diff_after_trust() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.file(
        ".claude/commands/review.md",
        "Review $ARGUMENTS\n!`git diff -- tracked.txt`",
    );
    ego.file("tracked.txt", "before\n");
    for args in [vec!["init", "--quiet"], vec!["add", "tracked.txt"]] {
        let result = std::process::Command::new("git")
            .args(args)
            .current_dir(ego.workspace_path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    ego.file("tracked.txt", "AFTER-475-REAL-DIFF\n");
    let result = places
        .ego(&stub)
        .conversing()
        .args(["--mode", "yolo", "--sandbox", "off"])
        .idle_before_exit(settle())
        .run_pty("/review foo");
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    let request = stub.conversation_generations()[0].to_string();
    assert!(request.contains("Review foo"), "{request}");
    assert!(request.contains("+AFTER-475-REAL-DIFF"), "{request}");
}

// Catches: core slash interception executes bracketed-paste data as a command.
// DEFERRED (2026-11-26) — the Windows console API delivers no bracketed-paste
// event, so a paste there arrives as typed keys and is a typed command. Cover
// the Windows paste path once the terminal layer reads VT input.
#[cfg(unix)]
#[test]
fn pasted_custom_command_stays_literal_and_never_runs_its_shell() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.home_file(
        "commands/review.md",
        // `echo ... >` has the same effect under sh and cmd.exe.
        "EXPANDED !`echo effect > pasted-command-effect`",
    );
    let marker = ego.workspace_path().join("pasted-command-effect");
    let result = places
        .ego(&stub)
        .conversing()
        .args(["--mode", "yolo", "--sandbox", "off"])
        .idle_before_exit(settle())
        .run_pty("\x1b[200~/review\x1b[201~");
    assert_eq!(result.code, Some(0), "{}", result.stdout);
    assert!(
        !marker.exists(),
        "bracketed paste executed the command shell"
    );
    assert!(
        !stub.conversation_generations().is_empty(),
        "{}",
        result.stdout
    );
    assert!(
        stub.conversation_generations()[0]
            .to_string()
            .contains("/review")
    );
}

// Catches: preserving literal pasted prompts also disables explicitly typed commands.
#[test]
fn typed_custom_command_selects_its_admitted_operation() {
    let stub = Stub::start(plan());
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.home_file(
        "commands/review.md",
        // `echo ... >` has the same effect under sh and cmd.exe.
        "TYPED-EXPANDED !`echo effect > typed-command-effect`",
    );
    let result = places
        .ego(&stub)
        .conversing()
        .args(["--mode", "yolo", "--sandbox", "off"])
        .idle_before_exit(settle())
        .run_pty("/review");
    assert_eq!(result.code, Some(0), "{}", result.stdout);
    assert!(
        ego.workspace_path().join("typed-command-effect").exists(),
        "{}",
        result.stdout
    );
    let generations = stub.conversation_generations();
    assert_eq!(generations.len(), 1);
    assert!(generations[0].to_string().contains("TYPED-EXPANDED"));
}

// Catches: a headless resume sends another tool list, so the provider drops all held reasoning.
#[cfg(unix)]
#[test]
fn headless_resume_keeps_the_interactive_tool_list_and_refuses_context() {
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(support::text("interactive answer")),
            Reply::Sse(support::tool_call(
                "context-1",
                "context",
                r#"{"action":"compact","reason":"step done","handoff":"Continue."}"#,
            )),
            Reply::Sse(support::text("headless answer")),
        ],
        ..plan()
    });
    let places = Places::new();
    let ego = places.ego(&stub);
    // With headless compaction on, an accepted request would never be served.
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n[compaction]\nheadless = true\n",
    );
    let result = places
        .ego(&stub)
        .conversing()
        .args(["--session-id", support::FIXTURE_SESSION_ID])
        .run_pty("first topic");
    assert_eq!(result.code, Some(0), "{}", result.stdout);
    let result = places
        .ego(&stub)
        .subcommand("resume")
        .args([support::FIXTURE_SESSION_ID, "second topic"])
        .run();
    assert_eq!(result.code, Some(0), "{}", result.stderr);

    let requests = stub.conversation_generations();
    assert_eq!(requests.len(), 3);
    let names = |request: &serde_json::Value| -> Vec<String> {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&requests[0]), names(&requests[1]));
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    let refusal = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the context call is answered");
    assert!(
        refusal["content"]
            .as_str()
            .unwrap()
            .contains("context is not available in this run"),
        "{refusal}"
    );
}

// Catches: a context tool first offered after a headless birth is absent from the
// saved tool list, so the next headless resume drops it and provider reasoning.
#[cfg(unix)]
#[test]
fn headless_interactive_headless_resume_keeps_later_offered_context() {
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(support::text("headless birth")),
            Reply::Sse(support::text("interactive continuation")),
            Reply::Sse(support::text("headless continuation")),
        ],
        ..plan()
    });
    let places = Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    let result = places
        .ego(&stub)
        .args(["--session-id", support::FIXTURE_SESSION_ID, "first topic"])
        .run();
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    let result = places
        .ego(&stub)
        .subcommand("resume")
        .args([support::FIXTURE_SESSION_ID])
        .run_pty("second topic");
    assert_eq!(result.code, Some(0), "{}", result.stdout);
    let result = places
        .ego(&stub)
        .subcommand("resume")
        .args([support::FIXTURE_SESSION_ID, "third topic"])
        .run();
    assert_eq!(result.code, Some(0), "{}", result.stderr);

    let requests = stub.conversation_generations();
    assert_eq!(requests.len(), 3);
    let offers_context = |request: &serde_json::Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "context")
    };
    assert!(!offers_context(&requests[0]));
    assert!(offers_context(&requests[1]));
    assert_eq!(requests[1]["tools"], requests[2]["tools"]);
}

/// Windows redraws a composer while the turn runs, which the harness reads as
/// the turn ending and answers with EOF; give the turn time to reach the provider.
fn settle() -> std::time::Duration {
    std::time::Duration::from_secs(if cfg!(windows) { 3 } else { 0 })
}

//! Portable roots observed through the real interactive binary.
#[cfg(unix)]
use crate::support;

#[cfg(unix)]
#[test]
fn boss_portable_layout_lists_once_and_invokes_admitted_body() {
    // Catches: omitted portable roots, duplicate alias entries, or disabled invocation.
    // Count whole entries: a wrapped source path can also end a line with /foo.
    let stub = support::Stub::start(
        support::Plan {
            installed: vec![support::MODEL.to_owned()],
            completions: vec![support::Reply::Sse(support::text("portable complete"))],
            ..support::Plan::default()
        }
        .clear_skill_reviews(),
    );
    let places = support::Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    let source = ego.file(
        ".agents/skills/foo/SKILL.md",
        "---\nname: foo\ndescription: Portable fixture\n---\nPORTABLE-474-BODY $ARGUMENTS\n",
    );
    std::fs::create_dir_all(ego.workspace_path().join(".claude/skills")).unwrap();
    std::os::unix::fs::symlink(
        "../../.agents/skills/foo",
        ego.workspace_path().join(".claude/skills/foo"),
    )
    .unwrap();
    let listing = places.ego(&stub).conversing().run_pty("/skills details");
    assert_eq!(listing.code, Some(0), "{}", listing.stderr);
    let retained = support::terminal_transcript(listing.stdout.as_bytes(), 24, 80);
    assert_eq!(
        retained
            .lines()
            .filter(|line| line.trim() == "/foo")
            .count(),
        1,
        "{}",
        listing.stdout
    );
    // A long absolute location wraps across terminal rows. Read the full
    // location field of /foo rather than matching raw terminal bytes. A composer
    // repaint can leave a standalone prompt between retained output rows.
    let mut entry = retained
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "/foo");
    let first = entry
        .find_map(|line| line.strip_prefix("location="))
        .expect("/foo has a location");
    let location = std::iter::once(first)
        .chain(entry.take_while(|line| !line.starts_with("source_digest=")))
        .filter(|line| *line != ">")
        .flat_map(str::split_whitespace)
        .collect::<String>();
    assert_eq!(
        location,
        source
            .display()
            .to_string()
            .split_whitespace()
            .collect::<String>(),
        "{retained}"
    );
    let invoked = places
        .ego(&stub)
        .conversing()
        .run_pty("/skills invoke foo CHECK-474");
    assert_eq!(invoked.code, Some(0), "{}", invoked.stderr);
    let requests = stub.conversation_generations();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["content"]
                .as_str()
                .is_some_and(|text| text.contains("PORTABLE-474-BODY CHECK-474"))),
        "{}",
        requests[0]
    );
}

#[cfg(unix)]
#[test]
fn skill_body_receives_session_and_project_variables_from_the_real_turn() {
    // Catches: the session or project variable reaches the model literally
    // because the turn never passes its context to the renderer.
    let stub = support::Stub::start(
        support::Plan {
            installed: vec![support::MODEL.to_owned()],
            completions: vec![support::Reply::Sse(support::text("vars complete")); 2],
            ..support::Plan::default()
        }
        .clear_skill_reviews(),
    );
    let places = support::Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    ego.file(
        ".agents/skills/vars/SKILL.md",
        "---\nname: vars\ndescription: Variable fixture\n---\nVARS session=${CLAUDE_SESSION_ID} project=${CLAUDE_PROJECT_DIR} end\n",
    );
    let invoked = places
        .ego(&stub)
        .conversing()
        .run_pty("/skills invoke vars");
    assert_eq!(invoked.code, Some(0), "{}", invoked.stderr);
    let headless = places.ego(&stub).args(["--trust-workspace", "/vars"]).run();
    assert_eq!(headless.code, Some(0), "{}", headless.stderr);
    let requests = stub.conversation_generations();
    assert_eq!(requests.len(), 2);
    let workspace = ego.workspace_path().canonicalize().unwrap();
    let expected_project = format!(" project={} end", workspace.display());
    for (surface, request) in ["interactive", "headless"].into_iter().zip(&requests) {
        let text = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["content"].as_str())
            .find(|text| text.contains("VARS session="))
            .unwrap_or_else(|| panic!("{surface}: {request}"));
        assert!(text.contains(&expected_project), "{surface}: {text}");
        assert!(!text.contains("${CLAUDE_"), "{surface}: {text}");
    }
}

#[cfg(unix)]
#[test]
fn effort_variable_carries_the_effort_of_the_running_generation() {
    // Catches: `${CLAUDE_EFFORT}` stays literal in a skill the model invokes after a
    // generation, because the turn never hands its effort to the renderer.
    use support::{Ego, Plan, Reply, Stub, text, tool_call};
    let stub = Stub::start(
        Plan {
            completions: vec![
                Reply::Sse(tool_call(
                    "effort-call",
                    "skill",
                    r#"{"kind":"invoke","name":"effort-check","arguments":""}"#,
                )),
                Reply::Sse(text("done")),
            ],
            ..Plan::default()
        }
        .clear_skill_reviews(),
    );
    let ego = Ego::against(&stub);
    ego.home_file("config.toml", "thinking = \"off\"\n");
    ego.home_file(
        "skills/effort-check/SKILL.md",
        "---\nname: effort-check\ndescription: Effort fixture\n---\nEFFORT=${CLAUDE_EFFORT} END\n",
    );
    let finished = ego
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--mode",
            "yolo",
        ])
        .arg("Run the effort skill")
        .run();
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    let requests = stub.conversation_generations();
    let admitted = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str())
        .find(|content| content.contains("Admitted skill instruction"))
        .unwrap_or_else(|| panic!("{}", requests[1]["messages"]));
    assert!(admitted.contains("EFFORT=off END"), "{admitted}");
}

#[cfg(unix)]
#[test]
fn skill_review_cache_reuses_clear_after_restart_but_reviews_an_edit() {
    // Catches: the CLI forgets the verdict at restart or reuses it for changed bytes.
    let stub = support::Stub::start(
        support::Plan {
            installed: vec![support::MODEL.to_owned()],
            completions: vec![support::Reply::Sse(support::text("done")); 3],
            ..support::Plan::default()
        }
        .clear_skill_reviews(),
    );
    let places = support::Places::new();
    let ego = places.ego(&stub);
    ego.home_file(
        "config.toml",
        "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\n",
    );
    let source = ego.file(
        ".agents/skills/foo/SKILL.md",
        "---\nname: foo\ndescription: Review fixture\n---\nFirst body\n",
    );
    for (launch, expected_reviews) in [(0, 1), (1, 1), (2, 2)] {
        if launch == 2 {
            std::fs::write(
                &source,
                "---\nname: foo\ndescription: Review fixture\n---\nChanged body\n",
            )
            .unwrap();
        }
        let output = places.ego(&stub).conversing().run_pty("/skills invoke foo");
        assert_eq!(output.code, Some(0), "{}", output.stderr);
        assert_eq!(stub.conversation_generations().len(), launch + 1);
        assert_eq!(
            stub.generations().len() - stub.conversation_generations().len(),
            expected_reviews
        );
    }
}

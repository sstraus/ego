use super::*;

// Catches a process signal being swallowed while automatic recovery awaits PreCompact.
#[cfg(unix)]
#[test]
fn headless_compaction_sigterm_cancels_the_held_pre_hook() {
    use std::time::{Duration, Instant};

    let stub = Stub::start(Plan {
        completions: vec![measured_read(280_000)],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let ego = Ego::against(&stub);
    ego.file("notes.md", "the contents");
    let marker = ego.workspace_path().join("pre-compact-entered");
    ego.home_file(
        "config.toml",
        &format!(
            "[[hooks]]\nevent = 'PreCompact'\n[hooks.handler]\ntype = 'command'\nshell = 'bash'\ncommand = \": > '{}'; exec sleep 15\"\ntimeout = 20\n[compaction]\nheadless = true\n",
            marker.display()
        ),
    );
    let mut running = ego
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--allow",
            "exec(bash *)",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "--retry",
            "0",
            "Read notes.md",
        ])
        .spawn();
    let entered = Instant::now() + Duration::from_secs(8);
    while !marker.exists() && running.is_running() && Instant::now() < entered {
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = marker.exists();
    if started {
        let pid = nix::unistd::Pid::from_raw(i32::try_from(running.child.id()).unwrap());
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    }
    let cancelled = Instant::now() + Duration::from_secs(3);
    while running.is_running() && Instant::now() < cancelled {
        std::thread::sleep(Duration::from_millis(10));
    }
    let settled = !running.is_running();
    if !settled {
        running.child.kill().unwrap();
    }
    let finished = running.finish();
    assert!(started, "PreCompact never entered: {}", finished.stderr);
    assert!(settled, "SIGTERM did not interrupt PreCompact");
    assert_eq!(finished.code, Some(143), "{}", finished.stderr);
    assert_eq!(stub.generations().len(), 1, "no checkpoint request");
}

// Catches a provider deadline being reported as the original overflow.
#[test]
fn headless_compaction_deadline_cancels_held_checkpoint_generation() {
    let gate = support::ReleaseGate::new();
    let stub = Stub::start(Plan {
        completions: vec![
            measured_read(280_000),
            Reply::GatedPaced {
                head: String::new(),
                tail: text(CHECKPOINT),
                gate: gate.clone(),
            },
        ],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let ego = Ego::against(&stub);
    ego.file("notes.md", "the contents");
    ego.home_file("config.toml", "[compaction]\nheadless = true\n");
    let finished = ego
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--retry",
            "0",
            "--timeout",
            "6s",
            "Read notes.md",
        ])
        .run();
    gate.release();
    assert_eq!(
        stub.generations().len(),
        2,
        "deadline reached checkpoint generation"
    );
    assert_eq!(finished.code, Some(124), "{}", finished.stderr);
}

// Catches a manual command bypassing the source's blocking PreCompact policy.
#[cfg(unix)]
#[test]
fn cold_compaction_cli_vetoes_then_replays_the_receipt() {
    let places = support::Places::new();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(text("source answer")),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("first adoption")),
            Reply::Sse(text("second adoption")),
        ],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let seed = places
        .ego(&stub)
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "Seed the session",
        ])
        .run();
    assert_eq!(seed.code, Some(0), "{}", seed.stderr);
    let compact = |request| {
        places
            .ego(&stub)
            .subcommand("compact")
            .args([
                support::FIXTURE_SESSION_ID,
                "--request-id",
                request,
                "--output",
                "json",
            ])
            .run()
    };
    let post = places.workspace_path().join("post-compact");
    let configure = |veto: bool| {
        let status = if veto { 2 } else { 0 };
        places.ego(&stub).home_file(
            "config.toml",
            &format!(
                "[permissions]\nallow = ['exec(bash *)']\n[[hooks]]\nevent = 'PreCompact'\n[hooks.handler]\ntype = 'command'\nshell = 'bash'\ncommand = 'echo checkpoint-policy >&2; exit {status}'\n[[hooks]]\nevent = 'PostCompact'\n[hooks.handler]\ntype = 'command'\nshell = 'bash'\ncommand = \"echo adopted >> '{}'\"\n",
                post.display()
            ),
        );
    };
    configure(true);
    let blocked = compact("0193a7d0-0000-7000-8000-000000001269");
    assert_ne!(blocked.code, Some(0), "{}", blocked.stdout);
    assert!(blocked.stderr.contains("PreCompact"), "{}", blocked.stderr);
    assert_eq!(stub.generations().len(), 1, "veto prevents summarization");
    configure(false);
    let request = "0193a7d0-0000-7000-8000-000000001270";
    let published = compact(request);
    assert_eq!(published.code, Some(0), "{}", published.stderr);
    configure(true);
    let replayed = compact(request);
    assert_eq!(replayed.code, Some(0), "{}", replayed.stderr);
    assert_eq!(
        stub.generations().len(),
        2,
        "replay uses the existing receipt"
    );
    assert!(
        !post.exists(),
        "publication and receipt replay do not adopt the target"
    );
    let receipt: Value = serde_json::from_str(&published.stdout).unwrap();
    let replay: Value = serde_json::from_str(&replayed.stdout).unwrap();
    assert_eq!(receipt["target_session_id"], replay["target_session_id"]);
    let target = receipt["target_session_id"].as_str().unwrap();
    for _ in 0..2 {
        let adopted = places
            .ego(&stub)
            .subcommand("resume")
            .args([
                target,
                "--model",
                "ollama/qwen3",
                "--sandbox",
                "off",
                "Use the checkpoint",
            ])
            .run();
        assert_eq!(adopted.code, Some(0), "{}", adopted.stderr);
    }
    assert_eq!(std::fs::read_to_string(post).unwrap(), "adopted\n");
}

// A writer settles the selection immediately before cold acquisition. The
// request must summarize the same source revision under the settled sandbox.
#[cfg(unix)]
#[test]
fn cold_compaction_uses_the_previous_writers_settled_selection() {
    use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
    use ego_core::event::id::{EventId, Producer, SessionId, TurnId};
    use ego_core::event::time::Timestamp;
    use ego_core::evidence::{EvidenceLogSource, EvidenceRecord};
    use ego_core::permit::Confinement;
    use ego_core::run::RunSelections;
    use ego_core::store::session_store::SessionStore;
    use ego_tools::clock::SystemClock;
    use ego_tools::store::{JsonlStore, OsIo};

    let places = support::Places::new();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(text("source answer")),
            Reply::Sse(text(CHECKPOINT)),
        ],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let seeded = places
        .ego(&stub)
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "Seed the session",
        ])
        .run();
    assert_eq!(seeded.code, Some(0), "{}", seeded.stderr);

    let source: SessionId = support::FIXTURE_SESSION_ID.parse().unwrap();
    let store = JsonlStore::new(
        places.home_path().join("sessions"),
        places.workspace_path().canonicalize().unwrap(),
        Box::new(OsIo),
    );
    let opened = ego_cli::session::open(&store, &source, &SystemClock).unwrap();
    let mut revision = opened.state.last_seq;
    let settled = revision.next();
    opened
        .writer
        .append(
            &source,
            &DomainEvent {
                env: Envelope {
                    seq: settled,
                    id: EventId::new(),
                    turn: TurnId::new(),
                    item: None,
                    parent: None,
                    ts: Timestamp::from_millis(1),
                    producer: Producer::Main,
                },
                kind: EventKind::SessionSelectionsSelected {
                    selections: RunSelections::empty().with_sandbox(Confinement::Ro),
                },
            },
        )
        .unwrap();
    drop(opened);

    let compacted = places
        .ego(&stub)
        .subcommand("compact")
        .args([support::FIXTURE_SESSION_ID, "--output", "json"])
        .run();
    assert_eq!(compacted.code, Some(0), "{}", compacted.stderr);
    let receipt: Value = serde_json::from_str(&compacted.stdout).unwrap();
    assert!(receipt["source_seq"].as_u64().unwrap() >= settled.get());
    let confinement = store
        .evidence_records(&source)
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|record| match record {
            EvidenceRecord::RunContext(context) => Some(context.execution().confinement()),
            _ => None,
        });
    assert_eq!(confinement, Some(Confinement::Ro));
}

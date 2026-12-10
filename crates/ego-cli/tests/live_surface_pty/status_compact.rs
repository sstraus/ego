use super::*;

// Catches: the live composer wraps the compact status or drops its core at 120 columns.
#[test]
fn compact_status_in_real_pty_at_120_columns() {
    compact_status_contract(120);
}

// Catches: width pressure hides reasoning, mode, or context before optional fields.
#[test]
fn compact_status_in_real_pty_at_60_columns() {
    compact_status_contract(60);
}

fn compact_status_contract(cols: u16) {
    use ego_core::event::domain::{DomainEvent, Envelope, EventKind, OccupancyProvenance};
    use ego_core::event::id::{EventId, Producer, Seq, SessionId, TurnId};
    use ego_core::event::time::Timestamp;
    use ego_core::session_lifecycle::SessionLifecycleStore;
    use ego_core::store::session_store::SessionStore;
    use ego_tools::store::{JsonlStore, OsIo};

    const ROWS: u16 = 24;
    let stub = Stub::start(Plan {
        context_length: Some(272_000),
        ..Plan::default()
    });
    let ego = Ego::against(&stub).conversing();
    ego.file("AGENTS.md", "# compact status fixture\n");
    let git = std::process::Command::new("git")
        .current_dir(ego.workspace_path())
        .args(["init", "-b", "feat/compact"])
        .output()
        .unwrap();
    assert!(git.status.success(), "git fixture: {:?}", git.stderr);
    let root = std::fs::canonicalize(ego.workspace_path()).unwrap();
    let store = JsonlStore::new(
        ego.home_path().join("sessions"),
        root.clone(),
        Box::new(OsIo),
    );
    let id: SessionId = support::FIXTURE_SESSION_ID.parse().unwrap();
    store
        .publish_empty_session(id, &root, Timestamp::from_millis(1))
        .unwrap();
    let mut seq = Seq::ZERO;
    seq.next();
    store
        .append(
            &id,
            &DomainEvent {
                env: Envelope {
                    seq,
                    id: EventId::new(),
                    turn: TurnId::new(),
                    item: None,
                    parent: None,
                    ts: Timestamp::from_millis(2),
                    producer: Producer::Main,
                },
                kind: EventKind::ContextWindowUpdated {
                    used_tokens: 58_000,
                    provenance: OccupancyProvenance::GenerationBoundary,
                    window: Some(272_000),
                },
            },
        )
        .unwrap();
    seq.next();
    use ego_core::cost::{
        CostAttribution, CostDelta, CurrencyCode, MeteringRevision, Money, PricingRevision,
        SubscriptionEquivalent,
    };
    let attempt =
        ego_core::generator::attempt::AttemptRef::first(ego_core::event::id::GenerationId::new());
    let turn = TurnId::new();
    store
        .append(
            &id,
            &DomainEvent {
                env: Envelope {
                    seq,
                    id: EventId::new(),
                    turn,
                    item: None,
                    parent: None,
                    ts: Timestamp::from_millis(3),
                    producer: Producer::Main,
                },
                kind: EventKind::GenerationStarted {
                    profile: None,
                    attempt,
                    role: ego_core::event::domain::GenerationRole::Main,
                    cache: None,
                    snapshot: None,
                },
            },
        )
        .unwrap();
    seq.next();
    store
        .append(
            &id,
            &DomainEvent {
                env: Envelope {
                    seq,
                    id: EventId::new(),
                    turn,
                    item: None,
                    parent: None,
                    ts: Timestamp::from_millis(3),
                    producer: Producer::Main,
                },
                kind: EventKind::UsageUpdated {
                    usage: ego_core::state::Usage::IDENTITY,
                    cost_delta: CostDelta::Known {
                        amount: Money::new("0".parse().unwrap(), CurrencyCode::new("USD").unwrap()),
                        attribution: CostAttribution::MeteringPolicy {
                            revision: MeteringRevision("fixture-subscription".into()),
                            equivalent: Some(Box::new(SubscriptionEquivalent::V1 {
                                model: "ollama/qwen3".into(),
                                source: PricingRevision("fixture-prices".into()),
                                service_tier: "standard".into(),
                                amount: Money::new(
                                    "0.661".parse().unwrap(),
                                    CurrencyCode::new("USD").unwrap(),
                                ),
                            })),
                        },
                        fx: None,
                    },
                    attempt,
                },
            },
        )
        .unwrap();
    let ego = ego
        .subcommand("resume")
        .arg(support::FIXTURE_SESSION_ID)
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--mode",
            "yolo",
        ])
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor");
    let (session, mut input, reader) = PtySession::start(&ego, ROWS, cols, Some((ROWS, cols)));
    let mut output = Vec::new();
    until(&reader, &mut output, b"Trust project files");
    let start = output.len();
    input.write_all(b"yes\r").unwrap();
    input.flush().unwrap();
    until_prompt_from(&reader, &mut output, start);
    if cols == 120 {
        until_normalized(&reader, &mut output, start, "⎇ feat/compact●");
    }
    until_screen_has(&reader, &mut output, (ROWS, cols), "qwen3 · ");
    let mut parser = vt100::Parser::new(ROWS, cols, 0);
    parser.process(&output);
    let screen = parser.screen();
    let rows = screen.rows(0, cols).collect::<Vec<_>>();
    let status = rows
        .iter()
        .find(|row| row.contains("qwen3 · "))
        .unwrap_or_else(|| panic!("no status: {rows:?}"));
    assert!(
        status.contains("qwen3 · off · yolo ▰▰▱▱▱▱▱▱▱▱ 58k/272k"),
        "{rows:?}"
    );
    assert_eq!(
        rows.iter().filter(|row| row.contains("58k/272k")).count(),
        1,
        "{rows:?}"
    );
    assert!(status.contains("≈$0.66"), "{rows:?}");
    assert_eq!(status.contains("⎇ feat/compact●"), cols == 120, "{rows:?}");
    assert!(rows.iter().any(|row| row.starts_with('>')), "{rows:?}");
    let start = output.len();
    input.write_all(b"/statusline\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "subscription-equivalent");
    input.write_all(b"\x1b").unwrap();
    input.flush().unwrap();
    settle_for_absence(&reader, &mut output);
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
}

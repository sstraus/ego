//! contract for story 047-c3e7's target-session durability boundary.

use crate::store_io::{Fault, FaultIo, Operation};
use ego_core::cost::{CostDelta, UnknownCost};
use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
use ego_core::event::id::{EventId, Producer, Seq, SessionId, TurnId};
use ego_core::event::time::Timestamp;
use ego_core::session::{TargetPublication, TargetSeed, TargetStore};
use ego_core::state::Usage;
use ego_core::store::session_store::{SessionEntry, SessionStore};
use ego_tools::store::{JsonlStore, OsIo};
use futures::StreamExt;
use futures::executor::block_on;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::tempdir;

const ALWAYS_ALIVE: &dyn Fn(u32) -> bool = &|_| true;

fn lease_inputs() -> ego_tools::store::LeaseInputs<'static> {
    ego_tools::store::LeaseInputs {
        pid: 47047,
        now: Timestamp::from_millis(9_000),
        stale_after: Duration::from_secs(30),
        is_alive: ALWAYS_ALIVE,
    }
}

fn read_all(store: &JsonlStore, id: &SessionId) -> Vec<DomainEvent> {
    block_on(
        store
            .read(id)
            .expect("target log exists")
            .collect::<Vec<_>>(),
    )
    .into_iter()
    .map(
        |result| match result.expect("target log is durable and decodable") {
            SessionEntry::Event(event) => event,
            SessionEntry::RunTransaction(_) => {
                panic!("compaction target contained a run transaction")
            }
            SessionEntry::Evidence(_)
            | SessionEntry::NoticeDelivered(_)
            | SessionEntry::ModelSelected(_) => {
                panic!("compaction target contained evidence")
            }
        },
    )
    .collect()
}

fn seq(value: u64) -> Seq {
    let mut result = Seq::default();
    for _ in 0..value {
        result.next();
    }
    result
}

fn event(kind: EventKind) -> DomainEvent {
    DomainEvent {
        env: Envelope {
            seq: Seq::default(),
            id: EventId::new(),
            turn: TurnId::new(),
            item: None,
            parent: None,
            ts: Timestamp::from_millis(1_000),
            producer: Producer::Main,
        },
        kind,
    }
}

fn seed(source: SessionId, at_seq: Seq) -> TargetSeed {
    TargetSeed::fork(source, at_seq, Timestamp::from_millis(1_000))
}

fn assert_lineage_fields(lineage: &impl serde::Serialize, source: SessionId, at_seq: Seq) {
    let value = serde_json::to_value(lineage).expect("typed lineage serialises");
    assert_eq!(value["kind"], "fork");
    assert_eq!(value["source"], serde_json::to_value(source).unwrap());
    assert_eq!(value["at_seq"], serde_json::to_value(at_seq).unwrap());
}

#[test]
fn target_seed_is_durable_before_publication_and_carries_one_lineage_event() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
    let target = SessionId::new();
    let source = SessionId::new();
    let open = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");
    let publication = open.writer.publish_target(&seed(source, seq(7)));
    assert_eq!(
        publication,
        TargetPublication::PublishedDurably { diagnostic: None }
    );

    let events = read_all(&store, &target);
    assert_eq!(
        events.len(),
        1,
        "the seed is the target's first semantic event"
    );
    assert_eq!(events[0].env.seq, seq(1));
    assert!(events[0].env.item.is_none());
    assert_eq!(events[0].env.parent, None);
    assert_eq!(events[0].env.producer, Producer::Main);
    assert!(matches!(
        &events[0].kind,
        EventKind::Forked { source: actual, at_seq , .. }
            if *actual == source && *at_seq == seq(7)
    ));
    drop(open);
}

// Catches: the publisher rejects the GoalTransitioned suffix produced for a waiting goal.
#[test]
fn canonical_waiting_goal_seed_publishes_and_reopens_with_its_wait() {
    use ego_core::event::id::GoalId;
    use ego_core::goal::{GoalOwner, GoalTransition};
    use ego_core::session::PreparedFork;
    use ego_core::state::SessionState;

    for title in [None, Some("Waiting goal")] {
        let root = tempdir().unwrap();
        let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
        let id = GoalId::new();
        let source = SessionState::replay([
            event(EventKind::SessionTitleChanged {
                title: title.map(str::to_owned),
            }),
            event(EventKind::GoalSet {
                id,
                objective: "Collect the completed build".into(),
                owner: GoalOwner::Automated,
                ceilings: Default::default(),
                derived_from: None,
            }),
            event(EventKind::GoalTransitioned {
                id,
                transition: GoalTransition::Waiting {
                    reason: "Build completion".into(),
                },
            }),
        ]);
        let fork = PreparedFork::new(SessionId::new(), &source, Timestamp::EPOCH).unwrap();
        let target = SessionId::new();
        let open = store.open_writer(&target, lease_inputs()).unwrap();
        assert_eq!(
            open.writer.publish_target(fork.seed()),
            TargetPublication::PublishedDurably { diagnostic: None },
        );
        drop(open);
        let reopened = store.resume(&target).unwrap().0;
        let goal = reopened.goal.unwrap();
        assert_eq!(goal.waiting_on.as_deref(), Some("Build completion"));
        assert_eq!(goal.derived_from, Some(id));
        assert_eq!(reopened.title.as_deref(), title);
    }
}

// Catches: the store refuses a fork or provider switch because its seed holds PinsChanged.
#[test]
fn pinned_fork_seeds_publish_and_reopen_with_their_pins() {
    use ego_core::plan::{PlanStep, PlanUpdate, StepStatus};
    use ego_core::session::PreparedFork;

    let pins = |next_id: u64| -> ego_core::compact::ConstraintLedger {
        serde_json::from_value(serde_json::json!({
            "next_id": next_id,
            "entries": {"1": "Never edit generated files"},
        }))
        .unwrap()
    };
    let source = |constraints| {
        ego_core::state::SessionState::replay([
            event(EventKind::SessionTitleChanged {
                title: Some("Pinned".into()),
            }),
            event(EventKind::PlanUpdated {
                update: PlanUpdate::Replace {
                    steps: vec![PlanStep {
                        id: "check".into(),
                        text: "Check result".into(),
                        status: StepStatus::Pending,
                        reason: None,
                    }],
                },
            }),
            event(EventKind::WorklistContinuation {
                completed: Vec::new(),
                text: "Continue".into(),
            }),
            event(EventKind::PinsChanged { constraints }),
        ])
    };
    let publish = |fork: &PreparedFork| {
        let root = tempdir().unwrap();
        let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
        let target = SessionId::new();
        let open = store.open_writer(&target, lease_inputs()).unwrap();
        let publication = open.writer.publish_target(fork.seed());
        drop(open);
        let listing = publication
            .switch_target()
            .then(|| store.resume(&target).unwrap().0.constraints.listing());
        (publication, listing)
    };
    let at = Timestamp::EPOCH;
    let pinned = source(pins(1));
    let selections = ego_core::run::RunSelections::empty().with_model_and_thinking(
        ego_core::config::ModelRef("openai/gpt-6.2-sol".into()),
        ego_core::generator::types::ThinkingLevel::Low,
    );
    for fork in [
        PreparedFork::new(SessionId::new(), &pinned, at).unwrap(),
        PreparedFork::neutral(SessionId::new(), &pinned, at, selections).unwrap(),
    ] {
        assert_eq!(
            publish(&fork),
            (
                TargetPublication::PublishedDurably { diagnostic: None },
                Some("1: Never edit generated files".to_owned()),
            )
        );
    }

    // A ledger whose entry id was never allocated is not one a producer writes.
    let mut malformed = source(pins(1));
    malformed.constraints = pins(0);
    let fork = PreparedFork::new(SessionId::new(), &malformed, at).unwrap();
    assert_eq!(
        publish(&fork),
        (
            TargetPublication::NotPublished {
                diagnostic: "a target requires one canonical typed sequence-1 seed event".into(),
            },
            None,
        )
    );
}

// Catches: the durable publisher rejects the canonical account suffix, or copies source policy.
#[test]
fn named_connections_target_seeds_publish_account_before_reopen_with_other_metadata() {
    for (compaction, connection, title) in [
        (false, Some("account_b"), None),
        (false, Some("account_b"), Some("Fork title")),
        (false, None, Some("Legacy fork")),
        (true, Some("account_b"), None),
        (true, None, None),
    ] {
        let root = tempdir().expect("temporary session root");
        let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
        let target = SessionId::new();
        let source = ego_core::state::SessionState::replay([
            event(EventKind::SessionSelectionsSelected {
                selections: ego_core::run::RunSelections::new(
                    None,
                    None,
                    Some(ego_core::config::Mode::Yolo),
                    None,
                    Some("source-profile".into()),
                )
                .with_connection(connection.map(str::to_owned)),
            }),
            event(EventKind::SessionTitleChanged {
                title: title.map(str::to_owned),
            }),
        ]);
        let fork =
            ego_core::session::PreparedFork::new(SessionId::new(), &source, Timestamp::EPOCH)
                .expect("prepare fork");
        let open = store
            .open_writer(&target, lease_inputs())
            .expect("target lease");
        let seed = if compaction {
            TargetSeed::compaction(
                SessionId::new(),
                Seq::ZERO,
                4,
                "Checkpoint".into(),
                Timestamp::EPOCH,
            )
        } else {
            fork.seed().clone()
        };
        assert_eq!(
            open.writer.publish_target(&seed),
            TargetPublication::PublishedDurably { diagnostic: None }
        );
        if compaction {
            // Both target producers use TargetSeed::with_connection for this canonical suffix.
            // Record it from the real producer rather than hand-writing an account event.
            for event in fork.seed().events().skip(1) {
                open.writer.append(&target, event).unwrap();
            }
        }
        drop(open);
        let reopened = store.resume(&target).expect("durable target resumes").0;
        assert_eq!(
            store.selected_connection(&target).unwrap().as_deref(),
            connection
        );
        assert_eq!(
            reopened.session_selections,
            connection
                .map(|id| ego_core::run::RunSelections::empty().with_connection(Some(id.into())))
        );
        assert_eq!(reopened.title.as_deref(), title);
        let id = serde_json::to_value(target).unwrap();
        let path = root.path().join(id.as_str().unwrap()).join("manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            manifest["connection"].as_str(),
            connection,
            "target manifest must publish the actual seed account, never source policy or a default"
        );
    }
}

#[test]
fn reopening_after_target_seed_recovers_lineage_without_source_history_or_totals() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
    let target = SessionId::new();
    let source = SessionId::new();
    let open = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");
    assert_eq!(
        open.writer.publish_target(&seed(source, seq(41))),
        TargetPublication::PublishedDurably { diagnostic: None }
    );
    drop(open);

    let resumed = store.resume(&target).expect("target resumes");
    assert!(
        resumed.0.items.is_empty(),
        "a fork seed carries no target item"
    );
    assert_eq!(
        resumed.0.usage.total_tokens(),
        0,
        "target starts fresh totals"
    );
    assert!(
        resumed.0.compactions.is_empty(),
        "in-place compaction is absent"
    );
    assert_eq!(resumed.0.forks.len(), 1, "a fork seed records one fork");
    assert_lineage_fields(
        resumed
            .0
            .lineage
            .as_ref()
            .expect("resume exposes typed lineage"),
        source,
        seq(41),
    );

    let listed = store.list().expect("target is listable");
    let target_meta = listed
        .iter()
        .find(|meta| meta.id == target)
        .expect("target appears in catalogue");
    assert_lineage_fields(
        target_meta
            .lineage
            .as_ref()
            .expect("catalogue exposes typed lineage"),
        source,
        seq(41),
    );
}

#[test]
fn existing_target_is_refused_without_publication() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
    let target = SessionId::new();
    let first = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");
    assert!(
        first
            .writer
            .publish_target(&seed(SessionId::new(), seq(3)))
            .switch_target()
    );
    drop(first);
    let existing = store
        .open_writer(&target, lease_inputs())
        .expect("existing target writer lease");
    let publication = existing
        .writer
        .publish_target(&seed(SessionId::new(), seq(4)));
    assert!(matches!(
        publication,
        TargetPublication::NotPublished { .. }
    ));
    assert!(!publication.switch_target());
    assert!(publication.retry_safe());
}

#[test]
fn publication_outcomes_are_exhaustive_and_retry_policy_is_explicit() {
    let outcomes = [
        TargetPublication::NotPublished {
            diagnostic: "target append refused".to_string(),
        },
        TargetPublication::PublishedDurably { diagnostic: None },
        TargetPublication::PublishedDurabilityUncertain {
            diagnostic: "parent directory barrier failed".to_string(),
        },
    ];
    for outcome in &outcomes {
        match outcome {
            TargetPublication::NotPublished { diagnostic } => {
                assert!(!diagnostic.is_empty());
                assert!(!outcome.switch_target());
                assert!(outcome.retry_safe());
            }
            TargetPublication::PublishedDurably { diagnostic } => {
                assert!(diagnostic.is_none());
                assert!(outcome.switch_target());
                assert!(!outcome.retry_safe());
            }
            TargetPublication::PublishedDurabilityUncertain { diagnostic } => {
                assert!(!diagnostic.is_empty());
                assert!(outcome.switch_target());
                assert!(!outcome.retry_safe());
            }
        }
    }
}

#[test]
fn prepublication_target_failure_is_not_published_and_is_retry_safe() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(
        root.path(),
        "/ws",
        Box::new(FaultIo::new(|operation, _| match operation {
            Operation::Publish => Fault::Fail("injected target publication failure"),
            _ => Fault::Pass,
        })),
    );
    let target = SessionId::new();
    let open = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");

    let publication = open.writer.publish_target(&seed(SessionId::new(), seq(5)));
    assert!(matches!(
        publication,
        TargetPublication::NotPublished { .. }
    ));
    assert!(!publication.switch_target());
    assert!(publication.retry_safe());
}

#[test]
fn post_rename_durability_uncertainty_publishes_target_and_forbids_retry() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(
        root.path(),
        "/ws",
        Box::new(FaultIo::new(|operation, _| match operation {
            Operation::Publish => Fault::PublishUncertain("parent directory barrier failed"),
            _ => Fault::Pass,
        })),
    );
    let target = SessionId::new();
    let open = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");
    let publication = open.writer.publish_target(&seed(SessionId::new(), seq(8)));
    assert!(matches!(
        publication,
        TargetPublication::PublishedDurabilityUncertain { ref diagnostic }
            if diagnostic.contains("parent directory barrier failed")
    ));
    assert!(publication.switch_target());
    assert!(!publication.retry_safe());
    drop(open);
    assert_eq!(
        read_all(&store, &target).len(),
        1,
        "visible target is authoritative"
    );
}

#[test]
fn authoritative_log_survives_manifest_cache_failure_with_diagnostic() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(
        root.path(),
        "/ws",
        Box::new(FaultIo::new(|operation, path| match operation {
            Operation::Replace | Operation::Publish
                if path.file_name().is_some_and(|name| name == "manifest.json") =>
            {
                Fault::Fail("injected manifest cache failure")
            }
            _ => Fault::Pass,
        })),
    );
    let target = SessionId::new();
    let open = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");
    let publication = open.writer.publish_target(&seed(SessionId::new(), seq(9)));
    assert!(matches!(
        publication,
        TargetPublication::PublishedDurably {
            diagnostic: Some(ref diagnostic)
        } if diagnostic.contains("manifest")
    ));
    assert!(publication.switch_target());
    assert!(!publication.retry_safe());
    drop(open);
    assert_eq!(
        read_all(&store, &target).len(),
        1,
        "log publication is authoritative"
    );
}

#[test]
fn crash_before_the_seed_line_is_recovered_as_an_unusable_target() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
    let target = SessionId::new();
    let open = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");
    assert_eq!(
        open.writer.publish_target(&seed(SessionId::new(), seq(2))),
        TargetPublication::PublishedDurably { diagnostic: None }
    );
    drop(open);
    let id = serde_json::to_value(target)
        .expect("target id serialises")
        .as_str()
        .expect("target id is a string")
        .to_string();
    let log = root.path().join(PathBuf::from(id)).join("events.jsonl");
    let bytes = std::fs::read(&log).expect("seed log exists");
    std::fs::write(&log, &bytes[..bytes.len() - 1]).expect("tear the final newline");
    let repair = store.recover(&target).expect("crash recovery runs");
    assert!(!repair.is_clean());
    let resumed = store
        .resume(&target)
        .expect("recovery leaves a readable target");
    assert!(resumed.0.items.is_empty(), "no seed means no usable target");
}

#[test]
fn source_totals_are_not_silently_carried_into_the_fresh_target() {
    let root = tempdir().expect("temporary session root");
    let store = JsonlStore::new(root.path(), "/ws", Box::new(OsIo));
    let source = SessionId::new();
    let target = SessionId::new();
    let source_usage = Usage {
        uncached_input_tokens: 31,
        output_tokens: 9,
        ..Usage::IDENTITY
    };
    let attempt =
        ego_core::generator::attempt::AttemptRef::first(ego_core::event::id::GenerationId::new());
    let mut started = event(EventKind::GenerationStarted {
        profile: None,
        attempt,
        role: ego_core::event::domain::GenerationRole::Main,
        cache: None,
        snapshot: None,
    });
    started.env.seq = seq(1);
    store
        .append(&source, &started)
        .expect("source attempt is durable");
    let mut booked = event(EventKind::UsageUpdated {
        usage: source_usage,
        cost_delta: CostDelta::Unknown(UnknownCost::ProviderReportedNoUsage),
        attempt,
    });
    booked.env.seq = seq(2);
    booked.env.turn = started.env.turn;
    store
        .append(&source, &booked)
        .expect("source usage is durable");
    let open = store
        .open_writer(&target, lease_inputs())
        .expect("target writer lease");
    assert_eq!(
        open.writer.publish_target(&seed(source, seq(2))),
        TargetPublication::PublishedDurably { diagnostic: None }
    );
    drop(open);

    let source_state = store.resume(&source).expect("source resumes").0;
    let target_state = store.resume(&target).expect("target resumes").0;
    assert_eq!(source_state.usage, source_usage);
    assert_eq!(target_state.usage, Usage::IDENTITY);
    assert!(target_state.charges.is_empty());
}

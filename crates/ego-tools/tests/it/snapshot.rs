//! Snapshots: bounded replay, and the cases where a snapshot must be
//! thrown away rather than trusted.
//!
//! See `plans/m0a-contracts.md` Step 7 and `ARCHITECTURE.md` .
//!
//! The load-bearing assertion in this file is *state equality*:
//! `resume(snapshot + suffix)` must equal `resume(full log)`. It is worth
//! being precise about why that is a strong test rather than a tautology.
//! `SessionState` derives `PartialEq` over every field it has — turns,
//! items, the `known_events` set, `unresolved_parents`, usage totals,
//! permissions, hooks, subagents, errors, compactions, forks — so a
//! snapshot path that dropped, duplicated or reordered a single event
//! changes at least one of them. Nothing here compares a summary or a
//! digest that could agree by luck.

use ego_core::cost::{
    Amount, CostAttribution, CostDelta, CumulativeCost, CurrencyCode, Money, PricingRevision,
};
use ego_core::event::domain::{
    DomainEvent, Envelope, EventKind, ExitReason, OccupancyProvenance, SubagentTerminal,
};
use ego_core::event::hook::{
    HookActivation, HookCatalogueEntryEvidence, HookCatalogueEvidence, HookDescriptorEvidence,
    HookSourceAuthority, HookSourceLocation,
};
use ego_core::event::id::{
    EventId, ItemId, Producer, Seq, SessionId, SubagentInvocationId, TurnId,
};
use ego_core::event::time::Timestamp;
use ego_core::evidence::{
    ConfigProvenance, EvidenceAdmissionService, EvidenceWrite, RunContextEvidence, RunInvocationId,
};
use ego_core::generator::types::ErrorKind;
use ego_core::permit::{Authority, CanonPath, Escalation, OpName, ToolResult};
use ego_core::run::{RunId, RunSelections};
use ego_core::state::{SessionState, Usage};
use ego_core::store::blob::{BlobId, BlobRef};
use ego_core::store::session_store::{NoticeDelivery, SessionStore};
use ego_tools::store::{JsonlStore, OsIo, SNAPSHOT_VERSION, SnapshotRejection, StoreIo};
use tempfile::{TempDir, tempdir};

/// Exercise the production checkpoint cadence at a chosen semantic cut, then append its tail.
pub(super) fn append_checkpointed(
    store: &JsonlStore,
    id: &SessionId,
    events: Vec<DomainEvent>,
    prefix: usize,
) -> Vec<DomainEvent> {
    assert!((1..=events.len()).contains(&prefix));
    let mut seq = Seq::ZERO;
    let template = &events[0];
    let mut padded = Vec::new();
    for _ in prefix..500 {
        padded.push(DomainEvent {
            env: Envelope {
                seq: seq.next(),
                id: EventId::new(),
                turn: template.env.turn,
                item: None,
                parent: None,
                ts: template.env.ts,
                producer: Producer::Main,
            },
            kind: EventKind::SessionTitleChanged {
                title: Some("checkpoint padding".into()),
            },
        });
    }
    for mut event in events {
        event.env.seq = seq.next();
        padded.push(event);
    }
    let opened = store.open_writer(id, snapshot::lease()).unwrap();
    for event in &padded {
        opened.writer.append(id, event).unwrap();
    }
    padded
}

// Wrapped in a module named `snapshot` so `cargo test -p ego-tools
// snapshot` (the story's VERIFY command) matches these tests by substring:
// cargo's filter matches the full test path, not the source file name.
// The module keeps the test names `snapshot::<test>` that `--test snapshot` selected
// before the binaries were consolidated.
#[allow(clippy::module_inception)]
mod snapshot {
    use super::*;

    #[derive(serde::Deserialize)]
    struct SnapshotFields {
        v: u32,
        session: SessionId,
        source_seq: Seq,
        state: SessionState,
    }

    fn blob_ref(bytes: u64) -> BlobRef {
        BlobRef::new(
            BlobId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .unwrap(),
            bytes,
        )
    }

    struct Fixture {
        _dir: TempDir,
        store: JsonlStore,
        id: SessionId,
        events: Vec<DomainEvent>,
    }

    impl Fixture {
        fn snapshot_path(&self) -> std::path::PathBuf {
            self._dir
                .path()
                .join(session_dir_name(&self.id))
                .join("snapshot.json")
        }

        /// The reduction of the whole log, computed independently of the
        /// store's own resume path — this is the oracle every bounded
        /// resume is compared against.
        fn full_replay(&self) -> SessionState {
            let mut state = SessionState::default();
            for ev in &self.events {
                state.apply(ev);
            }
            state
        }

        /// Reduce the first `n` events, as a snapshot taken mid-log would
        /// have.
        fn replay_prefix(&self, n: usize) -> (Seq, SessionState) {
            let mut state = SessionState::default();
            for ev in self.events.iter().take(n) {
                state.apply(ev);
            }
            (self.events[n - 1].env.seq, state)
        }
    }

    fn tokens(uncached_input: u64, output: u64) -> Usage {
        Usage {
            uncached_input_tokens: uncached_input,
            output_tokens: output,
            ..Usage::IDENTITY
        }
    }

    fn usd(decimal: &str) -> Money {
        Money::new(
            decimal.parse::<Amount>().expect("a valid test amount"),
            CurrencyCode::new("USD").expect("USD is a valid code"),
        )
    }

    fn priced(decimal: &str) -> CostDelta {
        CostDelta::Known {
            amount: usd(decimal),
            attribution: CostAttribution::Table {
                revision: PricingRevision("test-2026-08".to_string()),
            },
            fx: None,
        }
    }

    fn session_dir_name(id: &SessionId) -> String {
        match serde_json::to_value(id).expect("SessionId always serialises") {
            serde_json::Value::String(s) => s,
            other => panic!("SessionId did not serialise as a JSON string: {other:?}"),
        }
    }

    /// A log deliberately rich enough that state equality means something:
    /// it touches turns, items, usage, permissions, hooks, subagents,
    /// errors and compactions, and it carries a causal `parent` so
    /// `known_events` and `unresolved_parents` are exercised too.
    fn session_with_events() -> Fixture {
        session_with_checkpoint(None)
    }

    fn session_with_checkpoint(prefix: Option<usize>) -> Fixture {
        let dir = tempdir().unwrap();
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let id = SessionId::new();
        let turn1 = TurnId::new();
        let turn2 = TurnId::new();
        let item_msg = ItemId::new();
        let item_tool = ItemId::new();
        let subagent_invocation = SubagentInvocationId::new();
        let child_run: RunId =
            "00000000-0000-0000-0000-000000000101.00000000-0000-7000-8000-000000000102"
                .parse()
                .unwrap();
        let mut seq = Seq::default();

        let first_id = EventId::new();
        let mut events = Vec::new();
        let mut push = |seq: Seq, turn, item, kind, parent, ev_id| {
            events.push(DomainEvent {
                env: Envelope {
                    seq,
                    id: ev_id,
                    turn,
                    item,
                    parent,
                    ts: Timestamp::from_millis(1_000 + seq_index(seq)),
                    producer: Producer::Main,
                },
                kind,
            });
        };

        push(
            seq.next(),
            turn1,
            Some(item_msg),
            EventKind::UserPrompt {
                audio: Vec::new(),
                text: "list the files".to_string(),
                images: Vec::new(),
                queued_prompt: None,
            },
            None,
            first_id,
        );
        push(
            seq.next(),
            turn1,
            Some(item_msg),
            EventKind::AssistantMessageStarted,
            Some(first_id),
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            Some(item_tool),
            EventKind::ToolCallStarted {
                name: "bash".to_string(),
                args: "ls".to_string(),
                call_id: Some("call_a".to_string()),
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            Some(item_tool),
            EventKind::ToolCallCompleted {
                ok: true,
                result: ToolResult::builtin("file1\n"),
            },
            None,
            EventId::new(),
        );
        let attempt = ego_core::generator::attempt::AttemptRef::first(
            ego_core::event::id::GenerationId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::GenerationStarted {
                profile: None,
                attempt,
                role: ego_core::event::domain::GenerationRole::Main,
                cache: None,
                snapshot: None,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::UsageUpdated {
                usage: tokens(120, 45),
                cost_delta: priced("0.001035"),
                attempt,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::ContextWindowUpdated {
                used_tokens: 165,
                provenance: OccupancyProvenance::GenerationBoundary,
                window: None,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::HookCatalogueAdmitted {
                descriptors: HookCatalogueEvidence::new(vec![HookCatalogueEntryEvidence::new(
                    HookDescriptorEvidence::new(
                        HookSourceAuthority::Project,
                        HookSourceLocation::parse("hooks/project.json").unwrap(),
                        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                            .parse()
                            .unwrap(),
                        0,
                    ),
                    HookActivation::Persistent,
                )])
                .unwrap(),
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::TurnCompleted {
                ok: true,
                exit_reason: ExitReason::Completed,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            Some(item_tool),
            EventKind::PermissionRequested {
                tool: "edit".to_string(),
                escalation: Escalation::NoRuleCovers {
                    op: OpName::Write,
                    path: CanonPath::new("/etc/hosts"),
                },
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            Some(item_tool),
            EventKind::PermissionDecided {
                allowed: Some(false),
                by: Some(Authority::Boundary),
                reason: None,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::SubagentRequested {
                invocation: subagent_invocation,
                task: blob_ref(12),
                selections: RunSelections::empty(),
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::SubagentSpawned {
                invocation: subagent_invocation,
                child: child_run,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn1,
            None,
            EventKind::SubagentSettled {
                invocation: subagent_invocation,
                child: Some(child_run),
                terminal: SubagentTerminal::Returned {
                    final_message: blob_ref(4),
                },
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn2,
            None,
            EventKind::Compacted {
                summary: "earlier turns summarised".to_string(),
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn2,
            None,
            EventKind::Error {
                message: "rate limited".to_string(),
                kind: ErrorKind::Unclassified,
            },
            None,
            EventId::new(),
        );
        let attempt = ego_core::generator::attempt::AttemptRef::first(
            ego_core::event::id::GenerationId::new(),
        );
        push(
            seq.next(),
            turn2,
            None,
            EventKind::GenerationStarted {
                profile: None,
                attempt,
                role: ego_core::event::domain::GenerationRole::Main,
                cache: None,
                snapshot: None,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn2,
            None,
            EventKind::UsageUpdated {
                usage: tokens(10, 5),
                cost_delta: priced("0.000105"),
                attempt,
            },
            None,
            EventId::new(),
        );
        push(
            seq.next(),
            turn2,
            None,
            EventKind::TurnCompleted {
                ok: true,
                exit_reason: ExitReason::Completed,
            },
            None,
            EventId::new(),
        );

        let events = if let Some(prefix) = prefix {
            append_checkpointed(&store, &id, events, prefix)
        } else {
            for ev in &events {
                store.append(&id, ev).unwrap();
            }
            events
        };

        Fixture {
            _dir: dir,
            store,
            id,
            events,
        }
    }

    /// `Seq`'s inner value, read back through its `Serialize` impl — it is
    /// a newtype with no accessor, exactly like `SessionId`.
    fn seq_index(seq: Seq) -> u64 {
        serde_json::to_value(seq).unwrap().as_u64().unwrap()
    }

    // -- AC1: resume(snapshot + suffix) == resume(full log) ---------------

    /// The central property. A snapshot taken at every possible point in
    /// the log must produce exactly the same state as replaying the whole
    /// thing — not approximately, and not only at convenient boundaries.
    #[test]
    fn snapshot_plus_suffix_equals_full_replay_at_every_cut_point() {
        let fx = session_with_events();
        let expected = fx.full_replay();

        // Sanity: the oracle must be non-trivial, or equality proves
        // nothing.
        assert!(!expected.turns.is_empty());
        assert!(!expected.items.is_empty());
        assert_ne!(expected.usage.uncached_input_tokens, 0);
        assert_eq!(
            expected.cost,
            CumulativeCost::Known {
                total: usd("0.00114")
            },
            "the two priced generations must have summed exactly"
        );
        assert_eq!(expected.context.used_tokens, Some(165));
        assert!(!expected.permissions.is_empty());
        assert!(!expected.subagents.is_empty());
        assert!(!expected.hook_catalogue().is_empty());
        assert!(!expected.errors.is_empty());
        assert!(!expected.compactions.is_empty());
        assert!(!expected.known_events.is_empty());

        for n in 1..=fx.events.len() {
            let fx = session_with_checkpoint(Some(n));
            let expected = fx.full_replay();
            let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

            assert_eq!(rejection, None, "cut {n}: snapshot should have been used");
            assert_eq!(resumed, expected, "cut {n}: bounded resume diverged");
        }
    }

    /// With no snapshot at all, resume must still produce the same state —
    /// by replaying — and must say that it did.
    #[test]
    fn snapshot_absent_falls_back_to_full_replay() {
        let fx = session_with_events();

        let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

        assert_eq!(rejection, Some(SnapshotRejection::Absent));
        assert_eq!(resumed, fx.full_replay());
    }

    /// A snapshot records the `seq` it was taken at, and round-trips
    /// through the file unchanged.
    #[test]
    fn snapshot_records_its_source_seq_and_round_trips() {
        let fx = session_with_checkpoint(Some(4));
        let (source_seq, prefix_state) = fx.replay_prefix(500);

        let written: SnapshotFields =
            serde_json::from_slice(&std::fs::read(fx.snapshot_path()).unwrap()).unwrap();
        assert_eq!(written.v, SNAPSHOT_VERSION);
        assert_eq!(written.session, fx.id);
        assert_eq!(written.source_seq, source_seq);
        assert_eq!(written.state, prefix_state);
    }

    // -- AC1: stale snapshots are rejected --------------------------------

    /// **The staleness case that actually happens.** Story 007's tail
    /// repair truncates a torn log, so a snapshot can legitimately end up
    /// *ahead* of the log it describes. Trusting it would resurrect events
    /// the repair deliberately discarded.
    #[test]
    fn snapshot_ahead_of_a_repaired_log_is_rejected_and_does_not_resurrect_events() {
        let count = session_with_events().events.len();
        let fx = session_with_checkpoint(Some(count));
        let source_seq = fx.events.last().unwrap().env.seq;
        let full_state = fx.full_replay();

        // Damage and repair the log so it ends earlier than the checkpoint.

        let log_path = fx
            ._dir
            .path()
            .join(session_dir_name(&fx.id))
            .join("events.jsonl");
        let bytes = std::fs::read(&log_path).unwrap();
        let keep = bytes
            .iter()
            .enumerate()
            .filter(|&(_, &b)| b == b'\n')
            .map(|(i, _)| i + 1)
            .nth(5)
            .unwrap();
        let torn = &bytes[..keep + 1];
        std::fs::write(&log_path, torn).unwrap();

        let opened = fx.store.open_writer(&fx.id, lease()).unwrap();
        assert_eq!(opened.repair.truncated_bytes, 1);
        assert_eq!(std::fs::read(&log_path).unwrap(), bytes[..keep]);
        assert_eq!(
            opened.snapshot,
            Some(SnapshotRejection::AheadOfLog {
                snapshot: source_seq,
                log: fx.events[4].env.seq,
            })
        );
        let resumed = opened.state;

        // The decisive assertion: the resumed state matches the *repaired*
        // log, not the snapshot. If the snapshot had been trusted, the
        // truncated events would be back.
        let mut expected = SessionState::default();
        for ev in fx.events.iter().take(5) {
            expected.apply(ev);
        }
        assert_eq!(resumed, expected);
        assert_ne!(resumed, full_state, "truncated events must not reappear");
    }

    /// A snapshot belonging to another session must never be applied to
    /// this one's log, however well-formed it is.
    #[test]
    fn snapshot_from_a_different_session_is_rejected() {
        let fx = session_with_events();
        let (source_seq, prefix_state) = fx.replay_prefix(4);
        let foreign = serde_json::json!({
            "v": SNAPSHOT_VERSION, "session": SessionId::new(),
            "source_seq": source_seq, "state": prefix_state,
        });
        OsIo.replace_atomic_private(&fx.snapshot_path(), &serde_json::to_vec(&foreign).unwrap())
            .unwrap();

        let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

        assert_eq!(rejection, Some(SnapshotRejection::WrongSession));
        assert_eq!(resumed, fx.full_replay());
    }

    /// A snapshot written by a different format version is ignored rather
    /// than parsed optimistically.
    #[test]
    fn snapshot_with_an_unknown_version_is_rejected() {
        let fx = session_with_events();
        let (source_seq, prefix_state) = fx.replay_prefix(4);
        let future = serde_json::json!({
            "v": SNAPSHOT_VERSION + 1, "session": fx.id,
            "source_seq": source_seq, "state": prefix_state,
        });
        OsIo.replace_atomic_private(&fx.snapshot_path(), &serde_json::to_vec(&future).unwrap())
            .unwrap();

        let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

        assert_eq!(
            rejection,
            Some(SnapshotRejection::Version {
                found: SNAPSHOT_VERSION + 1
            })
        );
        assert_eq!(resumed, fx.full_replay());
    }

    #[test]
    fn version_seven_snapshot_is_a_cache_miss_after_the_codec_bump() {
        let fx = session_with_events();
        let (source_seq, prefix_state) = fx.replay_prefix(4);
        let legacy = serde_json::json!({
            "v": 7, "session": fx.id, "source_seq": source_seq, "state": prefix_state,
        });
        OsIo.replace_atomic_private(&fx.snapshot_path(), &serde_json::to_vec(&legacy).unwrap())
            .unwrap();

        let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

        assert_eq!(rejection, Some(SnapshotRejection::Version { found: 7 }));
        assert_eq!(resumed, fx.full_replay());
    }

    // Catches accepting an old question checkpoint but dropping its request or
    // failing to correlate the settlement when only the suffix is replayed.
    #[test]
    fn old_question_snapshot_without_intervention_replays_suffix_identically() {
        use ego_core::question::{QuestionOutcome, QuestionRequest, QuestionTarget};

        let dir = tempdir().unwrap();
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let id = SessionId::new();
        let turn = TurnId::new();
        let question = ItemId::new();
        // The exact request shape before #3422-1dd8, independently of its serializer.
        let old_request = serde_json::json!({
            "prompt": "Continue after inspection?",
            "mode": "free_text",
            "options": [],
            "free_text": true
        });
        let request: QuestionRequest = serde_json::from_value(old_request.clone()).unwrap();
        let mut seq = Seq::ZERO;
        let mut expected = SessionState::default();
        let opened = store.open_writer(&id, lease()).unwrap();
        for _ in 0..499 {
            let event = title_event(seq.next(), turn, "old checkpoint".into());
            opened.writer.append(&id, &event).unwrap();
            expected.apply(&event);
        }
        let mut requested = title_event(seq.next(), turn, String::new());
        requested.env.item = Some(question);
        requested.kind = EventKind::QuestionRequested {
            request,
            target: QuestionTarget::ModelTool {
                tool_call: ItemId::new(),
            },
        };
        opened.writer.append(&id, &requested).unwrap();
        expected.apply(&requested);
        assert!(expected.pending_question().is_some());

        let path = dir.path().join(id.to_string()).join("snapshot.json");
        let snapshot: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(snapshot["v"], SNAPSHOT_VERSION);
        assert_eq!(
            snapshot["state"]["pending_question"]["request"],
            old_request
        );

        let mut settled = title_event(seq.next(), turn, String::new());
        settled.env.item = Some(question);
        settled.env.parent = Some(requested.env.id);
        settled.kind = EventKind::QuestionSettled {
            outcome: QuestionOutcome::Cancelled,
        };
        opened.writer.append(&id, &settled).unwrap();
        expected.apply(&settled);
        drop(opened);

        let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let (opened, applied) = count_replayed(|| fresh.open_writer(&id, lease()).unwrap());
        assert_eq!(
            opened.snapshot, None,
            "old question bytes must remain a valid cache"
        );
        assert_eq!(applied, 1, "only the settlement suffix should be replayed");
        assert!(opened.state.pending_question().is_none());
        assert!(opened.state.settled_question(question).is_some());
        assert_eq!(opened.state, expected);
    }

    #[test]
    fn current_snapshot_replays_the_same_state_as_the_full_log() {
        let fx = session_with_checkpoint(Some(4));
        let written: SnapshotFields =
            serde_json::from_slice(&std::fs::read(fx.snapshot_path()).unwrap()).unwrap();
        assert_eq!(written.v, SNAPSHOT_VERSION);

        let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

        assert_eq!(rejection, None);
        assert_eq!(resumed, fx.full_replay());
    }

    /// A snapshot a *previous build of this binary* wrote, byte for byte, not
    /// a synthetic one with its version field poked. `ItemState` gained four
    /// required fields in
    /// `docs/guides/sessions.md`, so a v2 snapshot no
    /// longer even parses — and the point of this test is that it does not
    /// have to. Whichever rejection fires, resume produces the same state a
    /// full replay does, which is what makes "a snapshot is a cache" true
    /// rather than aspirational.
    #[test]
    fn a_snapshot_from_before_the_item_fields_falls_back_to_a_full_replay() {
        let fx = session_with_events();
        let (source_seq, _) = fx.replay_prefix(4);
        let v2 = serde_json::json!({
            "v": 2,
            "session": fx.id,
            "source_seq": source_seq,
            "state": {
                "last_seq": source_seq,
                "turns": {},
                // The shape v2 wrote: no seq, no kind, no call_id, no args,
                // and a `text` field carrying whichever of the two a tool
                // call happened to have last.
                "items": {},
                "known_events": [],
                "unresolved_parents": [],
                "usage": {
                    "uncached_input_tokens": 0,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "output_tokens": 0
                },
                "cost": { "Known": [] },
                "charges": [],
                "settled_attempts": {},
                "live_attempts": {},
                "attribution_began": false,
                "refusals": [],
                "context": { "used_tokens": null, "provenance": null },
                "permissions": [],
                "hooks": [],
                "subagents": [],
                "errors": [],
                "compactions": [],
                "forks": []
            }
        });
        OsIo.replace_atomic_private(&fx.snapshot_path(), &serde_json::to_vec(&v2).unwrap())
            .unwrap();

        let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

        assert!(
            rejection.is_some(),
            "a v2 snapshot is never silently accepted"
        );
        assert_eq!(resumed, fx.full_replay());
    }

    /// A corrupt snapshot file degrades to a full replay — it is a cache,
    /// and losing a cache must never lose a session.
    #[test]
    fn snapshot_that_does_not_parse_degrades_to_full_replay() {
        let fx = session_with_events();
        OsIo.replace_atomic_private(&fx.snapshot_path(), b"{not json")
            .unwrap();

        let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

        assert!(
            matches!(rejection, Some(SnapshotRejection::Unreadable(_))),
            "expected Unreadable, got {rejection:?}"
        );
        assert_eq!(resumed, fx.full_replay());
    }

    #[test]
    fn snapshot_rejects_a_log_trimmed_to_its_suffix() {
        let fx = session_with_checkpoint(Some(4));
        let path = fx.snapshot_path().with_file_name("events.jsonl");
        let bytes = std::fs::read(&path).unwrap();
        let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
        let mut trimmed = lines.next().unwrap().to_vec();
        trimmed.extend(lines.skip(4).flatten());
        std::fs::write(path, trimmed).unwrap();

        let error = fx.store.resume(&fx.id).unwrap_err().to_string();
        assert!(
            error.contains(
                "session record position is not contiguous: expected Seq(1), found Seq(5)"
            ),
            "trimmed log must not recover from the stale cache or replay only the suffix: {error}"
        );
    }

    #[test]
    // Catches: the leased writer never checkpoints, or fresh opens still reduce the prefix.
    fn leased_writer_checkpoints_and_fresh_open_replays_only_the_suffix() {
        let dir = tempdir().unwrap();
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let id = SessionId::new();
        let path = dir.path().join(id.to_string()).join("snapshot.json");
        let opened = store.open_writer(&id, lease()).unwrap();
        let turn = TurnId::new();
        let mut seq = Seq::ZERO;
        let mut expected = SessionState::default();
        for n in 1..=501 {
            let event = title_event(seq.next(), turn, format!("title {n}"));
            opened.writer.append(&id, &event).unwrap();
            expected.apply(&event);
            if n == 499 {
                assert!(
                    !path.exists(),
                    "a snapshot was published below the threshold"
                );
            }
        }
        drop(opened);
        ego_tools::privacy::validate_private_path(&path, ego_tools::privacy::PrivatePathKind::File)
            .expect("writer must publish an owner-only snapshot");
        let snapshot: SnapshotFields =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(snapshot.source_seq.get(), 500);
        assert_eq!(snapshot.state.last_seq.get(), 500);
        assert_eq!(snapshot.state.title.as_deref(), Some("title 500"));

        let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let (opened, applied) = count_replayed(|| fresh.open_writer(&id, lease()).unwrap());
        assert_eq!(opened.snapshot, None);
        assert_eq!(opened.state, expected);
        assert_eq!(applied, 1, "only event 501 should reach the reducer");
    }

    #[test]
    // Catches: a parseable snapshot resurrects state from a replaced log prefix.
    fn snapshot_from_a_regrown_log_falls_back_to_full_replay() {
        let dir = tempdir().unwrap();
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let id = SessionId::new();
        let turn = TurnId::new();
        let mut seq = Seq::ZERO;
        let opened = store.open_writer(&id, lease()).unwrap();
        let first = title_event(seq.next(), turn, "first".to_owned());
        opened.writer.append(&id, &first).unwrap();
        let log = dir.path().join(id.to_string()).join("events.jsonl");
        let prefix = std::fs::read(&log).unwrap();
        let mut regrown = prefix.clone();
        for _ in 1..500 {
            let mut original = title_event(seq.next(), turn, "original".to_owned());
            opened.writer.append(&id, &original).unwrap();
            original.kind = EventKind::SessionTitleChanged {
                title: Some("replaced".to_owned()),
            };
            // Changed payloads need fresh record checksums: a raw byte replacement
            // would test torn-log repair instead of snapshot-prefix verification.
            regrown.extend(
                ego_core::store::codec::encode_record(
                    original.env.seq,
                    &ego_core::store::session_store::SessionEntry::Event(original),
                )
                .unwrap(),
            );
            regrown.push(b'\n');
        }

        drop(opened);
        // Recover the short prefix, then regrow it with different events at the same
        // sequences without publishing a replacement checkpoint.
        std::fs::write(&log, prefix).unwrap();
        store.recover(&id).unwrap();
        std::fs::write(&log, regrown).unwrap();

        let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let (opened, applied) = count_replayed(|| fresh.open_writer(&id, lease()).unwrap());
        assert_eq!(opened.snapshot, Some(SnapshotRejection::LogMismatch));
        assert_eq!(opened.state.title.as_deref(), Some("replaced"));
        assert_eq!(applied, 500, "the replacement log should be fully replayed");
    }

    #[test]
    fn snapshot_cold_open_preserves_non_event_records_inside_the_verified_prefix() {
        let dir = tempdir().unwrap();
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let id = SessionId::new();
        let turn = TurnId::new();
        let mut seq = Seq::ZERO;
        let invocation = RunInvocationId::new();
        let context = RunContextEvidence::new(
            id,
            invocation,
            RunId::new(id, invocation.uuid()),
            ConfigProvenance::default(),
        );
        let service = EvidenceAdmissionService::new();
        let opened = store.open_candidate(&id, lease()).unwrap();
        let mut expected = SessionState::default();
        for n in 1..=501 {
            if n == 250 {
                assert_eq!(
                    service
                        .admit_run_context(&opened.writer, context.clone())
                        .unwrap(),
                    EvidenceWrite::Published,
                );
            }
            if n == 300 {
                store
                    .record_model_selection(&id, ego_core::config::ModelRef("example/test".into()))
                    .unwrap();
                store
                    .record_notice(
                        &id,
                        NoticeDelivery {
                            card_id: "example".into(),
                            source_path: None,
                            delivered_at: Timestamp::from_millis(n),
                        },
                    )
                    .unwrap();
            }
            let event = title_event(seq.next(), turn, format!("title {n}"));
            opened.writer.append(&id, &event).unwrap();
            expected.apply(&event);
        }
        drop(opened);

        let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let (opened, applied) = count_replayed(|| fresh.open_candidate(&id, lease()).unwrap());
        assert_eq!(opened.snapshot, None);
        assert_eq!(applied, 1);
        assert_eq!(opened.state, expected);
        assert_eq!(
            service.admit_run_context(&opened.writer, context).unwrap(),
            EvidenceWrite::AlreadyRecorded,
        );

        for n in 502..=1000 {
            let event = title_event(seq.next(), turn, format!("title {n}"));
            opened.writer.append(&id, &event).unwrap();
            expected.apply(&event);
        }
        drop(opened);
        let (opened, applied) = count_replayed(|| store.open_candidate(&id, lease()).unwrap());
        assert_eq!(opened.snapshot, None);
        assert_eq!(
            applied, 0,
            "the cold-seeded checkpoint must cover every event"
        );
        assert_eq!(opened.state, expected);
    }

    pub(super) fn lease() -> ego_tools::store::LeaseInputs<'static> {
        ego_tools::store::LeaseInputs {
            pid: std::process::id(),
            now: Timestamp::from_millis(10_000),
            stale_after: std::time::Duration::from_secs(30),
            is_alive: &|_| true,
        }
    }

    fn title_event(seq: Seq, turn: TurnId, title: String) -> DomainEvent {
        DomainEvent {
            env: Envelope {
                seq,
                id: EventId::new(),
                turn,
                item: None,
                parent: None,
                ts: Timestamp::from_millis(seq.get()),
                producer: Producer::Main,
            },
            kind: EventKind::SessionTitleChanged { title: Some(title) },
        }
    }

    #[test]
    // Catches: replay-span measurements disappear or count a concurrent thread's reducer calls.
    fn replay_counts_survive_concurrent_dispatch_scopes() {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for expected in [1usize, 2] {
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut measurements = Vec::new();
                    for round in 0..32 {
                        barrier.wait();
                        let (state, applied) = count_replayed(|| {
                            let mut state = SessionState::default();
                            let turn = TurnId::new();
                            let mut seq = Seq::ZERO;
                            for n in 1..=expected {
                                state.apply(&title_event(seq.next(), turn, format!("title {n}")));
                            }
                            state
                        });
                        measurements.push((round, state.title, applied));
                    }
                    // Finish every barrier rendezvous before asserting, so a
                    // missing observation fails instead of stranding its peer.
                    for (round, title, applied) in measurements {
                        assert_eq!(title.as_deref(), Some(format!("title {expected}").as_str()));
                        assert_eq!(applied, expected, "round {round}");
                    }
                });
            }
        });
    }

    fn count_replayed<T>(run: impl FnOnce() -> T) -> (T, usize) {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        thread_local! {
            static REPLAY_SPANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        // Retain one registered subscriber instead of rebuilding global callsite
        // interest for each thread-local measurement scope.
        static DISPATCH: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();

        #[derive(Default)]
        struct Counter(AtomicU64);

        impl Subscriber for Counter {
            fn enabled(&self, meta: &Metadata<'_>) -> bool {
                meta.target() == "ego_core::state" && meta.name() == "apply"
            }
            fn register_callsite(
                &self,
                meta: &'static Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                if self.enabled(meta) {
                    tracing::subscriber::Interest::sometimes()
                } else {
                    tracing::subscriber::Interest::never()
                }
            }
            fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
                Some(tracing::level_filters::LevelFilter::TRACE)
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                REPLAY_SPANS.with(|count| count.set(count.get() + 1));
                Id::from_u64(self.0.fetch_add(1, Ordering::Relaxed) + 1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, _: &Event<'_>) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }

        let dispatch = DISPATCH.get_or_init(|| tracing::Dispatch::new(Counter::default()));
        REPLAY_SPANS.with(|count| count.set(0));
        let result = tracing::dispatcher::with_default(dispatch, run);
        (result, REPLAY_SPANS.with(std::cell::Cell::get))
    }
}

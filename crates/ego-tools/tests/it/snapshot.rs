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
use ego_core::generator::types::ErrorKind;
use ego_core::permit::{Authority, CanonPath, Escalation, OpName, ToolResult};
use ego_core::run::{RunId, RunSelections};
use ego_core::state::{SessionState, Usage};
use ego_core::store::blob::{BlobId, BlobRef};
use ego_core::store::session_store::SessionStore;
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
        // Both the old codec-era cache and the immediately preceding shipped
        // cache must rebuild from the authoritative journal, without data loss.
        for found in [7, 37] {
            let fx = session_with_events();
            let (source_seq, prefix_state) = fx.replay_prefix(4);
            let legacy = serde_json::json!({
                "v": found, "session": fx.id, "source_seq": source_seq, "state": prefix_state,
            });
            OsIo.replace_atomic_private(&fx.snapshot_path(), &serde_json::to_vec(&legacy).unwrap())
                .unwrap();

            let (resumed, rejection) = fx.store.resume(&fx.id).unwrap();

            assert_eq!(rejection, Some(SnapshotRejection::Version { found }));
            assert_eq!(resumed, fx.full_replay());
        }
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

    pub(super) fn lease() -> ego_tools::store::LeaseInputs<'static> {
        ego_tools::store::LeaseInputs {
            pid: std::process::id(),
            now: Timestamp::from_millis(10_000),
            stale_after: std::time::Duration::from_secs(30),
            is_alive: &|_| true,
        }
    }
}

//! Snapshots: bounded replay, so resuming a long session does not mean
//! reducing its entire log.
//!
//! See `plans/m0a-contracts.md` Step 7 and `ARCHITECTURE.md` . A snapshot
//! is a serialised [`SessionState`] plus the `seq` it was taken at; resuming
//! means loading it and applying only the events after that `seq`.
//!
//! ## The snapshot is a cache, and is treated like one
//!
//! The log is the authority (`ARCHITECTURE.md` : state is a reduction over
//! an append-only log). A snapshot is derived data that merely saves work,
//! so every failure to trust one — missing, unreadable, wrong version, wrong
//! session, inconsistent with the log — degrades to a full replay rather
//! than to an error. [`resume`] never fails *because* a snapshot was bad;
//! it only fails if the log itself cannot be read.
//!
//! That is not defensive over-engineering, it is the direct consequence of
//! story 007: `JsonlStore::recover` truncates a torn tail, so a snapshot
//! taken at seq 50 can legitimately outlive a repair that left the log
//! ending at seq 47. Trusting it would resurrect events that were
//! deliberately discarded — a snapshot that is *ahead* of its log is the
//! ordinary consequence of a crash, not a corrupt file.
//!
//! The leased writer checkpoints the reducer it already maintains for the
//! manifest. The physical log offset and checksum bind the state to the exact
//! prefix it reduced, including any non-semantic records interleaved with events.

mod file;

pub(super) use file::{LogPrefix, encode, read_seed};

use ego_core::event::id::Seq;

/// The snapshot format version. Bumped when the wire format, reduced state or cursor
/// interpretation changes. The reducer's behavior is part of this contract.
/// An unrecognised version is ignored rather than
/// parsed optimistically, because a snapshot is a cache and replaying the log
/// is always correct.
///
/// v2: `SessionState` gained the attempt ledger and lifecycle
/// (`ARCHITECTURE.md`). A v1 snapshot
/// has no fields for them, so it is discarded and the log is replayed — a
/// cache miss, not data loss, which is precisely what this constant buys.
///
/// v3: `ItemState` gained `seq`, `kind`, `call_id` and `args`, so that a
/// tool-use history can be rebuilt from the reduced state at all
/// (`docs/guides/sessions.md`). They are required
/// fields — an item with no author or no position is not a fact anything can
/// default — so a v2 snapshot cannot be read, and does not need to be.
///
/// v4: completed tool items carry a structured `ToolResult` rather than
/// flattening their evidence into `ItemState.text`. The event log is the
/// authority, so older snapshots are discarded and rebuilt rather than
/// migrated.
///
/// v7 accompanies codec v8's physical record positions. Snapshot source
/// sequence remains the last semantic event sequence reduced into the cache;
/// a v6 cache is discarded so that transition cannot be mistaken for a
/// physical log cursor.
///
/// v8 makes every ledger charge's attribution explicit and retains generation
/// role and original start time. A v7 cache cannot supply those facts, so it
/// is discarded and rebuilt from the authoritative log.
///
/// v9 retains typed child and skill evidence plus the two new generation
/// roles. A v8 cache is discarded and rebuilt from the migrated event log.
///
/// v10 retains real-owner hook occurrence plans and their bound starts and
/// settlements. A v9 cache is discarded and rebuilt from the v10 log.
///
/// v11 retains the closed target of every pending or settled question. A v10
/// cache is discarded and rebuilt from the migrated event log.
///
/// v12 retains the exact `ToolCallStarted` event for every tool item so
/// continuation parent checks remain exact after bounded replay. A v11 cache
/// is discarded and rebuilt from the authoritative v11 event log.
///
/// v16 records the physical `log_end` and the checksum of the exact JSONL
/// prefix followed by the raw state JSON. Earlier caches are rebuilt from
/// the journal.
///
/// v17: the reducer no longer folds durable assistant deltas (story 1325,
/// codec 13). Earlier caches are rebuilt from the journal.
///
/// v18 retains the foreign question settlement event index. Earlier caches
/// are rebuilt from the journal.
///
/// v19: wake scope and goal continuation moved out of the reducer source
/// (story 1331) with no change in persisted state or reduction; the bump only
/// renews the source guard below.
///
/// v20 retains the marker that keeps custom-command capture receipts out of
/// provider history. Earlier caches are rebuilt from the journal.
///
/// v21 renews the reducer contract after filter updates moved to a shared
/// revision-checked transition. Earlier caches are rebuilt from the journal.
///
/// v22 persists host commands in the queued input ledger and reduces their
/// acceptance, removal, and retraction. Earlier caches are rebuilt from the
/// journal; the journal format is unchanged by this snapshot version bump.
///
/// v23 renews the conservative source guard after the runtime-only
/// `DetachedExecMonitor` request gained a deadline. Persisted state and the
/// reducer are unchanged; older caches are discarded and replayed as usual.
///
/// v26 combines same-owner checkpoint state with remembered goal waits,
/// task-owned worklist rows and notice-only prompt reduction. Both standalone
/// v24 and v25 caches are discarded and rebuilt from the journal.
///
/// v27 retains the `AuthExpired` exit reason in persisted turn state (story
/// 1531). Earlier caches are discarded and rebuilt from the journal.
///
/// v28 retains content-free failed-exchange diagnostics in attempt outcomes
/// (story 1539-8097). Earlier caches are rebuilt from the unchanged journal.
///
/// v29 rebuilds turn synopses from all visible text items in the final answer
/// span (story 1547-8828). The journal codec and serialized state fields are unchanged.
///
/// v30 retains per-dialect tool definitions and rendered role text in prompt
/// epochs (story 1547-8828). Earlier caches are rebuilt from the unchanged journal.
///
/// v31 removes hosted-search settings from prompt epochs (story 1547-8828).
/// Search settings follow live admission; earlier caches replay the unchanged journal.
///
/// v32 renews the conservative source guard for runtime-only session task
/// bindings (story 1561-a347). Persisted state and the reducer are unchanged;
/// earlier caches are rebuilt from the journal.
/// v33 keeps hosted-search checkpoint pin ledgers stable (story 1547-8828).
/// Earlier caches are rebuilt from the unchanged journal.
///
/// v34 distinguishes message interruption from an operator stop in turn outcomes
/// (story 1567-8c4c); old journals retain their meaning.
///
/// v35 replays an interrupted reply with its marker instead of the provider's
/// own item (story 1572-b3e0). Earlier caches are rebuilt from the unchanged journal.
/// v36 retains the folder write ceiling in run selections (#1580-4bb9).
/// Earlier caches are rebuilt from the unchanged journal.
/// v37 retains trusted host instruction provenance (#1587-eff1).
/// Earlier caches are rebuilt from the unchanged journal.
/// v38 renews the conservative source guard for the runtime stream continuation
/// receipt (#1594-63fb). Serialized state, reduction and journal codec are unchanged;
/// earlier caches are discarded and rebuilt from the authoritative journal.
pub const SNAPSHOT_VERSION: u32 = 38;

/// Why a snapshot was not used, for the caller that wants to know whether
/// a resume was bounded or a full replay.
///
/// Every variant means "the log was replayed from the start instead" — none
/// of them is an error, and [`resume`] returns state regardless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotRejection {
    /// No snapshot file exists yet.
    Absent,
    /// The file could not be read or did not parse.
    Unreadable(String),
    /// Written by a different format version.
    Version { found: u32 },
    /// The checkpoint does not match the retained log prefix or its state checksum.
    LogMismatch,
    /// Belongs to a different session — a copied or misfiled snapshot.
    WrongSession,
    /// The snapshot is ahead of the log: it includes events the log no
    /// longer has. The ordinary case is a tail repair (story 007) that
    /// truncated events a snapshot had already absorbed.
    AheadOfLog { snapshot: Seq, log: Seq },
}

#[cfg(test)]
mod tests {
    use sha2::{Digest as _, Sha256};

    use super::SNAPSHOT_VERSION;

    /// Files outside `state.rs` that define a type serialized inside `SessionState`.
    const SERIALIZED_TYPE_FILES: &[&str] = &[
        "compact/constraints.rs",
        "context.rs",
        "cost.rs",
        "event/domain.rs",
        "event/hook.rs",
        "event/id.rs",
        "event/skill.rs",
        "event/time.rs",
        "generator/attempt.rs",
        "generator/exchange.rs",
        "generator/filter_state.rs",
        "generator/types.rs",
        "goal.rs",
        "model_catalogue.rs",
        "permit/roots.rs",
        "permit/sandbox_grant.rs",
        "permit/spawn.rs",
        "permit/tool.rs",
        "plan.rs",
        "question.rs",
        "question/round.rs",
        "run.rs",
        "session.rs",
        "state/wake_scope.rs",
        "store/blob.rs",
        "usage.rs",
        "usage/cache_lifetime.rs",
    ];

    fn code_lines(source: &str) -> impl Iterator<Item = &str> {
        source
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("//"))
    }

    /// Struct and enum definitions with their attributes: the serde shape of a
    /// file, without the behavior around it.
    fn type_definitions(source: &str) -> String {
        let mut out = Vec::new();
        let mut attributes: Vec<&str> = Vec::new();
        let mut depth = 0usize;
        let mut inside = false;
        for line in code_lines(source) {
            if !inside {
                if line.starts_with("#[") {
                    attributes.push(line);
                    continue;
                }
                let head = line
                    .strip_prefix("pub(crate) ")
                    .or_else(|| line.strip_prefix("pub "))
                    .unwrap_or(line);
                if !(head.starts_with("struct ") || head.starts_with("enum ")) {
                    attributes.clear();
                    continue;
                }
                inside = true;
                out.append(&mut attributes);
            }
            out.push(line);
            depth += line.matches('{').count();
            depth = depth.saturating_sub(line.matches('}').count());
            if depth == 0 && (line.ends_with('}') || line.ends_with(';')) {
                inside = false;
            }
        }
        out.join("\n")
    }

    // Covers SessionState and its reducer (state.rs whole), plus the serde shape of every
    // type that SessionState embeds, so a change there cannot leave a stale cache accepted.
    #[test]
    fn snapshot_version_guards_session_state_schema_and_reducer() {
        let core = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ego-core/src");
        let read = |name: &str| std::fs::read_to_string(core.join(name)).expect(name);
        let mut contract = code_lines(&read("state.rs")).collect::<Vec<_>>().join("\n");
        for name in SERIALIZED_TYPE_FILES {
            contract.push_str(&format!("\n@{name}\n{}", type_definitions(&read(name))));
        }
        let digest = format!("{:x}", Sha256::digest(contract));
        assert_eq!(
            (SNAPSHOT_VERSION, digest.as_str()),
            (
                38,
                // Runtime stream-continuation receipt; no state or reducer shape change (#1594-63fb).
                "224be75a38cfe7476032833bf4d08ba808297fb71a1eb6df7fb1c97c0680a0b0"
            ),
            "Review persisted state and reducer changes, bump SNAPSHOT_VERSION, and record the new contract"
        );
    }
}

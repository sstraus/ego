//! In-place checkpoint confirmation and durable retry boundaries.

use std::fs;
use std::path::Path;

use crate::store_io::{Fault, FaultIo, Operation};
use ego_core::compact::{CompactionTargetFacts, CompactionTargetPort};
use ego_core::event::id::{Seq, SessionId};
use ego_core::session::{TargetPublication, TargetSeed, TargetStore};
use ego_core::store::session_store::SessionStore;
use ego_tools::store::{JsonlStore, OsIo};
use tempfile::{TempDir, tempdir};

fn fixture() -> (TempDir, JsonlStore) {
    let root = tempdir().expect("target root");
    let store = JsonlStore::new(root.path(), Path::new("/workspace"), Box::new(OsIo));
    (root, store)
}

fn seq(value: u64) -> Seq {
    let mut result = Seq::ZERO;
    for _ in 0..value {
        result.next();
    }
    result
}

fn log_path(root: &Path, id: SessionId) -> std::path::PathBuf {
    root.join(id.to_string()).join("events.jsonl")
}

fn facts(source: SessionId, source_seq: u64) -> CompactionTargetFacts {
    CompactionTargetFacts {
        source,
        source_seq: seq(source_seq),
        prompt_revision: 1,
    }
}

fn checkpoint() -> String {
    "# Objective\nContinue.\n# Binding constraints and preferences\nPreserve.\n# Completed work and evidence\nFixture.\n# Work in progress\nTransition.\n# Decisions and rationale\nTyped.\n# Blockers and uncertainty\nNone.\n# Ordered next steps\nTest.\n# Critical references\nADR."
        .to_owned()
}

fn compaction_seed(source: SessionId, source_seq: u64) -> TargetSeed {
    TargetSeed::compaction(
        source,
        seq(source_seq),
        1,
        checkpoint(),
        ego_core::event::time::Timestamp::from_millis(68_000),
    )
}

#[test]
fn corrupt_gapped_and_unknown_logs_cannot_confirm_a_checkpoint() {
    for bytes in [
        b"not-json\n".as_slice(),
        br#"{"seq":2,"checksum":0,"payload":{}}\n"#,
        br#"{"seq":1,"checksum":0,"payload":{"kind":"future_compaction"}}\n"#,
    ] {
        let (root, store) = fixture();
        let target = SessionId::new();
        let path = log_path(root.path(), target);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        assert!(store.applied(target, request()).is_err());
    }
}

fn lease() -> ego_tools::store::LeaseInputs<'static> {
    ego_tools::store::LeaseInputs {
        pid: std::process::id(),
        now: ego_core::event::time::Timestamp::from_millis(1000),
        stale_after: std::time::Duration::from_secs(30),
        is_alive: &|_| true,
    }
}

fn request() -> ego_core::run::RequestId {
    ego_core::run::RequestId::from_uuid(uuid::Uuid::now_v7())
}

// Catches a readable checkpoint left by failed append fsync being called durable on retry.
#[test]
fn retry_cannot_confirm_a_checkpoint_until_its_failed_sync_succeeds() {
    use ego_core::compact::{
        CompactionError, CompactionFuture, CompactionPreparation, CompactionTransitionError,
        CompactionTransitionRequest, CompactionTransitionService, PreparedCompaction,
    };
    use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
    use ego_core::event::id::{EventId, ItemId, Producer, TurnId};
    use ego_core::event::time::Timestamp;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct NoPreparation(SessionId);
    impl CompactionPreparation for NoPreparation {
        fn source(&self) -> SessionId {
            self.0
        }
        fn prepare<'a>(
            &'a mut self,
        ) -> CompactionFuture<'a, Result<PreparedCompaction, CompactionError>> {
            panic!("a committed request must not prepare a second checkpoint")
        }
    }

    let root = tempdir().unwrap();
    let fail = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&fail);
    let io = FaultIo::new(move |op, path| {
        if op == Operation::Fsync && path.ends_with("events.jsonl") && flag.load(Ordering::SeqCst) {
            Fault::Fail("checkpoint barrier unavailable")
        } else {
            Fault::Pass
        }
    });
    let store = JsonlStore::new(root.path(), Path::new("/workspace"), Box::new(io));
    let id = SessionId::new();
    let opened = store.open_candidate(&id, lease()).unwrap();
    assert!(
        opened
            .writer
            .publish_target(&compaction_seed(SessionId::new(), 9))
            .switch_target()
    );
    let request_id = request();
    let checkpoint = DomainEvent {
        env: Envelope {
            seq: seq(2),
            id: EventId::new(),
            turn: TurnId::new(),
            item: Some(ItemId::new()),
            parent: None,
            ts: Timestamp::from_millis(2000),
            producer: Producer::Main,
        },
        kind: EventKind::ContextCompacted {
            request_id,
            source_seq: seq(1),
            prompt_revision: 1,
            checkpoint: checkpoint(),
            latest_user_request: None,
            earlier_user_requests: Vec::new(),
            cooldown: None,
        },
    };
    fail.store(true, Ordering::SeqCst);
    let error = opened.writer.append(&id, &checkpoint).unwrap_err();
    assert!(error.to_string().contains("checkpoint barrier unavailable"));
    let bytes = fs::read(log_path(root.path(), id)).unwrap();
    assert!(bytes.ends_with(b"\n"));
    assert!(String::from_utf8_lossy(&bytes).contains("\"kind\":\"ContextCompacted\""));
    let request = CompactionTransitionRequest {
        request_id,
        source: id,
    };
    let mut preparation = NoPreparation(id);
    let error = futures::executor::block_on(CompactionTransitionService.compact(
        request,
        &mut preparation,
        &store,
    ))
    .unwrap_err();
    assert!(matches!(error, CompactionTransitionError::Target(_)));
    assert!(error.to_string().contains("checkpoint barrier unavailable"));
    fail.store(false, Ordering::SeqCst);
    let receipt = futures::executor::block_on(CompactionTransitionService.compact(
        request,
        &mut preparation,
        &store,
    ))
    .unwrap();
    assert_eq!(
        (receipt.source, receipt.target, receipt.source_seq),
        (id, id, seq(1))
    );
    assert_eq!(
        receipt.publication,
        TargetPublication::PublishedDurably { diagnostic: None }
    );
    assert_eq!(fs::read(log_path(root.path(), id)).unwrap(), bytes);
    assert_eq!(store.applied(id, self::request()).unwrap(), None);
    assert_eq!(store.applied(id, request_id).unwrap(), Some(facts(id, 1)));
}

#[test]
fn not_published_is_retry_safe_but_published_uncertainty_is_not() {
    let outcomes = [
        TargetPublication::NotPublished {
            diagnostic: "target was not visible".to_owned(),
        },
        TargetPublication::PublishedDurably { diagnostic: None },
        TargetPublication::PublishedDurabilityUncertain {
            diagnostic: "parent barrier failed".to_owned(),
        },
    ];
    assert!(outcomes[0].retry_safe());
    assert!(!outcomes[1].retry_safe());
    assert!(!outcomes[2].retry_safe());
}

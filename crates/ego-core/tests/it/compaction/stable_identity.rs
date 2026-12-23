use super::*;

use ego_core::compact::{
    CompactionFuture, CompactionPreparation, CompactionTransitionRequest,
    CompactionTransitionService,
};
use ego_core::event::domain::ExitReason;
use ego_core::event::id::DetachedExecId;
use ego_core::permit::{
    DetachedExecOutcome, DetachedExecSnapshot, StreamProvenance, ToolContentBlock,
};
use ego_core::run::RequestId;
use ego_core::session::{PreparedFork, TargetStore};
use ego_core::turn::Journal;
use ego_tools::store::{JsonlStore, LeaseInputs, OsIo};
use std::io::Write;
use std::process::{Command, Stdio};

struct TestDirectory(std::path::PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct LiveProcess(Option<std::process::Child>);

impl Drop for LiveProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Preparation<'a> {
    source: SessionId,
    future: Option<CompactionFuture<'a, Result<PreparedCompaction, CompactionError>>>,
}

impl CompactionPreparation for Preparation<'_> {
    fn source(&self) -> SessionId {
        self.source
    }

    fn prepare<'a>(
        &'a mut self,
    ) -> CompactionFuture<'a, Result<PreparedCompaction, CompactionError>> {
        self.future
            .take()
            .expect("only a new request prepares a checkpoint")
    }
}

fn lease() -> LeaseInputs<'static> {
    LeaseInputs {
        pid: std::process::id(),
        now: Timestamp::from_millis(68_000),
        stale_after: std::time::Duration::from_secs(60),
        is_alive: &|_| true,
    }
}

fn settled_output(
    evidence: &dyn EvidenceStore,
    id: DetachedExecId,
    output: std::process::Output,
) -> (EventKind, Vec<ego_core::store::evidence::EvidenceRef>) {
    assert!(output.status.success());
    let mut references = Vec::new();
    let mut blocks = Vec::new();
    for (stream, bytes) in [
        (StreamProvenance::Stdout, output.stdout),
        (StreamProvenance::Stderr, output.stderr),
    ] {
        let mut writer = evidence.begin().unwrap();
        writer.append(&bytes).unwrap();
        let reference = writer.commit().unwrap();
        blocks.push(ToolContentBlock::process(
            stream,
            &bytes,
            32,
            reference.clone(),
        ));
        references.push(reference);
    }
    (
        EventKind::DetachedExecSettled {
            snapshot: DetachedExecSnapshot {
                id,
                outcome: Some(DetachedExecOutcome::Exited {
                    code: 0,
                    result: ToolResult::new(blocks),
                }),
                stdout_tail: Vec::new(),
                stderr_tail: Vec::new(),
                stdout_omitted: 0,
                stderr_omitted: 0,
            },
        },
        references,
    )
}

// Catches successor UUID/evidence switches, replay of the discarded transcript,
// duplicate retry compactions, and a torn checkpoint replacing a valid context.
#[test]
#[cfg(unix)]
fn two_compactions_keep_original_uuid_and_detached_evidence() {
    let id = SessionId::new();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.tmp")
        .join(format!("agent-test-stable-uuid-{id}"));
    std::fs::create_dir_all(&root).unwrap();
    let _directory = TestDirectory(root.clone());
    let store = JsonlStore::new(&root, root.clone(), Box::new(OsIo));
    let ego_tools::store::OpenSession {
        state: opening,
        writer,
        ..
    } = store.open_candidate(&id, lease()).unwrap();
    let evidence = writer.evidence_store(1_000_000).unwrap();
    let sink = CollectingSink::new();
    let mut journal = Journal::new(
        id,
        &writer,
        &COMPACTION_CLOCK,
        &sink,
        Producer::Main,
        opening,
    );
    let turn = TurnId::new();
    journal
        .append(
            turn,
            Some(ItemId::new()),
            None,
            EventKind::UserPrompt {
                text: "original transcript must remain readable".into(),
                images: Vec::new(),
                audio: Vec::new(),
                queued_prompt: None,
            },
        )
        .unwrap();
    journal
        .append(
            turn,
            Some(ItemId::new()),
            None,
            EventKind::AssistantMessage {
                text: "old assistant transcript must not reach the provider".into(),
            },
        )
        .unwrap();
    journal
        .append(
            turn,
            None,
            None,
            EventKind::TurnCompleted {
                ok: true,
                exit_reason: ExitReason::Completed,
            },
        )
        .unwrap();
    let old_output = Command::new("sh")
        .args(["-c", "printf '%040000d\\n' 0; printf '%040001d\\n' 0 >&2"])
        .output()
        .unwrap();
    let old_id = DetachedExecId::new();
    journal
        .append(
            turn,
            None,
            None,
            EventKind::DetachedExecStarted { id: old_id },
        )
        .unwrap();
    let (settled, mut references) = settled_output(&evidence, old_id, old_output);
    journal
        .append(turn, Some(ItemId::new()), None, settled)
        .unwrap();

    // A real process remains blocked on stdin across both checkpoint commits.
    let live = Command::new("sh").args(["-c", "printf 'live-before\\n'; printf 'err-before\\n' >&2; IFS= read -r gate; printf 'live-after\\n'; printf 'err-after\\n' >&2"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut live = LiveProcess(Some(live));
    let live_id = DetachedExecId::new();
    journal
        .append(
            turn,
            None,
            None,
            EventKind::DetachedExecStarted { id: live_id },
        )
        .unwrap();
    let mut state = journal.into_state();
    let mut last_request = None;
    for objective in ["first replacement", "second replacement"] {
        let text = checkpoint().replace("Continue the release task.", objective);
        let (compact, _) = compaction_profile(
            "summary-model",
            ThinkingLevel::Low,
            32_000,
            4_096,
            false,
            vec![AiEvent::TextDelta { text }, AiEvent::Stop(StopReason::Stop)],
        );
        let (main, _) = compaction_profile(
            "main-model",
            ThinkingLevel::Low,
            32_000,
            4_096,
            false,
            Vec::new(),
        );
        let source = CompactionSource::new([
            (GenerationRole::Compaction, Ok(compact)),
            (GenerationRole::Main, Ok(main)),
        ]);
        let (mut loop_, _) = compaction_loop_with_store(
            source,
            state,
            None,
            Vec::new(),
            id,
            &writer,
            (&evidence, &writer),
        );
        let request = CompactionTransitionRequest {
            request_id: RequestId::from_uuid(uuid::Uuid::now_v7()),
            source: id,
        };
        let mut preparation = Preparation {
            source: id,
            future: Some(Box::pin(loop_.compact_in_place(
                request.request_id,
                None,
                Vec::new(),
            ))),
        };
        let receipt = futures::executor::block_on(CompactionTransitionService.compact(
            request,
            &mut preparation,
            &store,
        ))
        .unwrap();
        assert_eq!((receipt.source, receipt.target), (id, id));
        drop(preparation);
        state = loop_.into_state().unwrap();
        assert_eq!(state.detached_execs.get(&live_id), Some(&None));
        last_request = Some(request);
    }
    let before_retry = state.last_seq;
    let mut retry = Preparation {
        source: id,
        future: None,
    };
    futures::executor::block_on(CompactionTransitionService.compact(
        last_request.unwrap(),
        &mut retry,
        &store,
    ))
    .unwrap();
    assert_eq!(store.resume(&id).unwrap().0.last_seq, before_retry);
    live.0
        .as_mut()
        .unwrap()
        .stdin
        .take()
        .unwrap()
        .write_all(b"continue\n")
        .unwrap();
    let (settled, new_references) = settled_output(
        &evidence,
        live_id,
        live.0.take().unwrap().wait_with_output().unwrap(),
    );
    references.extend(new_references);
    let mut journal = Journal::new(id, &writer, &COMPACTION_CLOCK, &sink, Producer::Main, state);
    journal
        .append(TurnId::new(), Some(ItemId::new()), None, settled)
        .unwrap();
    drop(journal);
    drop(evidence);
    drop(writer);
    drop(store);

    // Fresh adapter, original UUID, and no PID index or predecessor directory.
    let store = JsonlStore::new(&root, root.clone(), Box::new(OsIo));
    let ego_tools::store::OpenSession { state, writer, .. } =
        store.open_candidate(&id, lease()).unwrap();
    let evidence = writer.evidence_store(1_000_000).unwrap();
    let expected = [
        format!("{}\n", "0".repeat(40_000)).into_bytes(),
        format!("{}\n", "0".repeat(40_001)).into_bytes(),
        b"live-before\nlive-after\n".to_vec(),
        b"err-before\nerr-after\n".to_vec(),
    ];
    for (reference, expected) in references.into_iter().zip(expected) {
        let mut full = Vec::new();
        let mut offset = 0;
        loop {
            let page = futures::executor::block_on(
                evidence.read_page(&EvidenceRead::new(reference.clone(), offset).unwrap()),
            )
            .unwrap();
            full.extend(page.bytes);
            let Some(next) = page.next_offset else {
                break;
            };
            offset = next;
        }
        assert_eq!(full, expected);
    }
    let history = conversation_from(&state).unwrap().0;
    let text = serde_json::to_string(&history).unwrap();
    assert!(text.contains("second replacement"));
    assert!(!text.contains("first replacement"));
    assert!(!text.contains("old assistant transcript must not reach the provider"));
    assert_eq!(
        state
            .items
            .values()
            .filter(|item| item.text == "original transcript must remain readable")
            .count(),
        1
    );
    assert_eq!(
        state
            .items
            .values()
            .filter(|item| item.kind == ItemKind::ContextCheckpoint)
            .count(),
        2
    );

    let fork = SessionId::new();
    let prepared = PreparedFork::new(id, &state, Timestamp::from_millis(69_000)).unwrap();
    let fork_opened = store.open_candidate(&fork, lease()).unwrap();
    assert!(
        fork_opened
            .writer
            .publish_target(prepared.seed())
            .switch_target()
    );
    assert_ne!(fork_opened.writer.id(), id);
    drop(fork_opened);
    let committed_seq = state.last_seq;
    drop(evidence);
    drop(writer);
    drop(store);
    // Simulate interruption in the next checkpoint record, never rewrite a valid prefix.
    let path = root.join(id.to_string()).join("events.jsonl");
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"{\"kind\":\"record\",\"seq\":")
        .unwrap();
    let store = JsonlStore::new(&root, root.clone(), Box::new(OsIo));
    let recovered = store.open_candidate(&id, lease()).unwrap();
    assert_eq!(recovered.state.last_seq, committed_seq);
    assert_eq!(
        recovered.state.context_checkpoint_seq(),
        store.resume(&id).unwrap().0.context_checkpoint_seq()
    );
    assert!(recovered.repair.truncated_bytes > 0);
    drop(recovered);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

//! A replayed user message carries the bytes of its prompt images, read from
//! the session that owns them.

use std::sync::Arc;
use std::time::Duration;

use ego_core::event::domain::{DomainEvent, Envelope, EventKind, ExitReason};
use ego_core::event::id::{EventId, ItemId, Producer, Seq, SessionId, TurnId};
use ego_core::event::time::{Clock, Timestamp};
use ego_core::generator::types::{ImageMediaType, ImageRef};
use ego_core::public::{ItemKind, PublicEvent};
use ego_core::run::RequestId;
use ego_core::session_lifecycle::{
    ActivityFuture, CloseFuture, ClosedSession, HoldSignalFuture, ReplayFrame, SessionActivity,
    SessionLifecycle, SessionLifecycleStore, SessionRunLifecycle,
};
use ego_core::store::blob::BlobStore;
use ego_core::store::session_store::SessionStore;
use ego_tools::store::{JsonlStore, LeaseInputs, OsIo};

struct NoRuns;
impl SessionRunLifecycle for NoRuns {
    fn activity(&self, _: SessionId) -> ActivityFuture<'_> {
        Box::pin(std::future::ready(Ok(SessionActivity::Inactive)))
    }
    fn cancel_and_settle(&self, id: SessionId) -> CloseFuture<'_> {
        Box::pin(std::future::ready(Ok(ClosedSession {
            id,
            cancelled: true,
        })))
    }
    fn hold(&self, _: SessionId, _: RequestId) -> HoldSignalFuture<'_> {
        Box::pin(std::future::ready(Ok(false)))
    }
}

struct FixedClock;
impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(100)
    }
}

const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn user_images(frames: &[ReplayFrame]) -> Vec<(bool, Vec<u8>, Option<usize>)> {
    frames
        .iter()
        .filter(|frame| {
            matches!(
                frame.event,
                PublicEvent::ItemCompleted {
                    kind: ItemKind::UserMessage,
                    ..
                }
            )
        })
        .flat_map(|frame| {
            frame
                .images
                .iter()
                .map(|image| (frame.inherited, image.bytes().to_vec(), image.text_offset()))
        })
        .collect()
}

// Catches: replay frames that keep only the prompt text, and a forked child
// reading an inherited image from its own blob store instead of the source's.
#[test]
fn replayed_user_messages_carry_their_image_bytes_in_source_and_fork() {
    let sessions = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonlStore::new(
        sessions.path(),
        workspace.path(),
        Box::new(OsIo),
    ));
    let source = SessionId::new();
    store
        .publish_empty_session(source, workspace.path(), Timestamp::from_millis(1))
        .unwrap();
    let answer = ItemId::new();
    {
        let open = store
            .open_writer(
                &source,
                LeaseInputs {
                    pid: std::process::id(),
                    now: Timestamp::from_millis(10),
                    stale_after: Duration::from_secs(60),
                    is_alive: &|_| true,
                },
            )
            .unwrap();
        let evidence = open.writer.evidence_store(4096).unwrap();
        let mut blob = BlobStore::begin(&evidence).unwrap();
        blob.append(PNG).unwrap();
        let reference = blob.commit().unwrap();
        let mut seq = Seq::ZERO;
        let turn = TurnId::new();
        for (item, kind) in [
            (
                Some(ItemId::new()),
                EventKind::UserPrompt {
                    audio: Vec::new(),
                    text: "look at this".into(),
                    images: vec![
                        ImageRef::new(reference, ImageMediaType::Png, 1, 1)
                            .unwrap()
                            .with_text_offset(5),
                    ],
                    queued_prompt: None,
                },
            ),
            (
                Some(answer),
                EventKind::AssistantMessage {
                    text: "one pixel".into(),
                },
            ),
            (
                None,
                EventKind::TurnCompleted {
                    ok: true,
                    exit_reason: ExitReason::Completed,
                },
            ),
        ] {
            open.writer
                .append(
                    &source,
                    &DomainEvent {
                        env: Envelope {
                            seq: seq.next(),
                            id: EventId::new(),
                            turn,
                            item,
                            parent: None,
                            ts: Timestamp::from_millis(11),
                            producer: Producer::Main,
                        },
                        kind,
                    },
                )
                .unwrap();
        }
    }
    let service = SessionLifecycle::new(Arc::clone(&store), Arc::new(NoRuns), Arc::new(FixedClock));
    let loaded = futures::executor::block_on(service.load(source, workspace.path())).unwrap();
    assert_eq!(
        user_images(&loaded.replay),
        [(false, PNG.to_vec(), Some(5))]
    );

    let child = futures::executor::block_on(service.fork_at(source, answer))
        .unwrap()
        .id;
    let loaded = futures::executor::block_on(service.load(child, workspace.path())).unwrap();
    assert_eq!(user_images(&loaded.replay), [(true, PNG.to_vec(), Some(5))]);
}

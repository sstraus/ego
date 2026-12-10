//! Catches: a status refresh blocked on a slow filesystem delays reconfigure or exit.

use super::*;
use std::sync::mpsc;
use std::time::{Duration, Instant};

struct BlockedSource {
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl crate::repl::status::GitFactsSource for BlockedSource {
    fn collect(&self) -> Result<crate::repl::status::GitFacts, String> {
        self.entered.send(()).unwrap();
        let _ = self.release.lock().unwrap().recv();
        Ok(crate::repl::status::GitFacts::new("late-branch", false))
    }
}

#[test]
fn retiring_a_worker_does_not_wait_for_a_blocked_collection_and_drops_its_result() {
    let (entered, entered_receiver) = mpsc::channel();
    let (release, release_receiver) = mpsc::channel();
    let status = Arc::new(Mutex::new(SurfaceStatus {
        status_base: Some(StatusBase {
            session: SessionId::new(),
            mode: Mode::Default,
            cwd: PathBuf::from("/workspace"),
            trust: Trust::Trusted,
            git: Some(GitFacts::new("current-branch", false)),
        }),
        ..SurfaceStatus::default()
    }));
    let worker = GitWorker::spawn(
        Arc::new(BlockedSource {
            entered,
            release: Mutex::new(release_receiver),
        }),
        Arc::clone(&status),
    )
    .unwrap();
    worker.sender.try_send(GitWork::Refresh).unwrap();
    entered_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the worker started collecting");

    let started = Instant::now();
    worker.request_retirement(&status);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "retire waited for the blocked collection"
    );

    release.send(()).unwrap();
    worker.join.join().unwrap();
    assert_eq!(
        status.lock().unwrap().status_base.as_ref().unwrap().git,
        Some(GitFacts::new("current-branch", false)),
        "a retired worker published its result"
    );
}

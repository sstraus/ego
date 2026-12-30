#![cfg(unix)]

//! contract for the protocol-neutral secret-child adapter.
//!
//! Credential commands remain owned by `ego-cli`, while process-group
//! ownership and bounded cleanup belong to `ego-tools`. This test names the
//! final secret-child seam expected by the preflight ADR. It deliberately does
//! not use the ordinary tool executor: tool evidence and null stdin are not
//! valid for a secret-bearing protocol.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ego_core::credentials::SecretMaterial;
use ego_core::event::domain::CancelCause;
use ego_core::permit::CanonPath;
use ego_core::turn::CancelToken;
use ego_tools::exec::{SecretChildError, SecretChildRequest, run_secret_child};

struct Fixture {
    _root: tempfile::TempDir,
    cancel: CancelToken,
    direct: PathBuf,
    descendant: PathBuf,
    run_deadline: Option<Instant>,
}

fn fixture(run_deadline_after: Option<Duration>) -> Fixture {
    let root = tempfile::tempdir().expect("fixture root");
    let cancel = CancelToken::new();
    let direct = root.path().join("direct.pid");
    let descendant = root.path().join("descendant.pid");
    Fixture {
        _root: root,
        cancel,
        direct,
        descendant,
        run_deadline: run_deadline_after.map(|duration| Instant::now() + duration),
    }
}

fn spec(
    fixture: &Fixture,
    body: &str,
    timeout: Option<Duration>,
    stdin: Option<SecretMaterial>,
) -> SecretChildRequest {
    let argv = vec![
        OsString::from("/bin/sh"),
        OsString::from("-c"),
        OsString::from(body),
        OsString::from("secret-child-fixture"),
        fixture.direct.as_os_str().to_os_string(),
        fixture.descendant.as_os_str().to_os_string(),
    ];
    SecretChildRequest {
        argv,
        cwd: Some(CanonPath::new(
            std::env::current_dir().expect("current directory"),
        )),
        stdin,
        cancel: fixture.cancel.clone(),
        run_deadline: fixture.run_deadline,
        command_timeout: timeout.unwrap_or(Duration::from_secs(5)),
        termination_grace: Duration::from_millis(100),
    }
}

fn tree_body() -> &'static str {
    r#"
printf '%s\n' "$$" > "$1"
sleep 5 &
printf '%s\n' "$!" > "$2"
while :; do sleep 1; done
"#
}

/// How long to wait for something that must happen.
///
/// It bounds how quickly a genuine failure is reported and nothing else: both
/// helpers below return the moment the condition holds, so a shorter window
/// makes no passing test stricter — it only decides how often a full-workspace
/// run, where thousands of tests compete for the same cores, reports a shell
/// that was merely slow as a shell that never ran.
const OBSERVATION_WINDOW: Duration = Duration::from_secs(15);

fn wait_for(path: &Path) {
    let deadline = Instant::now() + OBSERVATION_WINDOW;
    while recorded_pid(path).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        recorded_pid(path).is_some(),
        "secret-child fixture did not write a process ID to {path:?}"
    );
}

fn recorded_pid(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 0)
}

fn assert_gone(path: &Path) {
    let pid = recorded_pid(path)
        .expect("positive process ID in marker")
        .to_string();
    let deadline = Instant::now() + OBSERVATION_WINDOW;
    while Instant::now() < deadline {
        let alive = Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .output()
            .expect("kill utility")
            .status
            .success();
        if !alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let state = Command::new("ps")
        .args(["-p", pid.trim(), "-o", "pid,ppid,pgid,state,command"])
        .output()
        .expect("process state");
    panic!(
        "secret child {} survived cleanup: {}",
        pid.trim(),
        String::from_utf8_lossy(&state.stdout)
    );
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
}

#[cfg(unix)]
#[test]
fn cancellation_before_spawn_starts_no_secret_child() {
    let fixture = fixture(None);
    fixture.cancel.cancel(CancelCause::User);
    let result = runtime().block_on(run_secret_child(spec(
        &fixture,
        "printf '%s' \"$$\" > \"$1\"",
        None,
        None,
    )));

    assert!(
        matches!(result, Err(SecretChildError::Cancelled)),
        "{result:?}"
    );
    assert!(!fixture.direct.exists(), "cancelled child was spawned");
    assert!(
        !fixture.descendant.exists(),
        "cancelled child left a descendant"
    );
}

#[cfg(unix)]
#[test]
fn cancellation_after_spawn_terminates_waits_and_proves_the_complete_tree_absent() {
    let fixture = fixture(None);
    let cancel = fixture.cancel.clone();
    let descendant = fixture.descendant.clone();
    let canceller = std::thread::spawn(move || {
        wait_for(&descendant);
        cancel.cancel(CancelCause::User);
    });
    let result = runtime().block_on(run_secret_child(spec(
        &fixture,
        tree_body(),
        None,
        Some(SecretMaterial::new(b"refresh-request".to_vec())),
    )));
    canceller.join().expect("canceller");

    assert!(
        matches!(result, Err(SecretChildError::Cancelled)),
        "{result:?}"
    );
    assert_gone(&fixture.direct);
    assert_gone(&fixture.descendant);
}

#[cfg(unix)]
#[test]
fn independent_child_timeout_is_typed_and_cleans_the_complete_tree() {
    let fixture = fixture(None);
    // The tree has to exist before its cleanup means anything, and the script
    // writes its two markers before it starts looping. A timeout short enough
    // to fire before the shell has recorded itself leaves nothing to assert
    // about and reads as a missing marker file, so the observer proves the
    // tree is there and the timeout — which the body never ends on its own —
    // still fires well inside the window.
    let descendant = fixture.descendant.clone();
    let observer = std::thread::spawn(move || wait_for(&descendant));
    let result = runtime().block_on(run_secret_child(spec(
        &fixture,
        tree_body(),
        Some(Duration::from_secs(2)),
        None,
    )));
    observer.join().expect("process observer");

    assert!(
        matches!(result, Err(SecretChildError::CommandTimeout)),
        "{result:?}"
    );
    assert_gone(&fixture.direct);
    assert_gone(&fixture.descendant);
}

#[cfg(unix)]
#[test]
fn run_deadline_is_distinct_from_child_timeout_and_cleans_the_complete_tree() {
    let fixture = fixture(Some(Duration::from_secs(1)));
    let descendant = fixture.descendant.clone();
    let observer = std::thread::spawn(move || wait_for(&descendant));
    let result = runtime().block_on(run_secret_child(spec(&fixture, tree_body(), None, None)));
    observer.join().expect("process observer");

    assert!(
        matches!(result, Err(SecretChildError::RunTimeout)),
        "{result:?}"
    );
    assert_gone(&fixture.direct);
    assert_gone(&fixture.descendant);
}

#[test]
fn stdin_is_secret_material_and_successful_stdout_is_opaque_owned_material() {
    let fixture = fixture(None);
    let result = runtime().block_on(run_secret_child(spec(
        &fixture,
        "IFS= read -r request; printf '%s' \"$request\"",
        None,
        Some(SecretMaterial::new(b"stdin-secret\n".to_vec())),
    )));
    let output = result.expect("secret child succeeded");
    assert_eq!(output.stdout().expose_secret_bytes(), b"stdin-secret");
    assert!(!format!("{:?}", output.stdout()).contains("stdin-secret"));
}

#[cfg(unix)]
#[test]
fn partial_secret_stdout_is_discarded_on_failure_and_known_secrets_are_masked_in_stderr() {
    let fixture = fixture(None);
    let result = runtime().block_on(run_secret_child(spec(
        &fixture,
        "printf '%s' 'partial-secret'; printf 'rejected partial-secret' >&2; exit 17",
        None,
        None,
    )));
    let error = result.expect_err("failed secret child unexpectedly succeeded");
    let debug = format!("{error:?}");
    let display = error.to_string();
    assert!(
        !debug.contains("partial-secret"),
        "secret leaked in error debug"
    );
    assert!(
        !display.contains("partial-secret"),
        "secret leaked in error display"
    );
    assert!(display.contains("rejected"), "{display}");
}

/// Catches: a helper failure that shows only an exit code, or that echoes the
/// request secret it received on stdin; and capturing stderr that stops the
/// cancellation from reaching a descendant holding the stderr pipe.
#[cfg(unix)]
#[test]
fn helper_stderr_secret_is_masked_and_cancel_kills_descendants() {
    let masked = fixture(None);
    let request = br#"{"access":"acc-TOKEN-1234","refresh":"ref-TOKEN-5678"}"#.to_vec();
    let result = runtime().block_on(run_secret_child(spec(
        &masked,
        "cat >/dev/null; printf 'denied acc-TOKEN-1234 Bearer ghp.live-credential-9\\n' >&2; \
         printf 'ref-TOKEN-5678 again\\n' >&2; exit 3",
        None,
        Some(SecretMaterial::new(request)),
    )));
    let error = result.expect_err("failed secret child unexpectedly succeeded");
    let SecretChildError::Exit { code, stderr } = &error else {
        panic!("wrong failure: {error:?}");
    };
    assert_eq!(*code, Some(3));
    assert!(stderr.contains("denied"), "{stderr}");
    assert!(stderr.contains("again"), "{stderr}");
    for secret in ["acc-TOKEN-1234", "ref-TOKEN-5678", "ghp.live-credential-9"] {
        assert!(!stderr.contains(secret), "{secret} leaked: {stderr}");
        assert!(!format!("{error:?}").contains(secret), "{secret} in debug");
        assert!(!error.to_string().contains(secret), "{secret} in display");
    }

    // The diagnostic is bounded however much the helper writes.
    let noisy = fixture(None);
    let result = runtime().block_on(run_secret_child(spec(
        &noisy,
        "i=0; while [ $i -lt 4000 ]; do printf 'noise-line-%s-xxxxxxxxxxxxxxxxxxxxxxxx\\n' $i >&2; i=$((i+1)); done; exit 4",
        None,
        None,
    )));
    let Err(SecretChildError::Exit { stderr, .. }) = result else {
        panic!("wrong failure: {result:?}");
    };
    assert!(
        !stderr.is_empty() && stderr.len() <= 4096,
        "{}",
        stderr.len()
    );

    // A descendant that holds the stderr pipe open is still reaped.
    let tree = fixture(None);
    let cancel = tree.cancel.clone();
    let descendant = tree.descendant.clone();
    let canceller = std::thread::spawn(move || {
        wait_for(&descendant);
        cancel.cancel(CancelCause::User);
    });
    let started = Instant::now();
    let result = runtime().block_on(run_secret_child(spec(
        &tree,
        r#"
printf '%s\n' "$$" > "$1"
(sleep 5; echo late >&2) &
printf '%s\n' "$!" > "$2"
echo started >&2
while :; do sleep 1; done
"#,
        None,
        None,
    )));
    canceller.join().expect("canceller");
    assert!(
        matches!(result, Err(SecretChildError::Cancelled)),
        "{result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "cleanup stalled"
    );
    assert_gone(&tree.direct);
    assert_gone(&tree.descendant);
}

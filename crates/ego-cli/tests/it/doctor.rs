//! One diagnosis, two renderings, and nothing changed by looking.
//!
//! The contract these hold is
//! `ARCHITECTURE.md`,
//! and its testing section names exactly what has to be shown: identical
//! semantic snapshots from both surfaces, deterministic order, exit folding,
//! partial section failure, every redaction path, and proof that observing
//! writes nothing.
//!
//! Fixtures use an explicit workspace and an explicit `EGO_HOME`. Their
//! lifetimes are serialized because in-process observations share doctor's
//! bounded worker budget, even when their filesystem roots are independent.
//! Binary regressions also verify command exit and stderr behavior.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use tempfile::{TempDir, tempdir};

use ego_cli::doctor;
use ego_core::health::{HealthSection, HealthStatus};

#[cfg(not(windows))]
const PRIVATE_MACHINE_PATH: &str = "/Users/someone/.ssh/id_ed25519";
#[cfg(windows)]
const PRIVATE_MACHINE_PATH: &str = r"C:\Users\someone\.ssh\id_ed25519";

static DOCTOR_FIXTURE: Mutex<()> = Mutex::new(());

struct Scratch {
    directory: TempDir,
    _observation: MutexGuard<'static, ()>,
}

impl Scratch {
    fn path(&self) -> &Path {
        self.directory.path()
    }
}

/// Keep the shared worker allowance exclusive through every observation and
/// FIFO release, not just through one snapshot in a repeated-reading test.
fn scratch() -> Scratch {
    let observation = DOCTOR_FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Scratch {
        directory: tempdir().expect("a scratch workspace is creatable"),
        _observation: observation,
    }
}

/// The home doctor is handed, which is *not* the one the environment names.
///
/// Doctor takes its home as an argument precisely so a diagnosis can be taken
/// of somewhere other than the machine running it; a test that had to set
/// `EGO_HOME` would be a test proving that argument does nothing.
fn home_in(workspace: &Path) -> PathBuf {
    let home = workspace.join("home");
    fs::create_dir_all(&home).expect("the scratch EGO_HOME is creatable");
    home
}

fn observed(workspace: &Path) -> ego_core::health::HealthSnapshot {
    let home = home_in(workspace);
    let roots = doctor::visible_roots(workspace, Some(&home));
    // Offline: these tests assert the local facts and must not depend on which
    // provider keys the machine running them happens to hold.
    doctor::snapshot_offline(workspace.to_path_buf(), Some(home), &roots)
}

/// Every file under `root`, with its bytes, as one sorted listing.
fn contents(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if let Ok(bytes) = fs::read(&path) {
                found.push((path, bytes));
            }
        }
    }
    found.sort();
    found
}

// Catches: the doctor command hiding a diagnostic still shown in interactive text.
#[test]
fn the_interactive_surface_and_the_command_render_one_diagnosis() {
    let scratch = scratch();
    let workspace = scratch.path();
    let home = home_in(workspace);
    let interactive = doctor::text(&observed(workspace));
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ego"))
        .args(["doctor", "--offline"])
        .current_dir(workspace)
        .env("EGO_HOME", &home)
        .env("HOME", &home)
        .env_remove("EGO_PROFILE")
        .env_remove("EGO_LOG")
        .output()
        .expect("run standalone doctor");
    let standalone = String::from_utf8(output.stdout).expect("doctor text");
    for id in [
        "skills.plugins.claude",
        "skills.plugins.codex",
        "skills.dynamic",
    ] {
        let diagnostic = interactive
            .lines()
            .find(|line| line.contains(id))
            .unwrap_or_else(|| panic!("interactive diagnosis is missing {id}: {interactive}"));
        assert!(
            standalone.lines().any(|line| line == diagnostic),
            "standalone diagnosis is missing {diagnostic}: {standalone}"
        );
    }
}

#[test]
fn width_bounded_text_preserves_every_non_whitespace_character() {
    let scratch = scratch();
    let snapshot = observed(scratch.path());
    let expected = doctor::text(&snapshot)
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();

    for width in [80, 60, 40] {
        let rendered = doctor::text_with_width(&snapshot, width);
        assert!(
            rendered
                .lines()
                .all(|line| ego_cli::render::line::cells(line) <= width),
            "doctor exceeded {width} cells:\n{rendered}"
        );
        assert_eq!(
            rendered
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect::<String>(),
            expected,
            "doctor lost information at width {width}"
        );
    }
}

#[test]
fn width_bounded_text_preserves_the_complete_health_snapshot() {
    let scratch = scratch();
    let snapshot = observed(scratch.path());
    let canonical = doctor::text(&snapshot);
    let compact = |text: &str| {
        text.chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>()
    };

    for width in [80, 60, 40] {
        let rendered = doctor::text_with_width(&snapshot, width);
        assert!(
            rendered
                .lines()
                .all(|line| ego_cli::render::line::cells(line) <= width),
            "doctor exceeded {width} cells:\n{rendered}"
        );
        assert_eq!(
            compact(&rendered),
            compact(&canonical),
            "doctor lost semantic characters at width {width}"
        );
    }
}

#[test]
fn every_section_is_named_even_when_it_had_nothing_to_say() {
    let scratch = scratch();
    let workspace = scratch.path();
    let rendered = doctor::text(&observed(workspace));

    for section in HealthSection::ORDER {
        assert!(
            rendered
                .lines()
                .any(|line| line == format!("{}\tok", section.label())
                    || line.starts_with(&format!("{}\t", section.label()))),
            "the {} section is missing from:\n{rendered}",
            section.label(),
        );
    }
}

#[test]
fn the_sections_come_out_in_the_order_the_projection_fixes() {
    let scratch = scratch();
    let workspace = scratch.path();
    let snapshot = observed(workspace);

    let order: Vec<HealthSection> = snapshot
        .sections
        .iter()
        .map(|report| report.section)
        .collect();
    assert_eq!(
        order,
        HealthSection::ORDER.to_vec(),
        "doctor's output order is the projection's, not the probe list's",
    );
}

#[test]
fn two_readings_of_one_unchanged_workspace_say_the_same_thing() {
    let scratch = scratch();
    let workspace = scratch.path();
    let first = doctor::text(&observed(workspace));
    let second = doctor::text(&observed(workspace));

    assert_eq!(
        first, second,
        "a diagnosis that changes with nothing else changing cannot be diffed",
    );
}

#[test]
fn the_json_rendering_carries_the_version_and_every_section() {
    let scratch = scratch();
    let workspace = scratch.path();
    let snapshot = observed(workspace);
    let rendered = doctor::render(&snapshot, true).expect("the snapshot serializes");
    let parsed: serde_json::Value = serde_json::from_str(&rendered).expect("it is one JSON object");

    assert_eq!(
        parsed["v"],
        serde_json::json!(ego_core::health::HEALTH_SNAPSHOT_VERSION),
        "a consumer keys off the version before anything else",
    );
    let sections = parsed["sections"]
        .as_array()
        .expect("sections is an array")
        .iter()
        .map(|section| section["section"].as_str().expect("a section label"))
        .collect::<Vec<_>>();
    assert_eq!(
        sections,
        HealthSection::ORDER
            .iter()
            .map(|section| section.label())
            .collect::<Vec<_>>(),
        "the JSON carries the same nine sections in the same order as the text",
    );
    assert!(
        !rendered.contains('\n'),
        "`--json` is one line on a protocol-clean stdout",
    );
}

#[test]
fn a_warning_or_an_unchecked_fact_is_visible_and_still_exits_zero() {
    let scratch = scratch();
    let workspace = scratch.path();
    // macOS defaults to Adaptive, which refuses a workspace inside `$TMPDIR`
    // (where `tempdir` puts it) and doctor reports that refusal as an error.
    // Doctor runs in this process, so the sandbox is chosen by its config.
    fs::write(
        home_in(workspace).join("config.toml"),
        "sandbox = \"workspace\"\n",
    )
    .expect("the scratch config is writable");
    let snapshot = observed(workspace);

    // An empty workspace has no credentials and no measured sandbox, so it
    // reaches this assertion with `not_checked` items in it by construction.
    assert!(
        snapshot
            .items()
            .any(|item| item.status == HealthStatus::NotChecked),
        "an empty workspace has facts doctor refuses to establish",
    );
    assert!(
        snapshot.status() < HealthStatus::Error,
        "nothing an empty workspace reports is an operational error",
    );
    assert_eq!(
        snapshot.exit_code(),
        0,
        "a missing optional credential must not fail an otherwise valid install",
    );
}

#[test]
fn the_facts_doctor_will_not_establish_are_named_rather_than_claimed_healthy() {
    let scratch = scratch();
    let workspace = scratch.path();
    let snapshot = observed(workspace);

    for (section, probe) in [
        (HealthSection::Sandbox, "sandbox.capabilities"),
        (HealthSection::Catalogue, "catalogue.snapshot"),
    ] {
        let report = snapshot
            .sections
            .iter()
            .find(|report| report.section == section)
            .expect("the section is present");
        let item = report
            .items
            .iter()
            .find(|item| item.id.probe == probe)
            .unwrap_or_else(|| panic!("{probe} is reported"));
        assert_eq!(
            item.status,
            HealthStatus::NotChecked,
            "{probe} must not read as healthy: doctor never established it",
        );
        assert!(
            item.remediation.is_some(),
            "{probe} must name the command that would establish it",
        );
    }
}

#[test]
fn the_acp_section_publishes_what_a_host_would_actually_read() {
    let scratch = scratch();
    let workspace = scratch.path();
    let snapshot = observed(workspace);

    let report = snapshot
        .sections
        .iter()
        .find(|report| report.section == HealthSection::Acp)
        .expect("the ACP section is present");
    let advertised = ego_acp_durable::serve::durable_advertisement();
    let extensions = advertised
        .meta
        .iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.strip_prefix("it.straus.ego/")?.to_owned(), value)))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert!(
        !extensions.is_empty(),
        "this build advertises it.straus.ego extensions"
    );

    // Story 092's defect, made local: TUICommander could not reach
    // `_it.straus.ego/pause` because it expected two entries where ego publishes one,
    // and no ego surface said which. This is the surface that says it.
    for name in extensions.keys() {
        assert!(
            report
                .items
                .iter()
                .any(|item| item.id.subject.as_deref() == Some(name.as_str())),
            "the {name} extension is advertised but doctor does not report it",
        );
    }
    assert_eq!(
        report
            .items
            .iter()
            .filter(|item| item.id.probe == "acp.extension")
            .count(),
        extensions.len(),
        "doctor must report exactly the extensions the initialize answer carries",
    );
}

#[test]
fn observing_a_workspace_leaves_every_byte_of_it_alone() {
    let scratch = scratch();
    let workspace = scratch.path();
    fs::write(workspace.join("AGENTS.md"), b"be honest\n").expect("the fixture is writable");
    fs::create_dir_all(workspace.join(".ego")).expect("the session directory is creatable");

    let before = contents(workspace);
    let _ = observed(workspace);
    let after = contents(workspace);

    assert_eq!(
        before.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        after.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        "doctor created or removed a file",
    );
    assert_eq!(before, after, "doctor rewrote a file it was only reading");
}

#[test]
fn a_detail_may_name_a_visible_root_and_nothing_else_on_the_machine() {
    let scratch = scratch();
    let workspace = scratch.path();
    let home = home_in(workspace);
    let roots = doctor::visible_roots(workspace, Some(&home));

    for admitted in [
        workspace.join("config.toml"),
        home.join("auth.json"),
        PathBuf::from("/etc/ego/config.toml"),
    ] {
        ego_core::health::HealthDetail::sanitized("probe", admitted.display().to_string(), &roots)
            .unwrap_or_else(|_| panic!("{} is inside a visible root", admitted.display()));
    }
    // The case the redaction rule exists for: a path an operator would paste
    // into a public issue without noticing what it says about their machine.
    ego_cli::doctor::visible_roots(workspace, Some(&home));
    ego_core::health::HealthDetail::sanitized("probe", PRIVATE_MACHINE_PATH, &roots)
        .expect_err("a path outside every visible root must be refused, not printed");
}

#[test]
fn unsupported_foreign_plugin_roots_are_not_silently_reported_as_supported() {
    // Catches: a healthy standalone catalogue hides unsupported foreign sources.
    let scratch = scratch();
    let snapshot = observed(scratch.path());
    let text = doctor::text(&snapshot);
    for id in [
        "skills.plugins.claude",
        "skills.plugins.codex",
        "skills.dynamic",
    ] {
        assert!(text.contains(id), "missing source diagnostic: {id}");
    }
    assert!(text.contains("installed caches are not admitted"));
    assert!(text.contains("not_checked"));
}

/// A filesystem read that never completes must not suppress the whole diagnosis.
#[cfg(unix)]
#[test]
fn blocked_session_log_does_not_hide_other_doctor_sections() {
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::Duration;

    let scratch = scratch();
    let workspace = scratch.path().to_path_buf();
    let home = home_in(&workspace);
    let session = home.join("sessions/00000000-0000-7000-8000-000000000001");
    fs::create_dir_all(&session).expect("session directory");
    let log = session.join("events.jsonl");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&log)
            .status()
            .expect("mkfifo")
            .success()
    );
    // A real OS pipe, held open without bytes: JsonlStore's read cannot finish.
    let mut release = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&log)
        .expect("open FIFO");
    let roots = doctor::visible_roots(&workspace, Some(&home));
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = doctor::snapshot_offline(workspace, Some(home), &roots);
        let _ = send.send(result);
    });
    let result = receive.recv_timeout(Duration::from_secs(4));
    // Release even the pre-fix reader before asserting, so RED leaves no worker.
    release
        .write_all(b"invalid session header\n")
        .expect("release read");
    drop(release);
    worker.join().expect("snapshot did not panic");
    let snapshot = result.expect("blocked session replay must not block the doctor snapshot");
    assert_eq!(snapshot.sections.len(), 9);
    let sessions = snapshot
        .sections
        .iter()
        .find(|section| section.section == HealthSection::SessionStore)
        .expect("session section");
    assert_eq!(sessions.status(), HealthStatus::Error);
    assert!(doctor::text(&snapshot).contains("timed out"));
    let json: serde_json::Value =
        serde_json::from_str(&doctor::render(&snapshot, true).expect("JSON"))
            .expect("snapshot JSON");
    assert_eq!(json["sections"].as_array().expect("sections").len(), 9);
}

#[cfg(unix)]
#[test]
fn timed_out_doctor_does_not_claim_schema_validation_failed() {
    let scratch = scratch();
    let workspace = scratch.path();
    let home = home_in(workspace);
    let session = home.join("sessions/00000000-0000-7000-8000-000000000001");
    fs::create_dir_all(&session).expect("session directory");
    let log = session.join("events.jsonl");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&log)
            .status()
            .expect("mkfifo")
            .success()
    );
    // Real reads stay blocked until each child exits, not until a mock replies.
    let _keep_open = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&log)
        .expect("open FIFO");
    for json in [false, true] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ego"));
        command
            .arg("doctor")
            .current_dir(workspace)
            .env("EGO_HOME", &home)
            .env("HOME", &home)
            .env_remove("EGO_PROFILE")
            .env_remove("EGO_LOG");
        if json {
            command.arg("--json");
        }
        let output = command.output().expect("run doctor");
        assert_eq!(output.status.code(), Some(1), "json={json}");
        let stdout = String::from_utf8(output.stdout).expect("snapshot UTF-8");
        let stderr = String::from_utf8(output.stderr).expect("diagnostic UTF-8");
        assert!(stdout.contains("timed out"), "json={json}: {stdout}");
        if json {
            let snapshot: serde_json::Value =
                serde_json::from_str(&stdout).expect("protocol-clean JSON snapshot");
            assert_eq!(snapshot["v"], 1);
            assert_eq!(snapshot["sections"].as_array().expect("sections").len(), 9);
        }
        assert!(
            !stderr.contains("schema"),
            "doctor timeout falsely diagnosed as schema failure: {stderr}"
        );
        assert!(
            stderr.contains("the task did not complete successfully"),
            "missing honest task-failure diagnostic: {stderr}"
        );
    }
}

/// Catches: doctor counts a skill the owner's `[skills]` list hides, so it reports a
/// catalogue no run would use.
#[test]
fn doctor_counts_the_catalogue_a_run_would_use() {
    let scratch = scratch();
    let workspace = scratch.path();
    let home = home_in(workspace);
    for name in ["shown-one", "hidden-one"] {
        let directory = home.join("skills").join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Fixture.\n---\nBody.\n"),
        )
        .unwrap();
    }
    let admitted = |home: &Path| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ego"))
            .arg("doctor")
            .current_dir(workspace)
            .env("EGO_HOME", home)
            .env("HOME", home)
            .env_remove("EGO_PROFILE")
            .env_remove("EGO_LOG")
            .output()
            .expect("run doctor");
        let text = String::from_utf8(output.stdout).expect("snapshot UTF-8");
        text.split("skill(s) admitted")
            .next()
            .and_then(|head| head.split_whitespace().last().map(str::to_owned))
            .unwrap_or_else(|| panic!("no catalogue line: {text}"))
    };
    // The bundled context skill is always admitted: two fixtures make three.
    assert_eq!(admitted(&home), "3");
    fs::write(
        home.join("config.toml"),
        "[skills]\noff = [\"hidden-one\"]\n",
    )
    .unwrap();
    assert_eq!(admitted(&home), "2");
}

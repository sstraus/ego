use super::*;

// Catches: the selected CI profile enables only some of one-shot resume,
// queue refusal, and publication under the configured artifact root.
#[test]
fn ci_profile_keeps_tty_resume_headless_and_refuses_queue() {
    let fixture = Fixture::with_plan(Plan {
        completions: vec![
            Reply::Sse(costing(CI_RESULT, 11, 5)),
            Reply::Sse(costing("CI-RESUMED", 11, 5)),
        ],
        ..Plan::default()
    });
    let started = fixture.run_ci("jsonl");
    assert_eq!(started.code, Some(0), "{}", started.stderr);
    assert_eq!(fixture.sanitized_bundles().len(), 1);

    let resume = || {
        Ego::at(&fixture.home, &fixture.workspace, Some(&fixture.stub))
            .subcommand("resume")
            .env("EGO_PROFILE", "ci")
            .args([
                support::FIXTURE_SESSION_ID,
                "--instructions",
                "ci-instructions.md",
                "--thinking",
                "off",
                "ci resume task",
            ])
    };
    let queued = resume().args(["--queue"]).run();
    assert_eq!(queued.code, Some(2), "{}", queued.stderr);
    assert!(
        queued
            .stderr
            .contains("--queue cannot be combined with profile 'ci'"),
        "{}",
        queued.stderr
    );
    assert_eq!(fixture.stub.generations().len(), 1);
    assert_eq!(fixture.sanitized_bundles().len(), 1);

    // Both streams are terminals and no output format forces a one-shot seat.
    let resumed = resume().run_pty_to_exit();
    assert_eq!(
        resumed.code,
        Some(0),
        "{}\n{}",
        resumed.stdout,
        resumed.stderr
    );
    assert!(resumed.stdout.contains("CI-RESUMED"), "{}", resumed.stdout);
    assert_eq!(fixture.sanitized_bundles().len(), 2);
}

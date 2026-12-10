use super::{CONFIG, FIXTURE_SESSION_ID, Places, Plan, Reply, Stub, queued, support, user_texts};

// Catches: the queue looking up or leasing a store relative to the process
// directory when ordinary resume uses the workspace selected by -C.
#[test]
fn queued_and_plain_resume_share_the_workspace_relative_session_store() {
    let places = Places::new();
    let stub = Stub::start(Plan {
        completions: ["First.", "Second.", "Third."]
            .into_iter()
            .map(|reply| Reply::Sse(support::text(reply)))
            .collect(),
        ..Plan::default()
    });
    places.file("project/.keep", "");
    places.ego(&stub).home_file("config.toml", CONFIG);
    let location = ["-C", "project", "--session-dir", "local-sessions"];
    let ego = || places.ego(&stub).platform_sandbox().args(location);
    let first = ego()
        .args(["--session-id", FIXTURE_SESSION_ID, "Begin"])
        .run();
    assert_eq!(first.code, Some(0), "initial run: {}", first.stderr);
    let plain = ego()
        .subcommand("resume")
        .args([FIXTURE_SESSION_ID, "Plain follow-up"])
        .run();
    assert_eq!(plain.code, Some(0), "ordinary resume: {}", plain.stderr);

    let result = queued(&places, &stub, &location, "Queued follow-up").finish();
    assert_eq!(result.code, Some(0), "queued resume: {}", result.stderr);
    let generations = stub.generations();
    assert_eq!(generations.len(), 3);
    let history = user_texts(&generations[2]);
    for prompt in ["Begin", "Plain follow-up", "Queued follow-up"] {
        assert!(history.iter().any(|text| text == prompt), "{history:?}");
    }

    let launch_dir = places.workspace_path();
    assert!(
        launch_dir
            .join("project/local-sessions")
            .join(FIXTURE_SESSION_ID)
            .join("queue")
            .is_file(),
        "the queue lease belongs beside the resumed session"
    );
    assert!(!launch_dir.join("local-sessions").exists());
}

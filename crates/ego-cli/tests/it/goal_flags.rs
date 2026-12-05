//! Goal admission is bounded by the normal run controls, not by an evaluator.

use crate::support::{self, Places, Plan, Reply, Stub, text};
use ego_cli::cli::{self, Invocation};

fn parse(args: &[&str]) -> Result<Invocation, cli::UsageError> {
    cli::parse(
        std::iter::once("ego")
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect(),
    )
}

#[test]
fn goal_flags_accept_budget_and_reject_retired_evaluator() {
    for prefix in [
        vec!["run"],
        vec!["resume", support::FIXTURE_SESSION_ID],
        vec!["continue", support::FIXTURE_SESSION_ID],
        vec![],
    ] {
        let mut retired = prefix.clone();
        retired.extend(["--goal-check-command", r#"["checker"]"#, "Check it"]);
        assert!(parse(&retired).is_err());
        let mut argv = prefix;
        argv.extend(["--goal-turns", "3", "Check it"]);
        match parse(&argv).unwrap() {
            Invocation::Run(args) | Invocation::Resume(args) | Invocation::Interactive(args) => {
                assert_eq!(args.goal_turns, Some(3))
            }
            other => panic!("unexpected invocation: {other:?}"),
        }
    }
}

#[test]
fn goal_budget_bounds_ordinary_idle_without_second_engine_and_survives_resume() {
    let stub = Stub::start(Plan {
        completions: ["Initial reply", "One continuation", "Operator reply"]
            .into_iter()
            .map(|reply| Reply::Sse(text(reply)))
            .collect(),
        ..Plan::default()
    });
    let places = Places::new();
    let run = places
        .ego(&stub)
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "--goal",
            "Check the artifact",
            "--goal-turns",
            "1",
            "--output",
            "json",
            "Begin the goal",
        ])
        .run();
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.report()["goal"]["status"], "exhausted");
    assert_eq!(stub.generations().len(), 2);
    let resumed = places
        .ego(&stub)
        .subcommand("resume")
        .args([
            support::FIXTURE_SESSION_ID,
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--output",
            "json",
            "Inspect the artifact again",
        ])
        .run();
    assert_eq!(resumed.code, Some(0), "{}", resumed.stderr);
    assert_eq!(resumed.report()["goal"]["status"], "exhausted");
    assert_eq!(stub.generations().len(), 3);
}

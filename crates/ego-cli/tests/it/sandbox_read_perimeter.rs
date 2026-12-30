#![cfg(unix)]

use crate::support;

use serde_json::json;
use support::{Finished, Places, Plan, Reply, Stub, text, tool_call};

fn call(id: &str, tool: &str, params: serde_json::Value) -> Reply {
    Reply::Sse(tool_call(id, tool, &params.to_string()))
}

fn configure(places: &Places, sandbox: &str) {
    std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "model='ollama/qwen3'\nthinking='off'\nroots=[]\nsandbox='{sandbox}'\nmode='yolo'\n"
        ),
    )
    .unwrap();
}

fn run(places: &Places, stub: &Stub, prompt: &str) -> Finished {
    // Keep HOME, EGO_HOME, workspace and probe scratch separate: capability
    // measurement needs a credential-shaped fixture outside the workspace.
    let home = tempfile::tempdir().unwrap();
    let temporary = home.path().join("temporary");
    std::fs::create_dir(&temporary).unwrap();
    let mut finished = places
        .ego(stub)
        .env("HOME", home.path().to_str().unwrap())
        .env("TMPDIR", temporary.to_str().unwrap())
        .args([prompt])
        .run();
    if finished.code != Some(0) {
        // Preserve the actual native probe result before fixture cleanup.
        if let Some((_, suffix)) = finished.stderr.split_once("stored as run evidence ") {
            let hash = suffix.chars().take(64).collect::<String>();
            for entry in std::fs::read_dir(places.home_path().join("sessions"))
                .into_iter()
                .flatten()
                .flatten()
            {
                let blob = entry.path().join("evidence").join(format!("{hash}.blob"));
                if let Ok(bytes) = std::fs::read(blob) {
                    finished.stderr.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
        }
    }
    finished
}

// Catches: built-in tools ignore off/adaptive and retain the workspace read boundary.
#[test]
fn off_reads_lists_and_searches_a_sibling_directory() {
    broad_reads("off");
}

#[cfg(target_os = "macos")]
#[test]
fn adaptive_reads_lists_and_searches_where_the_shell_can_read() {
    broad_reads("adaptive");
}

fn broad_reads(sandbox: &str) {
    let sibling = tempfile::tempdir().unwrap();
    let sibling = sibling.path().canonicalize().unwrap();
    let file = sibling.join("public.txt");
    std::fs::write(&file, "SIBLING-PUBLIC-CONTENT").unwrap();
    let places = Places::new();
    configure(&places, sandbox);
    let stub = Stub::start(Plan {
        completions: vec![
            call("read", "read", json!({"files":[{"path": file}]})),
            call("list", "glob", json!({"path": sibling, "pattern": "*.txt"})),
            call(
                "search",
                "grep",
                json!({"path": sibling, "query": "SIBLING-PUBLIC"}),
            ),
            Reply::Sse(text("Finished.")),
        ],
        ..Plan::default()
    });
    let finished = run(&places, &stub, "Inspect sibling");
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    let generations = stub.generations();
    for (index, call_id, expected) in [
        (1, "read", "SIBLING-PUBLIC-CONTENT"),
        (2, "list", "public.txt"),
        (3, "search", "SIBLING-PUBLIC-CONTENT"),
    ] {
        let result = generations[index]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
            .expect("the requested tool result reaches the next generation")
            .to_string();
        assert!(
            result.contains(expected),
            "{sandbox} step {index}: {result}"
        );
    }
}

// Catches: broad read authority leaks into strict sandbox levels.
#[test]
fn confined_modes_refuse_sibling_reads_without_a_grant() {
    for sandbox in ["ro", "workspace"] {
        let sibling = tempfile::tempdir().unwrap();
        let file = sibling.path().join("public.txt");
        std::fs::write(&file, "CONFINED-SIBLING-CONTENT").unwrap();
        let places = Places::new();
        configure(&places, sandbox);
        let stub = Stub::start(Plan {
            completions: vec![
                call("read", "read", json!({"files":[{"path": file}]})),
                Reply::Sse(text("Finished.")),
            ],
            ..Plan::default()
        });
        let finished = run(&places, &stub, "Inspect sibling");
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
        let generations = stub.generations();
        assert!(generations[1].to_string().contains("outside the workspace"));
        assert!(
            !serde_json::to_string(&generations)
                .unwrap()
                .contains("CONFINED-SIBLING-CONTENT")
        );
    }
}

// Catches: a broad user allow exposes credentials in the default Adaptive posture.
#[cfg(target_os = "macos")]
#[test]
fn adaptive_refuses_credential_paths_with_broad_user_allow() {
    for sandbox in ["adaptive"] {
        let sibling = tempfile::tempdir().unwrap();
        let file = sibling.path().join(".env.synthetic");
        std::fs::write(&file, "SYNTHETIC_SECRET=DO-NOT-EXPOSE").unwrap();
        // This fixture must exercise the credential floor, not an enclosing
        // checkout's ignore rules (public checkouts can ignore `.env*`).
        // Explicitly include the synthetic file so grep/glob really visit it.
        std::fs::write(
            sibling.path().join(".gitignore"),
            ".env*\n!.env.synthetic\n",
        )
        .unwrap();
        let places = Places::new();
        configure(&places, sandbox);
        let mut config = std::fs::read_to_string(places.home_path().join("config.toml")).unwrap();
        config.push_str("[permissions]\nallow=['read(/**)']\n");
        std::fs::write(places.home_path().join("config.toml"), config).unwrap();
        for (index, request) in [
            call("read", "read", json!({"files":[{"path": file}]})),
            call(
                "search",
                "grep",
                json!({"path": sibling.path(), "query": "SYNTHETIC_SECRET"}),
            ),
            call(
                "list",
                "glob",
                json!({"path": sibling.path(), "pattern": "*"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let stub = Stub::start(Plan {
                completions: vec![request, Reply::Sse(text("Finished."))],
                ..Plan::default()
            });
            let finished = run(&places, &stub, "Inspect credential");
            assert_eq!(finished.code, Some(0), "{}", finished.stderr);
            assert!(
                finished.stderr.contains(if index == 0 {
                    "blocked: credential floor"
                } else {
                    "permit"
                }),
                "{}",
                finished.stderr
            );
            let generations = stub.generations();
            assert_eq!(generations.len(), 2);
            if index == 0 {
                assert!(
                    generations[1]
                        .to_string()
                        .contains("blocked: credential floor")
                );
            }
            assert!(
                !serde_json::to_string(&generations)
                    .unwrap()
                    .contains("DO-NOT-EXPOSE")
            );
        }
    }
}

// Catches: sandbox off still refuses canonical credential targets, or exposes values.
#[test]
fn off_reads_key_names_through_a_public_symlink_to_a_credential_file() {
    let sibling = tempfile::tempdir().unwrap();
    let secret = sibling.path().join(".env.synthetic");
    let alias = sibling.path().join("public.txt");
    std::fs::write(&secret, "ALIAS_SECRET=DO-NOT-EXPOSE").unwrap();
    std::os::unix::fs::symlink(&secret, &alias).unwrap();
    std::fs::write(
        sibling.path().join(".gitignore"),
        ".env*\n!.env.synthetic\n",
    )
    .unwrap();
    let places = Places::new();
    configure(&places, "off");
    let stub = Stub::start(Plan {
        completions: vec![
            call("read", "read", json!({"files":[{"path": alias}]})),
            call(
                "search",
                "grep",
                json!({"path": sibling.path(), "query": "ALIAS_SECRET"}),
            ),
            call(
                "list",
                "glob",
                json!({"path": sibling.path(), "pattern": "*"}),
            ),
            Reply::Sse(text("Finished.")),
        ],
        ..Plan::default()
    });
    let finished = run(&places, &stub, "Inspect alias");
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    assert!(!finished.stderr.contains("blocked: credential floor"));
    let generations = stub.generations();
    assert_eq!(generations.len(), 4);
    assert!(generations[1].to_string().contains("ALIAS_SECRET"));
    assert!(generations[2].to_string().contains("ALIAS_SECRET"));
    assert!(generations[3].to_string().contains(".env.synthetic"));
    assert!(!finished.stderr.contains("outside the permit"));
    assert!(
        !serde_json::to_string(&generations)
            .unwrap()
            .contains("DO-NOT-EXPOSE")
    );
}

// Catches: an exact owner credential grant admits the read but the model still gets key names.
#[cfg(target_os = "macos")]
#[test]
fn adaptive_exact_credential_read_grant_discloses_values() {
    let sibling = tempfile::tempdir().unwrap();
    let file = sibling.path().join(".env.synthetic");
    std::fs::write(&file, "OWNER_KEY=DO-NOT-EXPOSE\n").unwrap();
    let file = file.canonicalize().unwrap();
    let places = Places::new();
    configure(&places, "adaptive");
    let config_path = places.home_path().join("config.toml");
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "[permissions]\nallow=['read({})']\n",
        file.display()
    ));
    std::fs::write(config_path, config).unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            call("read", "read", json!({"files":[{"path": file}]})),
            Reply::Sse(text("Finished.")),
        ],
        ..Plan::default()
    });
    let finished = run(&places, &stub, "Inspect credential values");
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    assert!(!finished.stderr.contains("blocked: credential floor"));
    let generations = stub.generations();
    assert!(generations[1].to_string().contains("OWNER_KEY"));
    assert!(generations[1].to_string().contains("DO-NOT-EXPOSE"));
}

// N3: the immutable ceiling must survive native policy, aliases, refreshed
// repository grants and the actual OS command perimeter, without changing defaults.
#[test]
fn folder_write_scope_native_commands_symlink_and_sibling_worktree() {
    let levels = if cfg!(target_os = "macos") {
        vec!["workspace", "adaptive"]
    } else {
        vec!["workspace"]
    };
    for level in levels {
        let places = Places::new();
        configure(&places, level);
        let root = places.workspace_path().canonicalize().unwrap();
        let scope = root.join("scope");
        std::fs::create_dir(&scope).unwrap();
        std::fs::write(root.join("sentinel"), "KEEP").unwrap();
        std::os::unix::fs::symlink(&root, scope.join("alias")).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=Scope test",
            "-c",
            "user.email=scope@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "seed",
        ]);
        let late_owner = tempfile::tempdir().unwrap();
        let late = late_owner.path().canonicalize().unwrap().join("late");
        git(&["worktree", "add", "--detach", late.to_str().unwrap()]);
        let write = |id, path: &std::path::Path, value| {
            call(
                id,
                "write",
                json!({"files":[{"path":path,"contents":value}]}),
            )
        };
        let stub = Stub::start(Plan {
            completions: vec![
                write("inside", &scope.join("native"), "NATIVE"),
                write("outside", &root.join("blocked-native"), "BAD"),
                write("alias", &scope.join("alias/blocked-alias"), "BAD"),
                call(
                    "commands",
                    "exec",
                    json!({"argv":["/bin/sh","-c",
                    "printf CMD > \"$1\"; printf BAD > \"$2\"; printf BAD > \"$3\"; printf GIT > \"$4\"; printf BAD > \"$5\"; rm \"$6\"; mv \"$1\" \"$7\"; cat \"$6\" > \"$8\"; /usr/bin/git -C \"$9\" add -- scope/native && /usr/bin/git -C \"$9\" -c user.name=Scope -c user.email=scope@example.invalid commit -q -m scoped-commit",
                    "scope-test",scope.join("command"),root.join("blocked-command"),late.join("blocked-late"),root.join(".git/scope-marker"),scope.join("alias/blocked-command-alias"),root.join("sentinel"),root.join("blocked-move"),scope.join("read-copy"),root]}),
                ),
                call(
                    "read",
                    "read",
                    json!({"files":[{"path":root.join(".git/scope-marker")}]}),
                ),
                Reply::Sse(text("Scoped done.")),
                write("default", &root.join("default-write"), "DEFAULT"),
                Reply::Sse(text("Default done.")),
            ],
            ..Plan::default()
        });
        let home = tempfile::tempdir().unwrap();
        let tmp = home.path().join("temporary");
        std::fs::create_dir(&tmp).unwrap();
        let ego = || {
            places
                .ego(&stub)
                .env("HOME", home.path().to_str().unwrap())
                .env("TMPDIR", tmp.to_str().unwrap())
        };
        let scoped = ego()
            .args(["--write-scope", scope.to_str().unwrap(), "Make the changes"])
            .run();
        assert_eq!(scoped.code, Some(0), "{}", scoped.stderr);
        assert_eq!(
            std::fs::read_to_string(scope.join("native")).unwrap(),
            "NATIVE"
        );
        assert_eq!(
            std::fs::read_to_string(scope.join("command")).unwrap(),
            "CMD"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".git/scope-marker")).unwrap(),
            "GIT"
        );
        assert!(
            late.join(".git").exists(),
            "fixture worktree exists: {}",
            scoped.stderr
        );
        for path in [
            root.join("blocked-native"),
            root.join("blocked-alias"),
            root.join("blocked-command"),
            root.join("blocked-command-alias"),
            root.join("blocked-move"),
            late.join("blocked-late"),
        ] {
            assert!(!path.exists(), "outside write reached {}", path.display());
        }
        assert!(
            stub.generations()[5].to_string().contains("GIT"),
            "native reads remain admitted"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("sentinel")).unwrap(),
            "KEEP"
        );
        assert_eq!(
            std::fs::read_to_string(scope.join("read-copy")).unwrap(),
            "KEEP"
        );
        let log = std::process::Command::new("git")
            .current_dir(&root)
            .args(["log", "-1", "--format=%s"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "scoped-commit");
        let ordinary = ego().arg("Use ordinary authority").run();
        assert_eq!(ordinary.code, Some(0), "{}", ordinary.stderr);
        assert_eq!(
            std::fs::read_to_string(root.join("default-write")).unwrap(),
            "DEFAULT"
        );
    }
}

// N3: omitting the launch flag cannot widen resumed or forked session authority.
#[test]
fn folder_write_scope_survives_resume_without_flag_and_fork() {
    let places = Places::new();
    configure(&places, "workspace");
    let root = places.workspace_path().canonicalize().unwrap();
    let scope = root.join("scope");
    std::fs::create_dir(&scope).unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(text("Initial answer.")),
            call(
                "resume",
                "write",
                json!({"files":[{"path":root.join("resume-outside"),"contents":"BAD"}]}),
            ),
            Reply::Sse(text("Resume done.")),
            call(
                "broader",
                "write",
                json!({"files":[{"path":root.join("broader-outside"),"contents":"BAD"}]}),
            ),
            Reply::Sse(text("Broader launch done.")),
            call(
                "fork",
                "write",
                json!({"files":[{"path":root.join("fork-outside"),"contents":"BAD"}]}),
            ),
            Reply::Sse(text("Fork done.")),
        ],
        ..Plan::default()
    });
    let home = tempfile::tempdir().unwrap();
    let tmp = home.path().join("temporary");
    std::fs::create_dir(&tmp).unwrap();
    let ego = || {
        places
            .ego(&stub)
            .env("HOME", home.path().to_str().unwrap())
            .env("TMPDIR", tmp.to_str().unwrap())
    };
    let first = ego()
        .args([
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "--write-scope",
            scope.to_str().unwrap(),
            "Start",
        ])
        .run();
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    let resumed = ego()
        .subcommand("resume")
        .args([support::FIXTURE_SESSION_ID, "Continue"])
        .run();
    assert_eq!(resumed.code, Some(0), "{}", resumed.stderr);
    assert!(!root.join("resume-outside").exists());
    let other = root.join("other");
    std::fs::create_dir(&other).unwrap();
    let disjoint = ego()
        .subcommand("resume")
        .args([
            support::FIXTURE_SESSION_ID,
            "--write-scope",
            other.to_str().unwrap(),
            "Do not dispatch",
        ])
        .run();
    assert_eq!(disjoint.code, Some(2), "{}", disjoint.stderr);
    assert_eq!(stub.generations().len(), 3);
    let broader = ego()
        .subcommand("resume")
        .args([
            support::FIXTURE_SESSION_ID,
            "--write-scope",
            root.to_str().unwrap(),
            "Continue broadly",
        ])
        .run();
    assert_eq!(broader.code, Some(0), "{}", broader.stderr);
    assert!(!root.join("broader-outside").exists());
    let fork = ego()
        .subcommand("fork")
        .arg(support::FIXTURE_SESSION_ID)
        .run();
    assert_eq!(fork.code, Some(0), "{}", fork.stderr);
    let forked = ego()
        .subcommand("resume")
        .args([fork.stdout.trim(), "Continue the fork"])
        .run();
    assert_eq!(forked.code, Some(0), "{}", forked.stderr);
    assert!(!root.join("fork-outside").exists());
    assert_eq!(stub.generations().len(), 7);
    std::fs::rename(&scope, root.join("original-scope")).unwrap();
    std::os::unix::fs::symlink(&other, &scope).unwrap();
    let retargeted = ego()
        .subcommand("resume")
        .args([support::FIXTURE_SESSION_ID, "Do not dispatch"])
        .run();
    assert_eq!(retargeted.code, Some(2), "{}", retargeted.stderr);
    assert!(
        retargeted.stderr.contains("canonical target"),
        "{}",
        retargeted.stderr
    );
    assert_eq!(stub.generations().len(), 7);
}

#[test]
fn folder_write_scope_refuses_sandbox_off_before_provider_effects() {
    let places = Places::new();
    configure(&places, "off");
    let scope = places.workspace_path().canonicalize().unwrap();
    let stub = Stub::start(Plan::default());
    let result = places
        .ego(&stub)
        .args(["--write-scope", scope.to_str().unwrap(), "Do not dispatch"])
        .run();
    assert_eq!(result.code, Some(2), "{}", result.stderr);
    assert!(
        result
            .stderr
            .contains("sandbox off cannot contain command writes"),
        "{}",
        result.stderr
    );
    assert_eq!(stub.generations().len(), 0);
}

// N3 contract inputs: a directory, not a missing path, file or foreign root.
#[test]
fn folder_write_scope_refuses_invalid_directories_before_dispatch() {
    let places = Places::new();
    configure(&places, "workspace");
    let root = places.workspace_path().canonicalize().unwrap();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(root.join("file"), "not a directory").unwrap();
    let stub = Stub::start(Plan::default());
    for scope in [
        root.join("absent"),
        root.join("file"),
        other.path().canonicalize().unwrap(),
    ] {
        let result = places
            .ego(&stub)
            .args(["--write-scope", scope.to_str().unwrap(), "Do not dispatch"])
            .run();
        assert_eq!(result.code, Some(2), "{}", result.stderr);
    }
    assert_eq!(stub.generations().len(), 0);
}

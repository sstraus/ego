use std::process::Command;

// Catches: config prints stored values while doctor omits or redacts admitted roots.
#[test]
fn effective_perimeter_is_shared_without_widening_doctor_redaction() {
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    let home = scratch.path().join("ego-home");
    let extra = scratch.path().join("admitted root");
    for path in [&workspace, &home, &extra] {
        std::fs::create_dir(path).unwrap();
    }
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[profile.inspect]\nsandbox = 'ro'\nroots = [{{path = '{}', access = 'read'}}]\n",
            extra.display()
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ego"))
            .args(args)
            .current_dir(&workspace)
            .env("EGO_HOME", &home)
            .env("EGO_PROFILE", "inspect")
            .env_remove("EGO_MODEL")
            .output()
            .unwrap()
    };
    let config = run(&["config", "ls", "--effective"]);
    assert!(
        config.status.success(),
        "{}",
        String::from_utf8_lossy(&config.stderr)
    );
    let block = String::from_utf8(config.stdout).unwrap();
    assert!(block.starts_with("perimeter:\n"));
    // Text fields escape backslash, so a Windows path shows its separators doubled.
    let field = |path: &std::path::Path| {
        path.canonicalize()
            .unwrap()
            .display()
            .to_string()
            .replace('\\', "\\\\")
    };
    assert!(block.contains(&format!("workspace\t{}", field(&workspace))));
    assert!(block.contains(&format!("root\t{}\tread\tuser", field(&extra))));
    assert!(block.contains("sandbox\tro\tuser"));
    assert!(block.contains("capabilities\tnot_checked"));
    assert!(block.contains("network\tonline"));
    let doctor = run(&["doctor"]);
    assert!(
        String::from_utf8(doctor.stdout)
            .unwrap()
            .contains(block.trim_end())
    );
    let json = run(&["config", "ls", "--effective", "--json"]);
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["capabilities"], "not_checked");
    assert_eq!(
        value["capabilities_reason"],
        "no completed backend measurement is available; inspection does not run probes"
    );
    assert!(value.get("probe_evidence").is_none());
    assert_eq!(value["sandbox"], "ro");
    assert_eq!(value["roots"][0]["source"], "user");
    let visible = ego_cli::doctor::visible_roots(&workspace, Some(&home));
    assert!(
        ego_core::health::HealthDetail::sanitized(
            "other.diagnostic",
            extra.to_string_lossy(),
            &visible
        )
        .is_err(),
        "the perimeter exception must not admit paths for other diagnostics"
    );
}

// Catches: /config perimeter is sent to the model or accepts unknown subcommands.
#[test]
fn slash_perimeter_is_local_and_rejects_unknown_arguments() {
    use ego_cli::repl::actions::{ActionId, ActionRegistry, Dispatch, InputOrigin};
    let registry = ActionRegistry::final_surface();
    assert!(matches!(
        registry.classify(registry.submit("/config", InputOrigin::Typed)),
        Dispatch::Action(ActionId::Config)
    ));
    assert!(
        matches!(registry.classify(registry.submit("/config set mode 'plan'", InputOrigin::Typed)), Dispatch::Config(arguments) if arguments == "set mode 'plan'")
    );
    assert!(matches!(
        registry.classify(registry.submit("/config set mode 'plan'", InputOrigin::BracketedPaste)),
        Dispatch::Prompt
    ));
    assert!(matches!(
        registry.classify(registry.submit("/config perimeter", InputOrigin::Typed)),
        Dispatch::Config(arguments) if arguments == "perimeter"
    ));
    assert!(matches!(
        registry.classify(registry.submit("/config unknown", InputOrigin::Typed)),
        Dispatch::Refused { .. }
    ));
}

// Catches: inspection reconstructs an online/default run instead of projecting the live session.
#[test]
fn session_perimeter_retains_offline_confinement_and_canonical_roots() {
    use ego_core::config::{ConfigLayer, Source, Trust, resolve};
    use ego_core::permit::{CanonPath, Confinement, RunConfinement};
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().canonicalize().unwrap();
    let layer = ConfigLayer::parse(Source::User, "sandbox = 'ro'").unwrap();
    let effective = resolve(&[layer], Trust::Untrusted, None).unwrap();
    let confinement =
        RunConfinement::new(Confinement::Ro, true, CanonPath::new(&workspace)).unwrap();
    let perimeter = ego_cli::perimeter::Perimeter::session(&confinement, &effective, &[]);
    let block = perimeter.text();
    assert!(block.contains("sandbox\tro\tuser"));
    assert!(block.contains("network\toffline\tinvocation"));
    assert!(block.contains("roots\tnone\tdefault"));
    assert!(
        ego_cli::doctor::observed_session(workspace, 1000, &perimeter)
            .contains("network  offline  invocation")
    );
}

// Catches: a journal read error is reported as an absent approval and suggests
// deleting a valid grant; either failure must still leave the root unadmitted.
#[test]
fn receipt_journal_errors_are_not_reported_as_missing_approvals() {
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    let home = scratch.path().join("ego-home");
    let extra = scratch.path().join("external");
    let store = home.join("sessions");
    let session = "00000000-0000-4000-8000-000000000001";
    let journal = store.join(session);
    let temp = scratch.path().join("tmp");
    for path in [&workspace, &home, &extra, &journal, &temp] {
        std::fs::create_dir_all(path).unwrap();
    }
    let config = format!(
        "sandbox = 'ro'\nroots = [{{path = '{}', access = 'read-write', consent = {{revision = '00000000-0000-4000-8000-000000000002', session = '{session}', store = '{}'}}}}]\n",
        extra.display(),
        store.display(),
    );
    std::fs::write(home.join("config.toml"), &config).unwrap();
    let log = journal.join("events.jsonl");
    for (codec, verification_failed) in [
        (Some(serde_json::json!(999)), true),
        (None, true),
        (Some(serde_json::json!(12)), false),
        (
            Some(serde_json::json!(
                "PRIVATE_JOURNAL_SENTINEL\u{1b}[31m\u{202e}"
            )),
            true,
        ),
    ] {
        if let Some(codec) = &codec {
            // A header needs no checksum. No approval has been committed in this journal.
            let header = serde_json::json!({
                "v": codec,
                "session": session,
                "created": 0,
                "workspace_root": workspace,
            });
            std::fs::write(&log, format!("{header}\n")).unwrap();
        } else {
            std::fs::remove_file(&log).unwrap();
        }
        let output = Command::new(env!("CARGO_BIN_EXE_ego"))
            .args(["config", "ls", "--effective", "--json"])
            .current_dir(&workspace)
            .env("EGO_HOME", &home)
            .env("TMPDIR", &temp)
            .env_remove("EGO_PROFILE")
            .env_remove("EGO_MODEL")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "codec {codec:?}: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        for bytes in [&output.stdout, &output.stderr] {
            assert!(
                !String::from_utf8_lossy(bytes).contains("PRIVATE_JOURNAL_SENTINEL"),
                "receipt diagnostics exposed a journal value",
            );
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            value["roots"].as_array().unwrap().is_empty(),
            "an unverified root was admitted for codec {codec:?}: {value}",
        );
        let warnings = value["warnings"].as_array().unwrap();
        let note = warnings
            .iter()
            .filter_map(serde_json::Value::as_str)
            .find(|note| note.contains("configured root"))
            .expect("a skipped receipt root must be reported");
        assert!(note.contains("no access granted"), "{note}");
        if verification_failed {
            assert!(
                note.contains("receipt journal could not be verified"),
                "{note}"
            );
            assert!(!note.contains("no matching committed receipt"), "{note}");
            assert!(!note.contains("ego roots rm"), "{note}");
            if codec.as_ref().and_then(serde_json::Value::as_u64) == Some(999) {
                assert!(note.contains("999"), "the codec error was lost: {note}");
            }
        } else {
            assert!(note.contains("no matching committed receipt"), "{note}");
            assert!(note.contains("ego roots rm"), "{note}");
        }
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml")).unwrap(),
            config
        );
    }
}

// Story 966-97ad. Catches: a configured root that no longer exists aborts the
// perimeter views, so the user cannot even run `ego doctor` to see what is wrong.
#[test]
fn a_missing_configured_root_is_reported_and_never_stops_the_perimeter_views() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("ego-home");
    std::fs::create_dir(&home).unwrap();
    // Keep the workspace outside the adaptive temporary-directory control floor.
    let temp = scratch.path().join("tmp");
    std::fs::create_dir(&temp).unwrap();
    // A missing leaf under an existing parent is a valid exact file grant
    // (story 954); a missing parent still cannot be admitted.
    let missing = scratch.path().join("gone-root").join("child");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[profile.inspect]\nroots = [{{path = '{}', access = 'read-write'}}]\n",
            missing.display()
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ego"))
            .args(args)
            .current_dir(scratch.path())
            .env("EGO_HOME", &home)
            .env("TMPDIR", &temp)
            .env("EGO_PROFILE", "inspect")
            .env_remove("EGO_MODEL")
            .output()
            .unwrap()
    };
    let inspection = run(&["config", "ls", "--effective"]);
    let text = String::from_utf8_lossy(&inspection.stdout).into_owned()
        + &String::from_utf8_lossy(&inspection.stderr);
    assert!(inspection.status.success(), "{text}");
    assert!(
        text.contains("does not exist") || text.contains("cannot be resolved"),
        "the skipped root is not reported: {text}"
    );
    assert!(text.contains("no access granted"), "{text}");
    let doctor = run(&["doctor", "--json"]);
    let output = String::from_utf8_lossy(&doctor.stdout).into_owned();
    assert!(
        !output.contains("could not be resolved or admitted"),
        "doctor still fails on the missing root: {output}"
    );
}

// Catches: a canonical alias loses its read-only access or workspace overlap warning.
#[cfg(unix)]
#[test]
fn overlapping_roots_admit_read_nesting_and_warn_on_workspace_overlap() {
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    let home = scratch.path().join("ego-home");
    let nested = workspace.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir(&home).unwrap();
    let alias = scratch.path().join("alias");
    std::os::unix::fs::symlink(&nested, &alias).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_ego"))
            .args(["config", "ls", "--effective", "--json"])
            .current_dir(&workspace)
            .env("EGO_HOME", &home)
            // Adaptive refuses a workspace inside `$TMPDIR`, where `tempdir` puts it.
            .env("TMPDIR", scratch.path().join("tmp"))
            .env("EGO_PROFILE", "inspect")
            .env_remove("EGO_MODEL")
            .output()
            .unwrap()
    };
    let config = |access| {
        format!(
            "[profile.inspect]\nroots=[{{path='{}',access='read-write'}},{{path='{}',access='{access}'}}]\n",
            workspace.display(),
            alias.display()
        )
    };
    std::fs::write(home.join("config.toml"), config("read")).unwrap();
    let output = run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value["roots"][1]["path"],
        nested.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(value["roots"][1]["access"], "read");
    std::fs::write(home.join("config.toml"), config("read-write")).unwrap();
    let output = run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("overlaps the workspace"))
    );
    assert_eq!(
        value["roots"][1]["path"],
        nested.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(value["roots"][1]["access"], "read-write");
}

// Catches: session inspection hides a real measurement or substitutes the mechanism's promised caps.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn session_perimeter_projects_existing_probe_evidence_without_remeasuring() {
    use ego_core::config::{Trust, resolve};
    use ego_core::event::id::SessionId;
    use ego_core::permit::{CanonPath, Confinement, ExecCaps, ExecObservation, RunConfinement};
    use ego_core::turn::CancelToken;
    use ego_tools::exec::{ExecLimits, ExecRunConfig, HttpCallTimeout, RunEffectPorts};
    use ego_tools::http::SystemResolver;
    use ego_tools::store::SessionEvidenceStore;
    use std::sync::Arc;

    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let workspace = workspace.canonicalize().unwrap();
    let confinement =
        RunConfinement::new(Confinement::Ro, false, CanonPath::new(&workspace)).unwrap();
    let effective = resolve(&[], Trust::Untrusted, None).unwrap();
    let evidence =
        SessionEvidenceStore::open(scratch.path(), SessionId::new(), 1024 * 1024).unwrap();
    let config = ExecRunConfig::new(
        confinement.clone(),
        evidence,
        CancelToken::new(),
        ExecLimits::default(),
        HttpCallTimeout::default(),
        None,
        Arc::new(SystemResolver::new()),
    );
    let (observation, transcript) = RunEffectPorts::observe(&config).await.unwrap();
    let transcript =
        transcript.expect("the real paired suite must retain its measurement transcript");
    let perimeter = ego_cli::perimeter::Perimeter::session(&confinement, &effective, &[])
        .with_execution_observation(&observation, Some(&transcript));
    let value = serde_json::to_value(&perimeter).unwrap();
    assert_eq!(
        value["capabilities"],
        serde_json::to_value(observation.capabilities()).unwrap()
    );
    assert_eq!(value["backend"], observation.backend().name());
    assert_eq!(
        value["probe_evidence"],
        serde_json::to_value(&transcript).unwrap()
    );
    assert!(value.get("capabilities_reason").is_none());
    assert!(!perimeter.text().contains("not_checked"));
    let doctor = ego_cli::doctor::observed_session(workspace.clone(), 1000, &perimeter);
    assert!(
        doctor.contains("the existing execution backend measurement"),
        "{doctor}"
    );
    assert!(!doctor.contains("which doctor does not do"), "{doctor}");

    // Exercise an empty domain observation at the projection boundary. This
    // does not claim that the host's OS produced an empty measurement.
    let empty = ExecObservation::new(
        observation.backend().clone(),
        ExecCaps::empty(),
        observation.policy_digest().clone(),
    );
    let empty_view = perimeter.with_execution_observation(&empty, Some(&transcript));
    let value = serde_json::to_value(&empty_view).unwrap();
    assert_eq!(value["capabilities"], serde_json::json!([]));
    assert!(empty_view.text().contains("no confinement guarantee"));
    assert!(!empty_view.text().contains("not_checked"));

    let unmeasured = empty_view.with_execution_observation(&observation, None);
    let value = serde_json::to_value(unmeasured).unwrap();
    assert_eq!(value["capabilities"], "not_checked");
    assert_eq!(
        value["capabilities_reason"],
        "the selected backend ran no capability probes"
    );
    assert!(value.get("probe_evidence").is_none());
}

// Catches: effective CLI/doctor omit selected destination declarations or read ambient HOME policy.
#[test]
fn destination_profile_is_shared_by_effective_cli_and_doctor_in_isolated_home() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    let ego_home = home.join(".ego");
    let workspace = scratch.path().join("workspace");
    std::fs::create_dir_all(&ego_home).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(
        ego_home.join("config.toml"),
        "[profile.docs]\nsandbox='off'\nnetwork='on'\n[profile.docs.permissions]\nallow=['net(docs.example.test:443)']\ndeny=['net(blocked.example.test)']\n",
    ).unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_ego"))
            .args(args)
            .current_dir(&workspace)
            .env("HOME", &home)
            .env("EGO_HOME", &ego_home)
            .env("EGO_PROFILE", "docs")
            .env_remove("EGO_MODEL")
            .output()
            .unwrap();
        if args.first() == Some(&"doctor") {
            // Missing credentials can make the health snapshot unhealthy; rendering still succeeds.
            assert!(matches!(output.status.code(), Some(0 | 1)));
        } else {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        output.stdout
    };
    let json: serde_json::Value =
        serde_json::from_slice(&run(&["config", "ls", "--effective", "--json"])).unwrap();
    assert_eq!(json["destination_policy"]["profile"], "docs");
    assert_eq!(json["destination_policy"]["rules"][0]["effect"], "deny");
    let rules = json["destination_policy"]["rules"].as_array().unwrap();
    let docs = rules
        .iter()
        .find(|rule| rule["rule"] == "net(docs.example.test:443)")
        .unwrap();
    assert_eq!(docs["source"], "user");
    assert!(
        rules
            .iter()
            .any(|rule| rule["rule"] == "net(crates.io:443)" && rule["source"] == "default")
    );
    assert_eq!(json["capabilities"], "not_checked");
    let block = String::from_utf8(run(&["config", "ls", "--effective"])).unwrap();
    assert!(block.contains("destination_allow\tnet(docs.example.test:443)\tuser"));
    assert!(block.contains("net rules do not filter child sockets"));
    let doctor = String::from_utf8(run(&["doctor"])).unwrap();
    assert!(doctor.contains(block.trim_end()), "{doctor}");
}

#[cfg(target_os = "macos")]
// Catches: filesystem sandbox off incorrectly hides the Seatbelt backend required by --offline.
#[test]
fn offline_with_filesystem_sandbox_off_reports_seatbelt() {
    use ego_core::config::{Trust, resolve};
    use ego_core::permit::{CanonPath, Confinement, RunConfinement};

    let effective = resolve(&[], Trust::Untrusted, None).expect("default configuration");
    let confinement = RunConfinement::new(
        Confinement::Off,
        true,
        CanonPath::new("/Users/operator/workspace"),
    )
    .expect("supported invocation policy");
    let rendered = ego_cli::perimeter::Perimeter::session(&confinement, &effective, &[]).text();

    assert!(rendered.contains("  sandbox\toff\tdefault"), "{rendered}");
    assert!(
        rendered.contains("  network\toffline\tinvocation"),
        "{rendered}"
    );
    assert!(rendered.contains("  backend\tseatbelt"), "{rendered}");
}

// Catches: a judge grant is applied but missing from perimeter inspection,
// shown under another source, or listed once per repeated publication.
#[test]
fn judge_grants_are_listed_once_as_judge_roots() {
    use ego_core::config::{Trust, resolve};
    use ego_core::permit::{CanonPath, Confinement, RunConfinement};

    let effective = resolve(&[], Trust::Untrusted, None).expect("default configuration");
    let confinement = RunConfinement::new(
        Confinement::Workspace,
        false,
        CanonPath::new(std::env::temp_dir()),
    )
    .expect("supported invocation policy");
    let granted = CanonPath::new("/Users/operator/Exports/report.json");
    let rendered = ego_cli::perimeter::Perimeter::session(&confinement, &effective, &[])
        .with_residual_grants(&[granted.clone(), granted])
        .text();

    let line = "  root\t/Users/operator/Exports/report.json\tread-write\tjudge";
    assert_eq!(rendered.matches(line).count(), 1, "{rendered}");
}

//! What the pinned TUICommander client is told when it initializes real `ego`.
//!
//! Story 092 keeps the client in its own repository, sharing no crate and
//! reading no ego session file. That is the right boundary and it has one cost:
//! nothing on either side had both halves in view, and the two came apart
//! without a single test going red. TUICommander looked for the pause extension
//! under the response's own `_meta`, as two separately versioned `pause` and
//! `resume` entries; ego advertises it under `agentCapabilities._meta` as one
//! `hold` entry naming both methods. Every test in both repositories passed,
//! and no host could have found `_it.straus.ego/pause`.
//!
//! So this drives the packaged binary the way that client does — same
//! subcommand, same argv shape, the recorded `initialize` params byte for byte —
//! and pins the answer as a committed golden. It deliberately spawns
//! `CARGO_BIN_EXE_ego` rather than composing a router in-process: the
//! advertisement depends on which ports `ego-cli` wires up, so a fixture that
//! built its own router would prove what a test composed, not what ships.
//!
//! It is the ego half of the compatibility proof. The exact versions both sides
//! are pinned at are in `docs/integrations/acp.md`; changing either end
//! changes this golden, which is the point.
//!
//! The additive `steer` v1 advertisement was reviewed deliberately: the pinned
//! client at `49db2e63`, `src-tauri/src/acp/mod.rs::capability_snapshot`, reads
//! only known fields and the named `hold` and `compact` metadata entries via
//! `ego_extensions`. It ignores the extra `steer` entry; the exact golden still
//! catches removal or reshaping of the capabilities that client uses.
//!
//! Story 439 adds `sessionCapabilities.delete._meta["it.straus.ego/force"]=true` for
//! explicit uncertain-run deletion. The same pinned client checks only
//! `session.delete.is_some()` in `capability_snapshot`, so the additive
//! metadata preserves its deletion availability and existing negotiation.

//! Story 481 deliberately advertises legacy SSE support. The pinned client
//! copies `mcp.sse` into its capability snapshot; the regenerated golden
//! enables that operation without changing any existing lifecycle extension.

//! Story 484 enables durable audio input. The pinned client's
//! `capability_snapshot` copies `prompt.audio` directly into `prompt_audio`;
//! this deliberate false-to-true change exposes the implemented surface and
//! does not reshape lifecycle methods or extensions.

//! Story 800 reconciles the child activity v1 advertisement from story 772.
//! Advertising support is not subscribing the client: only initialize requests
//! with `clientCapabilities._meta["it.straus.ego/childActivity"].version=1` enable updates.
//! The pinned host's `capability_snapshot` reads named hold/compact entries via
//! `ego_extensions` and ignores this extra metadata key. The recorded client
//! request remains unchanged. See `docs/integrations/acp.md`.

//! Steer accepts images since commit 2756e055e, so `steer.contentTypes` adds
//! `image` after `text`. The pinned host ignores the `steer` entry, as reviewed
//! above; the hold and compact entries it reads are unchanged.

//! Story 1580 adds only the opt-in `writeScope` metadata advertisement. The pinned
//! client reads named hold/compact entries and ignores this unknown metadata key;
//! its existing negotiated capabilities and lifecycle methods remain unchanged.

use std::io::{BufRead, BufReader, Write};

use crate::support;

use support::Ego;

/// The `initialize` params TUICommander sends, recorded from its client.
///
/// Source: `src-tauri/src/acp/mod.rs::build_initialize_request` at the SHA in
/// `docs/integrations/acp.md`, asserted there by
/// `initialize_is_v1_and_advertises_exact_client_capabilities`. `clientInfo` is
/// absent because that client does not send one; a fixture that helpfully added
/// it would stop being a recording.
fn recorded_client_initialize() -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
        },
    })
}

fn golden_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/goldens/tuicommander/initialize.json")
}

/// Ask the real `ego acp` the recorded question and hand back its whole answer.
fn answered_initialize() -> serde_json::Value {
    let mut running = Ego::nowhere().subcommand("acp").spawn_conversing();
    let mut inbox = BufReader::new(running.child.stdout.take().expect("stdout was piped"));
    let mut outbox = running.child.stdin.take().expect("stdin was piped");

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": recorded_client_initialize(),
    });
    writeln!(outbox, "{request}").expect("the agent is reading");
    outbox.flush().expect("the agent is reading");

    let answer = loop {
        let mut line = String::new();
        let read = inbox.read_line(&mut line).expect("the agent writes UTF-8");
        assert!(read > 0, "`ego acp` closed stdout without answering");
        let frame: serde_json::Value =
            serde_json::from_str(&line).unwrap_or_else(|error| panic!("{line:?}: {error}"));
        if frame.get("id").and_then(serde_json::Value::as_u64) == Some(1) {
            break frame;
        }
    };

    drop(outbox);
    running.finish();
    answer
}

/// Everything the client negotiates on, which is not `agentInfo`.
///
/// `agentInfo.version` moves with every ego release and no host branches on it,
/// so pinning it would turn a release into a golden diff and teach whoever hits
/// it to regenerate this file without reading it.
fn negotiated(answer: &serde_json::Value) -> serde_json::Value {
    let result = answer
        .get("result")
        .unwrap_or_else(|| panic!("initialize was refused: {answer}"));
    serde_json::json!({
        "protocolVersion": result["protocolVersion"],
        "agentCapabilities": result["agentCapabilities"],
    })
}

#[test]
fn the_packaged_agent_answers_the_pinned_client_exactly_what_it_answered_before() {
    let path = golden_path();
    let committed: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display())),
    )
    .expect("the golden is JSON");

    assert_eq!(
        negotiated(&answered_initialize()),
        committed,
        "what `ego acp` advertises changed. A host reads this to decide which \
         operations exist, so read the diff against TUICommander's \
         `capability_snapshot` before regenerating it: \
         cargo test -p ego-cli --test tuicommander_compatibility_092 -- --ignored"
    );
}

/// The two things the pinned client actually looks at, named on their own.
///
/// The golden above would go red for these, but it goes red for any change at
/// all and says only that something moved. This says which thing moved and why
/// it matters, and it is the exact mistake that shipped: metadata read from the
/// wrong object, or an entry shaped the way the other repository's plan guessed
/// rather than the way this one sends it.
#[test]
fn the_hold_extension_is_where_the_client_looks_and_nowhere_else() {
    let answer = answered_initialize();
    let result = &answer["result"];

    let hold = &result["agentCapabilities"]["_meta"]["it.straus.ego/hold"];
    assert_eq!(hold["version"], 1, "hold advertisement: {answer}");
    assert_eq!(hold["pause"], "_it.straus.ego/pause");
    assert_eq!(hold["resume"], "_it.straus.ego/resume");

    assert!(
        result.get("_meta").is_none(),
        "the response carries a second `_meta`; a client reading that one \
         instead would find no extension and silently offer no pause: {answer}"
    );
}

/// Not a test — the way the golden above is written.
#[test]
#[ignore = "writes the golden; run deliberately after reading the diff"]
fn regenerate() {
    let path = golden_path();
    std::fs::create_dir_all(path.parent().expect("a golden lives in a directory"))
        .expect("a writable fixture directory");
    let mut text = serde_json::to_string_pretty(&negotiated(&answered_initialize()))
        .expect("the answer serializes");
    text.push('\n');
    std::fs::write(&path, text).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    println!("wrote {}", path.display());
}

// Catches: the setup catalogue remaining selectable after first-run account
// binding, or a later offer containing a model its own setter refuses.
#[test]
fn acp_model_offers_follow_account_binding_without_hiding_new_session_routes() {
    use serde_json::{Value, json};
    use support::{AcpHost, Places, Plan, Reply, Stub, text};

    fn models(options: &Value) -> Vec<String> {
        options
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "model" || option["configId"] == "model")
            .unwrap_or_else(|| panic!("no model option: {options}"))["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["value"].as_str().unwrap().to_owned())
            .collect()
    }

    fn selection(version: u64, session: &str, model: &str) -> Value {
        let mut params = json!({"sessionId": session, "configId": "model", "value": model});
        if version == 2 {
            params["type"] = json!("id");
        }
        params
    }

    fn open(host: &mut AcpHost, places: &Places) -> (String, Value) {
        let id = host.send_request(
            "session/new",
            json!({
                "cwd": places.workspace_path(), "mcpServers": []
            }),
        );
        let mut session = None;
        let mut offers = std::collections::BTreeMap::new();
        loop {
            let frame = host.read_frame_with_deadline(support::ACP_MEASURED_OPTIONS_DEADLINE);
            if frame["id"] == id && frame.get("method").is_none() {
                assert!(frame.get("error").is_none(), "{frame}");
                let opened = frame["result"]["sessionId"].as_str().unwrap().to_owned();
                if frame["result"]["configOptions"]
                    .as_array()
                    .is_some_and(|options| !options.is_empty())
                {
                    offers.insert(opened.clone(), frame["result"]["configOptions"].clone());
                }
                session = Some(opened);
            }
            if frame["params"]["update"]["sessionUpdate"] == "config_option_update" {
                let options = &frame["params"]["update"]["configOptions"];
                if options
                    .as_array()
                    .is_some_and(|options| !options.is_empty())
                {
                    offers.insert(
                        frame["params"]["sessionId"].as_str().unwrap().to_owned(),
                        options.clone(),
                    );
                }
            }
            if let Some(session) = &session
                && let Some(offer) = offers.get(session)
            {
                return (session.clone(), offer.clone());
            }
        }
    }

    for version in [1, 2] {
        let places = Places::new();
        let stub = Stub::start(Plan {
            completions: vec![Reply::Sse(text("BOUND-MODEL-1596"))],
            ..Plan::default()
        });
        std::fs::write(places.home_path().join("config.toml"), format!(
            "model='anthropic/claude-sonnet-5-5'\nsandbox='{}'\n[connections.primary]\nname='Fixture'\nvendor='anthropic'\naccess='key'\nkey_env='ACP_MODEL_FIXTURE_KEY'\n[connections.secondary]\nname='Second fixture'\nvendor='gemini'\naccess='key'\nkey_env='ACP_SECOND_FIXTURE_KEY'\n",
            support::PLATFORM_SANDBOX,
        )).unwrap();
        let new_host = || {
            AcpHost::adopt(
                Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
                    .subcommand("acp")
                    .env("ACP_MODEL_FIXTURE_KEY", "fixture-only-key")
                    .env("ACP_SECOND_FIXTURE_KEY", "second-fixture-only-key")
                    .env("GEMINI_BASE_URL", &format!("http://{}", stub.address))
                    .spawn_conversing(),
            )
        };
        let initialize = || {
            if version == 1 {
                recorded_client_initialize()
            } else {
                json!({"protocolVersion": 2, "info": {"name":"model-offer-test","version":"0"}, "capabilities": {}})
            }
        };
        let mut host = new_host();
        let initialized = host.request("initialize", initialize());
        assert_eq!(
            initialized["result"]["protocolVersion"], version,
            "{initialized}"
        );

        let (unstarted, setup) = open(&mut host, &places);
        assert!(
            models(&setup).contains(&"gemini/gemini-3.8-flash".to_owned()),
            "{setup}"
        );
        let selected = host.request(
            "session/set_config_option",
            selection(version, &unstarted, "gemini/gemini-3.8-flash"),
        );
        assert!(selected.get("error").is_none(), "{selected}");

        let (session, setup) = open(&mut host, &places);
        assert!(
            models(&setup).contains(&"gemini/gemini-3.8-flash".to_owned()),
            "{setup}"
        );
        let prompt = host.send_request(
            "session/prompt",
            json!({
                "sessionId": session, "prompt": [{"type":"text", "text":"Reply with the marker"}]
            }),
        );
        let mut bound = None;
        let mut answered = false;
        let mut idle = false;
        let mut saw_text = false;
        let mut offer_preceded_text = false;
        loop {
            let frame = host.read_frame();
            assert!(frame.get("error").is_none(), "{frame}");
            let update = if frame["params"]["sessionId"] == session {
                &frame["params"]["update"]
            } else {
                &Value::Null
            };
            if update["sessionUpdate"] == "config_option_update" {
                bound = Some(update["configOptions"].clone());
            }
            if update["sessionUpdate"] == "agent_message_chunk" {
                if !saw_text {
                    offer_preceded_text = bound.as_ref().is_some_and(|options| {
                        models(options)
                            .iter()
                            .all(|model| model.starts_with("anthropic/"))
                    });
                }
                saw_text = true;
            }
            if frame["id"] == prompt && frame.get("method").is_none() {
                answered = true;
                if version == 1 {
                    assert_eq!(frame["result"]["stopReason"], "end_turn", "{frame}");
                }
            }
            if update["sessionUpdate"] == "state_update" && update["state"] == "idle" {
                assert_eq!(update["stopReason"], "end_turn", "{frame}");
                idle = true;
            }
            if answered && (version == 1 || idle) {
                break;
            }
        }
        assert!(saw_text);
        // If admission did not refresh the offer, the setup options remain
        // the client's advertised choices and must still be accepted.
        let offered = models(bound.as_ref().unwrap_or(&setup));
        assert!(
            offered.contains(&"anthropic/claude-sonnet-5-5".to_owned()),
            "{offered:?}"
        );
        for model in offered {
            let selected = host.request(
                "session/set_config_option",
                selection(version, &session, &model),
            );
            assert!(
                selected.get("error").is_none(),
                "advertised model {model} was refused: {selected}"
            );
        }
        assert!(
            offer_preceded_text,
            "the bound offer must precede provider text"
        );
        let (_, new_setup) = open(&mut host, &places);
        assert!(
            models(&new_setup).contains(&"gemini/gemini-3.8-flash".to_owned()),
            "{new_setup}"
        );
        assert_eq!(stub.generations().len(), 1);
        host.finish();

        // Reconnecting must preserve the bound current model as a selectable
        // no-op, not expose another account or require fresh generation.
        let mut resumed = new_host();
        let initialized = resumed.request("initialize", initialize());
        assert_eq!(initialized["result"]["protocolVersion"], version);
        let attached = resumed.send_request(
            if version == 1 {
                "session/load"
            } else {
                "session/resume"
            },
            json!({"sessionId": session, "cwd": places.workspace_path(), "mcpServers": []}),
        );
        let mut answered = false;
        let mut restored_options = None;
        loop {
            let frame = resumed.read_frame_with_deadline(support::ACP_MEASURED_OPTIONS_DEADLINE);
            if frame["id"] == attached && frame.get("method").is_none() {
                assert!(frame.get("error").is_none(), "{frame}");
                answered = true;
                if frame["result"]["configOptions"]
                    .as_array()
                    .is_some_and(|options| !options.is_empty())
                {
                    restored_options = Some(frame["result"]["configOptions"].clone());
                }
            }
            if frame["params"]["sessionId"] == session
                && frame["params"]["update"]["sessionUpdate"] == "config_option_update"
            {
                restored_options = Some(frame["params"]["update"]["configOptions"].clone());
            }
            if answered && restored_options.is_some() {
                break;
            }
        }
        let restored_options = restored_options.unwrap();
        let current = restored_options
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "model" || option["configId"] == "model")
            .unwrap()["currentValue"]
            .as_str()
            .unwrap();
        assert!(
            models(&restored_options).contains(&current.to_owned()),
            "{restored_options}"
        );
        assert!(
            models(&restored_options)
                .iter()
                .all(|model| model.starts_with("anthropic/")),
            "{restored_options}"
        );
        let kept = resumed.request(
            "session/set_config_option",
            selection(version, &session, current),
        );
        assert!(kept.get("error").is_none(), "{kept}");
        assert!(
            models(&kept["result"]["configOptions"]).contains(&current.to_owned()),
            "{kept}"
        );
        assert_eq!(stub.generations().len(), 1);
        resumed.finish();
    }
}

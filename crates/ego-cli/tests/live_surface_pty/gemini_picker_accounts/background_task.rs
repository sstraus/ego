use super::*;

// Catches cached child authority refusing an existing account or losing a newly saved one.
#[test]
fn background_task_inherits_live_gemini_picker_account() {
    use ego_core::event::domain::EventKind;
    use ego_core::store::codec::{StoreLine, decode_log};
    use ego_core::store::session_store::SessionEntry;

    let mut failures = Vec::new();
    for captured in [true, false] {
        let result = std::panic::catch_unwind(|| {
            const CHILD: &str = "Print child account proof";
            const PARENT: &str = "Start a background account test";
            const KEY: &str = "picker-child-key";
            // Use the Gemini wire contract fixture, replacing its function payload with Ego's task.
            let wire = include_str!(
                "../../../../ego-ai/tests/goldens/profile/gemini/stream/tool_calls.sse"
            );
            let (prefix, _) = wire
                .split_once("event: step.start\ndata: {\"index\":1")
                .unwrap();
            let (_, suffix) = wire.split_once("event: interaction.status_update").unwrap();
            let call = serde_json::json!({"index":1,"step":{
                "type":"function_call", "id":"child01", "name":"task",
                "arguments":{}
            },"event_type":"step.start"});
            let arguments = serde_json::json!({"index":1,"delta":{
                "type":"arguments_delta", "arguments":serde_json::json!({"name":"Account proof","prompt":CHILD,"background":true}).to_string()
            },"event_type":"step.delta"});
            let tool = format!(
                "{prefix}event: step.start\ndata: {call}\n\nevent: step.delta\ndata: {arguments}\n\nevent: step.stop\ndata: {{\"index\":1,\"event_type\":\"step.stop\"}}\n\nevent: interaction.status_update{suffix}"
            );
            let text =
                include_str!("../../../../ego-ai/tests/goldens/profile/gemini/stream/text.sse");
            let stub = Stub::start_concurrent(Plan {
                // The first delegation activates the coordinator prompt; the next call actually runs.
                completions: vec![
                    Reply::WireSse(tool.clone()),
                    Reply::WireSse(
                        tool.replace("child01", "child02")
                            .replace("v1_4de1", "v1_child02"),
                    ),
                    Reply::WireSse(text.into()),
                ],
                ..Plan::default()
            });
            let ego = Ego::against(&stub)
                .conversing()
                .args([
                    "--model",
                    "ollama/qwen3",
                    "--sandbox",
                    "off",
                    "--mode",
                    "yolo",
                    "--session-id",
                    support::FIXTURE_SESSION_ID,
                ])
                .env("TERM", "xterm-256color")
                .env("GEMINI_BASE_URL", &format!("http://{}", stub.address));
            ego.file("AGENTS.md", "# child account fixture\n");
            let path = ego.home_file("config.toml", "model = 'ollama/qwen3'\n");
            if captured {
                login_fixture_gemini_account(&ego, "other-account-key");
                login_fixture_gemini_account(&ego, KEY);
            }
            let (session, mut input, reader) = PtySession::start(&ego, 30, 140, Some((30, 140)));
            let mut output = Vec::new();
            until(&reader, &mut output, b"Trust project files");
            let start = output.len();
            input.write_all(b"yes\r").unwrap();
            input.flush().unwrap();
            until_post_trust_prompt(&reader, &mut output, start);
            if !captured {
                login_fixture_gemini_account(&ego, KEY);
            }
            let config = ego_core::config::ConfigLayer::parse(
                ego_core::config::Source::User,
                &std::fs::read_to_string(path).unwrap(),
            )
            .unwrap()
            .value;
            let chosen = config.account_numbers["gemini"]
                .iter()
                .find(|(_, number)| **number == if captured { 2 } else { 1 })
                .unwrap()
                .0;
            let start = output.len();
            input.write_all(b"/model\r").unwrap();
            input.flush().unwrap();
            until_normalized(&reader, &mut output, start, "Select model");
            let start = output.len();
            input.write_all(b"gemini-3.8-flash\r").unwrap();
            input.flush().unwrap();
            if captured {
                until_normalized(
                    &reader,
                    &mut output,
                    start,
                    "Select account for gemini/gemini-3.8-flash",
                );
                input.write_all(b"2\r").unwrap();
                input.flush().unwrap();
            }
            until_normalized(
                &reader,
                &mut output,
                start,
                "Select reasoning for gemini/gemini-3.8-flash",
            );
            let start = output.len();
            input.write_all(b"s").unwrap();
            input.flush().unwrap();
            until_normalized(
                &reader,
                &mut output,
                start,
                "Model: gemini/gemini-3.8-flash",
            );
            until_post_trust_prompt(&reader, &mut output, start);
            let start = output.len();
            write!(input, "{PARENT}\r").unwrap();
            input.flush().unwrap();
            until_normalized(&reader, &mut output, start, "Turn elapsed");
            until_post_trust_prompt(&reader, &mut output, start);
            let parent_journal = ego
                .home_path()
                .join("sessions")
                .join(support::FIXTURE_SESSION_ID)
                .join("events.jsonl");
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let journal = std::fs::read_to_string(&parent_journal).unwrap();
                if journal.contains("SubagentSettled") {
                    break;
                }
                assert!(
                    journal.contains("BackgroundTaskRequested") && Instant::now() < deadline,
                    "background task never settled; requests: {:?}; journal: {journal}",
                    stub.requests()
                        .iter()
                        .map(|req| &req.body)
                        .collect::<Vec<_>>()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            input.write_all(b"/quit\r").unwrap();
            input.flush().unwrap();
            assert!(session.quit(input).success());

            let sessions = ego.home_path().join("sessions");
            let entries = |id: &str| {
                decode_log(&std::fs::read(sessions.join(id).join("events.jsonl")).unwrap())
                    .unwrap()
                    .into_iter()
                    .filter_map(|line| match line {
                        StoreLine::Record(record) => Some(
                            serde_json::from_str::<SessionEntry>(record.payload.get()).unwrap(),
                        ),
                        _ => None,
                    })
            };
            let child = entries(support::FIXTURE_SESSION_ID)
                .find_map(|entry| match entry {
                    SessionEntry::Event(event) => match event.kind {
                        EventKind::SubagentSpawned { child, .. } => Some(child),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("background task was admitted");
            assert!(entries(&child.session_id().to_string()).any(|entry| match entry {
                SessionEntry::Event(event) => matches!(event.kind, EventKind::SessionSelectionsSelected { selections } if selections.connection() == Some(chosen.as_str())),
                SessionEntry::RunTransaction(run) => run.selections().connection() == Some(chosen.as_str()),
                _ => false,
            }), "child did not persist the selected account");
            let child_request = stub
                .requests()
                .into_iter()
                .find(|request| {
                    request.path.ends_with("/interactions")
                        && request.body.contains(CHILD)
                        && !request.body.contains(PARENT)
                })
                .expect("background task sent a Gemini request");
            assert_eq!(
                child_request
                    .headers
                    .get("x-goog-api-key")
                    .map(String::as_str),
                Some(KEY)
            );
            let body: serde_json::Value = serde_json::from_str(&child_request.body).unwrap();
            assert_eq!(body["model"], "gemini-3.8-flash");
        });
        if let Err(failure) = result {
            failures.push(format!(
                "captured={captured}: {}",
                failure
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| failure.downcast_ref::<&str>().copied())
                    .unwrap_or("non-text panic")
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

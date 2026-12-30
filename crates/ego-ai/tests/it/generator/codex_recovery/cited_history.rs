use super::*;

fn append_reply(req: &mut GenRequest, events: Vec<AiEvent>, reply: &Value, expected: &Value) {
    let mut content: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            AiEvent::ReasoningState(state) => Some(ContentBlock::Reasoning { state }),
            AiEvent::ProviderContent { state, .. } | AiEvent::ProviderMessage { state } => {
                Some(ContentBlock::ProviderContent { state, text: None })
            }
            _ => None,
        })
        .collect();
    // This socket fixture emits completed native items, not argument deltas.
    let call = reply.as_array().unwrap().last().unwrap();
    content.push(ContentBlock::ToolUse {
        call_id: call["call_id"].as_str().unwrap().into(),
        name: call["name"].as_str().unwrap().into(),
        args: call["arguments"].as_str().unwrap().into(),
    });
    let result = expected.as_array().unwrap().last().unwrap();
    let mut messages = req.messages.messages().to_vec();
    messages.push(Message {
        role: Role::Assistant,
        content,
    });
    messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            call_id: result["call_id"].as_str().unwrap().into(),
            output: result["output"].as_str().unwrap().into(),
            is_error: false,
        }],
    });
    req.messages = Conversation::new(messages).unwrap();
}

// Catches: losing the one full replay after annotated search, or retaining full
// replay after the later uncited response instead of sending only the new delta.
// Live proof (1581): session b27a6d99-eb46-4814-aedb-302bcd5ee884, 2026-12-29,
// sent a cited reply, one full replay, then four continuations; new sealed
// reasoning survived continuation. See sequence-specific-proof.json in the
// retained agent-test-1587/live evidence and the integration report in internals/.
#[tokio::test]
async fn cited_search_history_replays_once_then_continues_with_exact_delta() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/codex-cited-continuation.json"
    ))
    .unwrap();
    let replies = fixture["replies"].as_array().unwrap();
    let (http, generator, mut req, mut gate) = setup(vec![Ok(vec![
        Ok(Reply::Items(replies[0].as_array().unwrap().clone())),
        Ok(Reply::Items(replies[1].as_array().unwrap().clone())),
        Ok(Reply::Complete),
    ]
    .into())]);
    req.web_search = Some(ego_core::generator::types::HostedSearch {
        max_requests: std::num::NonZeroU32::new(5).unwrap(),
        allow_live_access: true,
    });
    for n in 0..2 {
        let (events, _) = collect(&generator, &req, &mut gate).await;
        append_reply(
            &mut req,
            events,
            &replies[n],
            &fixture["expected_inputs"][n],
        );
    }
    collect(&generator, &req, &mut gate).await;
    let sent = http.sent.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].get("previous_response_id"), None);
    assert_eq!(sent[1]["input"], fixture["expected_inputs"][0]);
    assert_eq!(sent[2]["previous_response_id"], "resp_old");
    // The tenth fixture item is the new call_2 result, not acknowledged output.
    assert_eq!(sent[2]["input"], json!([fixture["expected_inputs"][1][9]]));
    assert_eq!(http.opened.load(std::sync::atomic::Ordering::SeqCst), 1);
}

// Catches: rejected IDs reinserted before new reasoning, or leaking into another session.
// A scripted provider rejection over captured uncited items exercises recovery
// independently of the known citation trigger. Previously rejected items must not
// be inserted before new sealed reasoning; an unrelated session must retain them.
#[tokio::test]
async fn rejected_reasoning_recovers_full_history_without_reinserting_rejected_ids() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/codex-rejected-continuation.json"
    ))
    .unwrap();
    let replies = fixture["replies"].as_array().unwrap();
    let rejected_id = replies[0]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "reasoning")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let (http, generator, mut req, mut gate) = setup(vec![
        Ok(vec![
            Ok(Reply::Items(replies[0].as_array().unwrap().clone())),
            Ok(Reply::RejectedItems(
                replies[1].as_array().unwrap().clone(),
                rejected_id.into(),
            )),
            Ok(Reply::Items(replies[2].as_array().unwrap().clone())),
            Ok(Reply::Complete),
        ]
        .into()),
        Ok(vec![Ok(Reply::Complete)].into()),
    ]);
    for n in 0..3 {
        let (events, _) = collect(&generator, &req, &mut gate).await;
        append_reply(
            &mut req,
            events,
            &replies[n],
            &fixture["expected_inputs"][n],
        );
    }
    collect(&generator, &req, &mut gate).await;
    assert_eq!(http.opened.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A different session cannot inherit another session's provider rejections.
    req.cache.as_mut().unwrap().session_id = SessionId::new();
    collect(&generator, &req, &mut gate).await;
    let sent = http.sent.lock().unwrap();
    assert_eq!(sent.len(), 5);
    assert_eq!(sent[1]["previous_response_id"], "resp_old");
    assert_eq!(sent[1]["input"], json!([fixture["expected_inputs"][0][5]]));
    let mut expected = fixture["expected_inputs"][1].clone();
    expected
        .as_array_mut()
        .unwrap()
        .retain(|item| item["id"] != rejected_id);
    assert_eq!(sent[2].get("previous_response_id"), None);
    assert_eq!(sent[2]["input"], expected);
    assert_eq!(sent[3]["previous_response_id"], "resp_old");
    assert_eq!(sent[3]["input"], json!([fixture["expected_inputs"][2][13]]));
    for request in &sent[2..4] {
        assert!(
            request["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["id"] != rejected_id)
        );
    }
    assert_eq!(sent[4].get("previous_response_id"), None);
    assert_eq!(sent[4]["input"], fixture["expected_inputs"][2]);
    assert!(
        sent[4]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == rejected_id)
    );
    assert_eq!(http.opened.load(std::sync::atomic::Ordering::SeqCst), 2);
}

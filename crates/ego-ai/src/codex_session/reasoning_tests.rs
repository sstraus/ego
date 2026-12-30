use super::*;

struct RecordedSocket(std::collections::VecDeque<Value>);

impl HttpWebSocket for RecordedSocket {
    fn send(
        &mut self,
        _: crate::http::PreparedHttpCall,
    ) -> futures::future::BoxFuture<'_, Result<(), TransportError>> {
        panic!("a response stream must not resend")
    }

    fn receive(
        &mut self,
    ) -> futures::future::BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        let frame = self
            .0
            .pop_front()
            .map(|event| serde_json::to_vec(&event).unwrap());
        Box::pin(async move { Ok(frame) })
    }
}

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/fixtures/codex-reasoning-continuation.json"
    ))
    .unwrap()
}

fn request() -> Value {
    json!({"model":"codex","store":false,"input":[{"role":"user","content":"read"}]})
}

// Feed captured frames through the production completion path, then inspect the
// request JSON. The expected history suffix is recorded independently by the driver.
async fn next_request(
    session: &Arc<Mutex<Session>>,
    body: Value,
    record: &Value,
) -> (Value, Value) {
    let socket = RecordedSocket(record["events"].as_array().unwrap().clone().into());
    let chunks = response_chunks(
        session.clone().lock_owned().await,
        Box::new(socket),
        body.clone(),
        "example.invalid".into(),
        |_| {},
        Duration::from_secs(2),
        None,
    );
    for chunk in chunks.collect::<Vec<_>>().await {
        chunk.unwrap();
    }
    let mut next = body;
    next["input"].as_array_mut().unwrap().extend(
        record["next_input_suffix"]
            .as_array()
            .unwrap()
            .iter()
            .cloned(),
    );
    let sent = session
        .lock()
        .await
        .continuation
        .take()
        .unwrap()
        .request(&next);
    (next, sent)
}

#[tokio::test]
async fn reasoning_continuation_cited_search_forces_only_one_full_replay() {
    // Catches both a permanent citation/ sealed-state ban and URL-only detection.
    for annotation_kind in ["url_citation", "unrecognized_annotation"] {
        let mut capture = fixture();
        let cited = &mut capture["cited"][0];
        cited["events"][2]["item"]["content"][0]["annotations"][0]["type"] = json!(annotation_kind);
        cited["next_input_suffix"][2]["content"][0]["annotations"][0]["type"] =
            json!(annotation_kind);
        let session = Arc::new(Mutex::new(Session::default()));
        let (body, sent) = next_request(&session, request(), cited).await;
        assert_eq!(sent, body, "first post-search request: {annotation_kind}");
        let (_, sent) = next_request(&session, body, &capture["cited"][1]).await;
        assert_eq!(sent["previous_response_id"], "redacted-11");
        assert_eq!(
            sent["input"],
            json!([capture["cited"][1]["next_input_suffix"][3]])
        );
    }
}

#[tokio::test]
async fn reasoning_continuation_uncited_search_keeps_sealed_state_incremental() {
    // Catches a search-only guard or the old blanket encrypted-reasoning ban.
    let capture = fixture();
    let session = Arc::new(Mutex::new(Session::default()));
    let (body, sent) = next_request(&session, request(), &capture["uncited"][0]).await;
    assert_eq!(sent["previous_response_id"], "redacted-6");
    assert_eq!(
        sent["input"],
        json!([capture["uncited"][0]["next_input_suffix"][4]])
    );
    let (_, sent) = next_request(&session, body, &capture["uncited"][1]).await;
    assert_eq!(sent["previous_response_id"], "redacted-11");
    assert_eq!(
        sent["input"],
        json!([capture["uncited"][1]["next_input_suffix"][3]])
    );
}

#[tokio::test]
async fn reasoning_continuation_prefix_mismatch_forces_only_next_request_full() {
    // Catches a missing safety net and one that permanently disables continuation.
    let capture = fixture();
    let session = Arc::new(Mutex::new(Session::default()));
    let (body, sent) = next_request(&session, request(), &capture["cited"][1]).await;
    assert_eq!(sent["previous_response_id"], "redacted-11");
    let (body, sent) = next_request(&session, body, &capture["cited"][2]).await;
    assert_eq!(sent, body);
    let (_, sent) = next_request(&session, body, &capture["uncited"][1]).await;
    assert_eq!(sent["previous_response_id"], "redacted-11");
    assert_eq!(
        sent["input"],
        json!([capture["uncited"][1]["next_input_suffix"][3]])
    );
}

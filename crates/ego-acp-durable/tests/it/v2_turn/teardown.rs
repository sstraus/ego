use super::*;

// Catches: the first close discards the turn completion before the other
// close can observe it, leaving the second request unanswered.
#[tokio::test]
async fn overlapping_v2_closes_both_reply_after_the_single_cancelled_idle() {
    overlapping_v2_teardowns("session/close").await;
}

// Catches: delete waits for the completion that an overlapping close
// has already removed from the live session.
#[tokio::test]
async fn overlapping_v2_close_and_delete_both_reply_after_the_single_cancelled_idle() {
    overlapping_v2_teardowns("session/delete").await;
}

async fn overlapping_v2_teardowns(second_method: &str) {
    let fixture = DurableAcpFixture::new();
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session, "held turn", None))
        .await;
    tokio::time::timeout(WAIT, fixture.turn_began())
        .await
        .expect("the turn reached the held executor");

    let first = connection
        .send_request("session/close", json!({"sessionId": session}))
        .await;
    let second = connection
        .send_request(second_method, json!({"sessionId": session}))
        .await;
    let (_, mut frames) = tokio::time::timeout(
        WAIT,
        connection.request("session/list", json!({"cwd": ROOT})),
    )
    .await
    .expect("the router processed the requests while the turn was held");
    fixture.release_turn();

    let completed = tokio::time::timeout(WAIT, async {
        while ![first, second].into_iter().all(|id| {
            frames
                .iter()
                .any(|frame| frame["id"] == id && frame.get("method").is_none())
        }) {
            frames.push(connection.frame().await);
        }
    })
    .await;
    assert!(
        completed.is_ok(),
        "close and {second_method} must answer: {frames:#?}"
    );
    assert_eq!(states(&frames), ["running", "idle"], "{frames:#?}");
    let (idle_index, idle) = frames
        .iter()
        .enumerate()
        .filter_map(|(index, frame)| state(frame).map(|update| (index, update)))
        .find(|(_, update)| update["state"] == "idle")
        .unwrap();
    assert_eq!(idle["stopReason"], "cancelled", "{idle}");
    for id in [first, second] {
        let (index, answer) = response(&frames, id);
        assert!(idle_index < index, "close preceded idle: {frames:#?}");
        assert!(answer["result"].is_object(), "{answer}");
    }
    connection.abort().await;
}

// Catches: the recovery watcher sends idle without completing the wait
// that holds the close response behind it.
#[tokio::test]
async fn closing_a_recovered_v2_turn_replies_after_cancelled_idle() {
    let fixture = DurableAcpFixture::new();
    let session = fixture.seed_running_session(ROOT);
    fixture.enable_running_recovery();
    fixture.block_recovery_observe();
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection).await;
    let (answer, before) = connection
        .request("session/resume", json!({"sessionId": session, "cwd": ROOT}))
        .await;
    assert!(answer["result"].is_object(), "{answer}");
    assert_eq!(states(&before), ["running"], "{before:#?}");
    tokio::time::timeout(WAIT, fixture.recovery_observe_began())
        .await
        .expect("recovery reached the held executor");
    let close = connection
        .send_request("session/close", json!({"sessionId": session}))
        .await;
    tokio::time::timeout(
        WAIT,
        connection.request("session/list", json!({"cwd": ROOT})),
    )
    .await
    .expect("the router processed close while recovery was held");
    fixture.release_recovery_observe();
    let idle = until_idle(&mut connection).await;
    assert_eq!(states(&idle), ["idle"], "{idle:#?}");
    assert_eq!(
        state(idle.last().unwrap()).unwrap()["stopReason"],
        "cancelled"
    );
    assert!(!idle.iter().any(|frame| frame["id"] == close), "{idle:#?}");
    let (answer, after) = tokio::time::timeout(WAIT, connection.response(close))
        .await
        .expect("close is answered after the recovered turn sends idle");
    assert!(answer["result"].is_object(), "{answer}");
    assert!(states(&after).is_empty(), "{after:#?}");
    connection.abort().await;
}

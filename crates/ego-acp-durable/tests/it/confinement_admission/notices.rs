use ego_acp_durable::serve::AcpNotices;
use serde_json::{Value, json};

use super::*;

fn router_with_notices(
    fixture: &support::DurableAcpFixture,
    admission: Arc<Admission>,
    notices: AcpNotices,
) -> ego_acp_durable::serve::AcpRouter {
    fixture.router_with_trust_and_notices(
        Some(Arc::new(Seat::new(Confinement::Ro))),
        Some(admission),
        None,
        notices,
    )
}

async fn failed_measurement(connection: &mut support::Connected, session: &str) -> Vec<Value> {
    let frames = frames_until(
        connection,
        Duration::from_secs(5),
        "the sandbox notice",
        |frame| frame["params"]["update"]["sessionUpdate"] == "notice",
    )
    .await;
    let frame = frames.last().unwrap();
    assert_eq!(frame["method"], "session/update");
    assert_eq!(frame["params"]["sessionId"], session);
    let notice = &frame["params"]["update"];
    assert_eq!(notice["title"], "Initial sandbox measurement failed");
    assert_eq!(notice["severity"], "error");
    frames
}

// Catches: the async admission failure reaches config controls but never reaches the idle client as a notice.
#[tokio::test]
async fn v2_idle_session_receives_failed_background_measurement_notice() {
    let fixture = support::DurableAcpFixture::new();
    let admission = Arc::new(Admission::failing());
    admission.blocks();
    let mut connection = support::Connected::new(v2_seat_router(&fixture, &admission));
    let session = open_v2(&mut connection).await;

    admission.release();

    let frames = failed_measurement(&mut connection, &session).await;
    assert!(
        !frames
            .iter()
            .any(|frame| v2_state(frame) == Some("running"))
    );
    assert!(!fixture.has_run(&session));
    connection.abort().await;
}

// Catches: closing the first connection aborts its producer, drops the queued notice, or replays it on every resume.
#[tokio::test]
async fn v2_resume_delivers_background_measurement_notice_queued_while_detached_once() {
    let fixture = support::DurableAcpFixture::new();
    let notices = AcpNotices::default();
    let admission = Arc::new(Admission::failing());
    admission.blocks();
    let mut first = support::Connected::new(router_with_notices(
        &fixture,
        Arc::clone(&admission),
        notices.clone(),
    ));
    let session = open_v2(&mut first).await;
    let (closed, _) = first
        .request("session/close", json!({"sessionId": session}))
        .await;
    assert!(closed["result"].is_object(), "{closed}");
    first.abort().await;
    admission.release();
    // The test uses a current-thread runtime. The measurement returns and the
    // producer publishes in the same execution step that signals completion.
    tokio::time::timeout(Duration::from_secs(5), admission.completed.notified())
        .await
        .expect("measurement keeps running after the connection closes");

    let new_connection = || {
        support::Connected::new(router_with_notices(
            &fixture,
            Arc::new(Admission::default()),
            notices.clone(),
        ))
    };
    let mut second = new_connection();
    initialize_v2(&mut second).await;
    let (resumed, replay) = second
        .request(
            "session/resume",
            json!({"sessionId": session, "cwd": ROOT, "replayFrom": {"type": "start"}}),
        )
        .await;
    assert!(resumed["result"].is_object(), "{resumed}");
    assert!(
        replay
            .iter()
            .any(|frame| frame["params"]["update"]["sessionUpdate"] == "replay_complete")
    );
    assert!(
        replay
            .iter()
            .all(|frame| frame["params"]["update"]["sessionUpdate"] != "notice")
    );
    failed_measurement(&mut second, &session).await;
    second.abort().await;

    let mut third = new_connection();
    initialize_v2(&mut third).await;
    let (resumed, _) = third
        .request("session/resume", json!({"sessionId": session, "cwd": ROOT}))
        .await;
    assert!(resumed["result"].is_object(), "{resumed}");
    let later = third.announced(ROOT).await;
    assert!(
        later.is_empty(),
        "delivered notice was replayed: {later:#?}"
    );
    third.abort().await;
}

// Catches: the terminal config update targets the closed seat, or a hung
// measurement leaves the resumed seat with no terminal update.
#[tokio::test(start_paused = true)]
async fn v2_resumed_seat_receives_terminal_sandbox_readiness() {
    for (finish, expected) in [(true, "ready"), (false, "failed")] {
        let fixture = support::DurableAcpFixture::new();
        let notices = AcpNotices::default();
        let admission = Arc::new(Admission::default());
        admission.blocks();
        let mut first = support::Connected::new(router_with_notices(
            &fixture,
            Arc::clone(&admission),
            notices.clone(),
        ));
        initialize_v2(&mut first).await;
        let (created, _) = first.request("session/new", json!({"cwd": ROOT})).await;
        let session = created["result"]["sessionId"].as_str().unwrap();
        assert_eq!(
            created["result"]["_meta"]["it.straus.ego/configOptions"]["state"], "pending",
            "{created}"
        );
        let (closed, _) = first
            .request("session/close", json!({"sessionId": session}))
            .await;
        assert!(closed["result"].is_object(), "{closed}");
        first.abort().await;

        // Keep the original setup in flight independently of the resume's
        // own admission, so it settles only after the new seat is attached.
        let mut second = support::Connected::new(router_with_notices(
            &fixture,
            Arc::new(Admission::default()),
            notices,
        ));
        initialize_v2(&mut second).await;
        let (resumed, _) = second
            .request("session/resume", json!({"sessionId": session, "cwd": ROOT}))
            .await;
        assert!(resumed["result"].is_object(), "{resumed}");
        if finish {
            admission.release();
        }

        let frames = frames_until(
            &mut second,
            Duration::from_secs(180),
            "terminal sandbox configuration",
            |frame| frame["params"]["update"]["sessionUpdate"] == "config_option_update",
        )
        .await;
        let frame = frames.last().unwrap();
        assert_eq!(frame["params"]["sessionId"], session, "{frame}");
        let update = &frame["params"]["update"];
        assert_eq!(
            update["_meta"]["it.straus.ego/configOptions"]["state"], expected,
            "{update}"
        );
        if finish {
            assert!(
                update["configOptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|option| option["configId"] == "sandbox"),
                "{update}"
            );
        } else {
            assert_eq!(update["configOptions"], json!([]), "{update}");
            assert_eq!(
                update["_meta"]["it.straus.ego/error"]["data"],
                "the initial sandbox measurement timed out",
                "{update}"
            );
            assert!(
                frames.iter().any(|frame| {
                    frame["params"]["update"]["title"] == "Initial sandbox measurement failed"
                }),
                "{frames:#?}"
            );
        }
        second.abort().await;
    }
}

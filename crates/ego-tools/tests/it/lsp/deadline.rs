use std::future::pending;
use std::time::Duration;

use serde_json::json;
use tokio::io::DuplexStream;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

use super::*;

struct FakeServers(std::sync::Mutex<Option<oneshot::Sender<()>>>);

impl DuplexSpawner for FakeServers {
    fn spawn(&self, spec: SpawnSpec) -> BoxFuture<'static, Result<DuplexHandle, TransportError>> {
        let stalled = if spec.argv()[0] == "rust-analyzer" {
            Some(self.0.lock().unwrap().take().expect("one stalled server"))
        } else {
            assert_eq!(spec.argv(), ["gopls"]);
            None
        };
        let (client, server) = tokio::io::duplex(8192);
        tokio::spawn(serve(server, stalled));
        Box::pin(async move { Ok(Box::new(Session(client.compat())) as DuplexHandle) })
    }
}

pub(super) async fn write_message(writer: &mut tokio::io::WriteHalf<DuplexStream>, message: Value) {
    let response = message.to_string();
    let header = format!("Content-Length: {}\r\n\r\n", response.len());
    writer.write_all(header.as_bytes()).await.unwrap();
    writer.write_all(response.as_bytes()).await.unwrap();
}

pub(super) async fn reply(
    writer: &mut tokio::io::WriteHalf<DuplexStream>,
    id: &Value,
    result: Value,
) {
    write_message(
        writer,
        json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
    .await;
}

pub(super) async fn initialize(
    reader: &mut tokio::io::BufReader<tokio::io::ReadHalf<DuplexStream>>,
    writer: &mut tokio::io::WriteHalf<DuplexStream>,
) {
    let initialize = read(reader).await.unwrap();
    assert_eq!(initialize["method"], "initialize");
    reply(writer, &initialize["id"], json!({"capabilities": {}})).await;
    assert_eq!(read(reader).await.unwrap()["method"], "initialized");
}

async fn serve(stream: DuplexStream, stalled: Option<oneshot::Sender<()>>) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::new(reader);
    initialize(&mut reader, &mut writer).await;

    if let Some(stalled) = stalled {
        let mut header = String::new();
        reader.read_line(&mut header).await.unwrap();
        let length: usize = header
            .trim_end()
            .strip_prefix("Content-Length: ")
            .unwrap()
            .parse()
            .unwrap();
        assert!(length > 8192, "the frame must fill the pipe");
        stalled.send(()).unwrap();
        pending::<()>().await;
    } else {
        assert_eq!(
            read(&mut reader).await.unwrap()["method"],
            "textDocument/didOpen"
        );
        let definition = read(&mut reader).await.unwrap();
        assert_eq!(definition["method"], "textDocument/definition");
        let uri = &definition["params"]["textDocument"]["uri"];
        let start = json!({"line": 0, "character": 0});
        reply(
            &mut writer,
            &definition["id"],
            json!({"uri": uri, "range": {"start": start, "end": start}}),
        )
        .await;
    }
}

// Catches a blocked didOpen write that exceeds the query budget and
// prevents a different language from initializing and answering.
#[tokio::test(start_paused = true)]
async fn a_stalled_lsp_write_times_out_without_blocking_another_language() {
    let dir = workspace();
    std::fs::write(dir.path().join("stalled.rs"), " ".repeat(1 << 20)).unwrap();
    let pool = LspPool::new(dir.path(), EnvPolicy::Inherited);
    let (started, writing) = oneshot::channel();
    let spawner = Arc::new(FakeServers(std::sync::Mutex::new(Some(started))));

    let start = Instant::now();
    let blocked = timeout(
        Duration::from_secs(35),
        pool.query(
            request(Operation::Definition, "stalled.rs", Some((1, 1))),
            spawner.clone(),
        ),
    );
    let responsive = async {
        timeout(Duration::from_secs(1), writing)
            .await
            .unwrap()
            .unwrap();
        let answer = timeout(
            Duration::from_secs(5),
            pool.query(
                request(Operation::Definition, "use.go", Some((1, 1))),
                spawner,
            ),
        )
        .await;
        (answer, start.elapsed())
    };
    let (stalled, (healthy, healthy_elapsed)) = tokio::join!(blocked, responsive);

    assert!(
        matches!(&stalled, Ok(Err(error)) if error.contains("writing") && error.contains("deadline"))
            && start.elapsed() <= Duration::from_secs(30)
            && matches!(&healthy, Ok(Ok(Answer::Locations(locations))) if locations.len() == 1 && locations[0].path == "use.go")
            && healthy_elapsed < start.elapsed(),
        "stalled at {:?}: {stalled:?}, other language at {healthy_elapsed:?}: {healthy:?}",
        start.elapsed(),
    );
}

use std::sync::Mutex;

use serde_json::json;
use tokio::io::{BufReader, DuplexStream, duplex, split};

use super::deadline::{initialize, reply, write_message};
use super::*;

struct FakeServer(Mutex<Option<DuplexStream>>);

impl DuplexSpawner for FakeServer {
    fn spawn(&self, spec: SpawnSpec) -> BoxFuture<'static, Result<DuplexHandle, TransportError>> {
        assert_eq!(spec.argv(), ["gopls"]);
        let client = self.0.lock().unwrap().take().expect("one server");
        Box::pin(async move { Ok(Box::new(Session(client.compat())) as DuplexHandle) })
    }
}

fn definition_at_revision(query: &Value, revision: &Value) -> Value {
    let line = revision.as_u64().unwrap() - 1;
    let position = json!({"line": line, "character": 0});
    json!({
        "uri": query["params"]["textDocument"]["uri"],
        "range": {"start": position, "end": position}
    })
}

// Catches: an overlapping didChange changing the first definition's result.
#[tokio::test(start_paused = true)]
async fn concurrent_lsp_queries_use_their_own_document_revisions() {
    let dir = workspace();
    let path = dir.path().join("use.go");
    std::fs::write(&path, "original\n").unwrap();
    let pool = LspPool::new(dir.path(), EnvPolicy::Inherited);
    let (client, server) = duplex(8192);
    let spawner = Arc::new(FakeServer(Mutex::new(Some(client))));
    let (reader, mut writer) = split(server);
    let mut reader = BufReader::new(reader);

    let first = pool.query(
        request(Operation::Definition, "use.go", Some((1, 1))),
        spawner.clone(),
    );
    tokio::pin!(first);
    let receive_first = async {
        initialize(&mut reader, &mut writer).await;
        (
            read(&mut reader).await.unwrap(),
            read(&mut reader).await.unwrap(),
        )
    };
    let (opened, original) = tokio::select! {
        answer = &mut first => panic!("definition answered before the server replied: {answer:?}"),
        frames = receive_first => frames,
    };
    assert_eq!(opened["params"]["textDocument"]["text"], "original\n");

    std::fs::write(&path, "replacement\nsecond line\n").unwrap();
    let second = pool.query(
        request(Operation::Definition, "use.go", Some((2, 1))),
        spawner,
    );
    tokio::pin!(second);
    // Peek without cancelling a partially read frame. Paused time waits
    // for the second query's blocking filesystem work before advancing.
    tokio::select! {
        biased;
        bytes = reader.fill_buf() => panic!("second query wrote early: {:?}", bytes.unwrap()),
        answer = &mut second => panic!("second query answered early: {answer:?}"),
        () = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
    }
    reply(
        &mut writer,
        &original["id"],
        definition_at_revision(&original, &opened["params"]["textDocument"]["version"]),
    )
    .await;
    let first = first.await.unwrap();

    let answer_updated = async {
        let changed = read(&mut reader).await.unwrap();
        assert_eq!(
            changed["params"]["contentChanges"][0]["text"],
            "replacement\nsecond line\n"
        );
        let updated = read(&mut reader).await.unwrap();
        reply(
            &mut writer,
            &updated["id"],
            definition_at_revision(&updated, &changed["params"]["textDocument"]["version"]),
        )
        .await;
    };
    let (second, ()) = tokio::join!(second, answer_updated);
    let second = second.unwrap();

    assert!(
        matches!(first, Answer::Locations(ref locations)
        if locations.len() == 1 && locations[0].line == 1
            && locations[0].text.as_deref() == Some("original")),
        "{first:?}"
    );
    assert!(
        matches!(second, Answer::Locations(ref locations)
        if locations.len() == 1 && locations[0].line == 2
            && locations[0].text.as_deref() == Some("second line")),
        "{second:?}"
    );
}

// Catches: a late old-version or versionless publish populating the new cache.
#[tokio::test(start_paused = true)]
async fn lsp_diagnostics_ignore_publishes_without_a_matching_revision() {
    let dir = workspace();
    let pool = LspPool::new(dir.path(), EnvPolicy::Inherited);
    let (client, server) = duplex(8192);
    let spawner = Arc::new(FakeServer(Mutex::new(Some(client))));
    let (reader, mut writer) = split(server);
    let mut reader = BufReader::new(reader);

    let warm = pool.query(
        request(Operation::Diagnostics, "use.go", None),
        spawner.clone(),
    );
    let opened = async {
        initialize(&mut reader, &mut writer).await;
        let opened = read(&mut reader).await.unwrap();
        let uri = opened["params"]["textDocument"]["uri"].clone();
        write_message(&mut writer, diagnostics(&uri, 1, "initial")).await;
        uri
    };
    let (warm, uri) = tokio::join!(warm, opened);
    assert!(matches!(
        warm.unwrap(),
        Answer::Diagnostics {
            published: true,
            ..
        }
    ));

    std::fs::write(dir.path().join("use.go"), "package updated\n").unwrap();
    let query = pool.query(
        request(Operation::Diagnostics, "use.go", None),
        spawner.clone(),
    );
    let send = async {
        let changed = read(&mut reader).await.unwrap();
        assert_eq!(changed["params"]["textDocument"]["version"], 2);
        write_message(&mut writer, diagnostics(&uri, 1, "old revision")).await;
        let mut unversioned = diagnostics(&uri, 1, "old revision with no version");
        unversioned["params"]
            .as_object_mut()
            .unwrap()
            .remove("version");
        write_message(&mut writer, unversioned).await;
        // The reply acknowledges that the client reader consumed both publishes.
        write_message(&mut writer, json!({"jsonrpc": "2.0", "id": 800, "method": "workspace/configuration", "params": {"items": []}})).await;
        assert_eq!(read(&mut reader).await.unwrap()["id"], 800);
    };
    let (answer, ()) = tokio::join!(query, send);
    let answer = answer.unwrap();
    assert!(
        matches!(answer, Answer::Diagnostics { published: false, ref items } if items.is_empty()),
        "{answer:?}"
    );

    let query = pool.query(request(Operation::Diagnostics, "use.go", None), spawner);
    let current = diagnostics(&uri, 2, "current revision");
    let send = write_message(&mut writer, current);
    let (answer, ()) = tokio::join!(query, send);
    let answer = answer.unwrap();
    assert!(
        matches!(answer, Answer::Diagnostics { published: true, ref items }
        if items.len() == 1 && items[0].message == "current revision"),
        "{answer:?}"
    );
}

fn diagnostics(uri: &Value, version: u32, message: &str) -> Value {
    let position = json!({"line": 0, "character": 0});
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": uri,
            "version": version,
            "diagnostics": [{"range": {"start": position, "end": position}, "message": message}]
        }
    })
}

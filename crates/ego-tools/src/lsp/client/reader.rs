//! Dispatch language server responses, requests and diagnostics.

use serde_json::{Value, json};
use tokio::time::Instant;

use super::super::frame::read_frame;
use super::{Connection, Published};

pub(super) async fn read_loop(
    mut reader: impl futures::AsyncBufRead + Unpin,
    connection: &Connection,
) {
    let reason = loop {
        let message = match read_frame(&mut reader).await {
            Ok(Some(message)) => message,
            Ok(None) => break "the language server exited".to_owned(),
            Err(error) => break error,
        };
        let method = message.get("method").and_then(Value::as_str);
        match (method, message.get("id")) {
            // A response to one of our requests.
            (None, Some(id)) => {
                let Some(id) = id.as_i64() else { continue };
                let reply = connection
                    .state
                    .lock()
                    .expect("lsp state")
                    .pending
                    .remove(&id);
                if let Some(reply) = reply {
                    let result = match message.get("error") {
                        Some(error) => Err(format!(
                            "the language server refused the request: {}",
                            error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("no message")
                        )),
                        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = reply.send(result);
                }
            }
            // A request from the server. Answer so it does not wait: empty
            // configuration, and acceptance of progress and registrations.
            (Some(method), Some(id)) => {
                let result = if method == "workspace/configuration" {
                    let items = message
                        .pointer("/params/items")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    Value::Array(vec![Value::Null; items])
                } else {
                    Value::Null
                };
                let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let deadline = Instant::now() + super::super::REQUEST;
                if let Err(error) = connection.write(method, &answer, None, deadline).await {
                    break error;
                }
            }
            (Some("textDocument/publishDiagnostics"), None) => {
                let Some(uri) = message.pointer("/params/uri").and_then(Value::as_str) else {
                    continue;
                };
                let version = message.pointer("/params/version").and_then(Value::as_i64);
                let items = message
                    .pointer("/params/diagnostics")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                {
                    let mut shared = connection.state.lock().expect("lsp state");
                    shared.publishes += 1;
                    let generation = shared.publishes;
                    let Some(document) = shared.diagnostics.get_mut(uri) else {
                        continue;
                    };
                    // Wire order cannot tie a versionless publish to the text
                    // we just sent; it may be a late result for older text.
                    if version != Some(document.version) {
                        continue;
                    }
                    document.latest = Some(Published { generation, items });
                }
                connection.published.notify_waiters();
            }
            // Log and progress notifications carry nothing the tool reports.
            _ => {}
        }
    };
    connection.close(reason);
}

//! One language server connection: JSON-RPC 2.0 with `Content-Length`
//! framing over the server's stdio (LSP 3.17 "Base Protocol").

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::io::{AsyncReadExt as _, BufReader};
use futures::{AsyncRead, AsyncWrite};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

mod reader;

use super::frame::write_frame;
use reader::read_loop;

type Writer = Box<dyn AsyncWrite + Send + Unpin>;
type Reply = oneshot::Sender<Result<Value, String>>;

/// The diagnostics a server last published for one document.
#[derive(Debug, Clone)]
pub(crate) struct Published {
    /// Orders the accepted publishes for the diagnostics settle window.
    pub(crate) generation: u64,
    pub(crate) items: Vec<Value>,
}

struct DocumentDiagnostics {
    version: i64,
    latest: Option<Published>,
}

#[derive(Default)]
struct Shared {
    pending: HashMap<i64, Reply>,
    diagnostics: HashMap<String, DocumentDiagnostics>,
    publishes: u64,
    closed: Option<String>,
}

struct Connection {
    writer: tokio::sync::Mutex<Option<Writer>>,
    state: Mutex<Shared>,
    published: Notify,
    closed: CancellationToken,
}

pub(crate) struct Client {
    connection: Arc<Connection>,
    next_id: AtomicI64,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Client {
    fn drop(&mut self) {
        // The reader holds the read half; ending it drops the last owner of
        // the process stdio, which terminates the server's process tree.
        self.reader.abort();
    }
}

impl Client {
    pub(crate) fn start(stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Self {
        let (read, write) = stream.split();
        let connection = Arc::new(Connection {
            writer: tokio::sync::Mutex::new(Some(Box::new(write))),
            state: Mutex::default(),
            published: Notify::new(),
            closed: CancellationToken::new(),
        });
        let reader = {
            let connection = Arc::clone(&connection);
            tokio::spawn(async move {
                tokio::select! {
                    _ = connection.closed.cancelled() => {}
                    () = read_loop(BufReader::new(read), &connection) => {}
                }
            })
        };
        Self {
            connection,
            next_id: AtomicI64::new(1),
            reader,
        }
    }

    /// Send a request and wait for its response.
    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        {
            let mut shared = self.connection.state.lock().expect("lsp state");
            if let Some(reason) = &shared.closed {
                return Err(reason.clone());
            }
            shared.pending.insert(id, reply);
        }
        let _pending = PendingRequest(&self.connection, id);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.connection
            .write(method, &message, None, deadline)
            .await?;
        match timeout_at(deadline, answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("the language server connection closed".into()),
            Err(_) => Err(format!(
                "the language server did not answer {method} before the query deadline"
            )),
        }
    }

    pub(crate) async fn notify(
        &self,
        method: &str,
        params: Value,
        document_revision: Option<(&str, i64)>,
        deadline: Instant,
    ) -> Result<(), String> {
        self.connection
            .write(
                method,
                &json!({"jsonrpc": "2.0", "method": method, "params": params}),
                document_revision,
                deadline,
            )
            .await
    }

    /// Whether the connection ended: the server exited or broke the protocol.
    pub(crate) fn is_closed(&self) -> bool {
        self.connection
            .state
            .lock()
            .expect("lsp state")
            .closed
            .is_some()
    }

    /// The diagnostics last published for `uri`, if any.
    pub(crate) fn last_published(&self, uri: &str) -> Option<Published> {
        self.connection
            .state
            .lock()
            .expect("lsp state")
            .diagnostics
            .get(uri)
            .and_then(|document| document.latest.clone())
    }

    /// Wait for a new publish, then allow follow-up publishes until the
    /// document is quiet or the query deadline arrives.
    pub(crate) async fn diagnostics_after(
        &self,
        uri: &str,
        deadline: Instant,
        settle: Duration,
    ) -> Option<Published> {
        let mut latest: Option<Published> = None;
        let mut until = deadline;
        loop {
            let notified = self.connection.published.notified();
            if let Some(next) = self.last_published(uri).filter(|next| {
                latest
                    .as_ref()
                    .is_none_or(|value| next.generation > value.generation)
            }) {
                latest = Some(next);
                until = deadline.min(Instant::now() + settle);
            }
            if self.is_closed() || Instant::now() >= until {
                return latest;
            }
            if timeout_at(until, notified).await.is_err() {
                return latest;
            }
        }
    }
}

struct PendingRequest<'a>(&'a Connection, i64);

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .expect("lsp state")
            .pending
            .remove(&self.1);
    }
}

impl Connection {
    async fn write(
        &self,
        method: &str,
        message: &Value,
        document_revision: Option<(&str, i64)>,
        deadline: Instant,
    ) -> Result<(), String> {
        let timed_out =
            || format!("the language server exceeded the deadline while writing {method}");
        let mut slot = timeout_at(deadline, self.writer.lock())
            .await
            .map_err(|_| timed_out())?;
        if let Some(reason) = &self.state.lock().expect("lsp state").closed {
            return Err(reason.clone());
        }
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        let mut writer = slot.take().expect("open connection has a writer");
        let mut write = InterruptedWrite(Some(self));
        if let Some((uri, version)) = document_revision {
            // Accept immediate diagnostics for this revision. A cancelled
            // write from here closes the connection and discards this cache.
            self.state.lock().expect("lsp state").diagnostics.insert(
                uri.to_owned(),
                DocumentDiagnostics {
                    version,
                    latest: None,
                },
            );
        }
        let result = match timeout_at(deadline, write_frame(&mut writer, message)).await {
            Ok(Ok(())) => {
                *slot = Some(writer);
                Ok(())
            }
            Ok(Err(error)) => Err(format!(
                "cannot write {method} to the language server: {error}"
            )),
            Err(_) => Err(timed_out()),
        };
        if let Err(reason) = &result {
            self.close(reason.clone());
        }
        write.0 = None;
        result
    }

    fn close(&self, reason: String) {
        let pending = {
            let mut state = self.state.lock().expect("lsp state");
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(reason.clone());
            std::mem::take(&mut state.pending)
        };
        for (_, reply) in pending {
            let _ = reply.send(Err(reason.clone()));
        }
        self.closed.cancel();
        self.published.notify_waiters();
    }
}

/// A cancelled frame may have left a partial message on the stream.
struct InterruptedWrite<'a>(Option<&'a Connection>);

impl Drop for InterruptedWrite<'_> {
    fn drop(&mut self) {
        if let Some(connection) = self.0 {
            connection.close("writing an LSP frame was interrupted".into());
        }
    }
}

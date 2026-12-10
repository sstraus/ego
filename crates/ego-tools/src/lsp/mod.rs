//! The language servers of one session, behind [`ego_core::code_intel::CodeIntel`].
//!
//! A server starts at the first query for its language, through the run's
//! guarded duplex spawner, so it runs under the run's confinement like an
//! MCP stdio server. It stays up for the session; dropping the pool drops
//! the connection, which terminates the server's process tree.

mod client;
mod frame;
mod location;
mod server;
mod text;

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ego_core::code_intel::{Answer, CodeIntel, CodeIntelRequest, Diagnostic, Operation};
use ego_core::permit::{DuplexSpawner, EnvPolicy};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use tokio::time::{Instant, timeout_at};

use server::Running;

const REQUEST: Duration = Duration::from_secs(30);
const DIAGNOSTICS: Duration = Duration::from_secs(20);
const SETTLE: Duration = Duration::from_millis(500);
/// The largest source file sent to a server.
const MAX_FILE: u64 = 4 * 1024 * 1024;

type ServerSlot = Arc<tokio::sync::Mutex<Option<Running>>>;
type DocumentSlot = Arc<tokio::sync::Mutex<()>>;
type Documents = Mutex<HashMap<PathBuf, DocumentSlot>>;

struct DocumentQuery<'a> {
    documents: &'a Documents,
    path: &'a Path,
    slot: Option<DocumentSlot>,
}

impl<'a> DocumentQuery<'a> {
    fn new(documents: &'a Documents, path: &'a Path) -> Self {
        let slot = Arc::clone(
            documents
                .lock()
                .expect("lsp document map")
                .entry(path.to_owned())
                .or_default(),
        );
        Self {
            documents,
            path,
            slot: Some(slot),
        }
    }

    fn slot(&self) -> &tokio::sync::Mutex<()> {
        self.slot.as_deref().expect("live document slot")
    }
}

impl Drop for DocumentQuery<'_> {
    fn drop(&mut self) {
        let mut documents = self.documents.lock().expect("lsp document map");
        // Drop the query's reference under the map lock so concurrent drops
        // cannot both mistake each other for a remaining waiter.
        drop(self.slot.take());
        if documents
            .get(self.path)
            .is_some_and(|slot| Arc::strong_count(slot) == 1)
        {
            documents.remove(self.path);
        }
    }
}

/// The language servers of one session; clones share them.
#[derive(Clone)]
pub struct LspPool {
    inner: Arc<Pool>,
}

struct Pool {
    root: PathBuf,
    /// `root` as a server's file URI names it. A Windows canonical root is
    /// verbatim (`\\?\C:\...`); the URI round trip gives `C:\...`, which
    /// is how every location the server returns is spelled.
    uri_root: PathBuf,
    environment: EnvPolicy,
    servers: Mutex<HashMap<&'static [&'static str], ServerSlot>>,
    documents: Documents,
}

impl LspPool {
    /// `root` is the workspace; `environment` is the exec tool's.
    pub fn new(root: &Path, environment: EnvPolicy) -> Self {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let uri_root = url::Url::from_directory_path(&root)
            .ok()
            .and_then(|uri| uri.to_file_path().ok())
            .unwrap_or_else(|| root.clone());
        Self {
            inner: Arc::new(Pool {
                root,
                uri_root,
                environment,
                servers: Mutex::new(HashMap::new()),
                documents: Mutex::new(HashMap::new()),
            }),
        }
    }
}

impl CodeIntel for LspPool {
    fn query(
        &self,
        request: CodeIntelRequest,
        spawner: Arc<dyn DuplexSpawner>,
    ) -> BoxFuture<'static, Result<Answer, String>> {
        let pool = Arc::clone(&self.inner);
        Box::pin(async move { pool.answer(request, spawner).await })
    }
}

impl Pool {
    async fn answer(
        self: Arc<Self>,
        request: CodeIntelRequest,
        spawner: Arc<dyn DuplexSpawner>,
    ) -> Result<Answer, String> {
        let deadline = Instant::now()
            + match request.operation {
                Operation::Diagnostics => DIAGNOSTICS,
                Operation::Definition | Operation::References => REQUEST,
            };
        let path = blocking_io(deadline, {
            let pool = Arc::clone(&self);
            let asked = request.path.clone();
            move || pool.resolve(&asked)
        })
        .await??;
        let (server, language) = text::server_for(&path).ok_or_else(|| {
            format!(
                "no language server is known for {}; lsp supports {}",
                request.path,
                text::SUPPORTED
            )
        })?;
        let uri = url::Url::from_file_path(&path)
            .map_err(|()| format!("{} has no file URI", path.display()))?;
        let document = DocumentQuery::new(&self.documents, &path);
        // Keep this revision stable on the connection until the answer arrives.
        let _document = timeout_at(deadline, document.slot().lock())
            .await
            .map_err(|_| {
                format!(
                    "{} exceeded the query deadline waiting for its pending LSP query",
                    path.display()
                )
            })?;
        let source = blocking_io(deadline, {
            let path = path.clone();
            move || read_source(&path)
        })
        .await??;

        let slot = Arc::clone(
            self.servers
                .lock()
                .expect("lsp server map")
                .entry(server.argv)
                .or_default(),
        );
        let mut slot = timeout_at(deadline, slot.lock()).await.map_err(|_| {
            format!("the language server {} exceeded the query deadline while waiting for document sync", server.argv[0])
        })?;
        // A server whose transport closed is replaced on the next query.
        if slot
            .as_ref()
            .is_some_and(|running| running.client.is_closed())
        {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(
                Running::start(
                    &self.root,
                    &self.environment,
                    server.argv,
                    spawner,
                    deadline,
                )
                .await?,
            );
        }
        let running = slot.as_mut().expect("server started above");
        let changed = match running
            .sync(uri.as_str(), language, &source, deadline)
            .await
        {
            Ok(changed) => changed,
            Err(error) => {
                *slot = None;
                return Err(error);
            }
        };
        let client = Arc::clone(&running.client);
        drop(slot);

        match request.operation {
            Operation::Diagnostics => {
                let published = match (changed, client.last_published(uri.as_str())) {
                    (false, Some(published)) => Some(published),
                    _ => {
                        client
                            .diagnostics_after(uri.as_str(), deadline, SETTLE)
                            .await
                    }
                };
                Ok(match published {
                    Some(published) => Answer::Diagnostics {
                        published: true,
                        items: published
                            .items
                            .iter()
                            .filter_map(|item| diagnostic(item, &source))
                            .collect(),
                    },
                    None => Answer::Diagnostics {
                        published: false,
                        items: Vec::new(),
                    },
                })
            }
            Operation::Definition | Operation::References => {
                let at = request.position.expect("parse requires a position");
                let line = text::line_of(&source, at.line as usize - 1)
                    .ok_or_else(|| format!("{} has no line {}", request.path, at.line))?;
                let mut params = json!({
                    "textDocument": {"uri": uri.as_str()},
                    "position": {"line": at.line - 1, "character": text::utf16_offset(line, at.column)},
                });
                let method = if request.operation == Operation::Definition {
                    "textDocument/definition"
                } else {
                    params["context"] = json!({"includeDeclaration": true});
                    "textDocument/references"
                };
                let result = client.request(method, params, deadline).await?;
                let source_path = uri.to_file_path().ok();
                let root = self.uri_root.clone();
                let locations = blocking_io(deadline, move || {
                    location::locations(&root, &result, source_path.as_deref(), &source)
                })
                .await?;
                Ok(Answer::Locations(locations))
            }
        }
    }

    /// The asked file, which must be inside the workspace.
    fn resolve(&self, asked: &str) -> Result<PathBuf, String> {
        let joined = self.root.join(asked);
        let path = joined
            .canonicalize()
            .map_err(|error| format!("{asked}: {error}"))?;
        if !path.starts_with(&self.root) {
            return Err(format!(
                "{asked} is outside the workspace; lsp answers only for workspace files"
            ));
        }
        Ok(path)
    }
}

async fn blocking_io<T: Send + 'static>(
    deadline: Instant,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let mut task = tokio::task::spawn_blocking(work);
    match timeout_at(deadline, &mut task).await {
        Ok(result) => result.map_err(|error| format!("the LSP source reader failed: {error}")),
        Err(_) => {
            // Cancel queued work; the OS may still finish a read already in progress.
            task.abort();
            Err("reading LSP source files exceeded the query deadline".into())
        }
    }
}

fn read_source(path: &Path) -> Result<String, String> {
    let io_error = |error| format!("{}: {error}", path.display());
    let not_regular = || format!("{} is not a regular file", path.display());
    let too_large = || {
        format!(
            "{} exceeds the LSP source limit of {MAX_FILE} bytes",
            path.display()
        )
    };
    if !std::fs::metadata(path).map_err(io_error)?.is_file() {
        return Err(not_regular());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // A path may be replaced by a FIFO between metadata and open.
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(not_regular());
    }
    if metadata.len() > MAX_FILE {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(too_large());
    }
    String::from_utf8(bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn diagnostic(item: &Value, source: &str) -> Option<Diagnostic> {
    let start = item.pointer("/range/start")?;
    let line = start.get("line")?.as_u64()? as u32;
    let offset = start.get("character")?.as_u64()? as u32;
    let column = text::line_of(source, line as usize)
        .map_or(offset + 1, |text| text::char_column(text, offset));
    Some(Diagnostic {
        line: line + 1,
        column,
        severity: match item.get("severity").and_then(Value::as_u64) {
            Some(1) => Some("error"),
            Some(2) => Some("warning"),
            Some(3) => Some("information"),
            Some(4) => Some("hint"),
            _ => None,
        },
        source: item
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_owned),
        code: match item.get("code") {
            Some(Value::String(code)) => Some(code.clone()),
            Some(Value::Number(code)) => Some(code.to_string()),
            _ => None,
        },
        message: item.get("message")?.as_str()?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: the reader blocking in open on a FIFO with no writer.
    #[cfg(unix)]
    #[test]
    fn lsp_source_read_rejects_a_fifo_without_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.go");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRUSR).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        // If open regresses, let the test fail without joining the blocked reader.
        let reader = std::thread::spawn(move || send.send(read_source(&path)).unwrap());
        let result = receive
            .recv_timeout(Duration::from_secs(2))
            .expect("the FIFO blocked the source reader");
        reader.join().unwrap();
        assert!(
            matches!(result, Err(ref e) if e.contains("not a regular file")),
            "{result:?}"
        );
    }

    // Catches: keeping idle paths forever, or evicting their lock while a
    // query is waiting and letting a third query use a different lock.
    #[test]
    fn lsp_document_slot_lives_until_the_last_query_drops() {
        let documents = Documents::default();
        let path = Path::new("source.go");
        let first = DocumentQuery::new(&documents, path);
        let waiting = DocumentQuery::new(&documents, path);
        drop(first);
        let third = DocumentQuery::new(&documents, path);
        assert!(std::ptr::eq(waiting.slot(), third.slot()));
        drop(waiting);
        drop(third);
        assert!(documents.lock().unwrap().is_empty());
    }
}

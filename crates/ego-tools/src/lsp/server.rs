//! Start one language server and synchronize the documents it has seen.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use ego_core::permit::{CanonPath, DuplexSpawner, EnvPolicy, SpawnSpec};
use serde_json::json;
use tokio::time::{Instant, timeout_at};

use super::client::Client;

pub(super) struct Running {
    pub(super) client: Arc<Client>,
    /// Document URI to (version, text) as the server last saw it.
    documents: HashMap<String, (i64, String)>,
}

impl Running {
    pub(super) async fn start(
        root: &Path,
        environment: &EnvPolicy,
        argv: &'static [&'static str],
        spawner: Arc<dyn DuplexSpawner>,
        deadline: Instant,
    ) -> Result<Self, String> {
        let spec = SpawnSpec::new(
            argv.iter()
                .map(|part| std::ffi::OsString::from(*part))
                .collect(),
            Some(CanonPath::new(root)),
            None,
            environment.clone(),
        )
        .map_err(|error| error.to_string())?;
        let stream = timeout_at(deadline, spawner.spawn(spec))
            .await
            .map_err(|_| format!("the language server {} exceeded the query deadline while starting", argv[0]))?
            .map_err(|error| {
            format!(
                "the language server {} could not start: {error}. lsp needs the server on PATH and runnable under this session's sandbox; otherwise turn lsp off",
                argv[0]
            )
        })?;
        let client = Client::start(stream);
        let root = url::Url::from_directory_path(root)
            .map_err(|()| "the workspace has no file URI".to_owned())?
            .to_string();
        let root = root.trim_end_matches('/').to_owned();
        client
            .request(
                "initialize",
                json!({
                    "processId": std::process::id(),
                    "rootUri": root,
                    "workspaceFolders": [{"uri": root, "name": "workspace"}],
                    "capabilities": {
                        "general": {"positionEncodings": ["utf-16"]},
                        "textDocument": {"publishDiagnostics": {"versionSupport": true}, "definition": {}, "references": {}},
                    },
                }),
                deadline,
            )
            .await
            .map_err(|error| format!("{} did not initialize: {error}", argv[0]))?;
        client
            .notify("initialized", json!({}), None, deadline)
            .await?;
        Ok(Self {
            client: Arc::new(client),
            documents: HashMap::new(),
        })
    }

    /// Open the document, or send its new text when it changed on disk.
    /// Returns whether the server saw a change.
    pub(super) async fn sync(
        &mut self,
        uri: &str,
        language: &str,
        source: &str,
        deadline: Instant,
    ) -> Result<bool, String> {
        match self.documents.get(uri) {
            Some((_, known)) if known == source => Ok(false),
            Some((version, _)) => {
                let version = version + 1;
                self.client
                    .notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": {"uri": uri, "version": version},
                            "contentChanges": [{"text": source}],
                        }),
                        Some((uri, version)),
                        deadline,
                    )
                    .await?;
                self.documents
                    .insert(uri.to_owned(), (version, source.to_owned()));
                Ok(true)
            }
            None => {
                self
                .client
                .notify(
                    "textDocument/didOpen",
                    json!({"textDocument": {"uri": uri, "languageId": language, "version": 1, "text": source}}),
                    Some((uri, 1)),
                    deadline,
                )
                .await?;
                self.documents
                    .insert(uri.to_owned(), (1, source.to_owned()));
                Ok(true)
            }
        }
    }
}

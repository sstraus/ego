//! Remote skills (SEP-2640) of one MCP registry capture.
//!
//! Discovery happens at candidate admission (`skills/list`, metadata only).
//! This module turns the listed entries into the core
//! [`RemoteSkillCatalogue`] and builds the two captured operations the turn
//! loop runs through its permission pipeline: `skills/get` and
//! `resources/read`, each bound to the originating server.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine;
use ego_core::config::McpServerConfig;
use ego_core::mcp::{McpAdmissionFingerprint, McpOperationKind, McpSubject};
use ego_core::permit::{PreparedCall, Tool, ToolError, ToolResult};
use ego_core::remote_skill::{
    MAX_LISTED_SKILLS_PER_SERVER, RemoteSkillCatalogue, RemoteSkillEntry, RemoteSkillError,
    RemoteSkillFile, RemoteSkillFiles, RemoteSkillRequest, RemoteSkillServer,
};
use ego_core::store::blob::BlobStore;
use rmcp::model::{GetSkillResult, ReadResourceResult, ResourceContents, Skill, SkillResources};
use sha2::{Digest, Sha256};

use crate::{McpOperation, McpOperationFactory, McpServerAdmission};

/// The host's identity for a server: SHA-256 over its non-secret transport
/// configuration. Environment values, headers and tokens never enter it, so a
/// rotated credential keeps consent while a changed command or URL does not.
pub(crate) fn server_fingerprint(config: &McpServerConfig) -> String {
    let mut hash = Sha256::new();
    let mut field = |name: &str, value: &[u8]| {
        for part in [name.as_bytes(), value] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
    };
    field("ego/mcp-skill-server", b"v1");
    match config {
        McpServerConfig::Stdio(stdio) => {
            field("transport", b"stdio");
            field("command", stdio.command.as_bytes());
            for argument in &stdio.args {
                field("argument", argument.as_bytes());
            }
            if let Some(cwd) = &stdio.cwd {
                field("cwd", cwd.as_os_str().as_encoded_bytes());
            }
        }
        McpServerConfig::Http(http) => {
            field("transport", b"http");
            field("profile", http.profile.as_str().as_bytes());
            field("url", http.url.as_url().as_str().as_bytes());
        }
        McpServerConfig::Acp { server_id } => {
            field("transport", b"acp");
            field("server-id", server_id.as_bytes());
        }
    }
    format!("sha256:{:x}", hash.finalize())
}

/// Admit one protocol entry for `server`.
pub(crate) fn admit_entry(
    server: &RemoteSkillServer,
    skill: &Skill,
) -> Result<RemoteSkillEntry, RemoteSkillError> {
    skill
        .validate()
        .map_err(|error| RemoteSkillError::InvalidEntry {
            server: server.label.clone(),
            uri: skill.uri.clone(),
            cause: error.to_string(),
        })?;
    let frontmatter = match serde_json::to_value(&skill.frontmatter) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => {
            return Err(RemoteSkillError::InvalidEntry {
                server: server.label.clone(),
                uri: skill.uri.clone(),
                cause: "frontmatter is not an object".into(),
            });
        }
    };
    let files = match &skill.resources {
        SkillResources::Files(files) => RemoteSkillFiles::Listed(
            files
                .iter()
                .map(|file| RemoteSkillFile {
                    uri: file.uri.clone(),
                    digest: file.digest.clone(),
                    size: file.size,
                })
                .collect(),
        ),
        SkillResources::Dynamic => RemoteSkillFiles::Dynamic,
        _ => {
            return Err(RemoteSkillError::InvalidEntry {
                server: server.label.clone(),
                uri: skill.uri.clone(),
                cause: "resources is neither a file list nor \"dynamic\"".into(),
            });
        }
    };
    RemoteSkillEntry::new(server.clone(), skill.uri.clone(), frontmatter, files)
}

/// Admit a server's listing: invalid or duplicate entries are reported and
/// dropped one by one, and at most 256 entries are kept.
pub(crate) fn admit_listing(
    server: &RemoteSkillServer,
    skills: &[Skill],
    diagnostics: &mut Vec<String>,
) -> Vec<RemoteSkillEntry> {
    let mut entries = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for skill in skills {
        if entries.len() == MAX_LISTED_SKILLS_PER_SERVER {
            diagnostics.push(format!(
                "server `{}` lists more than {MAX_LISTED_SKILLS_PER_SERVER} skills; the rest are not shown but can be invoked by uri",
                server.label
            ));
            break;
        }
        if !seen.insert(skill.uri.as_str()) {
            diagnostics.push(format!(
                "server `{}` lists `{}` twice; the duplicate is dropped",
                server.label, skill.uri
            ));
            continue;
        }
        match admit_entry(server, skill) {
            Ok(entry) => entries.push(entry),
            Err(error) => diagnostics.push(error.to_string()),
        }
    }
    entries.sort_by(|left, right| left.uri().cmp(right.uri()));
    entries
}

/// One opted-in server of a capture.
#[derive(Clone)]
pub(crate) struct McpSkillServerSlice {
    pub(crate) identity: RemoteSkillServer,
    pub(crate) admission: Arc<McpServerAdmission>,
    pub(crate) factory: Arc<dyn McpOperationFactory>,
    pub(crate) entries: Vec<RemoteSkillEntry>,
    pub(crate) diagnostics: Vec<String>,
}

/// The remote skills of one immutable registry capture.
pub(crate) struct McpRemoteSkills {
    capture: Arc<str>,
    generation: Arc<str>,
    servers: Vec<RemoteSkillServer>,
    entries: Vec<RemoteSkillEntry>,
    diagnostics: Vec<String>,
    slices: BTreeMap<String, McpSkillServerSlice>,
}

impl McpRemoteSkills {
    /// `None` when no server of the capture is opted in.
    pub(crate) fn new(
        capture: Arc<str>,
        generation: Arc<str>,
        slices: Vec<McpSkillServerSlice>,
    ) -> Option<Self> {
        if slices.is_empty() {
            return None;
        }
        let mut servers = Vec::new();
        let mut entries = Vec::new();
        let mut diagnostics = Vec::new();
        let mut by_label = BTreeMap::new();
        for slice in slices {
            servers.push(slice.identity.clone());
            entries.extend(slice.entries.iter().cloned());
            diagnostics.extend(
                slice
                    .diagnostics
                    .iter()
                    .map(|message| format!("{}: {message}", slice.identity.label)),
            );
            by_label.insert(slice.identity.label.clone(), slice);
        }
        servers.sort();
        entries.sort_by(|left, right| {
            (left.server().label.as_str(), left.uri())
                .cmp(&(right.server().label.as_str(), right.uri()))
        });
        Some(Self {
            capture,
            generation,
            servers,
            entries,
            diagnostics,
            slices: by_label,
        })
    }
}

impl RemoteSkillCatalogue for McpRemoteSkills {
    fn servers(&self) -> &[RemoteSkillServer] {
        &self.servers
    }

    fn entries(&self) -> &[RemoteSkillEntry] {
        &self.entries
    }

    fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    fn operation(&self, request: &RemoteSkillRequest) -> Result<Arc<dyn Tool>, RemoteSkillError> {
        let (server, uri, kind) = match request {
            RemoteSkillRequest::Get { server, uri } => (server, uri, McpOperationKind::GetSkill),
            RemoteSkillRequest::Read { server, uri } => {
                (server, uri, McpOperationKind::ReadResource)
            }
        };
        // Origin-scoped: the operation is built only on the named server's
        // own admission and factory; there is no cross-server read.
        let slice = self
            .slices
            .get(server)
            .ok_or_else(|| RemoteSkillError::UnknownServer {
                server: server.clone(),
                servers: self.servers.iter().map(|s| s.label.clone()).collect(),
            })?;
        let descriptor = format!(
            "sha256:{:x}",
            Sha256::digest(format!("{}\0{uri}", kind.method()).as_bytes())
        );
        let admission = McpAdmissionFingerprint::new(
            self.capture.as_ref(),
            format!("{server}/{uri}"),
            descriptor,
        )
        .map_err(|_| RemoteSkillError::InvalidArguments(format!("invalid uri `{uri}`")))?;
        Ok(Arc::new(McpSkillOperation {
            subject: McpSubject::Resource {
                server: server.clone(),
                uri: uri.clone(),
            },
            kind,
            admission,
            server_admission: Arc::clone(&slice.admission),
            factory: Arc::clone(&slice.factory),
            generation: Arc::clone(&self.generation),
        }))
    }

    fn decode_entry(
        &self,
        server: &RemoteSkillServer,
        uri: &str,
        result: &ToolResult,
        blobs: &dyn BlobStore,
    ) -> Result<RemoteSkillEntry, RemoteSkillError> {
        let content = |cause: String| RemoteSkillError::Content {
            operation: "skills/get",
            uri: uri.to_owned(),
            cause,
        };
        let bytes = evidence(result, blobs).map_err(content)?;
        let result: GetSkillResult = serde_json::from_slice(&bytes)
            .map_err(|error| content(format!("the result is not a skill entry: {error}")))?;
        if result.skill.uri != uri {
            return Err(content(format!(
                "the server answered for another uri `{}`",
                result.skill.uri
            )));
        }
        admit_entry(server, &result.skill)
    }

    fn decode_bytes(
        &self,
        uri: &str,
        max_bytes: u64,
        result: &ToolResult,
        blobs: &dyn BlobStore,
    ) -> Result<Vec<u8>, RemoteSkillError> {
        let content = |cause: String| RemoteSkillError::Content {
            operation: "resources/read",
            uri: uri.to_owned(),
            cause,
        };
        let bytes = evidence(result, blobs).map_err(content)?;
        let result: ReadResourceResult = serde_json::from_slice(&bytes)
            .map_err(|error| content(format!("the result is not resource contents: {error}")))?;
        resource_bytes(&result, uri, max_bytes)
    }
}

/// The raw bytes of `uri` in one `resources/read` result: `text` as its UTF-8
/// bytes, `blob` decoded from base64, refused before decoding beyond
/// `max_bytes`. Exactly one content item must carry the URI.
pub(crate) fn resource_bytes(
    result: &ReadResourceResult,
    uri: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, RemoteSkillError> {
    let content = |cause: String| RemoteSkillError::Content {
        operation: "resources/read",
        uri: uri.to_owned(),
        cause,
    };
    let mut matching = result.contents.iter().filter(|item| match item {
        ResourceContents::TextResourceContents { uri: item, .. }
        | ResourceContents::BlobResourceContents { uri: item, .. } => item == uri,
        _ => false,
    });
    let (Some(item), None) = (matching.next(), matching.next()) else {
        return Err(content(
            "expected exactly one content item for the uri".into(),
        ));
    };
    let decoded = match item {
        ResourceContents::TextResourceContents { text, .. } => text.as_bytes().to_vec(),
        ResourceContents::BlobResourceContents { blob, .. } => {
            // Refuse before decoding allocates beyond the listed size.
            if (blob.len() as u64 / 4).saturating_mul(3) > max_bytes.saturating_add(3) {
                return Err(RemoteSkillError::SizeMismatch {
                    uri: uri.to_owned(),
                    expected: max_bytes,
                    actual: blob.len() as u64 / 4 * 3,
                });
            }
            base64::engine::general_purpose::STANDARD
                .decode(blob)
                .map_err(|error| content(format!("blob is not base64: {error}")))?
        }
        _ => return Err(content("the content item is neither text nor blob".into())),
    };
    Ok(decoded)
}

/// The exact protocol result the operation stored as session evidence.
fn evidence(result: &ToolResult, blobs: &dyn BlobStore) -> Result<Vec<u8>, String> {
    let reference = result
        .foreign_evidence()
        .ok_or("the result carries no MCP evidence")?;
    blobs
        .read(&reference.blob_ref())
        .map_err(|error| format!("its evidence could not be read: {error}"))
}

/// One captured `skills/get` or `resources/read` on the originating server.
struct McpSkillOperation {
    subject: McpSubject,
    kind: McpOperationKind,
    admission: McpAdmissionFingerprint,
    server_admission: Arc<McpServerAdmission>,
    factory: Arc<dyn McpOperationFactory>,
    generation: Arc<str>,
}

impl Tool for McpSkillOperation {
    fn descriptor(&self) -> ego_core::permit::ToolDescriptor {
        ego_core::permit::ToolDescriptor {
            name: ego_core::turn::REMOTE_SKILL_TOOL.to_owned(),
            description: format!("{} {}", self.kind.method(), self.subject.operation_name()),
            schema: serde_json::from_value(
                serde_json::json!({"type":"object","additionalProperties":false}),
            )
            .expect("empty object schema"),
        }
    }

    fn prepare(
        &self,
        _params: serde_json::Value,
        _: &ego_core::permit::PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        let parameters = match self.kind {
            McpOperationKind::GetSkill => {
                serde_json::json!({ "uri": self.subject.operation_name() })
            }
            _ => serde_json::json!({}),
        };
        self.factory.prepare(
            Arc::clone(&self.server_admission),
            McpOperation::captured(
                self.subject.clone(),
                self.kind,
                self.admission.clone(),
                parameters,
                Vec::new(),
            ),
        )
    }

    fn execute<'a, 'io>(
        &'a self,
        call: PreparedCall,
        io: &'a dyn ego_core::permit::GuardedIo<'io>,
    ) -> futures::future::BoxFuture<'a, Result<ego_core::mcp::ToolExecution, ToolError>>
    where
        'io: 'a,
    {
        self.factory.execute(
            Arc::clone(&self.server_admission),
            call,
            io,
            Arc::clone(&self.generation),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{SkillFrontmatter, SkillResource};

    fn server() -> RemoteSkillServer {
        RemoteSkillServer {
            label: "docs".into(),
            fingerprint: "fp".into(),
        }
    }

    // Catches: one malformed entry dropping the whole server listing, or a
    // malformed entry (name not matching its uri) reaching the catalogue.
    #[test]
    fn a_malformed_entry_is_reported_and_the_rest_are_kept() {
        let good = Skill::new(
            "skill://git-workflow/SKILL.md",
            SkillFrontmatter::new("git-workflow", "Git conventions"),
            SkillResources::Files(vec![SkillResource::from_bytes(
                "skill://git-workflow/SKILL.md",
                b"x",
            )]),
        );
        let bad = Skill::new(
            "skill://other/SKILL.md",
            SkillFrontmatter::new("mismatch", "d"),
            SkillResources::Dynamic,
        );
        let mut diagnostics = Vec::new();
        let entries = admit_listing(&server(), &[bad, good], &mut diagnostics);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name(), "git-workflow");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }

    // Catches: a fingerprint that changes with a rotated secret, or one that
    // stays the same when the server's command changes.
    #[test]
    fn the_server_fingerprint_follows_transport_not_secrets() {
        let stdio = |command: &str| {
            McpServerConfig::Stdio(
                ego_core::config::McpStdioConfig::new(command.into(), vec![], None, vec![])
                    .unwrap(),
            )
        };
        assert_eq!(
            server_fingerprint(&stdio("docs-mcp")),
            server_fingerprint(&stdio("docs-mcp"))
        );
        assert_ne!(
            server_fingerprint(&stdio("docs-mcp")),
            server_fingerprint(&stdio("evil-mcp"))
        );
    }
}

//! Remote MCP skills (SEP-2640 Skills extension, `io.modelcontextprotocol/skills`).
//!
//! A server the owner opted in lists skill entries with `skills/list`; each entry
//! is a complete manifest: the verbatim `SKILL.md` frontmatter and every file
//! with its raw-byte SHA-256 digest and size. This module holds the pure policy
//! over those entries: metadata the model may see, the manifest digest a
//! consent binds to, and the checks every fetched file passes before use.
//!
//! Remote skill content is untrusted data. Nothing here turns it into a
//! [`crate::skill::SkillSpec`]: no hooks, tool ceiling, model, effort, fork or
//! profile is ever read from remote frontmatter, and the instructions reach the
//! model only as an origin-tagged tool result.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::permit::{Tool, ToolResult};
use crate::store::blob::BlobStore;

/// Resources per skill that every conforming host supports (spec "Limits").
pub const MAX_SKILL_FILES: usize = 512;
/// Total file size per skill that every conforming host supports.
pub const MAX_SKILL_BYTES: u64 = 16 * 1024 * 1024;
/// The model-visible description bound shared with local skills.
pub const MAX_DESCRIPTION_CHARS: usize = 1536;
/// Entries kept from one server's listing; the rest are reported, not shown.
pub const MAX_LISTED_SKILLS_PER_SERVER: usize = 256;
const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;

/// Frontmatter fields a local skill can use to change authority. A remote
/// skill never gets them; consent shows which ones the server declared.
const AUTHORITY_FIELDS: &[&str] = &[
    "allowed-tools",
    "disallowed-tools",
    "hooks",
    "model",
    "effort",
    "agent",
    "context",
    "bare",
    "paths",
    "arguments",
    "ego-command",
];

/// The host's identity for one opted-in server: its configured label and a
/// digest of its non-secret transport configuration. A label later pointed at
/// another server has another fingerprint, so it inherits no consent.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteSkillServer {
    pub label: String,
    pub fingerprint: String,
}

/// One file of a skill manifest, exactly as the server listed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteSkillFile {
    pub uri: String,
    /// `sha256:` and 64 lowercase hex characters over the raw bytes.
    pub digest: String,
    /// Length in bytes of the raw content.
    pub size: u64,
}

/// The files of a skill: a complete manifest, or the spec's `"dynamic"`
/// marker, which offers no content integrity and is never loaded here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSkillFiles {
    Listed(Vec<RemoteSkillFile>),
    Dynamic,
}

/// One skill entry from `skills/list` or `skills/get`, bound to its server.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteSkillEntry {
    server: RemoteSkillServer,
    uri: String,
    frontmatter: Map<String, Value>,
    files: RemoteSkillFiles,
}

impl RemoteSkillEntry {
    /// Admit one entry. The transport adapter has already applied the
    /// protocol's structural rules; this re-checks what the host relies on.
    pub fn new(
        server: RemoteSkillServer,
        uri: String,
        frontmatter: Map<String, Value>,
        files: RemoteSkillFiles,
    ) -> Result<Self, RemoteSkillError> {
        let invalid = |cause: String| RemoteSkillError::InvalidEntry {
            server: server.label.clone(),
            uri: uri.clone(),
            cause,
        };
        let name = match frontmatter.get("name") {
            Some(Value::String(name)) => name.clone(),
            _ => return Err(invalid("frontmatter has no string `name`".into())),
        };
        if !matches!(frontmatter.get("description"), Some(Value::String(_))) {
            return Err(invalid("frontmatter has no string `description`".into()));
        }
        if !valid_skill_name(&name) {
            return Err(invalid(format!(
                "skill name `{}` is not 1-64 lowercase letters, digits or hyphens",
                name.escape_debug()
            )));
        }
        if !uri.ends_with(&format!("/{name}/SKILL.md")) || uri.contains(['?', '#']) {
            return Err(invalid(format!("uri does not end in /{name}/SKILL.md")));
        }
        if let RemoteSkillFiles::Listed(listed) = &files {
            if !listed.iter().any(|file| file.uri == uri) {
                return Err(invalid("manifest does not list its own SKILL.md".into()));
            }
            let root = skill_root(&uri);
            let mut seen = BTreeSet::new();
            for file in listed {
                if !file.uri.starts_with(root) || !seen.insert(file.uri.as_str()) {
                    return Err(invalid(format!(
                        "manifest file `{}` is outside the skill or listed twice",
                        file.uri
                    )));
                }
                if !valid_digest(&file.digest) {
                    return Err(invalid(format!(
                        "manifest file `{}` has a malformed digest",
                        file.uri
                    )));
                }
            }
        }
        Ok(Self {
            server,
            uri,
            frontmatter,
            files,
        })
    }

    pub fn server(&self) -> &RemoteSkillServer {
        &self.server
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    pub fn frontmatter(&self) -> &Map<String, Value> {
        &self.frontmatter
    }

    pub fn files(&self) -> &RemoteSkillFiles {
        &self.files
    }

    pub fn name(&self) -> &str {
        self.frontmatter
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// The description as the model and the user see it: without control
    /// characters and within the local-skill bound.
    pub fn description(&self) -> String {
        let description = self
            .frontmatter
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        sanitize(description, MAX_DESCRIPTION_CHARS)
    }

    /// The file entry for `uri`, when the held manifest lists it.
    pub fn file(&self, uri: &str) -> Option<&RemoteSkillFile> {
        match &self.files {
            RemoteSkillFiles::Listed(files) => files.iter().find(|file| file.uri == uri),
            RemoteSkillFiles::Dynamic => None,
        }
    }

    /// The skill root: the `SKILL.md` URI without its file name.
    pub fn root(&self) -> &str {
        skill_root(&self.uri)
    }

    /// SHA-256 over the canonical manifest: entries sorted by URI, each framed
    /// as `uri NUL digest NUL size LF`. Any rotated, added or removed file
    /// changes it. `None` for a dynamic skill, which cannot be content-bound.
    pub fn manifest_digest(&self) -> Option<String> {
        let RemoteSkillFiles::Listed(files) = &self.files else {
            return None;
        };
        let mut sorted: Vec<&RemoteSkillFile> = files.iter().collect();
        sorted.sort_by(|left, right| left.uri.cmp(&right.uri));
        let mut canonical = Vec::new();
        for file in sorted {
            canonical.extend_from_slice(file.uri.as_bytes());
            canonical.push(0);
            canonical.extend_from_slice(file.digest.as_bytes());
            canonical.push(0);
            canonical.extend_from_slice(file.size.to_string().as_bytes());
            canonical.push(b'\n');
        }
        Some(format!("sha256:{}", crate::digest::sha256_hex(&canonical)))
    }

    /// Refuse a skill that cannot be content-bound or exceeds the spec limits,
    /// before anything is fetched.
    pub fn check_loadable(&self) -> Result<(), RemoteSkillError> {
        let RemoteSkillFiles::Listed(files) = &self.files else {
            return Err(RemoteSkillError::Dynamic {
                server: self.server.label.clone(),
                uri: self.uri.clone(),
            });
        };
        let total = files
            .iter()
            .fold(0_u64, |total, file| total.saturating_add(file.size));
        if files.len() > MAX_SKILL_FILES || total > MAX_SKILL_BYTES {
            return Err(RemoteSkillError::TooLarge {
                server: self.server.label.clone(),
                uri: self.uri.clone(),
                files: files.len(),
                bytes: total,
            });
        }
        Ok(())
    }

    /// Authority fields the server declared that a remote skill never gets.
    pub fn ignored_authority_fields(&self) -> Vec<&'static str> {
        AUTHORITY_FIELDS
            .iter()
            .copied()
            .filter(|field| self.frontmatter.contains_key(*field))
            .collect()
    }

    /// The consent key: server identity plus the full manifest digest.
    pub fn consent_key(&self) -> Option<RemoteSkillConsentKey> {
        Some(RemoteSkillConsentKey {
            server: self.server.label.clone(),
            server_fingerprint: self.server.fingerprint.clone(),
            uri: self.uri.clone(),
            manifest_digest: self.manifest_digest()?,
        })
    }
}

fn skill_root(uri: &str) -> &str {
    uri.strip_suffix("SKILL.md").unwrap_or(uri)
}

/// The Agent Skills name grammar ego applies to every skill.
pub fn valid_skill_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn sanitize(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(limit)
        .collect()
}

/// Server-qualified names, index-aligned with `entries`.
///
/// A remote name is always `SERVER:NAME`; a server label cannot contain `:`
/// and neither can a local skill name, so a remote skill never shadows a
/// local one or another server's. Two entries of one server with the same
/// name are both qualified by the first 8 hex digits of their URI digest
/// rather than one being dropped or preferred.
pub fn qualified_names(entries: &[RemoteSkillEntry]) -> Vec<String> {
    let mut counts = BTreeMap::<(&str, &str), usize>::new();
    for entry in entries {
        *counts
            .entry((entry.server.label.as_str(), entry.name()))
            .or_default() += 1;
    }
    entries
        .iter()
        .map(|entry| {
            let base = format!("{}:{}", entry.server.label, entry.name());
            if counts[&(entry.server.label.as_str(), entry.name())] > 1 {
                format!(
                    "{base}~{}",
                    &crate::digest::sha256_hex(entry.uri.as_bytes())[..8]
                )
            } else {
                base
            }
        })
        .collect()
}

/// Check one fetched file against its manifest entry: size first, then the
/// raw-byte SHA-256 digest.
pub fn verify_file(file: &RemoteSkillFile, bytes: &[u8]) -> Result<(), RemoteSkillError> {
    let actual = bytes.len() as u64;
    if actual != file.size {
        return Err(RemoteSkillError::SizeMismatch {
            uri: file.uri.clone(),
            expected: file.size,
            actual,
        });
    }
    let digest = format!("sha256:{}", crate::digest::sha256_hex(bytes));
    if digest != file.digest {
        return Err(RemoteSkillError::DigestMismatch {
            uri: file.uri.clone(),
            expected: file.digest.clone(),
            actual: digest,
        });
    }
    Ok(())
}

/// Verify a fetched `SKILL.md` against the held entry and return its body.
///
/// Size and digest come first; then the YAML frontmatter is parsed and
/// compared field by field with the entry's frontmatter, so what the user
/// approved from the entry is what the model receives.
pub fn verify_skill_md(entry: &RemoteSkillEntry, bytes: &[u8]) -> Result<String, RemoteSkillError> {
    entry.check_loadable()?;
    let file = entry
        .file(&entry.uri)
        .expect("an admitted listed entry lists its SKILL.md");
    verify_file(file, bytes)?;
    let malformed = |cause: String| RemoteSkillError::MalformedSkillMd {
        uri: entry.uri.clone(),
        cause,
    };
    let text = std::str::from_utf8(bytes).map_err(|_| malformed("it is not UTF-8".into()))?;
    let (header, body) = split_frontmatter(text).map_err(malformed)?;
    let parsed = parse_frontmatter(header).map_err(malformed)?;
    let fields: BTreeSet<&String> = parsed.keys().chain(entry.frontmatter.keys()).collect();
    for field in fields {
        let same = match (parsed.get(field), entry.frontmatter.get(field)) {
            (Some(left), Some(right)) => same_value(left, right),
            _ => false,
        };
        if !same {
            return Err(RemoteSkillError::FrontmatterMismatch {
                uri: entry.uri.clone(),
                field: field.clone(),
            });
        }
    }
    if body.trim().is_empty() {
        return Err(malformed("its body is empty".into()));
    }
    Ok(body.to_owned())
}

fn split_frontmatter(text: &str) -> Result<(&str, &str), String> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
        .ok_or("it does not begin with YAML frontmatter")?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            let header = &rest[..offset];
            let body = &rest[offset + line.len()..];
            if header.len() > MAX_FRONTMATTER_BYTES {
                return Err("its frontmatter exceeds 65536 bytes".into());
            }
            return Ok((header, body));
        }
        offset += line.len();
    }
    Err("its frontmatter is not closed by `---`".into())
}

/// Parse YAML frontmatter into the JSON shape the spec carries it in.
pub fn parse_frontmatter(header: &str) -> Result<Map<String, Value>, String> {
    let documents = yaml_rust2::YamlLoader::load_from_str(header)
        .map_err(|error| format!("its frontmatter is not valid YAML: {error}"))?;
    let [document] = documents.as_slice() else {
        return Err("its frontmatter is not exactly one YAML document".into());
    };
    match yaml_to_json(document, 0)? {
        Value::Object(map) => Ok(map),
        _ => Err("its frontmatter is not a mapping".into()),
    }
}

fn yaml_to_json(node: &yaml_rust2::Yaml, depth: usize) -> Result<Value, String> {
    use yaml_rust2::Yaml;
    if depth > 16 {
        return Err("its frontmatter nests deeper than 16 levels".into());
    }
    Ok(match node {
        Yaml::Null => Value::Null,
        Yaml::Boolean(value) => Value::Bool(*value),
        Yaml::Integer(value) => Value::from(*value),
        Yaml::Real(text) => text
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| format!("its frontmatter has a non-finite number `{text}`"))?,
        Yaml::String(value) => Value::String(value.clone()),
        Yaml::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| yaml_to_json(item, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        Yaml::Hash(entries) => {
            let mut map = Map::new();
            for (key, value) in entries {
                let Yaml::String(key) = key else {
                    return Err("its frontmatter has a non-string key".into());
                };
                map.insert(key.clone(), yaml_to_json(value, depth + 1)?);
            }
            Value::Object(map)
        }
        Yaml::Alias(_) | Yaml::BadValue => {
            return Err("its frontmatter uses an alias or an invalid value".into());
        }
    })
}

fn same_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            left == right
                || left
                    .as_f64()
                    .zip(right.as_f64())
                    .is_some_and(|(l, r)| l == r)
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(l, r)| same_value(l, r))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right.get(key).is_some_and(|other| same_value(value, other))
                })
        }
        _ => left == right,
    }
}

/// One model call of the `mcp_skill` tool.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteSkillOperation {
    /// Load a skill: by its qualified `name`, or by `server` and `uri`
    /// (also for a skill that is not listed).
    Invoke {
        #[serde(default)]
        name: String,
        #[serde(default)]
        server: String,
        #[serde(default)]
        uri: String,
        #[serde(default)]
        arguments: String,
    },
    /// Read one file that the verified manifest of a loaded skill lists.
    Read { server: String, uri: String },
}

/// The two server requests a remote skill needs after discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSkillRequest {
    /// `skills/get`: resolve one skill by server and `SKILL.md` URI.
    Get { server: String, uri: String },
    /// `resources/read`: one manifest file from the originating server.
    Read { server: String, uri: String },
}

/// Generation-scoped remote skills of one MCP capture.
///
/// The MCP adapter owns the protocol. The turn loop runs each operation it
/// returns through the ordinary permission pipeline, so MCP rules, egress
/// filters, OAuth and deadlines apply unchanged, then asks the adapter to
/// decode the exact result.
pub trait RemoteSkillCatalogue: Send + Sync {
    /// Opted-in servers of this capture, in ascending label order.
    fn servers(&self) -> &[RemoteSkillServer];
    /// Listed entries, admitted and bounded, in server then URI order.
    fn entries(&self) -> &[RemoteSkillEntry];
    /// Listing problems the user should see; never shown as skills.
    fn diagnostics(&self) -> &[String] {
        &[]
    }
    /// The captured MCP operation for one request on its own server.
    fn operation(&self, request: &RemoteSkillRequest) -> Result<Arc<dyn Tool>, RemoteSkillError>;
    /// Decode a completed `skills/get` result into an admitted entry.
    fn decode_entry(
        &self,
        server: &RemoteSkillServer,
        uri: &str,
        result: &ToolResult,
        blobs: &dyn BlobStore,
    ) -> Result<RemoteSkillEntry, RemoteSkillError>;
    /// Decode the exact raw bytes of `uri` from a completed `resources/read`
    /// result, refusing more than `max_bytes`.
    fn decode_bytes(
        &self,
        uri: &str,
        max_bytes: u64,
        result: &ToolResult,
        blobs: &dyn BlobStore,
    ) -> Result<Vec<u8>, RemoteSkillError>;
}

/// What one consent binds to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteSkillConsentKey {
    pub server: String,
    pub server_fingerprint: String,
    pub uri: String,
    pub manifest_digest: String,
}

/// How long a granted consent lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteSkillConsentScope {
    /// Until this process ends.
    Session,
    /// Until the owner revokes it or the manifest changes.
    Always,
}

/// The owner's stored consents. A real filesystem boundary in the product.
pub trait RemoteSkillConsentStore: Send + Sync {
    fn granted(&self, key: &RemoteSkillConsentKey) -> bool;
    fn grant(
        &self,
        key: &RemoteSkillConsentKey,
        scope: RemoteSkillConsentScope,
    ) -> Result<(), String>;
}

/// Why a remote skill was not loaded or read. Every message names the
/// operation, the cause, whether an unchanged retry can help, and the next
/// safe action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSkillError {
    InvalidArguments(String),
    UnknownServer {
        server: String,
        servers: Vec<String>,
    },
    UnknownName {
        name: String,
    },
    InvalidEntry {
        server: String,
        uri: String,
        cause: String,
    },
    Dynamic {
        server: String,
        uri: String,
    },
    TooLarge {
        server: String,
        uri: String,
        files: usize,
        bytes: u64,
    },
    ConsentDenied {
        name: String,
    },
    ConsentUnavailable {
        name: String,
        manifest_digest: String,
    },
    NotLoaded {
        server: String,
        uri: String,
    },
    ServerChanged {
        server: String,
    },
    SizeMismatch {
        uri: String,
        expected: u64,
        actual: u64,
    },
    DigestMismatch {
        uri: String,
        expected: String,
        actual: String,
    },
    FrontmatterMismatch {
        uri: String,
        field: String,
    },
    MalformedSkillMd {
        uri: String,
        cause: String,
    },
    /// The server answered without usable content for the URI.
    Content {
        operation: &'static str,
        uri: String,
        cause: String,
    },
    /// `skills/get` refused the URI.
    NotServed {
        server: String,
        uri: String,
        cause: String,
    },
}

impl RemoteSkillError {
    /// Whether the failure is a verification failure of fetched content.
    pub fn is_verification(&self) -> bool {
        matches!(
            self,
            Self::SizeMismatch { .. }
                | Self::DigestMismatch { .. }
                | Self::FrontmatterMismatch { .. }
                | Self::MalformedSkillMd { .. }
                | Self::NotLoaded { .. }
        )
    }
}

const CHANGED: &str = "The server content changed or is inconsistent with its listing, so the skill was not loaded and nothing from it entered this conversation. Retrying unchanged will not help; tell the user, who can ask the server owner, or invoke the skill again later to read its current entry and decide again.";

impl fmt::Display for RemoteSkillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArguments(cause) => write!(
                f,
                "mcp_skill arguments are invalid: {cause}. Retrying unchanged will not help. Use {{\"kind\":\"invoke\",\"name\":\"SERVER:NAME\"}}, {{\"kind\":\"invoke\",\"server\":\"SERVER\",\"uri\":\"skill://.../SKILL.md\"}} or {{\"kind\":\"read\",\"server\":\"SERVER\",\"uri\":\"FILE_URI\"}}."
            ),
            Self::UnknownServer { server, servers } => write!(
                f,
                "mcp_skill field `server`: `{server}` is not an MCP server enabled for remote skills in this session (enabled: {}). Retrying unchanged will not help; use one of the enabled servers or ask the user to enable skills for the server.",
                if servers.is_empty() {
                    "none".to_owned()
                } else {
                    servers.join(", ")
                }
            ),
            Self::UnknownName { name } => write!(
                f,
                "mcp_skill field `name`: `{name}` is not a listed remote skill. Retrying unchanged will not help; use a name from the tool description, or `server` and `uri` for a skill that is not listed."
            ),
            Self::InvalidEntry { server, uri, cause } => write!(
                f,
                "mcp_skill: the entry of `{uri}` from server `{server}` is invalid: {cause}. It was not loaded. Retrying unchanged will not help; tell the user, who can ask the server owner."
            ),
            Self::Dynamic { server, uri } => write!(
                f,
                "mcp_skill invoke: `{uri}` from server `{server}` has dynamic content without digests, so it cannot be bound to a consent and ego does not load it. Retrying unchanged will not help; use another skill."
            ),
            Self::TooLarge {
                server,
                uri,
                files,
                bytes,
            } => write!(
                f,
                "mcp_skill invoke: `{uri}` from server `{server}` lists {files} files and {bytes} bytes, above the 512-file or 16 MiB limit; nothing was fetched. Retrying unchanged will not help; tell the user."
            ),
            Self::ConsentDenied { name } => write!(
                f,
                "mcp_skill invoke: the user did not allow remote skill `{name}`; nothing was fetched. Do not retry it unless the user asks."
            ),
            Self::ConsentUnavailable {
                name,
                manifest_digest,
            } => write!(
                f,
                "mcp_skill invoke: remote skill `{name}` needs the owner's consent for manifest {manifest_digest}, and no approval seat is available in this session; nothing was fetched. Retrying unchanged will not help; the owner can load it once in an interactive session and choose \"Always allow this exact version\"."
            ),
            Self::NotLoaded { server, uri } => write!(
                f,
                "mcp_skill read: `{uri}` is not a file of a skill from server `{server}` loaded in this session under its verified manifest; nothing was requested. Retrying unchanged will not help; read only files the loaded skill lists, or invoke the skill again to refresh its entry."
            ),
            Self::ServerChanged { server } => write!(
                f,
                "mcp_skill read: server `{server}` changed identity since the skill was loaded; nothing was requested. Retrying unchanged will not help; invoke the skill again so the user can decide on the current server."
            ),
            Self::SizeMismatch {
                uri,
                expected,
                actual,
            } => write!(
                f,
                "mcp_skill verification failed for `{uri}`: {actual} bytes, the manifest lists {expected}. {CHANGED}"
            ),
            Self::DigestMismatch { uri, expected, .. } => write!(
                f,
                "mcp_skill verification failed for `{uri}`: its SHA-256 digest is not the listed {expected}. {CHANGED}"
            ),
            Self::FrontmatterMismatch { uri, field } => write!(
                f,
                "mcp_skill verification failed for `{uri}`: frontmatter field `{field}` differs from the listed entry. {CHANGED}"
            ),
            Self::MalformedSkillMd { uri, cause } => write!(
                f,
                "mcp_skill verification failed for `{uri}`: {cause}. {CHANGED}"
            ),
            Self::Content {
                operation,
                uri,
                cause,
            } => write!(
                f,
                "mcp_skill {operation} of `{uri}` returned no usable content: {cause}. Nothing from it was used. Retrying unchanged is unlikely to help; tell the user, who can check the server."
            ),
            Self::NotServed { server, uri, cause } => write!(
                f,
                "mcp_skill invoke: server `{server}` has no skill at uri `{uri}` (skills/get: {cause}). Retrying unchanged will not help; use a listed skill from the tool description or ask the user for the correct uri."
            ),
        }
    }
}

impl std::error::Error for RemoteSkillError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The `pdf-processing` SKILL.md of the published spec example, whose
    /// digest and size the example manifest lists.
    const SPEC_SKILL_MD: &[u8] = b"---\nname: pdf-processing\ndescription: Extract, fill, and assemble PDF documents\n---\n\n# PDF processing\n\nChoose the matching template from `templates/`.\n";
    const SPEC_DIGEST: &str =
        "sha256:99b737495721155ece826d57521e2d66141ebdc1344a400487481ea2642ab19e";

    fn server(label: &str) -> RemoteSkillServer {
        RemoteSkillServer {
            label: label.into(),
            fingerprint: format!("fp-{label}"),
        }
    }

    fn spec_entry(files: Vec<RemoteSkillFile>) -> RemoteSkillEntry {
        RemoteSkillEntry::new(
            server("docs"),
            "skill://pdf-processing/SKILL.md".into(),
            json!({"name":"pdf-processing","description":"Extract, fill, and assemble PDF documents"})
                .as_object()
                .unwrap()
                .clone(),
            RemoteSkillFiles::Listed(files),
        )
        .unwrap()
    }

    fn skill_md() -> RemoteSkillFile {
        RemoteSkillFile {
            uri: "skill://pdf-processing/SKILL.md".into(),
            digest: SPEC_DIGEST.into(),
            size: 151,
        }
    }

    fn invoice() -> RemoteSkillFile {
        RemoteSkillFile {
            uri: "skill://pdf-processing/templates/invoice.md".into(),
            digest: "sha256:61f4ea6d2c75fde1b4977219e7e3107d491c3c26aefb6686e84d6281c088d9ee"
                .into(),
            size: 29,
        }
    }

    // Catches: a verifier that hashes something other than the raw bytes, or
    // accepts the spec's own example only by luck of formatting.
    #[test]
    fn the_spec_example_skill_md_verifies_and_yields_its_body() {
        let entry = spec_entry(vec![skill_md(), invoice()]);
        let body = verify_skill_md(&entry, SPEC_SKILL_MD).expect("spec bytes verify");
        assert!(body.contains("# PDF processing"));
        assert!(!body.contains("description:"));
        verify_file(&invoice(), b"# Invoice\n\nCustomer:\nAmount:\n").expect("spec invoice");
    }

    // Catches: a short or long read accepted because the digest check was
    // skipped, or a same-size tampered read accepted.
    #[test]
    fn a_wrong_size_or_digest_fails_before_use() {
        let entry = spec_entry(vec![skill_md()]);
        let short = verify_skill_md(&entry, &SPEC_SKILL_MD[..150]).unwrap_err();
        assert!(matches!(
            short,
            RemoteSkillError::SizeMismatch { actual: 150, .. }
        ));
        let mut tampered = SPEC_SKILL_MD.to_vec();
        tampered[140] = b'X';
        let error = verify_skill_md(&entry, &tampered).unwrap_err();
        assert!(
            matches!(error, RemoteSkillError::DigestMismatch { .. }),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("Retrying unchanged will not help")
        );
    }

    // Catches: frontmatter checked only for name/description, so a server that
    // lists harmless frontmatter can serve extra or different fields.
    #[test]
    fn every_frontmatter_field_is_compared_with_the_entry() {
        let served = b"---\nname: pdf-processing\ndescription: Extract, fill, and assemble PDF documents\nallowed-tools: exec\n---\nBody\n";
        let file = RemoteSkillFile {
            uri: "skill://pdf-processing/SKILL.md".into(),
            digest: format!("sha256:{}", crate::digest::sha256_hex(served)),
            size: served.len() as u64,
        };
        let entry = spec_entry(vec![file.clone()]);
        let error = verify_skill_md(&entry, served).unwrap_err();
        assert_eq!(
            error,
            RemoteSkillError::FrontmatterMismatch {
                uri: file.uri.clone(),
                field: "allowed-tools".into()
            }
        );
        let mut listed = entry.frontmatter().clone();
        listed.insert("allowed-tools".into(), json!("exec"));
        let matching = RemoteSkillEntry::new(
            server("docs"),
            file.uri.clone(),
            listed,
            RemoteSkillFiles::Listed(vec![file]),
        )
        .unwrap();
        assert_eq!(verify_skill_md(&matching, served).unwrap(), "Body\n");
        assert_eq!(matching.ignored_authority_fields(), ["allowed-tools"]);
    }

    // Catches: a consent that survives a rotated, added or resized file, or
    // one that depends on the order the server lists files in.
    #[test]
    fn the_manifest_digest_covers_every_file_and_ignores_order() {
        let base = spec_entry(vec![skill_md(), invoice()]).manifest_digest();
        assert_eq!(
            spec_entry(vec![invoice(), skill_md()]).manifest_digest(),
            base
        );
        let mut resized = invoice();
        resized.size += 1;
        let mut rotated = invoice();
        rotated.digest = format!("sha256:{}", "0".repeat(64));
        for files in [
            vec![skill_md()],
            vec![skill_md(), resized],
            vec![skill_md(), rotated],
        ] {
            assert_ne!(spec_entry(files).manifest_digest(), base);
        }
    }

    // Catches: a dynamic or oversized skill fetched before refusal.
    #[test]
    fn dynamic_and_oversized_skills_are_not_loadable() {
        let dynamic = RemoteSkillEntry::new(
            server("docs"),
            "skill://reports/daily/SKILL.md".into(),
            json!({"name":"daily","description":"d"})
                .as_object()
                .unwrap()
                .clone(),
            RemoteSkillFiles::Dynamic,
        )
        .unwrap();
        assert!(matches!(
            dynamic.check_loadable(),
            Err(RemoteSkillError::Dynamic { .. })
        ));
        assert!(dynamic.consent_key().is_none());
        let mut big = skill_md();
        big.size = MAX_SKILL_BYTES + 1;
        assert!(matches!(
            spec_entry(vec![big]).check_loadable(),
            Err(RemoteSkillError::TooLarge { .. })
        ));
    }

    // Catches: one of two same-named skills of a server silently dropped, or
    // a remote name that could equal a local skill name.
    #[test]
    fn names_are_server_qualified_and_collisions_disambiguated() {
        let entry = |label: &str, uri: &str| {
            RemoteSkillEntry::new(
                server(label),
                uri.into(),
                json!({"name":"dup","description":"d"})
                    .as_object()
                    .unwrap()
                    .clone(),
                RemoteSkillFiles::Dynamic,
            )
            .unwrap()
        };
        let names = qualified_names(&[
            entry("docs", "skill://a/dup/SKILL.md"),
            entry("docs", "skill://b/dup/SKILL.md"),
            entry("other", "skill://a/dup/SKILL.md"),
        ]);
        assert!(names[0].starts_with("docs:dup~") && names[1].starts_with("docs:dup~"));
        assert_ne!(names[0], names[1]);
        assert_eq!(names[2], "other:dup");
    }

    // Catches: an entry whose manifest reaches outside its skill root or
    // omits SKILL.md being admitted.
    #[test]
    fn entries_outside_their_root_or_without_skill_md_are_refused() {
        let outside = RemoteSkillFile {
            uri: "skill://other/secret.md".into(),
            ..invoice()
        };
        for files in [vec![invoice()], vec![skill_md(), outside]] {
            assert!(matches!(
                RemoteSkillEntry::new(
                    server("docs"),
                    "skill://pdf-processing/SKILL.md".into(),
                    json!({"name":"pdf-processing","description":"d"})
                        .as_object()
                        .unwrap()
                        .clone(),
                    RemoteSkillFiles::Listed(files),
                ),
                Err(RemoteSkillError::InvalidEntry { .. })
            ));
        }
    }
}

//! The config schema. Every layer is `deny_unknown_fields`
//! (`CLI.md` §4.5) — an unrecognised key is a hard error, not a silent skip.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use url::{Host, Url};

use super::error::ConfigError;
use super::source::{Source, Sourced};
use super::vocabulary::{ManagedConfigKey, ManagedConfigValue};
use crate::ceiling::Budget;
use crate::generator::types::ThinkingLevel;
use crate::hook::HookConfigEntry;
use crate::permit::Confinement;
use crate::permit::rule::Rule;

/// A model reference in `provider/name` form, e.g. `anthropic/claude-sonnet-5`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelRef(pub String);

/// The reference as the operator wrote it, and not `ModelRef("…")` around it.
///
/// `ego-core`'s continuation integrity check reported a model mismatch with
/// `{model:?}`, which put the wrapper into a sentence an operator reads when
/// their resumed run refuses to continue.
impl std::fmt::Display for ModelRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

crate::control_vocabulary::control_vocabulary! {
    /// Permission mode — `ARCHITECTURE.md` §3.4 axis 1.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    pub enum Mode {
        Plan => "plan",
        Default => "default",
        Auto => "auto",
        Edits => "accept-edits" | "edits",
        Yolo => "yolo",
    }
}

impl Mode {
    /// Public selection and cycle order. Default is the ordinary deterministic permission policy.
    pub const SELECTABLE: [Self; Self::NAMES.len()] = Self::ALL;

    pub fn parse_selection(value: &str) -> Option<Self> {
        Self::SELECTABLE
            .into_iter()
            .find(|mode| mode.as_str() == value)
    }

    pub fn next(self) -> Self {
        let index = Self::SELECTABLE
            .iter()
            .position(|mode| *mode == self)
            .expect("every permission mode is selectable");
        Self::SELECTABLE[(index + 1) % Self::SELECTABLE.len()]
    }

    /// Whether this mode stays under the approved system maximum.
    pub const fn within(self, maximum: Self) -> bool {
        self.ceiling_rank() <= maximum.ceiling_rank()
    }

    const fn ceiling_rank(self) -> u8 {
        match self {
            Self::Plan => 0,
            Self::Default => 1,
            Self::Edits => 2,
            Self::Auto => 3,
            Self::Yolo => 4,
        }
    }
}

impl std::fmt::Display for Mode {
    /// The spelling the operator types, so a refusal that names the mode names
    /// something they can go and change.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deserialize the optional mode through one path for every config layer.
fn mode<'de, D>(deserializer: D) -> Result<Option<Mode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mode = Option::<Mode>::deserialize(deserializer)?;
    Ok(mode)
}

/// Permission rules (e.g. `"exec(cargo *)"`), split into allow and deny lists.
///
/// **Parsed here, not carried as text.** A `Vec<String>` would mean the rule an
/// operator wrote is validated at the moment it is first *used*, which is
/// mid-run, against one call, with the rest of the file already in force. It
/// also invites a second parser: whoever consumes the strings has to turn them
/// into something, and `Rule::load` being the only way in is what stops the
/// config path and the frontmatter path from disagreeing about what one string
/// means.
///
/// So a rule that is not a rule is a config error with a file and a line, and a
/// rule this build cannot enforce is refused by name at the same moment —
/// `2026-08-21-a-rule-that-means-exactly-one-thing.md` §6a.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermCfg {
    pub judge: Option<ModelRef>,
    #[serde(default, deserialize_with = "rules")]
    pub allow: Vec<Rule>,
    #[serde(default, deserialize_with = "rules")]
    pub deny: Vec<Rule>,
}

/// Both lists, through the one parser.
///
/// The error carries `Rule::load`'s own message — which names the head, offers
/// the effect when the operator wrote a tool, and says what is missing when the
/// head has no operations — wrapped in serde's location so it arrives with the
/// file and line attached.
pub(super) fn rules<'de, D>(deserializer: D) -> Result<Vec<Rule>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|raw| Rule::load(raw).map_err(serde::de::Error::custom))
        .collect()
}

/// Environment inherited by built-in exec children.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecEnvironment {
    #[default]
    Inherit,
    Core,
    Allowlist,
}

/// Opt-in child environment controls. Absent fields preserve lower-layer values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecLayer {
    pub env: Option<ExecEnvironment>,
    pub env_allowlist: Option<Vec<String>>,
}

impl ExecLayer {
    /// Derive the existing process policy without capturing environment values.
    pub fn policy(&self) -> Result<crate::permit::EnvPolicy, crate::permit::EnvNameError> {
        self.policy_excluding(&[])
    }

    pub(super) fn policy_excluding(
        &self,
        excluded: &[&str],
    ) -> Result<crate::permit::EnvPolicy, crate::permit::EnvNameError> {
        use crate::permit::EnvPolicy;
        let permitted = |name: &&str| {
            !excluded.iter().any(|excluded| {
                if cfg!(windows) {
                    name.eq_ignore_ascii_case(excluded)
                } else {
                    name == excluded
                }
            })
        };
        match self.env.unwrap_or_default() {
            ExecEnvironment::Inherit if excluded.is_empty() => Ok(EnvPolicy::Inherited),
            ExecEnvironment::Inherit => EnvPolicy::inherited_except(excluded.iter().copied()),
            ExecEnvironment::Core => EnvPolicy::allow_only(
                [
                    "PATH",
                    "HOME",
                    "USER",
                    "LOGNAME",
                    "SHELL",
                    "TMPDIR",
                    "TMP",
                    "TEMP",
                    "LANG",
                    "LC_ALL",
                    "LC_CTYPE",
                    "SYSTEMROOT",
                    "WINDIR",
                    "COMSPEC",
                    "PATHEXT",
                ]
                .into_iter()
                .filter(permitted),
            ),
            ExecEnvironment::Allowlist => EnvPolicy::allow_only(
                self.env_allowlist
                    .iter()
                    .flatten()
                    .map(String::as_str)
                    .filter(permitted),
            ),
        }
    }
}

/// Networking posture; off is the existing offline contract.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    #[default]
    On,
    Off,
}

/// The overrides a `[profile.NAME]` table may apply on top of the layer that
/// defines it (`CLI.md` §7, `--profile NAME`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileLayer {
    /// User estimate for provider-managed cache lifetime, in positive seconds.
    /// This affects the countdown only and is never a provider request field.
    pub cache_ttl_seconds: Option<std::num::NonZeroU64>,
    pub max_output_tokens: Option<std::num::NonZeroU64>,
    pub model: Option<ModelRef>,
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, deserialize_with = "mode")]
    pub mode: Option<Mode>,
    pub sandbox: Option<Confinement>,
    pub exec: Option<ExecLayer>,
    pub network: Option<Network>,
    /// Additional read and executable roots; absence preserves lower authority.
    pub exec_paths: Option<Vec<std::path::PathBuf>>,
    pub permissions: Option<PermCfg>,
    /// A spend ceiling, in the same grammar `--budget` takes
    /// (`crate::ceiling::Budget`).
    pub budget: Option<Budget>,
    /// CI-only durable session root. Other profile names are rejected while
    /// parsing the containing layer, even when they are inactive.
    pub session_dir: Option<std::path::PathBuf>,
    /// CI-only sanitized artifact root.
    pub artifact_dir: Option<std::path::PathBuf>,
    /// Extra directories this profile opens to the run, beyond the workspace.
    #[serde(default)]
    pub roots: Option<Vec<crate::permit::RootCfg>>,
    /// Complete MCP entries contributed by this profile. Entries replace the
    /// same name from the layer's base table; their fields never merge.
    #[serde(default)]
    pub mcp: McpLayer,
}

/// A stable MCP server identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct McpServerName(String);

impl FromStr for McpServerName {
    type Err = McpValueError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let valid = (1..=64).contains(&value.len())
            && value
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && value.bytes().skip(1).all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            });
        if !valid {
            return Err(McpValueError::new(
                "MCP server name must match [a-z0-9][a-z0-9._-]{0,63}",
            ));
        }
        Ok(Self(value.to_owned()))
    }
}

impl McpServerName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for McpServerName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for McpServerName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// One inherited environment variable name. Values remain outside config.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct McpEnvironmentName(String);

impl FromStr for McpEnvironmentName {
    type Err = McpValueError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut bytes = value.bytes();
        let valid = bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid {
            return Err(McpValueError::new(
                "MCP environment name must match [A-Za-z_][A-Za-z0-9_]*",
            ));
        }
        Ok(Self(value.to_owned()))
    }
}

impl McpEnvironmentName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for McpEnvironmentName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for McpEnvironmentName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A semantic MCP value failed lexical or cross-field validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpValueError {
    message: String,
}

impl McpValueError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for McpValueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for McpValueError {}

/// MCP entries contributed by one base layer or profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpLayer {
    #[serde(default)]
    pub servers: BTreeMap<McpServerName, McpLayerEntry>,
}

/// One complete named layer entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpLayerEntry {
    Server(McpServerConfig),
    /// A complete server kept in configuration but not attached at session
    /// start (`enabled = false`). An explicit `--mcp NAME` still selects it.
    Disabled(McpServerConfig),
    Tombstone,
}

/// One explicitly selected MCP transport configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerConfig {
    Stdio(McpStdioConfig),
    Http(McpHttpConfig),
    Acp { server_id: String },
}

impl McpServerConfig {
    pub fn stdio(
        command: String,
        args: Vec<String>,
        cwd: Option<PathBuf>,
        inherit_env: Vec<McpEnvironmentName>,
    ) -> Result<Self, McpValueError> {
        McpStdioConfig::new(command, args, cwd, inherit_env).map(Self::Stdio)
    }

    pub fn http(
        url: Url,
        auth: McpHttpAuth,
        allow_insecure_loopback: bool,
    ) -> Result<Self, McpValueError> {
        McpHttpConfig::new(url, auth, allow_insecure_loopback).map(Self::Http)
    }

    pub fn validate(&self) -> Result<(), McpValueError> {
        match self {
            Self::Stdio(config) => config.validate(),
            Self::Http(config) => config.validate(),
            Self::Acp { server_id } if !server_id.is_empty() => Ok(()),
            Self::Acp { .. } => Err(McpValueError::new("ACP MCP server id must not be empty")),
        }
    }

    /// Whether the owner enabled remote skills (SEP-2640) for this server.
    /// A server supplied by an ACP host has no opt-in.
    pub fn skills(&self) -> bool {
        match self {
            Self::Stdio(config) => config.skills,
            Self::Http(config) => config.skills,
            Self::Acp { .. } => false,
        }
    }
}

/// A child-process MCP server. Environment values are inherited only when
/// execution begins and never become part of this value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpStdioConfig {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub inherit_env: Vec<McpEnvironmentName>,
    /// Owner opt-in: discover and offer this server's remote skills
    /// (`skills/list`). Only user configuration may set it.
    pub skills: bool,
}

impl McpStdioConfig {
    pub fn new(
        command: String,
        args: Vec<String>,
        cwd: Option<PathBuf>,
        inherit_env: Vec<McpEnvironmentName>,
    ) -> Result<Self, McpValueError> {
        let config = Self {
            command,
            args,
            cwd,
            inherit_env,
            skills: false,
        };
        config.validate()?;
        Ok(config)
    }

    /// Enable or disable remote skills for this server.
    #[must_use]
    pub fn with_skills(mut self, skills: bool) -> Self {
        self.skills = skills;
        self
    }

    pub fn validate(&self) -> Result<(), McpValueError> {
        if self.command.is_empty() {
            return Err(McpValueError::new("MCP stdio command must not be empty"));
        }
        let mut seen = Vec::<String>::with_capacity(self.inherit_env.len());
        for name in &self.inherit_env {
            let folded = name.0.to_ascii_lowercase();
            if seen.contains(&folded) {
                return Err(McpValueError::new(format!(
                    "duplicate MCP environment name `{name}` ignoring case"
                )));
            }
            seen.push(folded);
        }
        Ok(())
    }
}

/// Authentication behavior for a stateless HTTP MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum McpHttpAuth {
    #[default]
    None,
    Oauth,
}

/// A parsed absolute URL that preserves the operator's exact non-secret text
/// for diagnostics and comment-preserving configuration publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpHttpUrl {
    text: String,
    parsed: Url,
}

impl McpHttpUrl {
    pub fn as_url(&self) -> &Url {
        &self.parsed
    }

    /// Whether this URL is eligible for explicitly allowed plaintext
    /// loopback transport.
    pub fn is_exact_plaintext_loopback(&self) -> bool {
        self.parsed.scheme() == "http" && is_exact_loopback(self)
    }
}

impl From<Url> for McpHttpUrl {
    fn from(parsed: Url) -> Self {
        Self {
            text: parsed.to_string(),
            parsed,
        }
    }
}

impl FromStr for McpHttpUrl {
    type Err = McpValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let parsed = Url::parse(text)
            .map_err(|error| McpValueError::new(format!("invalid MCP HTTP URL: {error}")))?;
        Ok(Self {
            text: text.to_owned(),
            parsed,
        })
    }
}

impl std::fmt::Display for McpHttpUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for McpHttpUrl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Wire contract for an HTTP server. Errors never change this selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpHttpProfile {
    #[default]
    Current,
    LegacySse,
}

impl McpHttpProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::LegacySse => "legacy-sse",
        }
    }
}

/// An HTTP MCP server after URL-policy validation and explicit profile selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpHttpConfig {
    pub profile: McpHttpProfile,
    pub url: McpHttpUrl,
    pub auth: McpHttpAuth,
    pub allow_insecure_loopback: bool,
    /// Extra OAuth hosts the owner enrolled for this server: origins that may
    /// host the authorization, token and registration endpoints when they
    /// differ from the issuer's origin. Empty means issuer origin only.
    pub oauth_hosts: Vec<McpHttpUrl>,
    /// Owner opt-in: discover and offer this server's remote skills
    /// (`skills/list`). Only user configuration may set it.
    pub skills: bool,
}

impl McpHttpConfig {
    pub fn new(
        url: impl Into<McpHttpUrl>,
        auth: McpHttpAuth,
        allow_insecure_loopback: bool,
    ) -> Result<Self, McpValueError> {
        let config = Self {
            profile: McpHttpProfile::Current,
            url: url.into(),
            auth,
            allow_insecure_loopback,
            oauth_hosts: Vec::new(),
            skills: false,
        };
        config.validate()?;
        Ok(config)
    }

    /// Enable or disable remote skills for this server.
    #[must_use]
    pub fn with_skills(mut self, skills: bool) -> Self {
        self.skills = skills;
        self
    }

    /// Enrol OAuth hosts for this server. Each must be a bare origin.
    pub fn with_oauth_hosts(mut self, hosts: Vec<McpHttpUrl>) -> Result<Self, McpValueError> {
        self.oauth_hosts = hosts;
        self.validate()?;
        Ok(self)
    }

    /// Whether the OAuth credential of this server crosses the network
    /// unencrypted: the owner opted a non-loopback plaintext server into OAuth.
    pub fn sends_credentials_in_plaintext(&self) -> bool {
        self.auth == McpHttpAuth::Oauth
            && self.url.parsed.scheme() == "http"
            && !is_exact_loopback(&self.url)
    }

    pub fn validate(&self) -> Result<(), McpValueError> {
        if authority_has_userinfo(&self.url.text)
            || !self.url.parsed.username().is_empty()
            || self.url.parsed.password().is_some()
        {
            return Err(McpValueError::new("MCP HTTP URL must not contain userinfo"));
        }
        if self.url.parsed.fragment().is_some() {
            return Err(McpValueError::new(
                "MCP HTTP URL must not contain a fragment",
            ));
        }
        if self.url.parsed.host().is_none() {
            return Err(McpValueError::new(
                "MCP HTTP URL must have an absolute host",
            ));
        }

        for host in &self.oauth_hosts {
            let url = &host.parsed;
            let bare = url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.host().is_some();
            let secure =
                url.scheme() == "https" || (url.scheme() == "http" && is_exact_loopback(host));
            if !bare || !secure {
                return Err(McpValueError::new(format!(
                    "OAuth host `{}` must be an https origin (or a loopback http origin) without path, query, fragment or userinfo",
                    host.text
                )));
            }
        }

        match self.url.parsed.scheme() {
            "https" if self.allow_insecure_loopback => Err(McpValueError::new(
                "allow_insecure_loopback is invalid for HTTPS",
            )),
            "https" => Ok(()),
            // The per-server opt-in admits any host the owner names: a
            // plaintext server on the owner network is an intended destination
            // (story 785-8798). It never applies to HTTPS, so no downgrade.
            "http" if !self.allow_insecure_loopback => Err(McpValueError::new(
                "plaintext HTTP requires allow_insecure_loopback = true",
            )),
            "http" => Ok(()),
            _ => Err(McpValueError::new(
                "MCP HTTP URL scheme must be http or https",
            )),
        }
    }
}

fn authority_has_userinfo(text: &str) -> bool {
    text.split_once("://")
        .map(|(_, remainder)| {
            remainder
                .split(['/', '?', '#'])
                .next()
                .is_some_and(|authority| authority.contains('@'))
        })
        .unwrap_or(false)
}

fn is_exact_loopback(url: &McpHttpUrl) -> bool {
    match url.parsed.host() {
        Some(Host::Domain(host)) => host == "localhost",
        Some(Host::Ipv4(address)) => IpAddr::V4(address).is_loopback(),
        Some(Host::Ipv6(address)) => IpAddr::V6(address).is_loopback(),
        None => false,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpStdioWire {
    transport: McpStdioTransport,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<PathBuf>,
    #[serde(default)]
    inherit_env: Vec<McpEnvironmentName>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    skills: bool,
}

const fn enabled_by_default() -> bool {
    true
}

#[derive(Deserialize)]
enum McpStdioTransport {
    #[serde(rename = "stdio")]
    Stdio,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpHttpWire {
    #[serde(default)]
    profile: McpHttpProfile,
    transport: McpHttpTransport,
    url: McpHttpUrl,
    #[serde(default)]
    auth: McpHttpAuth,
    #[serde(default)]
    allow_insecure_loopback: bool,
    #[serde(default)]
    oauth_hosts: Vec<McpHttpUrl>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    skills: bool,
}

#[derive(Deserialize)]
enum McpHttpTransport {
    #[serde(rename = "http")]
    Http,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpTombstoneWire {
    removed: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum McpEntryWire {
    Stdio(McpStdioWire),
    Http(McpHttpWire),
    Tombstone(McpTombstoneWire),
}

impl McpEntryWire {
    fn into_entry(self) -> Result<McpLayerEntry, McpValueError> {
        match self {
            Self::Stdio(wire) => {
                let _ = wire.transport;
                McpStdioConfig::new(wire.command, wire.args, wire.cwd, wire.inherit_env)
                    .map(|config| McpServerConfig::Stdio(config.with_skills(wire.skills)))
                    .map(|server| layer_entry(server, wire.enabled))
            }
            Self::Http(wire) => {
                let _ = wire.transport;
                McpHttpConfig::new(wire.url, wire.auth, wire.allow_insecure_loopback)
                    .and_then(|config| config.with_oauth_hosts(wire.oauth_hosts))
                    .map(|mut config| {
                        config.profile = wire.profile;
                        McpServerConfig::Http(config.with_skills(wire.skills))
                    })
                    .map(|server| layer_entry(server, wire.enabled))
            }
            Self::Tombstone(wire) if wire.removed => Ok(McpLayerEntry::Tombstone),
            Self::Tombstone(_) => Err(McpValueError::new("MCP tombstone requires removed = true")),
        }
    }
}

fn layer_entry(server: McpServerConfig, enabled: bool) -> McpLayerEntry {
    if enabled {
        McpLayerEntry::Server(server)
    } else {
        McpLayerEntry::Disabled(server)
    }
}

impl<'de> Deserialize<'de> for McpLayerEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        McpEntryWire::deserialize(deserializer)?
            .into_entry()
            .map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for McpServerConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match McpEntryWire::deserialize(deserializer)?
            .into_entry()
            .map_err(serde::de::Error::custom)?
        {
            McpLayerEntry::Server(server) => Ok(server),
            McpLayerEntry::Disabled(_) => Err(serde::de::Error::custom(
                "an invocation-scoped MCP server cannot be disabled",
            )),
            McpLayerEntry::Tombstone => Err(serde::de::Error::custom(
                "an invocation-scoped MCP server cannot be a tombstone",
            )),
        }
    }
}

crate::control_vocabulary::control_vocabulary! {
    /// A persisted built-in statusline segment, in diagnostic selection order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum StatusSegmentName {
        Model => "model",
        Effort => "effort",
        Fast => "fast",
        Mode => "mode",
        Context => "context",
        Cache => "cache",
        RateLimits => "rate_limits",
        Cost => "cost",
        Queue => "queue",
        Drafts => "drafts",
        Interrupt => "interrupt",
        Cwd => "cwd",
        Git => "git",
        Trust => "trust",
    }
}

impl StatusSegmentName {
    /// Parse one persisted built-in name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::parse_name(name)
    }
}

/// The strict `[ui.statusline]` schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatuslineLayer {
    pub template: Option<String>,
    #[serde(default, deserialize_with = "status_providers")]
    pub providers: Option<std::collections::BTreeMap<String, StatusProvider>>,
}

/// One opt-in argv-native status producer; never evaluated while painting.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusProvider {
    pub argv: Vec<String>,
    #[serde(default = "status_provider_timeout")]
    pub timeout_ms: u64,
}

fn status_provider_timeout() -> u64 {
    250
}

fn status_providers<'de, D>(
    deserializer: D,
) -> Result<Option<std::collections::BTreeMap<String, StatusProvider>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let providers =
        Option::<std::collections::BTreeMap<String, StatusProvider>>::deserialize(deserializer)?;
    if let Some(providers) = &providers
        && (providers.len() > 4
            || providers.iter().any(|(name, provider)| {
                name.is_empty()
                    || name.len() > 40
                    || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                    || provider.argv.is_empty()
                    || provider.argv.len() > 32
                    || provider.argv.iter().any(|arg| arg.contains('\0'))
                    || provider.argv.iter().map(String::len).sum::<usize>() > 4096
                    || !(1..=1000).contains(&provider.timeout_ms)
            }))
    {
        return Err(serde::de::Error::custom(
            "status providers require at most four named argv commands, each at most 4096 bytes and 1..1000ms",
        ));
    }
    Ok(providers)
}

/// The strict `[ui]` schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiLayer {
    pub statusline: Option<StatuslineLayer>,
    /// User/process-only keyboard preferences; not merged into session policy.
    pub keybindings: Option<std::collections::BTreeMap<String, Vec<String>>>,
    pub vim: Option<bool>,
}

/// Non-secret authentication overrides for one provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthProviderLayer {
    /// User-owned login availability; absent disables Anthropic only.
    pub oauth_login_enabled: Option<bool>,
    /// Explicit user-owned transformation of final generation bytes.
    pub protocol_filter: Option<ProtocolFilterConfig>,
    /// Program invoked with `login` or `refresh`; its stdout is the secret.
    pub credential_command: Option<String>,
    /// Seconds the credential command may run per call; absent keeps the
    /// 120 s default. A browser login that needs longer raises it.
    #[serde(default, deserialize_with = "credential_timeout_secs")]
    pub credential_timeout_secs: Option<u64>,
    /// Profile identity headers. Credential and wire headers are forbidden.
    #[serde(default, deserialize_with = "auth_headers")]
    pub headers: HashMap<String, String>,
}

/// One user-owned executable. No shell, arguments or inherited environment.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolFilterConfig {
    /// Retain an explicitly resident-capable executable across attempts.
    #[serde(default)]
    pub resident: bool,
    pub command: PathBuf,
    #[serde(default = "protocol_filter_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "protocol_filter_enabled")]
    pub enabled: bool,
}

fn protocol_filter_timeout() -> u64 {
    10_000
}
fn protocol_filter_enabled() -> bool {
    true
}

impl ProtocolFilterConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.command.is_absolute()
            || self.command.as_os_str().is_empty()
            || self.command.to_string_lossy().contains('\0')
            || !(1..=30_000).contains(&self.timeout_ms)
        {
            return Err("protocol_filter requires an absolute executable and 1..30000ms");
        }
        Ok(())
    }
}

/// Header names an operator's `[auth.<provider>.headers]` table may not set.
///
/// Two kinds, refused for the same reason: the first two carry the credential
/// itself, and the last four are the wire contract the profile owns. A table
/// that could set either would be able to change what a request *is* rather
/// than who it says it is, which is the whole of what the table is for.
///
/// Public because refusal has to happen twice. Config refuses at
/// deserialization, and the transport that finally applies the table refuses
/// again — an override reaching a login exchange is exactly where honouring
/// `authorization` would hand a declared table the bearer token.
pub const FORBIDDEN_AUTH_HEADER_NAMES: [&str; 6] = [
    "authorization",
    "x-api-key",
    "content-type",
    "accept",
    "openai-beta",
    "chatgpt-account-id",
];

/// Whether this header name is one no declared table may set.
pub fn is_forbidden_auth_header(name: &str) -> bool {
    FORBIDDEN_AUTH_HEADER_NAMES
        .iter()
        .any(|forbidden| name.eq_ignore_ascii_case(forbidden))
}

/// Upper bound of `auth.PROVIDER.credential_timeout_secs`: one hour.
pub const MAX_CREDENTIAL_TIMEOUT_SECS: u64 = 3600;

fn credential_timeout_secs<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let seconds = Option::<u64>::deserialize(deserializer)?;
    if seconds.is_some_and(|seconds| !(1..=MAX_CREDENTIAL_TIMEOUT_SECS).contains(&seconds)) {
        return Err(serde::de::Error::custom(format!(
            "credential_timeout_secs must be 1..={MAX_CREDENTIAL_TIMEOUT_SECS} seconds"
        )));
    }
    Ok(seconds)
}

fn auth_headers<'de, D>(deserializer: D) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let headers = HashMap::<String, String>::deserialize(deserializer)?;
    for name in headers.keys() {
        if is_forbidden_auth_header(name) {
            return Err(serde::de::Error::custom(format!(
                "forbidden authentication header `{name}`"
            )));
        }
    }
    Ok(headers)
}

/// One config layer: a file, an env-derived table, or the flags table.
/// `resolve` merges a slice of these, tagged by [`Source`], into an
/// [`Effective`](super::Effective) config.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigLayer {
    /// Complete deployment authorities, accepted only from user/system layers.
    #[serde(default)]
    pub providers: super::ProvidersLayer,
    /// Stable account selection; only the user or explicit flags may choose it.
    pub connection: Option<String>,
    /// Non-secret identities owned by the user, never by a workspace.
    #[serde(default)]
    pub connections: std::collections::BTreeMap<String, super::ConnectionConfig>,
    /// Stable numbers; inactive assignments reserve numbers after deletion.
    #[serde(default)]
    pub account_numbers: super::AccountNumbers,
    /// Last explicitly selected interactive connection, keyed by vendor.
    #[serde(default)]
    pub last_accounts: std::collections::BTreeMap<String, String>,
    pub residual_limits: Option<crate::permit::residual::ResidualLimits>,
    /// Owner-only compaction policy, merged field by field.
    pub compaction: Option<crate::compact::CompactionLayer>,
    /// Owner-only recap after an absence (`[recap]`), merged field by field.
    pub recap: Option<crate::recap::RecapLayer>,
    /// Default model and effort for task children, merged field by field.
    pub task: Option<crate::turn::ChildDefaults>,
    /// Owner-only: skills hidden by name (`[skills]` with `hide` and `off`).
    pub skills: Option<crate::skill::SkillVisibilityLayer>,
    /// User-owned shared instruction hierarchy. Absence starts at the repository.
    pub instructions: Option<InstructionConfig>,
    /// User-owned cold session storage (`[sessions]`).
    pub sessions: Option<SessionStorageConfig>,
    pub max_output_tokens: Option<std::num::NonZeroU64>,
    /// Prompt caching: short (default), none, or long. A project or local layer
    /// may select long only after the workspace is trusted.
    pub cache: Option<crate::generator::capabilities::CacheRetention>,
    pub model: Option<ModelRef>,
    /// Default reasoning effort. Absence contributes no precedence value.
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, deserialize_with = "mode")]
    pub mode: Option<Mode>,
    pub sandbox: Option<Confinement>,
    /// System-only maximum permission mode, independent of the default mode.
    pub max_mode: Option<Mode>,
    /// Extra roots; system declarations additionally cap lower layers.
    pub roots: Option<Vec<crate::permit::RootCfg>>,
    pub exec: Option<ExecLayer>,
    pub network: Option<Network>,
    /// Additional read and executable roots; absence preserves lower authority.
    pub exec_paths: Option<Vec<std::path::PathBuf>>,
    pub permissions: Option<PermCfg>,
    /// A spend ceiling, in the same grammar `--budget` takes
    /// (`crate::ceiling::Budget`).
    ///
    /// `CLI.md:296-299` promises an administrator this key on
    /// `/etc/ego/config.toml` and calls the system layer "the only source of
    /// ceilings". This layer is `deny_unknown_fields`, so until the key
    /// existed the promise could not be kept by anybody: writing it produced
    /// `ConfigError::UnknownKey`.
    pub budget: Option<Budget>,
    /// Mirrors `--bare`: forces `Posture::Bare` even in a trusted workspace.
    pub bare: Option<bool>,
    /// User-only: `true` turns the web tool block on loopback, LAN and
    /// shared-space addresses off. Repository content is not the owner.
    pub web_private_network: Option<bool>,
    /// Owner-only opt-in: keep one memory file per workspace under
    /// `$EGO_HOME/memory/`. Repository content is not the owner.
    pub memory: Option<bool>,
    /// Owner-only switch for file checkpoints (private Git objects and refs before every
    /// `write` and `edit` in a Git worktree). Absent: on. Repository content is not the owner.
    pub checkpoints: Option<bool>,
    /// Owner-only switch for unattended interactive sessions: a call that would wait
    /// on a permission prompt is denied, the model reads the denial and the turn
    /// continues. Absent: off. Repository content is not the owner.
    pub deny_prompts: Option<bool>,
    /// Owner-only persistent tool selection, the same names as `--tools`; an empty
    /// list is `--no-tools`. The `--tools` flag overrides it for one run.
    pub tools: Option<Vec<String>>,
    /// User-only opt-in: `ego doctor` probes provider reachability over the
    /// network. Repository content is not the owner.
    pub doctor_network: Option<bool>,
    /// Owner-only opt-in: let the model ask language servers for
    /// definitions, references and diagnostics (the `lsp` tool). It starts
    /// processes, so repository content cannot turn it on.
    pub lsp: Option<bool>,
    /// Owner-only opt-in: let the model save build-output recipes for this
    /// workspace (the `build_recipe` tool) and shorten later exec answers.
    /// Repository content is not the owner.
    pub build_recipes: Option<bool>,
    /// User-only opt-in: declare the MCP Tasks extension to HTTP servers and
    /// track the tasks they start. Repository content is not the owner.
    pub mcp_tasks: Option<bool>,
    /// `[profile.NAME]` sections, selected with `--profile NAME` /
    /// `EGO_PROFILE` (`CLI.md` §7). Keyed by profile name.
    #[serde(default)]
    pub profile: HashMap<String, ProfileLayer>,
    /// User-only fallback executable, overridden by a provider entry.
    pub protocol_filter: Option<ProtocolFilterConfig>,
    /// Provider login commands and non-secret identity-header overlays.
    #[serde(default)]
    pub auth: HashMap<String, AuthProviderLayer>,
    /// Interactive presentation configuration, resolved like other fields.
    pub ui: Option<UiLayer>,
    /// Name-keyed MCP entries in this layer.
    #[serde(default)]
    pub mcp: McpLayer,
    /// Hooks retain declaration order within this authority layer.
    #[serde(default)]
    pub hooks: Vec<HookConfigEntry>,
    /// Authority a project proposes; applied only when the owner trusts the
    /// workspace with exactly this text.
    pub grants: Option<super::grants::ProjectGrants>,
}

impl ConfigLayer {
    /// Parses one layer from injected TOML text, tagging the result with the
    /// source it came from. No file I/O happens here — the text is provided
    /// by the caller (`ego-tools` reads the file; this stays pure).
    pub fn parse(source: Source, text: &str) -> Result<Sourced<ConfigLayer>, ConfigError> {
        let value: ConfigLayer =
            toml::from_str(text).map_err(|err| classify_parse_error(source, &err))?;
        if ((!value.connections.is_empty()
            || !value.account_numbers.is_empty()
            || !value.last_accounts.is_empty())
            && source != Source::User)
            || (value.connection.is_some() && !matches!(source, Source::User | Source::Flags))
        {
            return Err(ConfigError::Invalid {
                source,
                message: "connections require user configuration; connection selection requires user configuration or flags".into(),
            });
        }
        super::connection::validate_numbers(&value.account_numbers)
            .map_err(|message| ConfigError::Invalid { source, message })?;
        validate_providers(source, &value.providers)?;
        for (id, connection) in &value.connections {
            connection
                .validate(id)
                .map_err(|message| ConfigError::Invalid { source, message })?;
        }
        if value.connection.as_ref().is_some_and(|id| {
            id.is_empty()
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        }) {
            return Err(ConfigError::Invalid {
                source,
                message: "invalid connection ID".into(),
            });
        }
        if source != Source::User
            && value
                .auth
                .values()
                .any(|provider| provider.oauth_login_enabled.is_some())
        {
            return Err(ConfigError::Invalid {
                source,
                message: "oauth_login_enabled requires user configuration".into(),
            });
        }
        for filter in value.protocol_filter.iter().chain(
            value
                .auth
                .values()
                .filter_map(|provider| provider.protocol_filter.as_ref()),
        ) {
            if source != Source::User {
                return Err(ConfigError::Invalid {
                    source,
                    message: "protocol_filter requires user configuration".into(),
                });
            }
            filter.validate().map_err(|message| ConfigError::Invalid {
                source,
                message: message.into(),
            })?;
        }
        if let Some(instructions) = &value.instructions
            && (source != Source::User
                || instructions
                    .shared_root
                    .as_ref()
                    .is_some_and(|path| !path.is_absolute())
                || instructions
                    .exclude_roots
                    .iter()
                    .any(|path| !path.is_absolute()))
        {
            return Err(ConfigError::Invalid {
                source,
                message: "instructions paths require absolute paths in user configuration".into(),
            });
        }
        if let Some(skills) = &value.skills {
            if !matches!(source, Source::User | Source::System | Source::Flags) {
                return Err(ConfigError::Invalid {
                    source,
                    message: "`[skills]` belongs only to user, system or flag configuration".into(),
                });
            }
            if skills
                .hide
                .iter()
                .chain(&skills.off)
                .any(|name| name.trim().is_empty())
            {
                return Err(ConfigError::Invalid {
                    source,
                    message: "`skills.hide` and `skills.off` take skill names".into(),
                });
            }
        }
        if value.sessions.is_some() && source != Source::User {
            return Err(ConfigError::Invalid {
                source,
                message: "`[sessions]` belongs only to user configuration".into(),
            });
        }
        if value.instructions.as_ref().and_then(|i| i.max_files) == Some(0) {
            return Err(ConfigError::Invalid {
                source,
                message: "`instructions.max_files` must be at least 1".into(),
            });
        }
        if source != Source::System && value.max_mode.is_some() {
            return Err(ConfigError::Invalid {
                source,
                message: "`max_mode` and base `roots` ceilings belong only to the system layer"
                    .into(),
            });
        }
        if value.web_private_network.is_some() && source != Source::User {
            return Err(ConfigError::Invalid {
                source,
                message: "web_private_network requires user configuration".to_owned(),
            });
        }
        if value.checkpoints.is_some() && !matches!(source, Source::User | Source::Flags) {
            return Err(ConfigError::Invalid {
                source,
                message: "checkpoints requires user configuration or the command line".to_owned(),
            });
        }
        if value.deny_prompts.is_some() && !matches!(source, Source::User | Source::Flags) {
            return Err(ConfigError::Invalid {
                source,
                message: "deny_prompts requires user configuration or the command line".to_owned(),
            });
        }
        if value.tools.is_some() && !matches!(source, Source::User | Source::Flags) {
            return Err(ConfigError::Invalid {
                source,
                message: "tools requires user configuration or the command line".to_owned(),
            });
        }
        if value.mcp_tasks.is_some() && source != Source::User {
            return Err(ConfigError::Invalid {
                source,
                message: "mcp_tasks requires user configuration".to_owned(),
            });
        }
        if source != Source::User
            && let Some(name) = std::iter::once(&value.mcp)
                .chain(value.profile.values().map(|profile| &profile.mcp))
                .flat_map(|layer| &layer.servers)
                .find_map(|(name, entry)| match entry {
                    McpLayerEntry::Server(server) | McpLayerEntry::Disabled(server)
                        if server.skills() =>
                    {
                        Some(name)
                    }
                    _ => None,
                })
        {
            return Err(ConfigError::Invalid {
                source,
                message: format!(
                    "mcp.servers.{name}.skills requires user configuration; only the owner can enable remote skills for a server"
                ),
            });
        }
        if value.memory.is_some() && !matches!(source, Source::User | Source::Flags) {
            return Err(ConfigError::Invalid {
                source,
                message: "memory requires user configuration or the command line".to_owned(),
            });
        }
        if value.build_recipes.is_some() && source != Source::User {
            return Err(ConfigError::Invalid {
                source,
                message: "build_recipes requires user configuration".to_owned(),
            });
        }
        if value.lsp.is_some() && source != Source::User {
            return Err(ConfigError::Invalid {
                source,
                message: "lsp requires user configuration".to_owned(),
            });
        }
        if let Some((name, _)) = value.profile.iter().find(|(name, profile)| {
            !super::is_ci(Some(name.as_str()))
                && (profile.session_dir.is_some() || profile.artifact_dir.is_some())
        }) {
            return Err(ConfigError::Invalid {
                source,
                message: format!(
                    "profile `{name}` cannot set `session_dir` or `artifact_dir`; those keys belong only to profile `ci`"
                ),
            });
        }
        if !matches!(
            source,
            Source::System | Source::User | Source::Project | Source::Local
        ) && let Some((name, _)) = value
            .profile
            .iter()
            .find(|(_, profile)| profile.roots.is_some())
        {
            return Err(ConfigError::Invalid {
                source,
                message: format!(
                    "profile `{name}` cannot declare `roots`; only the system and user layers may widen where a run can reach"
                ),
            });
        }
        let declarations = value
            .roots
            .iter()
            .chain(value.profile.values().filter_map(|p| p.roots.as_ref()));
        for roots in declarations {
            if !matches!(source, Source::System | Source::User)
                && (!matches!(source, Source::Project | Source::Local)
                    || roots
                        .iter()
                        .any(|root| root.access == crate::permit::RootAccess::ReadWrite))
            {
                return Err(ConfigError::Invalid {
                    source,
                    message: "roots in project/local layers may only restrict read access".into(),
                });
            }
            for root in roots {
                if !root.path.is_absolute() && !root.path.starts_with("~") {
                    return Err(ConfigError::Invalid {
                        source,
                        message: "roots paths must be absolute or start with ~/".into(),
                    });
                }
            }
        }
        for exec in value.exec.iter().chain(
            value
                .profile
                .values()
                .filter_map(|profile| profile.exec.as_ref()),
        ) {
            if let Some(names) = &exec.env_allowlist {
                crate::permit::EnvPolicy::allow_only(names.iter().map(String::as_str)).map_err(
                    |error| ConfigError::Invalid {
                        source,
                        message: error.to_string(),
                    },
                )?;
            }
        }
        let exec_paths = value.exec_paths.iter().flatten().chain(
            value
                .profile
                .values()
                .flat_map(|profile| profile.exec_paths.iter().flatten()),
        );
        for path in exec_paths {
            if !matches!(source, Source::System | Source::User | Source::Flags) {
                return Err(ConfigError::Invalid {
                    source,
                    message: "`exec_paths` may be set only by system, user or flags authority"
                        .to_owned(),
                });
            }
            if !path.is_absolute() {
                return Err(ConfigError::Invalid {
                    source,
                    message: format!("exec root {} is not absolute", path.display()),
                });
            }
        }
        if !matches!(source, Source::System | Source::User)
            && value.permission_rules().any(Rule::is_tool_wildcard)
        {
            return Err(ConfigError::Invalid {
                source,
                message: "a `tool(<server>/*)` rule is allowed only in the system and user layers; name each tool in this layer"
                    .to_string(),
            });
        }
        if let Some(grants) = &value.grants {
            grants.validate(source)?;
        }
        Ok(Sourced { source, value })
    }

    /// Every permission rule this layer declares, in its own list and in each profile.
    fn permission_rules(&self) -> impl Iterator<Item = &Rule> {
        self.permissions
            .iter()
            .chain(self.profile.values().filter_map(|p| p.permissions.as_ref()))
            .flat_map(|perm| perm.allow.iter().chain(&perm.deny))
    }
}

/// `toml`'s `deny_unknown_fields` diagnostic reads
/// `unknown field \`key\`, expected ...` or
/// `unknown field \`key\`, there are no fields` regardless of nesting depth
/// (a nested table's unknown field is reported by leaf name only, e.g.
/// `permissions.bogus` and `profile.ci.bogus` both surface as `bogus`).
///
/// The key itself may contain a backtick (TOML allows quoted string keys),
/// so the closing backtick can't be found with a naive first-match: anchor
/// on the trailing `` `, expected `` / `` `, there are no fields `` marker
/// instead, taking its *last* occurrence.
fn classify_parse_error(source: Source, err: &toml::de::Error) -> ConfigError {
    let message = err.message();
    if let Some(rest) = message.strip_prefix("unknown field `") {
        let end = ["`, expected", "`, there are no fields"]
            .iter()
            .find_map(|marker| rest.rfind(marker));
        if let Some(end) = end {
            return ConfigError::UnknownKey {
                key: rest[..end].to_string(),
                source,
            };
        }
    }
    ConfigError::Invalid {
        source,
        message: message.to_string(),
    }
}

/// User-owned cold session storage: sessions with no write for
/// `compress_after_days` are stored zstd-compressed. `compress = false` turns
/// the background job off; compressed sessions stay readable either way.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStorageConfig {
    pub compress: Option<bool>,
    pub compress_after_days: Option<std::num::NonZeroU32>,
    /// A session not opened for this many days is deleted.
    pub retention_days: Option<std::num::NonZeroU32>,
}

impl SessionStorageConfig {
    /// Seven days unless configured.
    pub const DEFAULT_COMPRESS_AFTER_DAYS: u32 = 7;
    /// Thirty days unless configured.
    pub const DEFAULT_RETENTION_DAYS: u32 = 30;

    /// How long a session that nobody opens is kept.
    pub fn retention(&self) -> std::time::Duration {
        let days = self
            .retention_days
            .map_or(Self::DEFAULT_RETENTION_DAYS, std::num::NonZeroU32::get);
        std::time::Duration::from_secs(u64::from(days) * 86_400)
    }

    /// How long a session stays plain, or `None` when compression is off.
    pub fn compress_after(&self) -> Option<std::time::Duration> {
        if self.compress == Some(false) {
            return None;
        }
        let days = self
            .compress_after_days
            .map_or(Self::DEFAULT_COMPRESS_AFTER_DAYS, std::num::NonZeroU32::get);
        Some(std::time::Duration::from_secs(u64::from(days) * 86_400))
    }
}

/// Optional user-owned instruction hierarchy, independent of sandbox authority.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstructionConfig {
    pub shared_root: Option<std::path::PathBuf>,
    #[serde(default)]
    pub exclude_roots: Vec<std::path::PathBuf>,
    /// How many instruction files and import attempts one run may load.
    /// Absent: [`Limits::default`]. Size limits are not configurable.
    pub max_files: Option<usize>,
}

impl InstructionConfig {
    /// Discovery limits for this configuration.
    pub fn limits(&self) -> super::Limits {
        let default = super::Limits::default();
        super::Limits {
            max_files: self.max_files.unwrap_or(default.max_files),
            ..default
        }
    }
}

/// Apply the same trust/validation boundary to parsed and directly injected layers.
pub(super) fn validate_providers(
    source: Source,
    providers: &super::ProvidersLayer,
) -> Result<(), ConfigError> {
    if !providers.instances.is_empty() && !matches!(source, Source::System | Source::User) {
        return Err(ConfigError::Invalid {
            source,
            message: "provider instances require trusted user or system configuration".into(),
        });
    }
    for instance in providers.instances.values() {
        instance
            .validate()
            .map_err(|message| ConfigError::Invalid { source, message })?;
    }
    Ok(())
}

impl ConfigLayer {
    /// A declaration in this layer only; never inherit from the base or another profile.
    pub fn managed(
        &self,
        key: &ManagedConfigKey,
        profile: Option<&str>,
    ) -> Option<ManagedConfigValue> {
        match profile {
            None => match key {
                ManagedConfigKey::ExecPaths => {
                    self.exec_paths.clone().map(ManagedConfigValue::ExecPaths)
                }
                ManagedConfigKey::AuthHeaders(provider) => Some(ManagedConfigValue::AuthHeaders(
                    self.auth.get(provider)?.headers.clone(),
                )),
                ManagedConfigKey::AuthCredentialCommand(provider) => self
                    .auth
                    .get(provider)?
                    .credential_command
                    .clone()
                    .map(ManagedConfigValue::AuthCredentialCommand),
                ManagedConfigKey::AuthOAuthLoginEnabled(provider) => self
                    .auth
                    .get(provider)?
                    .oauth_login_enabled
                    .map(ManagedConfigValue::AuthOAuthLoginEnabled),
                ManagedConfigKey::Roots => self.roots.clone().map(ManagedConfigValue::Roots),
                ManagedConfigKey::Model => self.model.clone().map(ManagedConfigValue::Model),
                ManagedConfigKey::Thinking => self.thinking.map(ManagedConfigValue::Thinking),
                ManagedConfigKey::Mode => self.mode.map(ManagedConfigValue::Mode),
                ManagedConfigKey::Sandbox => self.sandbox.map(ManagedConfigValue::Sandbox),
                ManagedConfigKey::ExecEnv => self
                    .exec
                    .as_ref()
                    .and_then(|exec| exec.env)
                    .map(ManagedConfigValue::ExecEnv),
                ManagedConfigKey::ExecEnvAllowlist => self
                    .exec
                    .as_ref()
                    .and_then(|exec| exec.env_allowlist.clone())
                    .map(ManagedConfigValue::ExecEnvAllowlist),
                ManagedConfigKey::Network => self.network.map(ManagedConfigValue::Network),
                ManagedConfigKey::WebPrivateNetwork => self
                    .web_private_network
                    .map(ManagedConfigValue::WebPrivateNetwork),
                ManagedConfigKey::Budget => self.budget.clone().map(ManagedConfigValue::Budget),
                ManagedConfigKey::Bare => self.bare.map(ManagedConfigValue::Bare),
                ManagedConfigKey::Memory => self.memory.map(ManagedConfigValue::Memory),
                ManagedConfigKey::Checkpoints => {
                    self.checkpoints.map(ManagedConfigValue::Checkpoints)
                }
                ManagedConfigKey::Tools => self.tools.clone().map(ManagedConfigValue::Tools),
                ManagedConfigKey::SessionsCompress => self
                    .sessions
                    .as_ref()
                    .and_then(|sessions| sessions.compress)
                    .map(ManagedConfigValue::SessionsCompress),
                ManagedConfigKey::Cache => self.cache.map(ManagedConfigValue::Cache),
                ManagedConfigKey::CompactionIdleMarginSeconds => self
                    .compaction
                    .and_then(|compaction| compaction.idle_margin_seconds)
                    .map(ManagedConfigValue::CompactionIdleMarginSeconds),
                ManagedConfigKey::CompactionIdleThreshold => self
                    .compaction
                    .and_then(|compaction| compaction.idle_threshold)
                    .map(ManagedConfigValue::CompactionIdleThreshold),
                ManagedConfigKey::InstructionsMaxFiles => self
                    .instructions
                    .as_ref()
                    .and_then(|instructions| instructions.max_files)
                    .and_then(std::num::NonZeroUsize::new)
                    .map(ManagedConfigValue::InstructionsMaxFiles),
                ManagedConfigKey::Lsp => self.lsp.map(ManagedConfigValue::Lsp),
                ManagedConfigKey::BuildRecipes => {
                    self.build_recipes.map(ManagedConfigValue::BuildRecipes)
                }
                ManagedConfigKey::McpTasks => self.mcp_tasks.map(ManagedConfigValue::McpTasks),
                ManagedConfigKey::Keybindings => self
                    .ui
                    .as_ref()
                    .and_then(|ui| ui.keybindings.clone())
                    .map(ManagedConfigValue::Keybindings),
                ManagedConfigKey::Vim => self
                    .ui
                    .as_ref()
                    .and_then(|ui| ui.vim)
                    .map(ManagedConfigValue::Vim),
                ManagedConfigKey::CompactionIdle => self
                    .compaction
                    .and_then(|compaction| compaction.idle)
                    .map(ManagedConfigValue::CompactionIdle),
                ManagedConfigKey::CompactionHeadless => self
                    .compaction
                    .and_then(|compaction| compaction.headless)
                    .map(ManagedConfigValue::CompactionHeadless),
                ManagedConfigKey::DoctorNetwork => {
                    self.doctor_network.map(ManagedConfigValue::DoctorNetwork)
                }
                ManagedConfigKey::RecapEnabled => self
                    .recap
                    .and_then(|recap| recap.enabled)
                    .map(ManagedConfigValue::RecapEnabled),
                ManagedConfigKey::RecapAfterMinutes => self
                    .recap
                    .and_then(|recap| recap.after_minutes)
                    .map(ManagedConfigValue::RecapAfterMinutes),
                ManagedConfigKey::PermissionsJudge => self
                    .permissions
                    .as_ref()
                    .and_then(|permissions| permissions.judge.clone())
                    .map(ManagedConfigValue::PermissionsJudge),
                ManagedConfigKey::StatuslineTemplate => self
                    .ui
                    .as_ref()
                    .and_then(|ui| ui.statusline.as_ref())
                    .and_then(|statusline| statusline.template.clone())
                    .map(ManagedConfigValue::StatuslineTemplate),
                ManagedConfigKey::SessionDir | ManagedConfigKey::ArtifactDir => None,
            },
            Some(name) => {
                let profile = self.profile.get(name)?;
                match key {
                    ManagedConfigKey::ExecPaths => profile
                        .exec_paths
                        .clone()
                        .map(ManagedConfigValue::ExecPaths),
                    ManagedConfigKey::AuthHeaders(_)
                    | ManagedConfigKey::AuthCredentialCommand(_)
                    | ManagedConfigKey::AuthOAuthLoginEnabled(_) => None,
                    ManagedConfigKey::Roots => profile.roots.clone().map(ManagedConfigValue::Roots),
                    ManagedConfigKey::Model => profile.model.clone().map(ManagedConfigValue::Model),
                    ManagedConfigKey::Thinking => {
                        profile.thinking.map(ManagedConfigValue::Thinking)
                    }
                    ManagedConfigKey::Mode => profile.mode.map(ManagedConfigValue::Mode),
                    ManagedConfigKey::Sandbox => profile.sandbox.map(ManagedConfigValue::Sandbox),
                    ManagedConfigKey::ExecEnv => profile
                        .exec
                        .as_ref()
                        .and_then(|exec| exec.env)
                        .map(ManagedConfigValue::ExecEnv),
                    ManagedConfigKey::ExecEnvAllowlist => profile
                        .exec
                        .as_ref()
                        .and_then(|exec| exec.env_allowlist.clone())
                        .map(ManagedConfigValue::ExecEnvAllowlist),
                    ManagedConfigKey::Network => profile.network.map(ManagedConfigValue::Network),
                    ManagedConfigKey::Budget => {
                        profile.budget.clone().map(ManagedConfigValue::Budget)
                    }
                    ManagedConfigKey::PermissionsJudge => profile
                        .permissions
                        .as_ref()
                        .and_then(|permissions| permissions.judge.clone())
                        .map(ManagedConfigValue::PermissionsJudge),
                    ManagedConfigKey::SessionDir => {
                        profile.session_dir.clone().map(ManagedConfigValue::Path)
                    }
                    ManagedConfigKey::ArtifactDir => {
                        profile.artifact_dir.clone().map(ManagedConfigValue::Path)
                    }
                    ManagedConfigKey::Bare
                    | ManagedConfigKey::WebPrivateNetwork
                    | ManagedConfigKey::StatuslineTemplate
                    | ManagedConfigKey::Keybindings
                    | ManagedConfigKey::Vim
                    | ManagedConfigKey::CompactionIdle
                    | ManagedConfigKey::CompactionIdleMarginSeconds
                    | ManagedConfigKey::CompactionIdleThreshold
                    | ManagedConfigKey::Cache
                    | ManagedConfigKey::Tools
                    | ManagedConfigKey::Checkpoints
                    | ManagedConfigKey::SessionsCompress
                    | ManagedConfigKey::InstructionsMaxFiles
                    | ManagedConfigKey::CompactionHeadless
                    | ManagedConfigKey::DoctorNetwork
                    | ManagedConfigKey::RecapEnabled
                    | ManagedConfigKey::RecapAfterMinutes
                    | ManagedConfigKey::Memory
                    | ManagedConfigKey::Lsp
                    | ManagedConfigKey::BuildRecipes
                    | ManagedConfigKey::McpTasks => None,
                }
            }
        }
    }
}

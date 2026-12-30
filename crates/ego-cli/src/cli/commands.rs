//! Clap command declarations shared by parsing, help, and completions.

use super::*;

/// The clap definition. Kept separate from [`Args`] so that the shape the
/// rest of the binary reads is the shape §4.5 describes — a mutually
/// exclusive group is one field — rather than clap's flat set of options.
#[derive(Debug, Parser)]
#[command(
    name = "ego",
    about = "Run an agent from a prompt, headless.",
    disable_help_subcommand = true
)]
pub(super) struct RunCommand {
    /// The prompt. `-` reads it from stdin.
    pub(super) prompt: Option<String>,

    #[command(flatten)]
    pub(super) flags: Flags,
}

/// `ego resume [ID] [PROMPT]` — the same [`Flags`], against a session that
/// already exists.
#[derive(Debug, Parser)]
#[command(
    name = "ego resume",
    about = "Continue a stored session.",
    after_help = "With terminal input and output, no ID opens the saved-session picker across roots. Otherwise no ID selects the latest session in this workspace. Explicit --output, --answer, --file, stdin prompt '-' or profile ci select headless resumption.\n\nA single non-UUID positional is a prompt-only form, not a session ID. For example: ego resume \"next step\" (or ego continue \"next step\"). Supply a UUID plus a prompt to name a specific session.",
    disable_help_subcommand = true
)]
pub(super) struct ResumeCommand {
    /// Session UUID; omit it for the terminal picker or headless latest in this workspace.
    pub(super) id: Option<String>,

    /// The prompt. `-` reads it from stdin.
    pub(super) prompt: Option<String>,

    /// Settle a pending question. Repeat for multiple sibling questions.
    #[arg(
        long = "answer",
        value_name = "QUESTION_ID=JSON",
        action = ArgAction::Append,
        value_parser = parse_resume_answer
    )]
    pub(super) answers: Vec<ResumeAnswer>,

    /// Accept the authority change shown for this resume, without a question. Applies to this resume only.
    #[arg(long, conflicts_with_all = ["name", "goal_operation"])]
    pub(super) accept_authority_delta: bool,

    /// Resume the session of this workspace whose title is exactly TITLE.
    #[arg(long, value_name = "TITLE", conflicts_with_all = ["name", "goal_operation"])]
    pub(super) title: Option<String>,

    /// Select the Nth session in this workspace's `ego ls` order (1 = first).
    #[arg(long, value_name = "N", conflicts_with_all = ["title", "name", "goal_operation", "fork_for_prompt"])]
    pub(super) rank: Option<std::num::NonZeroUsize>,

    /// Wait while another process owns the session, then run the prompt headless. Waiting counts toward --timeout.
    #[arg(long, conflicts_with = "answers")]
    pub(super) queue: bool,

    /// Fork this session and run the prompt in the fork. A busy source forks at the last successful turn.
    #[arg(long = "fork", requires = "id", conflicts_with_all = ["queue", "answers", "title", "name", "goal_operation"])]
    pub(super) fork_for_prompt: bool,

    /// Read or change the session title without starting a turn: show, set=TEXT, clear.
    #[arg(long, value_parser = parse_name_operation, requires = "id", conflicts_with_all = ["goal_operation", "prompt", "answers", "resume-run-options"])]
    pub(super) name: Option<NameOperation>,

    /// Read or change goal metadata without starting a turn: show, stop, set=TEXT, achieve, resume, block=REASON.
    #[arg(long, value_parser = parse_goal_operation, requires = "id", conflicts_with_all = ["name", "prompt", "answers", "resume-run-options"])]
    pub(super) goal_operation: Option<GoalOperation>,

    #[command(flatten)]
    pub(super) flags: Flags,
}

/// `ego ls` — the catalogue.
#[derive(Debug, Parser)]
#[command(
    name = "ego ls",
    about = "List sessions (this workspace; --all for every one).",
    disable_help_subcommand = true
)]
pub(super) struct LsCommand {
    /// Every session in the store, not just this workspace's.
    #[arg(long)]
    pub(super) all: bool,

    #[command(flatten)]
    pub(super) common: Common,
}

/// `ego usage` — deterministic accounting for this workspace's local logs.
#[derive(Debug, Parser)]
#[command(
    name = "ego usage",
    about = "Report usage, context and cost for this workspace.",
    disable_help_subcommand = true
)]
pub(super) struct UsageCommand {
    /// all|Ns|Nm|Nh
    #[arg(
        long,
        default_value = "all",
        value_parser = parse_usage_period,
        allow_hyphen_values = true
    )]
    pub(super) period: UsagePeriod,

    /// Report only this stored session.
    #[arg(long, value_name = "ID")]
    pub(super) session: Option<String>,

    /// Emit the exact versioned usage-report object.
    #[arg(long)]
    pub(super) json: bool,

    /// Keep role rows that recorded no activity in the text table.
    #[arg(long)]
    pub(super) all_roles: bool,

    #[command(flatten)]
    pub(super) places: Places,
}

/// `ego fork ID [--at ITEM]` — branch after a completed turn.
#[derive(Debug, Parser)]
#[command(
    name = "ego fork",
    about = "Fork a session at its tip or after the completed turn containing a message.",
    long_about = "Fork an inactive session at its tip. If the source is still open, copy through its last successfully completed turn without waiting for or copying incomplete work. An open source with no completed turn is refused. Use --at to select the completed turn containing a message.",
    disable_help_subcommand = true
)]
pub(super) struct ForkCommand {
    /// Stored session ID to fork.
    pub(super) source: String,

    /// Fork after the completed turn containing this message.
    #[arg(long, value_name = "ITEM_ID")]
    pub(super) at: Option<String>,

    #[command(flatten)]
    pub(super) common: Common,
}

/// `ego rewind ID --at ITEM` — restore the files and fork the conversation.
#[derive(Debug, Parser)]
#[command(
    name = "ego rewind",
    about = "Restore the files a session changed after a completed turn, then fork the conversation there.",
    disable_help_subcommand = true
)]
pub(super) struct RewindCommand {
    /// Stored session ID to rewind.
    pub(super) source: String,

    /// A user or assistant message of the turn to return to.
    #[arg(long, value_name = "ITEM_ID")]
    pub(super) at: String,

    #[command(flatten)]
    pub(super) common: Common,
}

/// `ego compact ID [--request-id UUID]` — the ordinary command mints its
/// idempotency identity; an advanced caller may retain a known identity.
#[derive(Debug, Parser)]
#[command(
    name = "ego compact",
    about = "Compact a session into its deterministic successor.",
    disable_help_subcommand = true
)]
pub(super) struct CompactCommand {
    /// Hard spend ceiling, as for run.
    #[arg(long)]
    pub(super) budget: Option<String>,
    /// Maximum generated tokens per request.
    #[arg(long)]
    pub(super) max_output_tokens: Option<std::num::NonZeroU64>,
    /// Stored session ID to compact.
    pub(super) source: String,

    /// Reuse this request UUID for a deterministic retry.
    #[arg(long = "request-id")]
    pub(super) request_id: Option<String>,

    #[command(flatten)]
    pub(super) common: Common,
}

/// `ego export ID` — no writer, provider, prompt, or host runtime.
#[derive(Debug, Parser)]
#[command(
    name = "ego export",
    about = "Export a session locally or as a structurally sanitized bundle.",
    disable_help_subcommand = true
)]
pub(super) struct ExportCommand {
    /// Stored session ID to export.
    pub(super) source: String,

    /// Remove private content structurally; exports are unsanitized by default.
    #[arg(long)]
    pub(super) sanitize: bool,

    /// Transcript format; JSONL is stdout-only and cannot be combined with --file.
    #[arg(long, value_enum, default_value_t = ExportFormat::Md)]
    pub(super) format: ExportFormat,

    /// Follow committed local transcript events until stopped.
    #[arg(long)]
    pub(super) follow: bool,

    /// Only emit transcript events after this session-local sequence.
    #[arg(long, value_name = "SEQ")]
    pub(super) after: Option<u64>,

    /// Write to PATH instead of stdout; its parent must exist. Refuse symlinks,
    /// non-regular targets and existing files with different bytes; identical bytes are accepted.
    #[arg(long, value_name = "PATH")]
    pub(super) file: Option<PathBuf>,

    #[command(flatten)]
    pub(super) places: Places,
}

#[derive(Debug, Parser)]
#[command(
    name = "ego models",
    about = "List models and manage their usage notes.",
    disable_help_subcommand = true,
    args_conflicts_with_subcommands = true
)]
pub(super) struct ModelsCommand {
    #[command(subcommand)]
    pub(super) action: Option<ModelsSubcommand>,

    #[command(flatten)]
    pub(super) args: ModelsArgs,
}

/// The model catalogue options and the selected usage-note operation.
#[derive(Debug, Clone, PartialEq, Eq, ClapArgs)]
pub struct ModelsArgs {
    #[arg(skip)]
    pub set_purpose: Option<(String, String)>,
    /// Internal identity override.
    #[arg(long, hide = true, conflicts_with = "account")]
    pub connection: Option<String>,
    /// Select an account by its stable number within the provider.
    #[arg(long, value_name = "N")]
    pub account: Option<std::num::NonZeroU32>,
    /// Restrict enumeration and output to one admitted provider.
    #[arg(long)]
    pub provider: Option<String>,

    /// Refresh the selected discoverable provider slices.
    #[arg(long)]
    pub refresh: bool,

    /// Emit the exact versioned snapshot object.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub(super) enum ModelsSubcommand {
    /// Set when to use a model.
    SetPurpose {
        /// Full provider/model ID.
        model: String,
        /// Usage guidance. Pass an empty string to clear the purpose.
        text: String,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "ego hooks",
    about = "Inspect the admitted system and user hook catalogue.",
    disable_help_subcommand = true
)]
pub(super) struct HooksCommand {
    #[command(subcommand)]
    pub(super) action: HooksSubcommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "ego doctor",
    about = "Report a read-only redacted health snapshot of this installation.",
    disable_help_subcommand = true
)]
pub struct DoctorArgs {
    /// Emit the exact versioned health snapshot.
    #[arg(long)]
    pub json: bool,
    /// Skip every provider network probe.
    #[arg(long)]
    pub offline: bool,
    /// Probe the network reachability of each configured provider, like `doctor_network = true`.
    #[arg(long)]
    pub probe_network: bool,
}

#[derive(Debug, Subcommand)]
pub(super) enum HooksSubcommand {
    /// List the admitted hook catalogue without changing configuration.
    Ls(HooksArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, ClapArgs)]
pub struct HooksArgs {
    /// Emit the exact versioned hook-listing object.
    #[arg(long)]
    pub json: bool,
}

/// The general shape of a session: what the model may use, what it is allowed
/// to do, and what it is told about where it is working.
///
/// Its own struct rather than seven fields on `Flags`, because these questions
/// are not about `ego run`. They are about a *session*, and every surface that
/// opens one — a terminal run, a resumed run, a served protocol — answers them
/// the same way or answers them wrongly. Declaring them once is what stops
/// `ego acp` from growing a `--tools` that means something else.
#[derive(Debug, Clone, Default, PartialEq, Eq, ClapArgs)]
pub(super) struct Shape {
    /// Grant reads of one existing canonical absolute upload directory.
    #[arg(long, value_name = "DIR")]
    pub(super) read_only_dir: Option<PathBuf>,

    /// Limit source writes to DIR; requires an enforcing sandbox.
    #[arg(long, value_name = "DIR")]
    pub(super) write_scope: Option<PathBuf>,

    /// Replace the system prompt. `@file` reads it from a file.
    #[arg(long)]
    pub(super) system: Option<String>,

    /// No ambient discovery, even in a trusted workspace.
    #[arg(long, conflicts_with = "instructions")]
    pub(super) bare: bool,

    /// Append to the system prompt. `@file` reads it from a file.
    #[arg(long)]
    pub(super) append_system: Option<String>,

    /// Select a trusted prompt-only style: concise, explanatory, or NAME from EGO_HOME/output-styles/NAME.md.
    #[arg(long, value_name = "NAME")]
    pub(super) output_style: Option<String>,

    /// Use this instruction file instead of discovering one.
    #[arg(long)]
    pub(super) instructions: Option<PathBuf>,

    /// Restrict the builtin tools to this comma-separated list.
    #[arg(long, value_delimiter = ',')]
    pub(super) tools: Option<Vec<String>>,

    /// Offer no builtin tools; run/resume also disable MCP. ACP still permits host-admitted MCP tools.
    #[arg(long, conflicts_with = "tools")]
    pub(super) no_tools: bool,

    /// Run with every hook off for this invocation; configuration is unchanged.
    #[arg(long)]
    pub(super) no_hooks: bool,

    /// Skip the skill safety review for this launch without changing permissions.
    #[arg(long)]
    pub(super) no_skill_safety_check: bool,

    /// Allow rule, e.g. 'read(src/**)'. Repeatable.
    #[arg(long, value_name = "RULE", action = ArgAction::Append)]
    pub(super) allow: Vec<String>,

    /// Deny rule, e.g. 'write(**)'. Repeatable.
    #[arg(long, value_name = "RULE", action = ArgAction::Append)]
    pub(super) deny: Vec<String>,

    /// Layer [profile.NAME] from config.
    #[arg(long)]
    pub(super) profile: Option<String>,
}

/// The weakest confinement a served protocol's sessions may run at.
///
/// Its own struct rather than a field, because the ceiling belongs to the
/// process that serves runs and not to the protocol it happens to speak:
/// `ego a2a` is the same question and flattens the same two lines.
///
/// `docs/guides/permissions.md`
#[derive(Debug, ClapArgs)]
pub(super) struct Ceiling {
    /// The weakest confinement a session may select: ro|workspace|adaptive|off; off = no confinement, credentials included.
    #[arg(long)]
    pub(super) sandbox: Option<Confinement>,
}

/// `ego a2a` — the Agent2Agent protocol, on an endpoint.
///
/// `--listen` is required and has no default. Every other surface ego serves
/// speaks over stdio to a parent that already had the right to run it; this one
/// opens an endpoint, and an endpoint that appears because a default said so is
/// one nobody decided to open.
#[derive(Debug, Parser)]
#[command(
    name = "ego a2a",
    about = "Serve Agent2Agent discovery information on a local or loopback endpoint.",
    disable_help_subcommand = true
)]
pub(super) struct A2aCommand {
    /// Run as if started in DIR. `ego a2a` keeps no sessions, so it takes no
    /// `--session-dir`.
    #[arg(short = 'C', value_name = "DIR")]
    pub(super) directory: Option<PathBuf>,

    #[command(flatten)]
    pub(super) ceiling: Ceiling,

    /// Where to serve: a socket path, or an address such as `127.0.0.1:8080`.
    ///
    /// Anything that parses as an address is one; anything else is a local
    /// endpoint, which the operating system authenticates and which therefore
    /// needs no credential. A path is preferred for that reason.
    #[arg(long)]
    pub(super) listen: String,

    /// Serve on an address reachable from outside this machine.
    #[arg(long)]
    pub(super) allow_public_bind: bool,
}

/// Finite launch limits when the owner names none.
const MCP_DEFAULT_CONCURRENT_RUNS: NonZeroUsize = NonZeroUsize::new(1).unwrap();
const MCP_DEFAULT_RETAINED_REQUESTS: NonZeroUsize = NonZeroUsize::new(16).unwrap();
const MCP_DEFAULT_RESOURCE_BYTES: NonZeroUsize = NonZeroUsize::new(65536).unwrap();

/// `ego mcp-server` — the scoped run protocol, on stdio.
#[derive(Debug, Parser)]
#[command(
    name = "ego mcp-server",
    about = "Serve scoped ego runs over MCP on stdio.",
    disable_help_subcommand = true
)]
pub(super) struct McpServerCommand {
    #[command(flatten)]
    pub(super) places: Places,

    /// Runs that may execute at once.
    #[arg(long, default_value_t = MCP_DEFAULT_CONCURRENT_RUNS)]
    pub(super) max_concurrent_runs: NonZeroUsize,

    /// Finished requests kept for status and resource reads.
    #[arg(long, default_value_t = MCP_DEFAULT_RETAINED_REQUESTS)]
    pub(super) retained_requests: NonZeroUsize,

    /// Largest resource body returned to a client, in bytes.
    #[arg(long, default_value_t = MCP_DEFAULT_RESOURCE_BYTES)]
    pub(super) max_resource_bytes: NonZeroUsize,

    /// Also let clients run in DIR. The directory given with -C (or the current one) is always allowed.
    #[arg(long, value_name = "DIR", action = ArgAction::Append)]
    pub(super) allow_root: Vec<PathBuf>,

    /// Also let clients select this model. The configured model is always allowed.
    #[arg(
        long,
        value_name = "P/M",
        action = ArgAction::Append,
        value_parser = parse_model_ref
    )]
    pub(super) allow_model: Vec<ModelRef>,

    /// Also let clients select this mode. The configured mode is always allowed.
    #[arg(long, value_parser = parse_mode, action = ArgAction::Append)]
    pub(super) allow_mode: Vec<Mode>,
}

/// Arguments shared by the three auth operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthArgs {
    pub name: Option<String>,
    pub connection: Option<String>,
    pub account: Option<std::num::NonZeroU32>,
    pub renew: bool,
    pub action: AuthAction,
    pub provider: Option<String>,
    pub device: bool,
    pub method: Option<AuthLoginMethod>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthImportKind {
    ApiKey,
    OauthToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthLoginMethod {
    ApiKey,
    Oauth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthAction {
    ProvidersJson,
    Usage {
        json: bool,
    },
    Login,
    LoginJson,
    Logout,
    LogoutJson,
    Token,
    Import {
        kind: AuthImportKind,
        expires_at: Option<u64>,
        json: bool,
    },
    Rename {
        json: bool,
    },
    Remove,
    RemoveJson,
    Status,
    StatusJson,
}

#[derive(Debug, Parser)]
#[command(name = "ego auth", about = "Manage provider credentials.")]
pub(super) struct AuthCommand {
    /// Internal identity override for maintenance.
    #[arg(long, global = true, hide = true, conflicts_with = "account")]
    pub(super) connection: Option<String>,
    /// Select an account by its stable number within the provider.
    #[arg(long, global = true, value_name = "N")]
    pub(super) account: Option<std::num::NonZeroU32>,
    #[command(subcommand)]
    pub(super) action: AuthSubcommand,
}

#[derive(Debug, Subcommand)]
pub(super) enum AuthSubcommand {
    /// List built-in provider sign-in and import capabilities without account access.
    Providers {
        /// Emit the versioned supported-provider catalogue as JSON.
        #[arg(long, required = true)]
        json: bool,
    },
    /// Read subscription quota without generating a model response.
    Usage {
        /// Limit the read to one stored provider.
        provider: Option<String>,
        /// Print quota and provider issues as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Authenticate and store a provider credential.
    Login {
        /// Provider to authenticate.
        provider: Option<String>,
        /// Renew a saved account instead of creating a new account.
        #[arg(long)]
        renew: bool,
        /// Prefer device-code OAuth login when the provider offers it.
        #[arg(long)]
        device: bool,
        /// Choose API-key registration or OAuth for a provider offering both.
        #[arg(long, value_enum)]
        method: Option<AuthLoginMethod>,
        /// Emit authorization progress and results as JSON lines.
        #[arg(long)]
        json: bool,
    },
    /// Import a key or static OAuth token from bounded piped stdin.
    Import {
        /// Provider whose credential to import.
        provider: String,
        /// Credential kind supplied through piped stdin.
        #[arg(long, value_enum)]
        kind: AuthImportKind,
        /// Display label for the imported account.
        #[arg(long)]
        name: Option<String>,
        /// Known OAuth-token expiry, in Unix seconds.
        #[arg(long)]
        expires_at: Option<u64>,
        /// Emit a secret-free credential import result.
        #[arg(long)]
        json: bool,
    },
    /// Change only the selected account's display label.
    Rename {
        /// Provider whose saved account to rename.
        provider: String,
        /// New display label for the selected account.
        #[arg(long)]
        name: String,
        /// Emit a secret-free account rename result.
        #[arg(long)]
        json: bool,
    },
    /// Export the current credential for one explicitly selected account to a pipe.
    Token {
        /// Provider whose selected account to export.
        provider: Option<String>,
    },
    /// Remove a stored provider credential.
    Logout {
        /// Provider whose credential to remove.
        provider: Option<String>,
        /// Emit a secret-free JSON result.
        #[arg(long)]
        json: bool,
    },
    /// Delete a saved account and its local credential without reusing its number.
    Remove {
        /// Provider whose saved account to delete.
        provider: String,
        /// Emit a secret-free account deletion result.
        #[arg(long)]
        json: bool,
    },
    /// Show credential type and expiry, never token values.
    #[command(alias = "list")]
    Status {
        /// Provider whose credential status to show.
        provider: Option<String>,
        /// Print versioned local credential presence without secret metadata.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "ego mcp",
    about = "Manage configured MCP servers.",
    disable_help_subcommand = true
)]
pub(super) struct McpCommand {
    #[command(subcommand)]
    pub(super) action: McpSubcommand,
}

#[derive(Debug, Parser)]
#[command(
    name = "ego config",
    about = "Manage stored user configuration.",
    disable_help_subcommand = true
)]
pub(super) struct ConfigCommand {
    #[command(subcommand)]
    pub(super) action: ConfigSubcommand,
}

#[derive(Debug, Parser)]
#[command(
    name = "ego rules",
    about = "Inspect and manage persistent permission rules.",
    disable_help_subcommand = true
)]
pub(super) struct RulesCommand {
    #[command(subcommand)]
    pub(super) action: RulesSubcommand,
}

#[derive(Debug, Subcommand)]
pub(super) enum RulesSubcommand {
    /// List the effective system and selected user rules.
    #[command(name = "ls")]
    List {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Persist one allow predicate.
    Allow {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Permission rule to store.
        rule: String,
    },
    /// Persist one deny predicate.
    Deny {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Permission rule to store.
        rule: String,
    },
    /// Remove one predicate ID from both selected user lists.
    Revoke {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Identifier of the rule to revoke.
        id: String,
    },
    /// Derive persistent rules from one prepared builtin call.
    Remember {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Resolve the call in this workspace.
        #[arg(short = 'C', value_name = "DIR")]
        directory: Option<PathBuf>,
        /// Confirm the proposed rules without a prompt.
        #[arg(long)]
        yes: bool,
        /// Rule effect to remember.
        effect: String,
        /// Builtin tool name.
        tool: String,
        /// Tool arguments as a JSON object.
        #[arg(value_name = "ARGS_JSON")]
        arguments: String,
    },
    /// Explain one prepared builtin call without running it.
    Explain {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Resolve the call in this workspace.
        #[arg(short = 'C', value_name = "DIR")]
        directory: Option<PathBuf>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Builtin tool name.
        tool: String,
        /// Tool arguments as a JSON object.
        #[arg(value_name = "ARGS_JSON")]
        arguments: String,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ConfigSubcommand {
    /// Inspect managed owner transaction capabilities as JSON.
    Capabilities,
    /// Read stored values and their opaque owner revision as JSON.
    Snapshot {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
    /// Atomically publish a bounded set of typed managed edits.
    Batch {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Set a key to a TOML value.
        #[arg(long = "set", value_name = "KEY=TOML_VALUE")]
        sets: Vec<String>,
        /// Apply only if the owner revision matches.
        #[arg(long, value_name = "REVISION")]
        if_revision: Option<String>,
        /// Remove a stored key.
        #[arg(long = "unset", value_name = "KEY")]
        unsets: Vec<String>,
    },

    /// Read one exact stored value.
    Get {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Managed configuration key.
        key: String,
    },
    /// Store one strictly typed TOML value.
    Set {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Managed key and its TOML value.
        #[arg(value_name = "KEY=TOML_VALUE")]
        assignment: String,
    },
    /// Remove one exact stored value.
    Unset {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Managed configuration key.
        key: String,
    },
    /// List the exact stored managed projection.
    #[command(name = "ls")]
    List {
        /// Select the named user profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Show the effective run perimeter instead of stored values.
        #[arg(long)]
        effective: bool,
    },
    /// Edit the complete user document in the selected external editor.
    Edit,
}

#[derive(Debug, Subcommand)]
pub(super) enum McpSubcommand {
    /// Add or replace one complete server entry.
    Add(McpAddCommand),
    /// Remove, mask, or reveal one configured server entry.
    #[command(name = "rm")]
    Remove {
        /// Name of the configured server.
        name: String,
    },
    /// List configured and admitted MCP state.
    #[command(name = "ls")]
    List {
        /// Emit the typed machine-readable projection.
        #[arg(long)]
        json: bool,
        /// Also list this invocation's `--mcp` selection (NAME or @FILE); it is not probed.
        #[arg(
            long,
            value_name = "NAME|@FILE",
            action = ArgAction::Append,
            value_parser = parse_mcp_selector
        )]
        mcp: Vec<McpSelector>,
    },
    /// Authorize a public OAuth client with an explicit registration strategy.
    Login {
        /// Name of the configured server.
        name: String,
        /// Operator-issued public client ID.
        #[arg(long, conflicts_with_all = ["cimd", "dcr"])]
        client_id: Option<String>,
        /// Published HTTPS client metadata document URL.
        #[arg(long, conflicts_with_all = ["client_id", "dcr"])]
        cimd: Option<String>,
        /// Explicitly use issuer-advertised dynamic registration.
        #[arg(long, conflicts_with_all = ["client_id", "cimd"])]
        dcr: bool,
        /// Loopback port registered with the authorization server (0 selects a free port).
        #[arg(long, default_value_t = 0)]
        callback_port: u16,
        /// Refresh an existing issuer/resource/account-bound credential without interaction.
        #[arg(long, requires = "issuer")]
        refresh: bool,
        /// Issuer bound to the credential to refresh.
        #[arg(long, requires = "refresh")]
        issuer: Option<String>,
        /// Account bound to the credential to refresh.
        #[arg(long, requires = "refresh")]
        account: Option<String>,
    },
    /// Reconcile every configured server, or one named server.
    Reload {
        /// Server to reconcile; omit to reconcile all servers.
        name: Option<String>,
    },
    /// Withdraw remote skill consents for a server, or for one of its skills.
    RevokeSkills {
        /// Server whose remote skill consents are withdrawn.
        name: String,
        /// Withdraw only the consent for this SKILL.md URI.
        #[arg(long, value_name = "URI")]
        uri: Option<String>,
    },
}

#[derive(Debug, ClapArgs)]
#[command(
    override_usage = "ego mcp add <NAME> --stdio [--cwd <DIR>] [--inherit-env <NAME>]... [--skills] -- <COMMAND> [ARG]...\n       ego mcp add <NAME> --http <URL> [--profile <current|legacy-sse>] [--auth <none|oauth>] [--allow-insecure-loopback] [--oauth-host <URL>]... [--skills]"
)]
pub(super) struct McpAddCommand {
    /// Name of the server to configure.
    pub(super) name: String,

    /// Configure a subprocess transport. Its command follows literal `--`.
    #[arg(long, required_unless_present = "http", conflicts_with = "http")]
    pub(super) stdio: bool,

    /// Configure a Streamable HTTP transport.
    #[arg(
        long,
        value_name = "URL",
        required_unless_present = "stdio",
        conflicts_with = "stdio"
    )]
    pub(super) http: Option<String>,

    /// Working directory for the stdio child.
    #[arg(long, value_name = "DIR", requires = "stdio", conflicts_with = "http")]
    pub(super) cwd: Option<PathBuf>,

    /// Environment variable inherited by the stdio child. Repeatable.
    #[arg(
        long,
        value_name = "NAME",
        action = ArgAction::Append,
        requires = "stdio",
        conflicts_with = "http"
    )]
    pub(super) inherit_env: Vec<String>,

    /// Explicit HTTP wire profile; never selected by fallback.
    #[arg(long, value_parser = ["current", "legacy-sse"], requires = "http", conflicts_with = "stdio")]
    pub(super) profile: Option<String>,

    /// HTTP authentication mode.
    #[arg(
        long,
        value_parser = ["none", "oauth"],
        requires = "http",
        conflicts_with = "stdio"
    )]
    pub(super) auth: Option<String>,

    /// Consent to plaintext HTTP for this server on loopback or the owner network.
    #[arg(long, requires = "http", conflicts_with = "stdio")]
    pub(super) allow_insecure_loopback: bool,

    /// Extra OAuth origin that may host this server's authorization, token or
    /// registration endpoint when it differs from the issuer's. Repeatable.
    #[arg(
        long,
        value_name = "URL",
        action = ArgAction::Append,
        requires = "http",
        conflicts_with = "stdio"
    )]
    pub(super) oauth_host: Vec<String>,

    /// Discover and offer this server's remote skills (SEP-2640). Loading one
    /// still asks for consent bound to its exact version.
    #[arg(long)]
    pub(super) skills: bool,
}

/// The three flags every subcommand takes, declared once.
///
/// `ls` starts no turn, so it shares almost nothing with `run` — but these
/// three it does share, and they are the three where a divergence would be
/// invisible: a `--session-dir` that `run` honoured and `ls` did not would
/// list the wrong store, and a `-C` that only one of them applied would list
/// the wrong workspace. Declaring them once is what makes "the same flag"
/// true by construction rather than by two authors agreeing.
#[derive(Debug, ClapArgs)]
pub(super) struct Common {
    #[command(flatten)]
    pub(super) places: Places,

    /// text|json|jsonl
    #[arg(long, value_enum)]
    pub(super) output: Option<Output>,
}

/// Which store and which workspace — the two `acp` shares with the rest.
///
/// Split out of [`Common`] rather than flattened wholesale, because `--output`
/// is the one flag `ego acp` must not have: its stdout *is* the JSON-RPC
/// stream, and a second writer on that descriptor does not produce a run with
/// noisy output, it produces a protocol the host cannot parse. A flag that
/// would corrupt the transport is not a flag with a bad default — it is one
/// the command does not take.
#[derive(Debug, ClapArgs)]
pub(super) struct Places {
    /// Override the store location.
    #[arg(long)]
    pub(super) session_dir: Option<PathBuf>,

    /// Run as if started in DIR.
    #[arg(short = 'C', value_name = "DIR")]
    pub(super) directory: Option<PathBuf>,
}

#[derive(Debug, ClapArgs)]
pub(super) struct Flags {
    /// Read UTF-8 JSON lines {"prompt":"..."} from stdin; run each turn in the same headless session.
    #[arg(long, value_parser = ["jsonl"], conflicts_with_all = ["prompt", "file"])]
    pub(super) input_format: Option<String>,

    /// Create a retained managed worktree on this explicitly approved new branch.
    #[arg(long, value_name = "BRANCH", conflicts_with_all = ["session", "session_id"])]
    pub(super) worktree: Option<String>,
    /// Read the instruction and its invocation configuration from an agent file.
    #[arg(
        short = 'f',
        long = "file",
        value_name = "FILE",
        conflicts_with = "prompt"
    )]
    pub(super) file: Option<PathBuf>,

    /// Supply one declared agent-file template variable. Requires --file.
    #[arg(long = "var", value_name = "KEY=VALUE", action = ArgAction::Append, requires = "file", conflicts_with = "prompt")]
    pub(super) vars: Vec<String>,

    /// Add exact image bytes as ordered context before the prompt text.
    #[arg(
        long = "attach",
        value_name = "IMAGE_PATH|HTTPS_IMAGE_URL",
        action = ArgAction::Append
    )]
    pub(super) attach: Vec<String>,

    /// provider/model slug, e.g. ollama/qwen3
    #[arg(short = 'm', long)]
    pub(super) model: Option<String>,

    /// Internal identity override.
    #[arg(long, hide = true, conflicts_with = "account")]
    pub(super) connection: Option<String>,
    /// Select an account by its stable number within the provider.
    #[arg(long, value_name = "N")]
    pub(super) account: Option<std::num::NonZeroU32>,

    /// No non-loopback egress from ego's own HTTP transport.
    #[arg(long)]
    pub(super) offline: bool,

    /// Explicit HTTP CONNECT proxy for provider HTTPS (no ambient proxy discovery).
    #[arg(long, value_name = "http://HOST[:PORT]")]
    pub(super) proxy: Option<String>,

    /// Additional PEM trust anchor for provider HTTPS through --proxy only.
    #[arg(long, value_name = "FILE", requires = "proxy")]
    pub(super) proxy_ca: Option<PathBuf>,

    /// Filesystem confinement: ro|workspace|adaptive|off; off = no confinement, credentials included.
    #[arg(long)]
    pub(super) sandbox: Option<Confinement>,

    /// off|minimal|low|medium|high|xhigh|max
    #[arg(long, value_parser = parse_thinking)]
    pub(super) thinking: Option<ThinkingLevel>,

    #[command(flatten)]
    pub(super) shape: Shape,

    /// Trust this launch's workspace without asking; remember the answer.
    #[arg(long, conflicts_with = "bare")]
    pub(super) trust_workspace: bool,

    /// Trust this workspace and future edits to its current named programs; remember the grant.
    #[arg(long, conflicts_with_all = ["bare", "trust_workspace"])]
    pub(super) trust_development_programs: bool,

    /// Named session: created or attached.
    #[arg(long, group = "session-choice")]
    pub(super) session: Option<String>,

    /// A session id supplied by the caller.
    #[arg(long, group = "session-choice")]
    pub(super) session_id: Option<String>,

    /// Refused: every run uses a durable session.
    #[arg(long, group = "session-choice", hide = true)]
    pub(super) ephemeral: bool,

    #[command(flatten)]
    pub(super) common: Common,

    /// Override the sanitized run-artifact root for profile `ci`.
    #[arg(long)]
    pub(super) artifact_dir: Option<PathBuf>,

    /// JSON Schema the final answer must validate against; `@file` or inline.
    #[arg(long)]
    pub(super) schema: Option<String>,

    /// How many times to re-prompt on a schema mismatch.
    #[arg(long, default_value_t = 2)]
    pub(super) schema_retries: u32,

    /// Additional delivery-safe attempts for each candidate.
    #[arg(long)]
    pub(super) retry: Option<u32>,

    /// Ordered provider/model candidate used after a delivery-safe failure.
    #[arg(
        long = "fallback",
        value_name = "P/M",
        action = ArgAction::Append,
        value_parser = parse_model_ref
    )]
    pub(super) fallbacks: Vec<ModelRef>,

    /// Hard cap: '2.5$' or '400k' tokens.
    #[arg(long)]
    pub(super) budget: Option<String>,

    /// Maximum generated tokens per request.
    #[arg(long)]
    pub(super) max_output_tokens: Option<std::num::NonZeroU64>,
    /// Set a checked session objective.
    #[arg(long)]
    pub(super) goal: Option<String>,

    /// Disable model-requested context transitions.
    #[arg(long)]
    pub(super) no_context_tool: bool,

    /// Permit the model to discard conversation history using clear.
    #[arg(long)]
    pub(super) context_clear: bool,

    /// Minimum completed turns between model-requested transitions.
    #[arg(long, default_value = "10", value_parser = clap::value_parser!(u32).range(1..))]
    pub(super) context_interval: u32,

    /// Optional maximum automatic goal continuation turns.
    #[arg(long)]
    pub(super) goal_turns: Option<u32>,

    /// Cap the turns this run may take.
    #[arg(long)]
    pub(super) max_turns: Option<u32>,

    /// Wall clock, e.g. '90s' or '10m'.
    #[arg(long)]
    pub(super) timeout: Option<String>,

    /// Select an effective server by name, even one marked enabled = false, or attach a strict invocation-scoped JSON MCP server.
    #[arg(
        long,
        value_name = "NAME|@FILE",
        action = ArgAction::Append,
        value_parser = parse_mcp_selector
    )]
    pub(super) mcp: Vec<McpSelector>,

    /// Attach only the servers that --mcp selects; enabled configured servers stay detached.
    #[arg(long)]
    pub(super) mcp_only: bool,

    /// Allow this run to reach one existing canonical absolute directory, read-only unless `:rw`. Not stored; `ego roots add` stores a root.
    #[arg(
        long,
        value_name = "PATH[:ro|rw]",
        action = ArgAction::Append,
        value_parser = parse_allow_dir
    )]
    pub(super) allow_dir: Vec<AllowDir>,

    /// Permission mode: plan|default|auto|accept-edits|yolo (alias: edits).
    #[arg(long, value_parser = parse_mode, group = "mode-choice")]
    pub(super) mode: Option<Mode>,

    /// Shorthand for --mode plan.
    #[arg(long, group = "mode-choice")]
    pub(super) plan: bool,

    /// Shorthand for --mode yolo.
    #[arg(long, group = "mode-choice")]
    pub(super) yolo: bool,

    /// Dotted-path config override, value parsed as TOML.
    #[arg(short = 'c', long = "set", value_name = "K=V", action = ArgAction::Append)]
    pub(super) set: Vec<String>,

    /// Suppress progress and diagnostics on stderr; stdout is unaffected.
    #[arg(short = 'q', long)]
    pub(super) quiet: bool,

    /// Never emit ANSI colour, whatever the terminal claims to support.
    #[arg(long)]
    pub(super) no_color: bool,

    /// Append plain output without terminal styling or live retry updates.
    #[arg(long)]
    pub(super) plain: bool,

    /// Use Vim normal/insert editing in the interactive composer.
    #[arg(long)]
    pub(super) vim: bool,

    /// Keep a memory file for this workspace that the model can add to.
    #[arg(long)]
    pub(super) memory: bool,

    /// Do not compress old sessions in the background during this run.
    #[arg(long)]
    pub(super) no_session_compression: bool,

    /// Do not save file checkpoints before writes during this run.
    #[arg(long)]
    pub(super) no_checkpoints: bool,
}

#[derive(Debug, Parser)]
pub(super) struct RootsCommand {
    #[command(subcommand)]
    pub(super) action: RootsSubcommand,
}

#[derive(Debug, Subcommand)]
pub(super) enum RootsSubcommand {
    /// Add or update one user perimeter root.
    Add {
        /// Select the named user profile.
        #[arg(long)]
        profile: Option<String>,
        /// Access granted to this root.
        #[arg(long, default_value = "read", value_enum)]
        access: RootAccessValue,
        /// Path of the perimeter root.
        path: PathBuf,
    },
    /// Remove a root by its stored spelling.
    Rm {
        /// Select the named user profile.
        #[arg(long)]
        profile: Option<String>,
        /// Path of the perimeter root.
        path: PathBuf,
    },
    /// List roots stored in the selected user target.
    Ls {
        /// Select the named user profile.
        #[arg(long)]
        profile: Option<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
    },
}

/// Clap adapter keeps the domain type independent of the CLI framework.
#[derive(Debug, Clone, Copy)]
pub(super) struct RootAccessValue(pub(super) ego_core::permit::RootAccess);

impl clap::ValueEnum for RootAccessValue {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            Self(ego_core::permit::RootAccess::Read),
            Self(ego_core::permit::RootAccess::ReadWrite),
        ]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "ego setup",
    about = "Review provider readiness and configure saved user settings in an interactive terminal.",
    disable_help_subcommand = true
)]
pub struct SetupArgs {
    /// Edit one user profile rather than the base user settings.
    #[arg(long)]
    pub profile: Option<String>,
    /// Resolve effective settings for this workspace.
    #[arg(short = 'C', long)]
    pub directory: Option<PathBuf>,
}

/// Delete one stored session without taking a model turn.
#[derive(Debug, Parser)]
#[command(
    name = "ego rm",
    about = "Delete a stored session (history is retained for descendants).",
    disable_help_subcommand = true
)]
pub(super) struct RmCommand {
    /// Stored session ID to delete; history needed by descendants is retained.
    #[arg(
        required_unless_present_any = ["incompatible", "expired"],
        conflicts_with_all = ["incompatible", "expired"]
    )]
    pub(super) source: Option<String>,
    /// Permanently remove sessions with an unsupported stored format. Requires --yes.
    #[arg(long, requires = "yes", conflicts_with_all = ["force", "expired"])]
    pub(super) incompatible: bool,
    /// Permanently remove sessions not opened within `sessions.retention_days`
    /// (30 by default). Open and held sessions stay. Requires --yes.
    #[arg(long, requires = "yes", conflicts_with = "force")]
    pub(super) expired: bool,
    /// Supply deletion confirmation without prompting; required without terminal stdin.
    #[arg(long)]
    pub(super) yes: bool,
    /// Acknowledge an uncertain prior run; does not replace deletion confirmation
    /// and is not a general override.
    #[arg(long)]
    pub(super) force: bool,
    #[command(flatten)]
    pub(super) places: Places,
}

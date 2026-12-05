//! The single source of truth for interactive actions.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ego_core::skill::AdmittedSkillOperation;

use crate::cli::{GoalOperation, NameOperation, SessionMetadataOperation};
use crate::skill::{SkillCatalogueCapture, SkillCatalogueView};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionId {
    Help,
    Context,
    Model,
    Thinking,
    Mode,
    Plan,
    Yolo,
    Permissions,
    Mcp,
    Login,
    Logout,
    Sessions,
    Fork,
    Compact,
    Pin,
    Unpin,
    Refresh,
    Clear,
    Usage,
    Statusline,
    Export,
    Doctor,
    Setup,
    Config,
    Quit,
    Sleep,
    New,
    Name,
    Goal,
    Tasks,
    Side,
    Tools,
    Expand,
    Skills,
    Hooks,
    Init,
    Retry,
    Version,
}

pub(crate) const NAME_GRAMMAR: &str = "usage: /name [show|set TEXT|clear]";
pub(crate) const GOAL_GRAMMAR: &str =
    "usage: /goal [TEXT|show|stop|set TEXT|achieve|resume|block REASON]";
pub(crate) const SIDE_GRAMMAR: &str =
    "usage: /side QUESTION (answers from the running turn's context, with no tools)";
pub(crate) const MCP_GRAMMAR: &str = "usage: /mcp [login NAME | toggle NAME | add NAME --http URL | add NAME --stdio -- COMMAND ...]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Local,
    PromptProducing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Enabled,
    Busy,
    BusyWithReason { reason: &'static str },
    Disabled { owner: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOrigin {
    Typed,
    BracketedPaste,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    text: String,
    origin: InputOrigin,
}

impl Submission {
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn origin(&self) -> InputOrigin {
        self.origin
    }
}

/// The immutable authority selected by a typed user context command.
#[derive(Clone)]
pub struct McpContextCommand {
    pub catalogue: ego_core::turn::CapturedToolCatalogue,
    pub name: String,
    pub parameters: serde_json::Value,
}
impl std::fmt::Debug for McpContextCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpContextCommand")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}
impl PartialEq for McpContextCommand {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.parameters == other.parameters
            && self.catalogue.generation() == other.catalogue.generation()
    }
}
impl Eq for McpContextCommand {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    Action(ActionId),
    Details(ActionId),
    History(String),
    Resume(Option<String>),
    SessionMetadata(SessionMetadataOperation),
    Skill(AdmittedSkillOperation),
    Skills(SkillSurfaceAction),
    Export(ExportSelection),
    Fork(ego_core::event::id::ItemId),
    Hooks,
    Init(String),
    Config(String),
    Mode(ego_core::config::Mode),
    ModelQuery(String),
    Setup(String),
    Tasks(String),
    Sleep(std::time::Duration),
    Side(String),
    Pins(ego_core::compact::PinCommand),
    Mcp(String),
    Login(Option<String>),
    /// Raw `/logout` arguments: empty, `PROVIDER` or `PROVIDER N`.
    Logout(String),
    McpContext(McpContextCommand),
    Prompt,
    Immediate,
    InteractiveIngress,
    Refused {
        reason: &'static str,
    },
    UnknownSlash(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSurfaceAction {
    List,
    Details,
    Diagnose,
    Rescan,
}

/// What `/export` was asked for, in the exporter's own terms.
///
/// The fields are exactly two of [`crate::cli::ExportArgs`]'s, and they are
/// carried rather than re-derived so the interactive surface cannot drift into
/// meaning something different by `json` than `ego export --format json` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportSelection {
    pub sanitize: bool,
    pub format: crate::cli::ExportFormat,
}

impl Default for ExportSelection {
    /// Sanitized markdown: see [`parse_export_action`] for why this is not the
    /// flag's default. This is also what the keyboard shortcut and the action
    /// menu select, since neither can carry a word.
    fn default() -> Self {
        Self {
            sanitize: true,
            format: crate::cli::ExportFormat::Md,
        }
    }
}

/// The action selected from one displayed registry snapshot.
///
/// Keeping the displayed availability with the identity prevents a menu that
/// has gone stale from silently authorising a different current action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionSelection {
    id: ActionId,
    displayed: Availability,
}

impl ActionSelection {
    pub fn id(&self) -> ActionId {
        self.id
    }
    pub fn displayed_availability(&self) -> Availability {
        self.displayed
    }
}

/// Everything a local handler needs from the routing layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalAction {
    pub id: ActionId,
    pub busy: bool,
}

/// A local action is single-flight: a second request observes the first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalActionOutcome {
    Completed,
    InFlight,
    Refused { reason: &'static str },
}

/// The only callable boundary owned by the registry.
pub trait ActionSink {
    fn invoke(&mut self, action: LocalAction) -> LocalActionOutcome;
}

/// An adapter that lets a controller retain its identity while the composite
/// owns the callable action port.
pub struct SharedActionSink<T> {
    inner: Arc<Mutex<T>>,
}

impl<T> SharedActionSink<T> {
    pub fn new(inner: Arc<Mutex<T>>) -> Self {
        Self { inner }
    }

    pub fn inner(&self) -> Arc<Mutex<T>> {
        Arc::clone(&self.inner)
    }
}

impl<T: ActionSink> ActionSink for SharedActionSink<T> {
    fn invoke(&mut self, action: LocalAction) -> LocalActionOutcome {
        self.inner
            .lock()
            .expect("shared action sink lock")
            .invoke(action)
    }
}

/// The one process-local dispatcher for independently owned local actions.
///
/// Each stable action ID has at most one handler. Missing routes refuse by
/// name instead of silently treating an enabled registration as completed.
pub struct CompositeActionSink {
    routes: HashMap<ActionId, Box<dyn ActionSink + Send>>,
}

impl CompositeActionSink {
    pub fn new() -> Self {
        Self {
            routes: HashMap::new(),
        }
    }

    pub fn register(
        &mut self,
        id: ActionId,
        sink: Box<dyn ActionSink + Send>,
    ) -> Result<(), CompositeActionSinkError> {
        if self.routes.contains_key(&id) {
            return Err(CompositeActionSinkError::Duplicate(id));
        }
        self.routes.insert(id, sink);
        Ok(())
    }

    pub fn handles(&self, id: ActionId) -> bool {
        self.routes.contains_key(&id)
    }

    pub fn validate_for(&self, registry: &ActionRegistry) -> Result<(), CompositeActionSinkError> {
        for registration in registry.iter() {
            if registry.availability(registration.id()) == Availability::Enabled
                && registry.kind(registration.id()) == ActionKind::Local
                && !self.handles(registration.id())
            {
                return Err(CompositeActionSinkError::Missing(registration.id()));
            }
        }
        Ok(())
    }
}

impl Default for CompositeActionSink {
    fn default() -> Self {
        Self::new()
    }
}

impl ActionSink for CompositeActionSink {
    fn invoke(&mut self, action: LocalAction) -> LocalActionOutcome {
        match self.routes.get_mut(&action.id) {
            Some(sink) => sink.invoke(action),
            None => LocalActionOutcome::Refused {
                reason: "the local action handler is not installed",
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositeActionSinkError {
    Duplicate(ActionId),
    Missing(ActionId),
}

impl std::fmt::Display for CompositeActionSinkError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Duplicate(id) => write!(formatter, "action handler for {id:?} is duplicated"),
            Self::Missing(id) => write!(formatter, "action handler for {id:?} is missing"),
        }
    }
}

impl std::error::Error for CompositeActionSinkError {}

/// A prompt-producing action is data for the existing interactive ingress.
/// It is deliberately not a queue and cannot acknowledge durability itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptPayload {
    pub id: ActionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionDispatch {
    Local(LocalActionOutcome),
    Prompt(PromptPayload),
    Refused { reason: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRegistration {
    id: ActionId,
    name: &'static str,
    description: &'static str,
    aliases: Vec<&'static str>,
    shortcuts: Vec<char>,
    /// The word the banner puts after this action's shortcut; empty keeps the
    /// shortcut out of the banner and in the help.
    shortcut_hint: &'static str,
    kind: ActionKind,
    availability: Availability,
}

/// A key that is not a letter shortcut of an action: the editor and the run
/// loop handle it, and the registry is what says so to a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyBinding {
    label: &'static str,
    hint: &'static str,
    description: &'static str,
}

impl KeyBinding {
    /// `hint` is the banner word after `label`; empty keeps it out of the banner.
    pub fn new(label: &'static str, hint: &'static str, description: &'static str) -> Self {
        Self {
            label,
            hint,
            description,
        }
    }
}

/// One key as shown to a person, whether it came from a chord binding or from
/// an action's shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEntry {
    pub label: String,
    /// The banner phrase after the label; empty when the banner omits the key.
    pub hint: &'static str,
    pub description: &'static str,
}

impl ActionRegistration {
    pub fn new(id: ActionId, name: &'static str, kind: ActionKind) -> Self {
        Self {
            id,
            name,
            description: "",
            aliases: Vec::new(),
            shortcuts: Vec::new(),
            shortcut_hint: "",
            kind,
            availability: Availability::Enabled,
        }
    }
    pub fn alias(mut self, alias: &'static str) -> Self {
        self.aliases.push(alias);
        self
    }
    pub fn shortcut(mut self, shortcut: char) -> Self {
        self.shortcuts.push(shortcut);
        self
    }
    pub fn shortcut_hint(mut self, hint: &'static str) -> Self {
        self.shortcut_hint = hint;
        self
    }
    pub fn description(mut self, description: &'static str) -> Self {
        self.description = description;
        self
    }
    pub fn unavailable(mut self, owner: &'static str) -> Self {
        self.availability = Availability::Disabled { owner };
        self
    }
    pub fn id(&self) -> ActionId {
        self.id
    }
    pub fn name(&self) -> &str {
        self.name
    }
    pub fn description_text(&self) -> &str {
        self.description
    }
    pub fn aliases(&self) -> &[&'static str] {
        &self.aliases
    }
    pub fn shortcuts(&self) -> &[char] {
        &self.shortcuts
    }
    pub fn disabled_reason(&self) -> Option<&'static str> {
        match self.availability {
            Availability::Disabled { owner } => Some(owner),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceSnapshot {
    availability: HashMap<ActionId, Availability>,
    skill_catalogue_digest: Option<String>,
}

impl SurfaceSnapshot {
    pub fn skill_catalogue_digest(&self) -> Option<&str> {
        self.skill_catalogue_digest.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryError(&'static str);

/// The inner sentence, and not `RegistryError("…")` around it.
///
/// The one thing this type holds is already a sentence written for a person,
/// so the only way to get it wrong was to print the wrapper too — which
/// `run.rs` did, with `{error:?}`, in a message an operator reads when their
/// slash commands failed to install.
impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for RegistryError {}

#[derive(Clone, Default)]
struct McpCommandView(Option<Arc<dyn ego_core::mcp::McpRuntimeBinding>>);
impl std::fmt::Debug for McpCommandView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpCommandView")
    }
}

#[derive(Debug, Clone)]
pub struct ActionRegistry {
    registrations: Vec<ActionRegistration>,
    bindings: Vec<KeyBinding>,
    custom_shortcuts: HashMap<ActionId, Vec<super::keyboard::Shortcut>>,
    live_availability: Arc<Mutex<HashMap<ActionId, Availability>>>,
    skill_view: Arc<Mutex<Option<SkillCatalogueView>>>,
    mcp_view: Arc<Mutex<McpCommandView>>,
}

impl<const N: usize> TryFrom<[ActionRegistration; N]> for ActionRegistry {
    type Error = RegistryError;
    fn try_from(value: [ActionRegistration; N]) -> Result<Self, Self::Error> {
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        let mut aliases = HashSet::new();
        let mut shortcuts = HashSet::new();
        for action in &value {
            if !ids.insert(action.id) {
                return Err(RegistryError("duplicate action id"));
            }
            if !names.insert(action.name) {
                return Err(RegistryError("duplicate action name"));
            }
            for alias in &action.aliases {
                if !aliases.insert(*alias) || names.contains(alias) {
                    return Err(RegistryError("duplicate action alias"));
                }
            }
            for shortcut in &action.shortcuts {
                if !shortcuts.insert(*shortcut) {
                    return Err(RegistryError("duplicate action shortcut"));
                }
            }
        }
        // Also reject a canonical name which appeared earlier as an alias.
        if value.iter().any(|action| aliases.contains(action.name)) {
            return Err(RegistryError("name conflicts with action alias"));
        }
        Ok(Self {
            registrations: value.into(),
            bindings: Vec::new(),
            custom_shortcuts: HashMap::new(),
            live_availability: Arc::new(Mutex::new(HashMap::new())),
            skill_view: Arc::new(Mutex::new(None)),
            mcp_view: Arc::new(Mutex::new(McpCommandView::default())),
        })
    }
}

impl ActionRegistry {
    pub fn final_surface() -> Self {
        use ActionId::*;
        use ActionKind::Local;
        let enabled = |id, name, description| {
            ActionRegistration::new(id, name, Local).description(description)
        };
        Self::try_from([
            enabled(Help, "help", "Show interactive actions and shortcuts"),
            enabled(Model, "model", "Choose the current model")
                .shortcut('p')
                .shortcut_hint("models"),
            enabled(Thinking, "thinking", "Choose reasoning effort"),
            enabled(Mode, "mode", "Inspect or change execution mode")
                .unavailable("the interactive mode controller"),
            enabled(Plan, "plan", "Enter plan mode").unavailable("the interactive mode controller"),
            enabled(Yolo, "yolo", "Confirm relaxed execution policy")
                .unavailable("the interactive permission controller"),
            enabled(
                Permissions,
                "permissions",
                "Inspect effective permission rules",
            )
            .unavailable("the interactive permission controller"),
            enabled(Mcp, "mcp", MCP_GRAMMAR),
            enabled(Login, "login", "Authorize a built-in OAuth provider: /login [PROVIDER]"),
            enabled(
                Logout,
                "logout",
                "Remove a saved provider credential: /logout [PROVIDER [N]]",
            ),
            enabled(Sessions, "sessions", "Browse saved sessions")
                .alias("history")
                .alias("resume")
                .alias("continue"),
            enabled(Fork, "fork", "Create a copy of this session"),
            enabled(Compact, "compact", "Compact the active context")
                .unavailable("the compaction service"),
            enabled(Pin, "pin", "List or add standing user constraints — /pin [TEXT]"),
            enabled(Unpin, "unpin", "Remove a standing user constraint — /unpin NUMBER"),
            enabled(Clear, "clear", "Start a fresh conversation and clear the composer"),
            enabled(Usage, "usage", "Show usage, context, cost and budget"),
            enabled(
                Context,
                "context",
                "Show the instruction files and workspace memory in the system prompt",
            ),
            enabled(Statusline, "statusline", "Configure the native status line"),
            enabled(
                Export,
                "export",
                "Export this session — /export [local|sanitized] [md|json|jsonl]",
            ),
            enabled(
                Config,
                "config",
                "Inspect configuration — /config [details | perimeter | roots | set KEY VALUE | roots revoke EXACT_PATH]",
            ),
            enabled(Setup, "setup", "Inspect expected work without effects"),
            enabled(Doctor, "doctor", "Show health — /doctor [details]"),
            enabled(Quit, "quit", "Exit the interactive session"),
            enabled(Sleep, "sleep", "Hold submissions — /sleep MINUTES"),
            enabled(
                Refresh,
                "refresh",
                "Apply current instructions in a new prompt epoch",
            ),
            enabled(New, "new", "Start a new saved session"),
            enabled(Name, "name", NAME_GRAMMAR),
            enabled(Goal, "goal", GOAL_GRAMMAR),
            enabled(
                Tasks,
                "tasks",
                "List tasks, attach or cancel — /tasks [tN | ID | cancel tN]; /detach returns",
            ).alias("detach"),
            enabled(
                Side,
                "side",
                "Ask a side question during a turn — /side QUESTION",
            ),
            enabled(Tools, "tools", "Show tools — /tools [details]"),
            enabled(
                Expand,
                "expand",
                "Show the full output of the last tool call",
            )
            .shortcut('o'),
            enabled(
                Skills,
                "skills",
                "Show skills — /skills [details|diagnose|rescan|invoke NAME]",
            )
            .unavailable("the skill catalogue"),
            enabled(Hooks, "hooks", "Inspect admitted hooks — /hooks [details]"),
            enabled(Init, "init", "Review project instruction initialization"),
            enabled(Retry, "retry", "Retry a waiting provider now").shortcut('r'),
            enabled(Version, "version", "Show packaged version information"),
        ])
        .expect("the final action surface is statically unique")
        .with_binding(KeyBinding::new(
            "Ctrl+B",
            "backgrounds",
            "Send the running exec to the background",
        ))
        .with_binding(KeyBinding::new(
            "Esc",
            "interrupts",
            "Interrupt the running turn",
        ))
        .with_binding(KeyBinding::new(
            "Enter",
            "queues",
            "While a turn is running, queue the line for the next safe boundary",
        ))
        .with_binding(KeyBinding::new(
            "Up",
            "recalls",
            "On the first composer line while busy, withdraw the last queued prompt; preserve the draft",
        ))
        .with_binding(KeyBinding::new(
            "Ctrl+Enter",
            "steers",
            "While busy, steer all queued prompts in order, then the composer; interrupt and deliver now",
        ))
        .with_binding(KeyBinding::new(
            "Ctrl+S",
            "draft",
            "Save the composer draft, or restore the last saved one",
        ))
        .with_binding(KeyBinding::new(
            "Ctrl+C",
            "",
            "Cancel a running turn; idle, abandon the line; twice in a row, exit",
        ))
    }

    /// Add a key the registry names but does not dispatch.
    pub fn with_binding(mut self, binding: KeyBinding) -> Self {
        self.bindings.push(binding);
        self
    }

    /// Every key, chords first and then the action shortcuts, in the one order
    /// the banner and the help both print.
    pub fn keys(&self) -> Vec<KeyEntry> {
        let chords = self.bindings.iter().map(|binding| KeyEntry {
            label: binding.label.to_owned(),
            hint: binding.hint,
            description: binding.description,
        });
        let shortcuts = self.iter().flat_map(|action| {
            self.action_shortcuts(action)
                .into_iter()
                .map(|shortcut| KeyEntry {
                    label: shortcut.label,
                    hint: action.shortcut_hint,
                    description: action.description,
                })
        });
        chords.chain(shortcuts).collect()
    }

    pub fn len(&self) -> usize {
        self.registrations.len()
    }
    pub fn is_empty(&self) -> bool {
        self.registrations.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &ActionRegistration> {
        self.registrations.iter()
    }
    pub fn names(&self) -> Vec<&str> {
        self.iter().map(ActionRegistration::name).collect()
    }
    pub fn aliases(&self) -> Vec<&str> {
        self.iter()
            .flat_map(|registration| registration.aliases.iter().copied())
            .collect()
    }
    pub fn id(&self, name: &str) -> Option<ActionId> {
        self.resolve_slash(name)
    }
    pub fn resolve_slash(&self, name: &str) -> Option<ActionId> {
        let name = name.strip_prefix('/').unwrap_or(name);
        self.iter().find(|a| a.name == name).map(|a| a.id)
    }
    pub fn resolve_alias(&self, alias: &str) -> Option<ActionId> {
        self.iter()
            .find(|a| a.aliases.contains(&alias))
            .map(|a| a.id)
    }
    pub fn resolve_shortcut(&self, shortcut: char) -> Option<ActionId> {
        self.resolve_key(KeyEvent::new(KeyCode::Char(shortcut), KeyModifiers::ALT))
    }

    pub(crate) fn shortcut_labels(&self, id: ActionId) -> Vec<String> {
        self.action_shortcuts(self.registration(id))
            .into_iter()
            .map(|key| key.label)
            .collect()
    }

    /// Replace each named action's complete shortcut list. An empty list
    /// disables its default; validate the final map so atomic swaps are legal.
    pub fn with_keybindings(
        mut self,
        overrides: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<Self, String> {
        for (name, keys) in overrides {
            let action = self
                .iter()
                .find(|action| action.name == name)
                .ok_or_else(|| {
                    format!(
                        "unknown keybinding action '{name}'; choose an action listed in '/help'"
                    )
                })?;
            let id = action.id;
            let shortcuts = keys
                .iter()
                .map(|key| super::keyboard::Shortcut::parse(key))
                .collect::<Result<Vec<_>, _>>()?;
            self.custom_shortcuts.insert(id, shortcuts);
        }
        let mut occupied = HashMap::new();
        for action in self.iter() {
            for shortcut in self.action_shortcuts(action) {
                if let Some(previous) =
                    occupied.insert((shortcut.code, shortcut.modifiers), action.name)
                {
                    return Err(format!(
                        "shortcut {} conflicts between /{previous} and /{}",
                        shortcut.label, action.name
                    ));
                }
            }
        }
        Ok(self)
    }

    fn action_shortcuts(&self, action: &ActionRegistration) -> Vec<super::keyboard::Shortcut> {
        self.custom_shortcuts
            .get(&action.id)
            .cloned()
            .unwrap_or_else(|| {
                action
                    .shortcuts
                    .iter()
                    .map(|letter| super::keyboard::Shortcut {
                        code: KeyCode::Char(*letter),
                        modifiers: KeyModifiers::ALT,
                        label: format!("Option+{}", letter.to_ascii_uppercase()),
                    })
                    .collect()
            })
    }

    pub fn resolve_key(&self, mut key: KeyEvent) -> Option<ActionId> {
        // macOS terminals may send Option+P as its text equivalent.
        if key.code == KeyCode::Char('π') && key.modifiers.is_empty() {
            key.code = KeyCode::Char('p');
            key.modifiers = KeyModifiers::ALT;
        }
        self.iter()
            .find(|action| {
                self.action_shortcuts(action)
                    .iter()
                    .any(|shortcut| shortcut.matches(key))
            })
            .map(|action| action.id)
    }
    fn registration(&self, id: ActionId) -> &ActionRegistration {
        self.iter()
            .find(|a| a.id == id)
            .expect("registered action id")
    }
    pub fn help(&self, id: ActionId) -> &ActionRegistration {
        self.registration(id)
    }
    pub fn availability(&self, id: ActionId) -> Availability {
        self.live_availability
            .lock()
            .expect("action availability lock")
            .get(&id)
            .copied()
            .unwrap_or_else(|| self.registration(id).availability)
    }
    pub fn kind(&self, id: ActionId) -> ActionKind {
        self.registration(id).kind
    }
    pub fn menu(&self, filter: &str) -> Vec<&ActionRegistration> {
        self.iter().filter(|a| a.name.starts_with(filter)).collect()
    }
    pub fn snapshot(&self) -> SurfaceSnapshot {
        let skill_catalogue_digest = self
            .skill_capture()
            .ok()
            .flatten()
            .map(|capture| capture.snapshot_digest().to_owned());
        SurfaceSnapshot {
            availability: self
                .iter()
                .map(|a| (a.id, self.availability(a.id)))
                .collect(),
            skill_catalogue_digest,
        }
    }

    pub(crate) fn bind_skill_view(&self, view: SkillCatalogueView) -> Result<(), RegistryError> {
        let mut current = self.skill_view.lock().expect("skill view lock");
        if current.is_some() {
            return Err(RegistryError("the skill catalogue view is already bound"));
        }
        *current = Some(view);
        drop(current);
        self.set_availability(ActionId::Skills, Availability::Enabled);
        Ok(())
    }

    /// A completed root redirect releases the old admitted catalogue.
    pub(crate) fn release_skill_view(&self) {
        *self.skill_view.lock().expect("skill view lock") = None;
        self.set_availability(ActionId::Skills, Availability::Busy);
    }

    fn skill_capture(&self) -> Result<Option<SkillCatalogueCapture>, RegistryError> {
        let view = self.skill_view.lock().expect("skill view lock").clone();
        view.map(|view| {
            view.capture()
                .map_err(|_| RegistryError("the skill catalogue view is unavailable"))
        })
        .transpose()
    }

    pub(crate) fn bind_mcp_view(&self, runtime: Arc<dyn ego_core::mcp::McpRuntimeBinding>) {
        self.mcp_view.lock().expect("MCP command view").0 = Some(runtime);
    }

    fn mcp_capture(&self) -> Option<ego_core::turn::CapturedToolCatalogue> {
        self.mcp_view
            .lock()
            .expect("MCP command view")
            .0
            .as_ref()?
            .context_commands()
            .ok()
    }

    pub(crate) fn mcp_menu(&self, filter: &str) -> Vec<(String, String)> {
        self.mcp_capture()
            .map(|capture| {
                capture
                    .tools()
                    .iter()
                    .filter_map(|tool| {
                        let ego_core::turn::RegisteredTool::Effect(tool) = tool else {
                            return None;
                        };
                        let descriptor = tool.descriptor();
                        let schema = serde_json::to_value(&descriptor.schema).ok()?;
                        let arguments = schema["properties"]
                            .as_object()
                            .filter(|properties| !properties.is_empty())
                            .map(|properties| {
                                let keys = properties
                                    .keys()
                                    .map(|key| format!("\"{key}\":\"...\""))
                                    .collect::<Vec<_>>()
                                    .join(",");
                                format!(" — {{{keys}}}")
                            })
                            .unwrap_or_default();
                        descriptor.name.starts_with(filter).then_some((
                            descriptor.name,
                            format!("{}{arguments}", descriptor.description),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn classify_mcp_context(&self, name: &str, raw: &str) -> Dispatch {
        let refused = || Dispatch::Refused {
            reason: "MCP context command is unavailable or arguments do not match its schema; use a JSON object of string arguments",
        };
        let Some(catalogue) = self.mcp_capture() else {
            return refused();
        };
        let Some(descriptor) = catalogue.tools().iter().find_map(|tool| match tool {
            ego_core::turn::RegisteredTool::Effect(tool) if tool.descriptor().name == name => {
                Some(tool.descriptor())
            }
            _ => None,
        }) else {
            return refused();
        };
        let parameters = if raw.trim().is_empty() {
            serde_json::json!({})
        } else {
            match serde_json::from_str(raw) {
                Ok(value) => value,
                Err(_) => return refused(),
            }
        };
        let Some(object) = parameters.as_object() else {
            return refused();
        };
        let Ok(schema) = serde_json::to_value(descriptor.schema) else {
            return refused();
        };
        let properties = schema["properties"].as_object();
        if object.iter().any(|(key, value)| {
            !value.is_string() || !properties.is_some_and(|properties| properties.contains_key(key))
        }) || schema["required"].as_array().is_some_and(|required| {
            required
                .iter()
                .filter_map(|key| key.as_str())
                .any(|key| !object.contains_key(key))
        }) {
            return refused();
        }
        Dispatch::McpContext(McpContextCommand {
            catalogue,
            name: name.to_owned(),
            parameters,
        })
    }

    pub(crate) fn skill_menu(&self, filter: &str) -> Vec<(String, String)> {
        self.skill_completion_entries(filter)
            .into_iter()
            .map(|(name, description, _)| (name, description))
            .collect()
    }

    pub(crate) fn skill_completion_entries(
        &self,
        filter: &str,
    ) -> Vec<(String, String, Option<crate::skill::SkillBadge>)> {
        let Ok(Some(capture)) = self.skill_capture() else {
            return Vec::new();
        };
        capture
            .core()
            .announce_for_user()
            .into_iter()
            .filter(|descriptor| descriptor.name.starts_with(filter))
            .map(|descriptor| {
                let badge = capture
                    .descriptor(&descriptor.name)
                    .and_then(|spec| capture.badge(spec));
                (
                    descriptor.name.clone(),
                    descriptor.description.clone(),
                    badge,
                )
            })
            .collect()
    }
    pub fn select(&self, id: ActionId, displayed: &SurfaceSnapshot) -> Option<ActionSelection> {
        displayed
            .availability
            .get(&id)
            .copied()
            .map(|availability| ActionSelection {
                id,
                displayed: availability,
            })
    }
    pub fn with_availability(mut self, id: ActionId, availability: Availability) -> Self {
        let action = self
            .registrations
            .iter_mut()
            .find(|a| a.id == id)
            .expect("registered action id");
        action.availability = availability;
        self
    }
    /// Change a live action without replacing the registry shared by the
    /// editor, completer, menu and dispatcher.
    pub fn set_availability(&self, id: ActionId, availability: Availability) {
        self.live_availability
            .lock()
            .expect("action availability lock")
            .insert(id, availability);
    }
    pub fn dispatch(&self, id: ActionId, displayed: &SurfaceSnapshot) -> Dispatch {
        let current = self.availability(id);
        if displayed.availability.get(&id) != Some(&current) {
            return Dispatch::Refused {
                reason: "action is no longer available",
            };
        }
        match current {
            Availability::Busy => Dispatch::Refused {
                reason: "ego is busy; wait for the current work to finish",
            },
            Availability::BusyWithReason { reason } => Dispatch::Refused { reason },
            Availability::Disabled { .. } => Dispatch::Refused {
                reason: "action is no longer available",
            },
            Availability::Enabled => self.route(id, false),
        }
    }
    pub fn route(&self, id: ActionId, _busy: bool) -> Dispatch {
        match self.kind(id) {
            ActionKind::Local => Dispatch::Immediate,
            ActionKind::PromptProducing => Dispatch::InteractiveIngress,
        }
    }
    pub fn dispatch_to(
        &self,
        selection: ActionSelection,
        current: &SurfaceSnapshot,
        busy: bool,
        sink: &mut dyn ActionSink,
    ) -> ActionDispatch {
        let Some(current_availability) = current.availability.get(&selection.id).copied() else {
            return ActionDispatch::Refused {
                reason: "action is no longer available",
            };
        };
        let registration = self.registration(selection.id);
        if selection.displayed != current_availability
            || current_availability != self.availability(selection.id)
        {
            return ActionDispatch::Refused {
                reason: "action is no longer available",
            };
        }
        match current_availability {
            Availability::Disabled { owner } => {
                return ActionDispatch::Refused { reason: owner };
            }
            Availability::Busy => {
                return ActionDispatch::Refused {
                    reason: "ego is busy; wait for the current work to finish",
                };
            }
            Availability::BusyWithReason { reason } => {
                return ActionDispatch::Refused { reason };
            }
            Availability::Enabled => {}
        }
        match registration.kind {
            ActionKind::Local => ActionDispatch::Local(sink.invoke(LocalAction {
                id: selection.id,
                busy,
            })),
            ActionKind::PromptProducing => {
                ActionDispatch::Prompt(PromptPayload { id: selection.id })
            }
        }
    }
    pub fn submit(&self, text: impl Into<String>, origin: InputOrigin) -> Submission {
        Submission {
            text: text.into(),
            origin,
        }
    }
    fn classify_skills(&self, raw_arguments: &str) -> Dispatch {
        if self.resolve_slash("skills") != Some(ActionId::Skills)
            || self.availability(ActionId::Skills) != Availability::Enabled
        {
            return Dispatch::Refused {
                reason: "the skill list is unavailable",
            };
        }
        let capture = match self.skill_capture() {
            Ok(Some(capture)) => capture,
            Ok(None) | Err(_) => {
                return Dispatch::Refused {
                    reason: "the skill list is unavailable",
                };
            }
        };
        match raw_arguments {
            "" | "list" => Dispatch::Skills(SkillSurfaceAction::List),
            "details" => Dispatch::Skills(SkillSurfaceAction::Details),
            "diagnose" => Dispatch::Skills(SkillSurfaceAction::Diagnose),
            "rescan" => Dispatch::Skills(SkillSurfaceAction::Rescan),
            arguments => match parse_skill_invoke(arguments) {
                Some((skill_name, raw_arguments)) => {
                    match admitted_skill_operation(&capture, skill_name, raw_arguments) {
                        Some(operation) => Dispatch::Skill(operation),
                        None => Dispatch::Refused {
                            reason: "the requested skill is not admitted for direct invocation",
                        },
                    }
                }
                None => Dispatch::Refused {
                    reason: "usage: /skills [list|details|diagnose|rescan|invoke <name> [arguments]]",
                },
            },
        }
    }

    fn classify_resume(&self, raw_arguments: &str) -> Dispatch {
        if self.availability(ActionId::Sessions) != Availability::Enabled {
            return Dispatch::Refused {
                reason: "resume is unavailable while a turn is running",
            };
        }
        let argument = raw_arguments.trim();
        if argument.split_whitespace().count() > 1 {
            return Dispatch::Refused {
                reason: "usage: /resume [SESSION_ID] or /continue",
            };
        }
        Dispatch::Resume((!argument.is_empty()).then(|| argument.to_owned()))
    }

    fn classify_history(&self, raw_arguments: &str) -> Dispatch {
        if self.availability(ActionId::Sessions) != Availability::Enabled {
            return Dispatch::Refused {
                reason: "history is unavailable while a turn is running",
            };
        }
        if raw_arguments.trim().is_empty() {
            Dispatch::Refused {
                reason: "usage: /history QUERY",
            }
        } else {
            Dispatch::History(raw_arguments.trim().to_owned())
        }
    }

    fn classify_config(&self, raw_arguments: &str) -> Dispatch {
        if self.availability(ActionId::Config) != Availability::Enabled {
            return Dispatch::Refused {
                reason: "config is unavailable",
            };
        }
        let arguments = raw_arguments.trim();
        if arguments.is_empty() {
            Dispatch::Action(ActionId::Config)
        } else if arguments == "details"
            || arguments == "perimeter"
            || arguments == "roots"
            || arguments.starts_with("set ")
            || arguments.starts_with("roots revoke ")
        {
            Dispatch::Config(arguments.to_owned())
        } else {
            Dispatch::Refused {
                reason: "usage: /config [details | perimeter | roots | set KEY TOML_VALUE | roots revoke EXACT_PATH]",
            }
        }
    }

    fn classify_registered(
        &self,
        name: &str,
        raw_arguments: &str,
        no_arguments: bool,
    ) -> Option<Dispatch> {
        let id = self
            .resolve_slash(name)
            .or_else(|| self.resolve_alias(name))?;
        if id == ActionId::Sleep {
            return Some(match raw_arguments.trim().parse::<u32>() {
                Ok(minutes @ 1..=1440) => {
                    Dispatch::Sleep(std::time::Duration::from_secs(u64::from(minutes) * 60))
                }
                _ => Dispatch::Refused {
                    reason: "usage: /sleep MINUTES (1–1440)",
                },
            });
        }
        if id == ActionId::Login {
            let arguments = raw_arguments.split_whitespace().collect::<Vec<_>>();
            return Some(match arguments.as_slice() {
                [] => Dispatch::Login(None),
                [provider] => Dispatch::Login(Some((*provider).to_owned())),
                _ => Dispatch::Refused {
                    reason: "usage: /login [PROVIDER]",
                },
            });
        }
        if id == ActionId::Logout {
            let arguments = raw_arguments.split_whitespace().collect::<Vec<_>>();
            return Some(match arguments.as_slice() {
                [] | [_] => Dispatch::Logout(arguments.join(" ")),
                [_, number] if number.parse::<u32>().is_ok_and(|number| number > 0) => {
                    Dispatch::Logout(arguments.join(" "))
                }
                _ => Dispatch::Refused {
                    reason: "usage: /logout [PROVIDER [N]]",
                },
            });
        }
        if id == ActionId::Model && !raw_arguments.trim().is_empty() {
            return Some(Dispatch::ModelQuery(raw_arguments.trim().to_owned()));
        }
        if id == ActionId::Mode && !raw_arguments.is_empty() {
            return Some(
                match ego_core::config::Mode::parse_selection(raw_arguments.trim()) {
                    Some(mode) => Dispatch::Mode(mode),
                    None => Dispatch::Refused {
                        reason: "usage: /mode [plan|default|auto|accept-edits|yolo]",
                    },
                },
            );
        }
        if matches!(
            id,
            ActionId::Mode | ActionId::Plan | ActionId::Yolo | ActionId::Permissions
        ) {
            return Some(if raw_arguments.is_empty() {
                Dispatch::Action(id)
            } else {
                Dispatch::Refused {
                    reason: "usage: /mode, /plan, /yolo, and /permissions take no arguments",
                }
            });
        }
        if matches!(id, ActionId::Help | ActionId::Tools | ActionId::Doctor)
            && raw_arguments.trim() == "details"
        {
            return Some(Dispatch::Details(id));
        }
        Some(if no_arguments {
            Dispatch::Action(id)
        } else if id == ActionId::Mcp {
            Dispatch::Mcp(raw_arguments.trim().to_owned())
        } else {
            Dispatch::Refused {
                reason: "this command takes no arguments; see '/help' for syntax",
            }
        })
    }

    fn unknown_slash(&self, name: &str) -> Dispatch {
        let mut candidates = self
            .names()
            .into_iter()
            .chain(self.aliases())
            .map(str::to_owned)
            .chain(self.skill_menu("").into_iter().map(|(name, _)| name))
            .map(|candidate| (command_distance(name, &candidate), candidate))
            .collect::<Vec<_>>();
        candidates.sort();
        candidates.dedup();
        let suggestions = candidates
            .into_iter()
            .take(3)
            .map(|(_, name)| format!("/{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        Dispatch::UnknownSlash(format!(
            "Unknown slash command. Similar commands: {suggestions}. See '/help' for syntax."
        ))
    }

    pub fn classify(&self, submission: Submission) -> Dispatch {
        if submission.origin == InputOrigin::Typed
            && let Some(command) = submission.text.strip_prefix('/')
        {
            let command = command.trim_end();
            let boundary = command.find(char::is_whitespace).unwrap_or(command.len());
            let name = &command[..boundary];
            let raw_arguments = command[boundary..].trim_start_matches(char::is_whitespace);
            let builtin_name = name.to_ascii_lowercase();
            let name = if self.resolve_slash(&builtin_name).is_some()
                || self.resolve_alias(&builtin_name).is_some()
            {
                if name != builtin_name {
                    let capture = match self.skill_capture() {
                        Ok(capture) => capture,
                        Err(_) => {
                            return Dispatch::Refused {
                                reason: "the skill catalogue view is unavailable",
                            };
                        }
                    };
                    if let Some(capture) = capture
                        && let Some(operation) =
                            admitted_skill_operation(&capture, name, raw_arguments)
                    {
                        return Dispatch::Skill(operation);
                    }
                }
                builtin_name.as_str()
            } else {
                name
            };
            if name.starts_with("mcp__") || name.starts_with("mcp_resource__") {
                return self.classify_mcp_context(name, raw_arguments);
            }
            if name == "init" && self.resolve_slash(name) == Some(ActionId::Init) {
                return if self.availability(ActionId::Init) == Availability::Enabled {
                    Dispatch::Init(raw_arguments.trim().to_owned())
                } else {
                    Dispatch::Refused {
                        reason: "init is unavailable",
                    }
                };
            }
            if name == "pin" && self.resolve_slash(name) == Some(ActionId::Pin) {
                let text = command[boundary..]
                    .strip_prefix(' ')
                    .unwrap_or(raw_arguments);
                return Dispatch::Pins(if text.trim().is_empty() || text == "list" {
                    ego_core::compact::PinCommand::List
                } else {
                    ego_core::compact::PinCommand::Pin(text.to_owned())
                });
            }
            if name == "unpin" && self.resolve_slash(name) == Some(ActionId::Unpin) {
                let number = raw_arguments.trim();
                return match number.parse::<u64>() {
                    Ok(id) if id > 0 && number.bytes().all(|byte| byte.is_ascii_digit()) => {
                        Dispatch::Pins(ego_core::compact::PinCommand::Unpin(id))
                    }
                    _ => Dispatch::Refused {
                        reason: "usage: /unpin NUMBER (use /pin to list pins)",
                    },
                };
            }
            if name == "detach" && self.resolve_alias(name) == Some(ActionId::Tasks) {
                return if raw_arguments.trim().is_empty() {
                    Dispatch::Tasks("/detach".to_owned())
                } else {
                    Dispatch::Refused {
                        reason: "usage: /detach",
                    }
                };
            }
            if name == "tasks" && self.resolve_slash(name) == Some(ActionId::Tasks) {
                return Dispatch::Tasks(raw_arguments.trim().to_owned());
            }
            if name == "side" && self.resolve_slash(name) == Some(ActionId::Side) {
                let question = raw_arguments.trim();
                return if question.is_empty() {
                    Dispatch::Refused {
                        reason: SIDE_GRAMMAR,
                    }
                } else {
                    Dispatch::Side(question.to_owned())
                };
            }
            if matches!(name, "resume" | "continue")
                && self.resolve_alias(name) == Some(ActionId::Sessions)
            {
                return self.classify_resume(raw_arguments);
            }
            if name == "history" && self.resolve_alias(name) == Some(ActionId::Sessions) {
                return self.classify_history(raw_arguments);
            }
            if name == "name" && self.resolve_slash(name) == Some(ActionId::Name) {
                return parse_name_action(raw_arguments);
            }
            if name == "goal" && self.resolve_slash(name) == Some(ActionId::Goal) {
                return parse_goal_action(raw_arguments);
            }
            if name == "skills" {
                return self.classify_skills(raw_arguments);
            }
            if name == "fork"
                && self.resolve_slash(name) == Some(ActionId::Fork)
                && !raw_arguments.is_empty()
            {
                return match raw_arguments.parse::<ego_core::event::id::ItemId>() {
                    Ok(item) => Dispatch::Fork(item),
                    Err(_) => Dispatch::Refused {
                        reason: "usage: /fork [message-id]",
                    },
                };
            }
            if name == "export" && self.resolve_slash(name) == Some(ActionId::Export) {
                return if self.availability(ActionId::Export) == Availability::Enabled {
                    parse_export_action(raw_arguments)
                } else {
                    Dispatch::Refused {
                        reason: "export is unavailable",
                    }
                };
            }
            if name == "setup" && self.resolve_slash(name) == Some(ActionId::Setup) {
                return if self.availability(ActionId::Setup) == Availability::Enabled {
                    Dispatch::Setup(raw_arguments.trim().to_owned())
                } else {
                    Dispatch::Refused {
                        reason: "setup is unavailable",
                    }
                };
            }
            if name == "config" && self.resolve_slash(name) == Some(ActionId::Config) {
                return self.classify_config(raw_arguments);
            }
            if name == "hooks" && self.resolve_slash(name) == Some(ActionId::Hooks) {
                let details = raw_arguments.trim() == "details";
                return if !raw_arguments.is_empty() && !details {
                    Dispatch::Refused {
                        reason: "usage: /hooks [details]",
                    }
                } else if self.availability(ActionId::Hooks) == Availability::Enabled {
                    if details {
                        Dispatch::Details(ActionId::Hooks)
                    } else {
                        Dispatch::Hooks
                    }
                } else {
                    Dispatch::Refused {
                        reason: "the hook catalogue is unavailable",
                    }
                };
            }
            if let Some(dispatch) =
                self.classify_registered(name, raw_arguments, boundary == command.len())
            {
                return dispatch;
            }
            let capture = match self.skill_capture() {
                Ok(Some(capture)) => capture,
                Ok(None) => return self.unknown_slash(name),
                Err(_) => {
                    return Dispatch::Refused {
                        reason: "the skill catalogue view is unavailable",
                    };
                }
            };
            if let Some(operation) = admitted_skill_operation(&capture, name, raw_arguments) {
                return Dispatch::Skill(operation);
            }
            return self.unknown_slash(name);
        }
        Dispatch::Prompt
    }
}

// Bound typo matching independently of a pasted or accidentally huge command name.
fn command_distance(left: &str, right: &str) -> usize {
    let mut row = (0..=right.chars().count()).collect::<Vec<_>>();
    for (i, a) in left.chars().take(64).enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in right.chars().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1)
                .min(row[j] + 1)
                .min(diagonal + usize::from(a != b));
            diagonal = above;
        }
    }
    row[right.chars().count()]
}

/// `/export [local|sanitized] [md|json|jsonl]`, in either order.
///
/// The two disclosure words are `CLI.md`'s own — line 74 describes `ego export`
/// as rendering "one local or structurally sanitized transcript" — so the slash
/// grammar names the same two things the flag does rather than inventing a
/// third vocabulary for one exporter.
///
/// **The default differs from the flag's, deliberately.** `ego export` writes a
/// file the operator named and defaults to a local transcript; `/export` writes
/// to the *transcript on screen*, which is a place a bundle can be read over a
/// shoulder or captured by a recorder, so it defaults to sanitized and makes
/// `local` the word you type when you mean it. Same exporter, same options,
/// different safe default for a different destination.
fn parse_export_action(arguments: &str) -> Dispatch {
    const USAGE: &str = "usage: /export [local|sanitized] [md|json|jsonl]";

    let mut selection = ExportSelection::default();
    let (mut disclosure, mut format) = (false, false);
    for word in arguments.split_whitespace() {
        let claimed = match word {
            "local" | "sanitized" => std::mem::replace(&mut disclosure, true),
            "md" | "json" | "jsonl" => std::mem::replace(&mut format, true),
            _ => return Dispatch::Refused { reason: USAGE },
        };
        // Saying the same thing twice is a typo, and the second word silently
        // winning is how an operator gets `local` when they typed `sanitized`.
        if claimed {
            return Dispatch::Refused { reason: USAGE };
        }
        match word {
            "local" => selection.sanitize = false,
            "sanitized" => selection.sanitize = true,
            "md" => selection.format = crate::cli::ExportFormat::Md,
            "json" => selection.format = crate::cli::ExportFormat::Json,
            "jsonl" => selection.format = crate::cli::ExportFormat::Jsonl,
            _ => unreachable!("every accepted word is matched above"),
        }
    }
    Dispatch::Export(selection)
}

fn parse_name_action(arguments: &str) -> Dispatch {
    let operation = match arguments {
        "" | "show" => NameOperation::Show,
        "clear" => NameOperation::Clear,
        _ => match arguments
            .strip_prefix("set")
            .and_then(|tail| tail.strip_prefix(char::is_whitespace))
            .map(|tail| tail.trim_start_matches(char::is_whitespace))
            .filter(|text| !text.is_empty())
        {
            Some(text) => NameOperation::Set(text.to_owned()),
            None => {
                return Dispatch::Refused {
                    reason: NAME_GRAMMAR,
                };
            }
        },
    };
    Dispatch::SessionMetadata(SessionMetadataOperation::Name(operation))
}

fn parse_goal_action(arguments: &str) -> Dispatch {
    let operation = match arguments {
        "" | "show" => GoalOperation::Show,
        "stop" => GoalOperation::Stop,
        "achieve" => GoalOperation::Achieve,
        "resume" => GoalOperation::Resume,
        _ if arguments == "extend"
            || arguments
                .strip_prefix("extend")
                .is_some_and(|tail| tail.starts_with(char::is_whitespace)) =>
        {
            return Dispatch::Refused {
                reason: GOAL_GRAMMAR,
            };
        }
        _ => {
            let (text, operation) = if let Some(tail) = arguments
                .strip_prefix("set")
                .and_then(|tail| tail.strip_prefix(char::is_whitespace))
            {
                (
                    tail.trim_start(),
                    GoalOperation::Set as fn(String) -> GoalOperation,
                )
            } else if let Some(tail) = arguments
                .strip_prefix("block")
                .and_then(|tail| tail.strip_prefix(char::is_whitespace))
            {
                (
                    tail.trim_start(),
                    GoalOperation::Block as fn(String) -> GoalOperation,
                )
            } else if matches!(arguments, "set" | "block")
                || ["show", "stop", "achieve", "resume"].iter().any(|keyword| {
                    arguments
                        .strip_prefix(keyword)
                        .is_some_and(|tail| tail.starts_with(char::is_whitespace))
                })
            {
                return Dispatch::Refused {
                    reason: GOAL_GRAMMAR,
                };
            } else {
                (arguments, GoalOperation::Set as fn(String) -> GoalOperation)
            };
            if text.is_empty() {
                return Dispatch::Refused {
                    reason: GOAL_GRAMMAR,
                };
            }
            operation(text.to_owned())
        }
    };
    Dispatch::SessionMetadata(SessionMetadataOperation::Goal(operation))
}

fn parse_skill_invoke(arguments: &str) -> Option<(&str, &str)> {
    let tail = arguments.strip_prefix("invoke")?;
    if !tail.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let invocation = tail.trim_start_matches(char::is_whitespace);
    if invocation.is_empty() {
        return None;
    }
    let boundary = invocation
        .find(char::is_whitespace)
        .unwrap_or(invocation.len());
    Some((
        &invocation[..boundary],
        invocation[boundary..].trim_start_matches(char::is_whitespace),
    ))
}

fn admitted_skill_operation(
    capture: &SkillCatalogueCapture,
    name: &str,
    raw_arguments: &str,
) -> Option<AdmittedSkillOperation> {
    capture.core().user_command(name, raw_arguments)
}

#[cfg(test)]
mod unknown_slash_tests {
    use super::*;

    // Catches: a separator with no argument makes a local command fail syntax validation.
    #[test]
    fn trailing_whitespace_does_not_create_command_arguments() {
        let registry = ActionRegistry::final_surface();
        for (command, expected) in [
            ("/help", Dispatch::Action(ActionId::Help)),
            ("/quit", Dispatch::Action(ActionId::Quit)),
            ("/continue", Dispatch::Resume(None)),
            ("/model", Dispatch::Action(ActionId::Model)),
            ("/mcp", Dispatch::Action(ActionId::Mcp)),
            ("/fork", Dispatch::Action(ActionId::Fork)),
            ("/hooks", Dispatch::Hooks),
        ] {
            for suffix in [" ", "   ", "\t", "\r\n", "\u{a0}\u{2003}"] {
                let input = format!("{command}{suffix}");
                assert_eq!(
                    registry.classify(registry.submit(&input, InputOrigin::Typed)),
                    expected,
                    "{input:?}"
                );
            }
        }
    }

    // Catches: exact-match subcommands or free-text arguments retaining trailing whitespace.
    #[test]
    fn trailing_whitespace_is_removed_before_parsing_command_arguments() {
        let registry = ActionRegistry::final_surface();
        for (input, expected) in [
            (
                "/name show \t",
                Dispatch::SessionMetadata(SessionMetadataOperation::Name(NameOperation::Show)),
            ),
            (
                "/goal achieve\u{2003}",
                Dispatch::SessionMetadata(SessionMetadataOperation::Goal(GoalOperation::Achieve)),
            ),
            (
                "/pin list ",
                Dispatch::Pins(ego_core::compact::PinCommand::List),
            ),
            (
                "/pin keep  internal spaces \t",
                Dispatch::Pins(ego_core::compact::PinCommand::Pin(
                    "keep  internal spaces".into(),
                )),
            ),
            (
                "/name set keep  internal spaces \t",
                Dispatch::SessionMetadata(SessionMetadataOperation::Name(NameOperation::Set(
                    "keep  internal spaces".into(),
                ))),
            ),
        ] {
            assert_eq!(
                registry.classify(registry.submit(input, InputOrigin::Typed)),
                expected,
                "{input:?}"
            );
        }
    }

    // Catches: normalization accepting real extra arguments or turning literal prompt text into commands.
    #[test]
    fn trailing_whitespace_normalization_preserves_command_boundaries() {
        let registry = ActionRegistry::final_surface();
        for input in [
            "/help extra ",
            "/quit extra\t",
            "/goal achieve extra\u{2003}",
        ] {
            assert!(
                matches!(
                    registry.classify(registry.submit(input, InputOrigin::Typed)),
                    Dispatch::Refused { .. }
                ),
                "{input:?}"
            );
        }
        for (input, origin) in [
            (" /help ", InputOrigin::Typed),
            ("/help \t", InputOrigin::BracketedPaste),
            ("ordinary prompt \t", InputOrigin::Typed),
        ] {
            let submission = registry.submit(input, origin);
            assert_eq!(submission.text(), input);
            assert_eq!(registry.classify(submission), Dispatch::Prompt);
        }
    }

    // Catches: /model terra is refused or forwarded to the paid model rather than routed locally.
    #[test]
    fn model_fragment_is_local_and_empty_model_keeps_picker() {
        let registry = ActionRegistry::final_surface();
        assert_eq!(
            registry.classify(registry.submit("/model", InputOrigin::Typed)),
            Dispatch::Action(ActionId::Model)
        );
        assert_eq!(
            registry.classify(registry.submit("/model terra", InputOrigin::Typed)),
            Dispatch::ModelQuery("terra".into())
        );
        assert_eq!(
            registry.classify(registry.submit("/model terra", InputOrigin::BracketedPaste)),
            Dispatch::Prompt
        );
    }

    // Catches: /logout text reaching the model, or a malformed account number
    // selecting an account instead of refusing.
    #[test]
    fn logout_is_a_local_command_with_an_optional_account_number() {
        let registry = ActionRegistry::final_surface();
        for (input, expected) in [
            ("/logout", Dispatch::Logout(String::new())),
            ("/logout anthropic", Dispatch::Logout("anthropic".into())),
            (
                "/logout anthropic 2",
                Dispatch::Logout("anthropic 2".into()),
            ),
        ] {
            assert_eq!(
                registry.classify(registry.submit(input, InputOrigin::Typed)),
                expected
            );
        }
        for input in [
            "/logout anthropic 0",
            "/logout anthropic two",
            "/logout a 1 b",
        ] {
            assert!(
                matches!(
                    registry.classify(registry.submit(input, InputOrigin::Typed)),
                    Dispatch::Refused { .. }
                ),
                "{input}"
            );
        }
    }

    // Catches: an interactive login command is sent to a paid model turn, or
    // bracketed-paste content unexpectedly starts authentication.
    #[test]
    fn login_is_a_local_typed_command_only() {
        let registry = ActionRegistry::final_surface();
        assert_eq!(
            registry.classify(registry.submit("/login", InputOrigin::Typed)),
            Dispatch::Login(None)
        );
        assert_eq!(
            registry.classify(registry.submit("/login anthropic", InputOrigin::Typed)),
            Dispatch::Login(Some("anthropic".into()))
        );
        assert!(matches!(
            registry.classify(registry.submit("/login anthropic extra", InputOrigin::Typed)),
            Dispatch::Refused { .. }
        ));
        assert_eq!(
            registry.classify(registry.submit("/login anthropic", InputOrigin::BracketedPaste)),
            Dispatch::Prompt
        );
    }

    // Catches: invalid or extra mode arguments escape into a paid model turn.
    #[test]
    fn invalid_mode_arguments_are_local_refusals_and_empty_keeps_picker() {
        let registry = ActionRegistry::final_surface();
        assert_eq!(
            registry.classify(registry.submit("/mode", InputOrigin::Typed)),
            Dispatch::Action(ActionId::Mode)
        );
        for input in [
            "/mode bogus",
            "/mode edits",
            "/mode nope",
            "/mode plan yolo",
        ] {
            assert!(matches!(
                registry.classify(registry.submit(input, InputOrigin::Typed)),
                Dispatch::Refused { .. }
            ));
        }
        for mode in ego_core::config::Mode::SELECTABLE {
            assert_eq!(
                registry.classify(registry.submit(format!("/mode {mode}"), InputOrigin::Typed)),
                Dispatch::Mode(mode)
            );
        }
    }

    // Catches: literal slash text is refused even when its origin or leading space escapes it.
    #[test]
    fn literal_slash_text_keeps_its_prompt_boundary() {
        let registry = ActionRegistry::final_surface();
        for (input, origin) in [
            (" /tmp/x", InputOrigin::Typed),
            ("/histor", InputOrigin::BracketedPaste),
            ("ordinary prompt", InputOrigin::Typed),
        ] {
            assert_eq!(
                registry.classify(registry.submit(input, origin)),
                Dispatch::Prompt
            );
        }
        for input in ["/tmp/x", "/", "/model-only"] {
            assert!(matches!(
                registry.classify(registry.submit(input, InputOrigin::Typed)),
                Dispatch::UnknownSlash(_)
            ));
        }
        assert_eq!(
            registry.classify(registry.submit("/help", InputOrigin::Typed)),
            Dispatch::Action(ActionId::Help)
        );
    }

    // Catches: a mistyped command crosses the prompt boundary and starts a paid turn.
    #[test]
    fn unknown_slash_input_is_refused_locally_with_suggestions() {
        let registry = ActionRegistry::final_surface();
        for (input, suggestion) in [("/histor", "/history"), ("/resum", "/resume")] {
            let dispatch = registry.classify(registry.submit(input, InputOrigin::Typed));
            assert_ne!(
                dispatch,
                Dispatch::Prompt,
                "{input} must never start a generation"
            );
            assert!(format!("{dispatch:?}").contains(suggestion));
        }
    }
}

#[cfg(test)]
mod export_grammar {
    use super::*;
    use crate::cli::ExportFormat;

    fn selection(arguments: &str) -> ExportSelection {
        match parse_export_action(arguments) {
            Dispatch::Export(selection) => selection,
            other => panic!("`/export {arguments}` should have been accepted: {other:?}"),
        }
    }

    fn refusal(arguments: &str) -> &'static str {
        match parse_export_action(arguments) {
            Dispatch::Refused { reason } => reason,
            other => panic!("`/export {arguments}` should have been refused: {other:?}"),
        }
    }

    /// Bare `/export` is the safe rendering, because its destination is a
    /// transcript on a screen rather than a file the operator chose.
    #[test]
    fn the_default_is_sanitized_markdown() {
        assert_eq!(
            selection(""),
            ExportSelection {
                sanitize: true,
                format: ExportFormat::Md
            }
        );
        assert_eq!(selection(""), ExportSelection::default());
    }

    /// Both axes, independently, and in whichever order they were typed —
    /// an operator should not have to remember which word comes first.
    #[test]
    fn each_word_sets_its_own_axis_in_either_order() {
        for arguments in ["local jsonl", "jsonl local"] {
            assert_eq!(
                selection(arguments),
                ExportSelection {
                    sanitize: false,
                    format: ExportFormat::Jsonl
                },
                "`/export {arguments}` names one disclosure and one format"
            );
        }
        assert!(
            selection("json").sanitize,
            "a format alone changes no disclosure"
        );
        assert_eq!(selection("json").format, ExportFormat::Json);
        assert_eq!(
            selection("local").format,
            ExportFormat::Md,
            "a disclosure alone changes no format"
        );
        assert!(!selection("local").sanitize);
        assert!(
            selection("sanitized").sanitize,
            "the safe word is sayable, not only implied"
        );
    }

    /// The failure this guards is the quiet one: `/export sanitized local`
    /// silently exporting a *local* bundle because the last word won.
    #[test]
    fn a_repeated_axis_is_refused_rather_than_letting_the_last_word_win() {
        for arguments in ["sanitized local", "local sanitized", "md json", "json json"] {
            assert!(
                refusal(arguments).contains("usage:"),
                "`/export {arguments}` says one thing twice and must be refused"
            );
        }
    }

    /// An unknown word is never a prompt and never a silent default: an
    /// operator who typed `/export markdown` must be told, not handed a
    /// bundle in a format they did not ask for.
    #[test]
    fn an_unknown_word_is_refused_and_the_usage_names_every_option() {
        let reason = refusal("markdown");
        for option in ["local", "sanitized", "md", "json", "jsonl"] {
            assert!(
                reason.contains(option),
                "the usage line must name `{option}`: {reason}"
            );
        }
        assert!(refusal("--format json").contains("usage:"));
        assert!(refusal("local extra").contains("usage:"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skill::{SkillCatalogue, SkillDiscovery};
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    struct Roots {
        _dir: TempDir,
        system: PathBuf,
        user: PathBuf,
        project: PathBuf,
    }

    impl Roots {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("skill roots");
            let system = dir.path().join("etc/ego/skills");
            let user = dir.path().join("home/.ego/skills");
            let project = dir.path().join("workspace/.ego/skills");
            for root in [&system, &user, &project] {
                fs::create_dir_all(root).expect("create skill root");
            }
            Self {
                _dir: dir,
                system,
                user,
                project,
            }
        }

        fn write(&self, root: &Path, name: &str, frontmatter: &str, body: &str) {
            let directory = root.join(name);
            fs::create_dir_all(&directory).expect("create skill directory");
            fs::write(
                directory.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: Explain {name}.\n{frontmatter}\n---\n{body}\n"
                ),
            )
            .expect("write skill");
        }

        fn catalogue(&self) -> SkillCatalogue {
            SkillCatalogue::discover(
                SkillDiscovery::new(
                    self.system.clone(),
                    self.user.clone(),
                    self.project.clone(),
                    false,
                ),
                &["help", "skills", "hooks", "quit", "q"],
            )
            .expect("valid skill catalogue")
        }

        fn registry(&self) -> (ActionRegistry, SkillCatalogue) {
            let catalogue = self.catalogue();
            let registry = ActionRegistry::final_surface();
            registry
                .bind_skill_view(catalogue.view())
                .expect("bind the owning catalogue view");
            (registry, catalogue)
        }
    }

    #[test]
    fn typed_skill_and_strict_surface_keep_exact_operation_and_refuse_non_user_skills() {
        let roots = Roots::new();
        roots.write(&roots.user, "explain", "argument-hint: QUERY", "Explain.");
        roots.write(
            &roots.user,
            "model-only",
            "user-invocable: false",
            "Model only.",
        );
        let (registry, _catalogue) = roots.registry();

        let Dispatch::Skill(direct) = registry
            .classify(registry.submit("/explain sh -c 'touch /tmp/nope'", InputOrigin::Typed))
        else {
            panic!("typed slash action must produce one Skill operation")
        };
        let Dispatch::Skill(strict) = registry.classify(registry.submit(
            "/skills invoke explain sh -c 'touch /tmp/nope'",
            InputOrigin::Typed,
        )) else {
            panic!("strict skill invocation must produce one Skill operation")
        };
        assert_eq!(direct.name(), "explain");
        assert_eq!(direct.raw_arguments(), "sh -c 'touch /tmp/nope'");
        assert_eq!(direct.descriptor_id(), strict.descriptor_id());
        assert_eq!(direct.raw_arguments(), strict.raw_arguments());
        assert_eq!(
            direct.descriptor_id(),
            registry
                .skill_capture()
                .expect("capture")
                .expect("bound catalogue")
                .descriptor("explain")
                .expect("descriptor")
                .descriptor()
                .id
        );

        assert_eq!(
            registry.classify(registry.submit(
                "The model says /explain sh -c 'touch /tmp/nope'",
                InputOrigin::BracketedPaste,
            )),
            Dispatch::Prompt
        );
        for command in [
            "/skills",
            "/skills list",
            "/skills diagnose",
            "/skills rescan",
        ] {
            assert!(
                matches!(
                    registry.classify(registry.submit(command, InputOrigin::Typed)),
                    Dispatch::Skills(_)
                ),
                "{command} must stay on the owned skills surface"
            );
        }
        for command in [
            "/skills invoke",
            "/skills invoke missing tail",
            "/skills invoke model-only tail",
        ] {
            assert!(
                matches!(
                    registry.classify(registry.submit(command, InputOrigin::Typed)),
                    Dispatch::Refused { .. }
                ),
                "{command} must be a typed refusal"
            );
        }
    }

    #[test]
    fn malformed_hooks_command_refuses_without_becoming_a_prompt() {
        let roots = Roots::new();
        let (registry, _catalogue) = roots.registry();

        assert_eq!(
            registry.classify(registry.submit("/hooks", InputOrigin::Typed)),
            Dispatch::Hooks
        );
        assert!(matches!(
            registry.classify(registry.submit("/hooks extra", InputOrigin::Typed)),
            Dispatch::Refused { .. }
        ));
    }

    // Catches: /detach becoming a child/parent model prompt or pasted text
    // accidentally changing terminal input ownership.
    #[test]
    fn detach_is_a_typed_terminal_command_not_pasted_prompt_control() {
        let registry = ActionRegistry::final_surface();
        assert_eq!(
            registry.classify(registry.submit("/detach", InputOrigin::Typed)),
            Dispatch::Tasks("/detach".into())
        );
        assert_eq!(
            registry.classify(registry.submit("/detach", InputOrigin::BracketedPaste)),
            Dispatch::Prompt
        );
        assert!(matches!(
            registry.classify(registry.submit("/detach extra", InputOrigin::Typed)),
            Dispatch::Refused { .. }
        ));
    }

    #[test]
    fn fixed_names_and_aliases_remain_actions_while_collisions_are_diagnostic() {
        let roots = Roots::new();
        for name in ["help", "skills", "hooks", "quit", "q"] {
            roots.write(&roots.user, name, "", "must not shadow an action");
        }
        let catalogue = roots.catalogue();
        let captured = catalogue.capture().expect("capture");
        assert_eq!(
            captured
                .descriptors()
                .iter()
                .map(|spec| spec.name())
                .collect::<Vec<_>>(),
            vec!["context-management"]
        );
        for name in ["help", "skills", "hooks", "quit", "q"] {
            assert!(
                captured
                    .diagnostics()
                    .iter()
                    .any(|diagnostic| diagnostic.name() == name && diagnostic.is_collision()),
                "collision for {name} must remain visible"
            );
        }
        let registry = ActionRegistry::final_surface();
        assert_eq!(registry.resolve_slash("help"), Some(ActionId::Help));
        assert_eq!(registry.resolve_slash("skills"), Some(ActionId::Skills));
        assert_eq!(registry.resolve_slash("hooks"), Some(ActionId::Hooks));
        assert_eq!(registry.resolve_slash("quit"), Some(ActionId::Quit));
        let custom = ActionRegistry::try_from([
            ActionRegistration::new(ActionId::Help, "help", ActionKind::Local).alias("q"),
            ActionRegistration::new(ActionId::Skills, "skills", ActionKind::Local),
        ])
        .expect("custom action registration");
        assert_eq!(custom.resolve_alias("q"), Some(ActionId::Help));
    }

    #[test]
    fn one_immutable_capture_drives_announcement_completion_and_authorization() {
        let roots = Roots::new();
        roots.write(&roots.user, "explain", "", "Explain.");
        let (registry, _catalogue) = roots.registry();
        let captured = registry
            .skill_capture()
            .expect("capture")
            .expect("bound catalogue");
        let snapshot = registry.snapshot();
        assert_eq!(
            snapshot.skill_catalogue_digest(),
            Some(captured.snapshot_digest())
        );
        assert_eq!(registry.skill_menu("exp").len(), 1);
        assert_eq!(captured.descriptor("explain").unwrap().name(), "explain");
        let captured_again = registry
            .skill_capture()
            .expect("capture")
            .expect("bound catalogue");
        assert!(Arc::ptr_eq(&captured.core(), &captured_again.core()));
    }
}

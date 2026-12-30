//! Builtin tool definitions shared by execution, policy and journal clients.
//! The catalogue is usable without instantiating tools or loading configuration.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    Read,
    Edit,
    Execute,
    Search,
    Fetch,
    #[default]
    Other,
}

/// The rule head to suggest when the operator enters a builtin name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleEffect {
    List,
    Search,
    Write,
}

/// Which skill tool lists accept this name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SkillAccess {
    #[default]
    None,
    DisallowOnly,
    Portable,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Builtin {
    pub name: &'static str,
    pub kind: Kind,
    /// The call accepts a `files` array with per-file paths.
    pub batch_file_paths: bool,
    pub terminal: bool,
    /// Recognize successful writes in old journal results without file evidence.
    pub legacy_rewind_writer: bool,
    pub browser_https: bool,
    pub duplicate_read_attribution: bool,
    pub rule_effect: Option<RuleEffect>,
    pub skill_access: SkillAccess,
}

const fn builtin(name: &'static str, kind: Kind) -> Builtin {
    Builtin {
        name,
        kind,
        batch_file_paths: false,
        terminal: false,
        legacy_rewind_writer: false,
        browser_https: false,
        duplicate_read_attribution: false,
        rule_effect: None,
        skill_access: SkillAccess::None,
    }
}

macro_rules! catalogue {
    ($($id:ident = $name:literal : $kind:ident $(, $field:ident = $value:expr)*;)*) => {
        $(pub const $id: Builtin = Builtin {
            $($field: $value,)*
            ..builtin($name, Kind::$kind)
        };)*
        pub const BUILTINS: &[Builtin] = &[$($id),*];
    };
}

catalogue! {
    ASK_QUESTION = "ask_question": Other, skill_access = SkillAccess::Portable;
    EDIT = "edit": Edit, batch_file_paths = true, legacy_rewind_writer = true,
        rule_effect = Some(RuleEffect::Write), skill_access = SkillAccess::Portable;
    EXEC = "exec": Execute, terminal = true, skill_access = SkillAccess::Portable;
    EXEC_CANCEL = "exec_cancel": Other;
    EXEC_MONITOR = "exec_monitor": Other;
    EXEC_STATUS = "exec_status": Other;
    GLOB = "glob": Search, duplicate_read_attribution = true,
        rule_effect = Some(RuleEffect::List), skill_access = SkillAccess::Portable;
    GREP = "grep": Search, duplicate_read_attribution = true,
        rule_effect = Some(RuleEffect::Search), skill_access = SkillAccess::Portable;
    IMAGE_GEN = "image_gen": Other;
    NOTEBOOK_EDIT = "notebook_edit": Edit, legacy_rewind_writer = true,
        rule_effect = Some(RuleEffect::Write), skill_access = SkillAccess::DisallowOnly;
    READ = "read": Read, batch_file_paths = true, duplicate_read_attribution = true,
        skill_access = SkillAccess::Portable;
    READ_TOOL_RESULT = "read_tool_result": Read, duplicate_read_attribution = true,
        skill_access = SkillAccess::Portable;
    TASK = "task": Other, skill_access = SkillAccess::DisallowOnly;
    WEB_FETCH = "web_fetch": Fetch, browser_https = true, duplicate_read_attribution = true,
        skill_access = SkillAccess::DisallowOnly;
    WEB_SEARCH = "web_search": Search;
    WEB_SEARCH_EXTERNAL = "web_search_external": Search;
    WRITE = "write": Edit, batch_file_paths = true, legacy_rewind_writer = true,
        skill_access = SkillAccess::Portable;
}

pub fn by_name(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|tool| tool.name == name)
}

/// Tools the harness answers itself, beside [`BUILTINS`]. The MCP entry points
/// (`mcp`, `mcp_batch`, `mcp_skill`) are absent: they follow their servers.
const HARNESS: &[&str] = &[
    "context",
    "goal",
    "history.open",
    "history.search",
    "model_catalogue",
    "skill",
    "worklist",
    crate::build_recipe::TOOL_NAME,
    crate::code_intel::TOOL_NAME,
    crate::memory::TOOL_NAME,
];

/// Whether ego itself provides the tool, so no MCP server can restore it.
pub(crate) fn is_own(name: &str) -> bool {
    by_name(name).is_some() || HARNESS.contains(&name)
}

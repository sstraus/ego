//! Shared names for instruction discovery and protected control paths.

pub const PRIMARY: &str = "AGENTS.md";
pub const NAMES: &[&str] = &[PRIMARY, "CLAUDE.md"];

/// The third directory protects private instructions but does not confer a skills grant.
pub const AGENT_HOMES: &[&str] = &[".codex", ".claude", ".claude-private"];

pub fn is_name(name: &str) -> bool {
    NAMES.iter().any(|entry| name.eq_ignore_ascii_case(entry))
}

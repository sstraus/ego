//! A2A listener credential configuration.

/// The variable the token is read from.
///
/// An environment variable rather than a flag, because a token on a command
/// line is in the process table and in the operator's shell history, and this
/// one is the whole of the authority to run code in their workspace.
pub const TOKEN_VAR: &str = "EGO_A2A_TOKEN";

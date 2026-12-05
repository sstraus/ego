//! ACP projection: core events → `session/update`, ACP requests → core
//! operations.
//!
//! See `ARCHITECTURE.md` §7. A thin projection over `ego-core`; it retains only
//! protocol correlation and active opaque cancellation keys while core owns
//! the durable run lifecycle. The protocol kernel it implements is `ego-acp`.

pub use ego_acp::negotiate;

pub mod auth;
pub mod controls;
pub mod permission;
pub mod project;
pub mod question;
pub mod sandbox;
pub mod serve;
pub mod sink;

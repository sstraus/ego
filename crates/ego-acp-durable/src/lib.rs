//! ACP requests and transports over Ego's durable session operations.
//!
//! The router registers protocol methods, manages connection-local state and
//! projects core events onto the wire. Core owns the durable run lifecycle.

pub mod auth;
pub mod controls;
pub mod permission;
pub mod project;
pub mod question;
pub mod sandbox;
pub mod serve;
pub mod sink;

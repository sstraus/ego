//! The ACP protocol kernel: negotiation, wire types, the [`backend::AcpBackend`]
//! port and handler registration.
//!
//! See `ARCHITECTURE.md` §7. This crate does not depend on `ego-core`; ego's
//! durable sessions implement the port in `ego-acp-durable`, so a gateway can
//! reuse the kernel without ego's session semantics.

pub mod backend;
pub mod errors;
pub mod gate;
pub mod negotiate;
pub mod ns;
pub mod router;
pub mod wire;

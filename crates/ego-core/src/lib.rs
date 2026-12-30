//! The harness: loop, reducer, permissions, sessions, subagents, skills,
//! hooks, compaction, truncation — and the owner of the conversation types
//! and all ports.
//!
//! See `ARCHITECTURE.md` §2 (crate layout) and §3 (core traits).
//!
//! This crate sees the world through traits only: it opens no sockets and no
//! files. Ports belong to the consumer — `ego-core` declares them, the
//! satellite crates implement them.

pub mod budget;
pub mod build_recipe;
pub mod ceiling;
pub mod code_intel;
pub mod command;
pub mod compact;
pub mod config;
pub mod context;
pub mod control;
mod control_vocabulary;
pub mod cost;
pub mod credentials;
pub mod digest;
pub mod egress;
pub mod endpoint;
pub mod environment;
pub mod event;
pub mod evidence;
pub mod exec_output;
pub mod export;
pub mod generation_model_source;
pub mod generator;
pub mod goal;
pub mod health;
pub mod history;
pub mod hook;
pub mod instruction_files;
pub mod mcp;
mod mcp_task;
pub mod memory;
pub mod model_catalogue;
pub mod model_prompts;
pub mod permit;
pub mod plan;
pub mod public;
pub mod question;
pub mod quota;
pub mod recap;
pub mod remote_skill;
pub mod run;
pub mod session;
pub mod session_lifecycle;
pub mod sink;
pub mod skill;
pub mod state;
pub mod store;
pub mod subagent;
pub mod suspension;
pub mod text_bound;
pub mod tool_catalogue;

pub mod turn;
pub mod usage;

pub mod secrets;

pub mod setup;

//! Projection of `ego-core`'s public event stream onto ACP `SessionUpdate`
//! values.
//!
//! See `ARCHITECTURE.md` §7. Projection functions only — no transport, no
//! server, no state of our own. The types come from the real
//! `agent-client-protocol-schema` crate rather than hand-rolled mirrors, so a
//! schema bump is a compile error instead of a silently stale golden.
//!
//! ## The input is [`PublicEvent`], not `DomainEvent`
//!
//! It used to be the domain event. The seam decided it: `EventSink` is the one
//! live channel a run publishes through (`sink.rs` — "live is the contract"),
//! and it carries the public projection. An ACP connection that wanted domain
//! events would have needed a second port in `ego-core` whose only consumer is
//! this crate, and two ports fed from one journal are two chances to disagree
//! about what was published and in what order.
//!
//! So the chain is **domain → public → ACP**, each link a pure function. What
//! that costs is stated below rather than discovered.
//!
//! ### It cost the item-less v1 chunk
//!
//! `project_public` maps an event with no item id to `None`, so an item-less
//! event no longer reaches this module at all. The old v1 mapping tolerated
//! one — `ContentChunk.message_id` is optional in v1 — and emitted a chunk
//! with no continuity rather than dropping content.
//!
//! That tolerance is gone, and it is a real narrowing, not a tidy-up. It is
//! acceptable because the public stream is the thing a host is being handed:
//! an event the JSONL consumer never sees is not one the ACP consumer should
//! see either, and two surfaces disagreeing about whether an event happened is
//! worse than both omitting it.
//!
//! ## Two functions, not one with a version flag
//!
//! [`project_v1`] and [`project_v2`] are separate mappings over the same
//! `PublicEvent`: pure, total, stateless `fn(&PublicEvent) -> Option<T>`. v1
//! and v2's `SessionUpdate` enums have genuinely different variant sets — v2
//! added `UserMessage`/`AgentMessage`/`AgentThought` (replace-semantics
//! upserts) and `ToolCallContentChunk` (an append-only primitive) that v1
//! simply does not have. A single function branching on a version enum would
//! smear that difference across every match arm; two thin functions keep each
//! version's shape honest and let a v1-only or v2-only schema change show up
//! as a diff in one function, not both.
//!
//! Which of the two a connection calls is decided by
//! [`negotiate`](ego_acp::negotiate::negotiate), and that is the whole reason
//! the negotiated version must be a decision rather than an echo.
//!
//! ## Stateless mapping and live notification sequence
//!
//! The pointwise v1/v2 mappings below remain 1-to-0-or-1. The live v1
//! sequence intentionally emits a second status update when a tool starts:
//! pending, then in-progress. Replay follows that same sequence.
//!
//! ## The v1/v2 asymmetry principle
//!
//! Several events are genuinely unrepresentable *by a stateless projection* in
//! v1 but representable in v2, for one recurring reason: v1's `SessionUpdate`
//! variants are either pure-append (chunks) or pure-replace
//! (`ToolCallUpdate.content`), with no way to say "this is the final,
//! authoritative value, discard what streamed before" for a *message*, and no
//! way to *append* to tool-call content at all. v2 added exactly these two
//! missing primitives.
//!
//! Where that happens the v1 mapping is `None`, documented at the match arm.
//! `None` is *not* a claim that nothing was lost — see the known limitation
//! below. It is the choice not to guess, because the nearest existing v1
//! variant is wrong in one direction or the other depending on history this
//! function cannot see.
//!
//! ## Known limitation: v1 loses a non-streamed final message
//!
//! `ItemCompleted { kind: AgentMessage }` is ego's *authoritative* message
//! text — the reducer assigns it rather than appending it, exactly matching
//! v2's `AgentMessage` patch semantics. v1 has no replace primitive for
//! messages at all: every message-shaped v1 variant is a `*Chunk`, and chunks
//! only ever append.
//!
//! So the correct v1 output depends on what the receiving client has *already
//! rendered* for that message id:
//!
//! - it has already rendered the streamed deltas ⇒ append nothing;
//! - it has rendered nothing (the message never streamed, or the client
//!   attached via `session/resume`, which the schema documents as resuming
//!   "without returning previous messages") ⇒ append the full text.
//!
//! A stateless function returns one fixed value, so it cannot satisfy both.
//! Both branches are wrong somewhere, and the choice is which way to be wrong:
//!
//! - **always emit a chunk** — the fully-streamed turn renders as
//!   `"Sure, one sec" + "Sure, one sec"`. v1 receivers concatenate arriving
//!   chunks, and no de-duplication is possible in general (legitimate text
//!   repeats — `"ha"` + `"ha"`). Corrupts the *common* case to rescue the rare
//!   one.
//! - **emit nothing** (what this does) — a message that never streamed is lost
//!   from the v1 transcript entirely.
//!
//! This is a real, accepted limitation, pinned by a test named for it rather
//! than left as an unremarked absence in the golden. It is not fixable inside
//! this module: correctness depends on what a given *client view* received,
//! and only the connection knows that. `ARCHITECTURE.md` §7 already classes
//! ACP adapters as lossy projections.
//!
//! `ItemDelta { kind: Tool }`'s v1 `None` is the same shape of limitation: v1
//! has no append primitive for tool-call content, and `ToolCallUpdate.content`
//! replaces the whole collection, so emitting one increment needs the
//! accumulated content a stateless projection does not have.
//!
//! ## `SessionUpdate::Other` is never produced
//!
//! v2's `SessionUpdate::Other` (an untagged escape hatch preserving an
//! unrecognised `sessionUpdate` discriminator and its raw fields) exists for
//! *receivers* tolerating updates from a newer protocol revision or a
//! genuinely custom extension they don't understand. We are always a
//! *producer* mapping a fixed, exhaustively-matched enum onto a fixed schema
//! version; we never have an "unknown" update to preserve, so there is nothing
//! for `Other` to do on this side.
//!
//! `v2::StopReason::Other`, by contrast, *is* produced (see [`idle_v2`]) for
//! the one ending v2 has no value for, a pause (`_it.straus.ego/paused`).
//! Failures use v2's own `error` stop reason with `data.kind`, never `Other`:
//! forcing them into `EndTurn` or `MaxTokens` would misreport why the turn
//! actually stopped.
//!
//! ## The third entry point: `project_acp_v1` / `project_acp_v2`
//!
//! `SessionUpdate::UsageUpdate` cannot be produced by a stateless function,
//! and it is the only variant that cannot:
//!
//! - its `used` is tokens *currently in context*, a level a compaction lowers
//!   — not derivable from any event's payload, and emphatically not from
//!   cumulative token totals, which recount prior history as input on every
//!   call and so diverge from occupancy from the second generation onward;
//! - its `cost` is the *cumulative session* cost, so even a per-generation
//!   cost delta has to be summed over everything before it;
//! - its `size` is the context window of the generation that reported the
//!   occupancy, which the reduction learns from the occupancy record itself
//!   and only falls back to `ModelCapabilities` for. The two are not the same
//!   window: a turn resolves a fresh profile per fallback candidate, so the
//!   caller's resolved capabilities describe the model it *intended* to use.
//!
//! So [`project_acp_v1`] and [`project_acp_v2`] take the reduced state *after*
//! the event and the resolved capabilities, and are the complete entry points.
//! [`project_v1`] and [`project_v2`] remain as the pure core, so the great
//! majority of the mapping stays testable without constructing a
//! `SessionState`.
//!
//! The ACP RFD is explicit that an agent must *not* send `UsageUpdate` when the
//! context size is unknown, and that clients must tolerate its absence. Both
//! `used` and `size` are therefore required to be known before anything is
//! emitted; `cost` is genuinely optional and is attached only when the
//! cumulative total is known in a single currency.
//!
//! ## Events with no `SessionUpdate` counterpart in either version
//!
//! - **`SessionStarted`** — the session's existence is established by
//!   `session/new` or `session/load`, a request/response pair, before any
//!   update can be sent. An update announcing it would arrive after the fact.
//! - **`TurnStarted`** — v1 has no turn concept in `session/update` at all,
//!   and v2's `StateUpdate` reports the agent's *working* state, which
//!   `session/prompt` being in flight already conveys.
//! - **`MeteringSelected`** — how a generation is billed is ego harness
//!   knowledge with no ACP concept.
//! - **Permission items** — permissions travel over
//!   `session/request_permission`, a request/response RPC pair the agent sends
//!   the client, not a `session/update` notification.
//! - **Question items** — questions travel over unstable form elicitation, a
//!   request/response RPC pair scoped to the session that asked, not as
//!   transcript chunks or tool-call updates. The durable question item stays
//!   inside ego: the answer arrives as the response to the very request that
//!   asked, so nothing is correlated by an id a host would have to hold.
//! - **Context checkpoints** — ACP has no checkpoint-author role or standard
//!   session-transition update. Omitting one preserves its low-authority
//!   context semantics instead of misreporting it as human or agent speech.
//! - **`Subagent` items** — no ACP 1.5.0 protocol concept.
//! - **`Error`** — a mid-turn error surfaces as the JSON-RPC error response to
//!   the `session/prompt` call, a different message shape (a response's error
//!   field, not a notification). Rendering it as an `AgentMessageChunk` would
//!   misrepresent an RPC-level fact as conversational content. A hook notice
//!   does not end the turn, so no RPC carries it: [`project_acp_updates_v1`]
//!   sends it live as a notice, as replay does.
//!
//! ## Notices are never message chunks
//!
//! V1 notices (cost anomalies, hook errors, replayed failures and execution
//! policy notices) go through `notice_v1`, a `session_info_update` carrying
//! `_meta["it.straus.ego/notice"]`. A notice in
//! `agent_message_chunk` is joined to the model's answer by any client that
//! reads the answer from those chunks (story 1202-c67e). v2 has a standard
//! `notice` update instead, built in `v2_notice`.
//!
//! ## v2 live state
//!
//! v2's standard updates (terminals, diffs, the background snapshot) need a
//! little state a public event does not carry. [`V2Live`] keeps it per
//! session and calls the per-family projections (`v2_notice`, `v2_plan`,
//! `v2_subagent`, `v2_tool`, `v2_terminal`).
//! - **`ProviderRetry`** — a live status, not transcript, and stateful: it
//!   must be cleared when the next attempt shows output or the turn ends.
//!   [`AcpSink`](crate::sink::AcpSink) owns that state and sends
//!   [`provider_retry_v1`] / [`provider_retry_cleared_v1`]; replay never
//!   shows a wait that ended long ago.
//! - **`TurnCompleted`, v1 only** — v1 turn completion rides the
//!   `session/prompt` response's `stop_reason`, never a `session/update`.
//!   v2 ends a turn with `state_update idle`, built from the run's settlement
//!   by [`idle_v2`], so `project_v2` maps this event to nothing as well.

use agent_client_protocol_schema::{IndexMap, v1, v2};
use ego_core::cost::Money;
use ego_core::event::domain::ExitReason;
use ego_core::event::id::ItemId;
use ego_core::generator::capabilities::ModelCapabilities;
use ego_core::public::{ItemKind, PublicEvent};
use ego_core::run::{DeniedBy, RunTermination};
use ego_core::session_lifecycle::ReplayFrame;
use ego_core::state::SessionState;
use std::path::PathBuf;

mod child;
mod notice;
mod tool;
mod turn_failure;
mod usage;
mod user_message;
mod v1_projection;
mod v2_live;
mod v2_notice;
mod v2_plan;
mod v2_projection;
mod v2_replay;
mod v2_session_info;
mod v2_subagent;
mod v2_terminal;
mod v2_tool;

pub use child::*;
pub use notice::*;
pub(crate) use tool::*;
pub(crate) use turn_failure::failure_kind;
pub use turn_failure::turn_failure_kind;
pub use usage::*;
pub use user_message::*;
pub use v1_projection::*;
pub use v2_live::*;
pub use v2_notice::*;
pub use v2_plan::*;
pub use v2_projection::*;
pub use v2_replay::*;
pub use v2_session_info::*;
pub use v2_subagent::*;
pub(crate) use v2_terminal::*;
pub(crate) use v2_tool::*;

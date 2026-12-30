# ACP v2 is canonical and v1 is a frozen projection

**Status:** accepted
**Date:** 2026-11-28
**Supersedes:** sections 6 and 7 of
the original ACP v1 negotiation decision.
Sections 1 to 5 of that record stay as history. The `negotiate` function of its
section 6.4 stays, with the new table below.

Plan: `plans/acp-v1-v2-standard.md`, Step 12. Story: 1222-91c4.

## Problem

The 2026-08-21 record configured one router arm, v1, because v2 was a draft
behind `unstable_protocol_v2`. Section 7 kept that state for M5 and made the
upstream release status the expiry condition.

On 2026-11-28 Boss decided that ACP follows the official standard and that ego
serves v1 and v2 (`AGENTS.md`, Product direction). Stories 1210 to 1220 moved
ego to `agent-client-protocol` 5.6.1 and schema 1.22.0, configured the v2 arm
and served the v2 turn model, resume and replay, updates, inputs, authentication
and the fork opt-in. The two-arm router contradicts section 6.2 ("we configure
v1 only") and section 7 ("v1 remains the only served protocol").

With two served versions, a feature can land on either one. Without a rule, each
new feature is built twice or drifts onto v1, which the hosts we target are
leaving.

## Decision

1. **ego serves v1 and v2 on every ACP transport.** The SDK protocol router has
   both arms. The negotiation table is:

   | The client asks for | We answer |
   |---|---|
   | `1` | `1` |
   | `2` or any higher integer | `2` |
   | `0` | refused with `-32022` and `data: {requested, supported: [1, 2]}` |

   `crates/ego-acp/src/negotiate.rs` holds the table as `SERVED` and
   `negotiate`; `tests/it/negotiate.rs` and `tests/it/initialize.rs` drive the
   same table through the real router.

2. **v2 is canonical.** New ACP behavior is designed on v2 types first. Where
   v2 has a standard form, ego uses it. Where it has none, ego uses ACP's own
   extension mechanism: `_meta` keys `it.straus.ego/<name>`, methods and enum
   values `_it.straus.ego/<name>`, and custom capabilities in `_meta`. Never
   add a bare `_meta.ego` key or an extension value without a leading underscore.

3. **v1 is a frozen projection.** v1 gets no new features, no new `_meta` keys,
   no new methods and no new capabilities. A v1 change is permitted only to fix
   a defect. The v1 wire is pinned by `crates/ego-acp-durable/tests/it/v1_frozen.rs`:
   the v1 `initialize` answer (`tests/golden/initialize_v1.json`) and a
   fingerprint of the v1 projection golden (`tests/golden/session_v1.jsonl`).
   A defect fix updates the golden, the fingerprint and this record in the same
   commit.

4. **Both versions support the upstream draft MCP-over-ACP transport.**

5. **V1 retirement criterion: both major editor hosts that embed ACP agents
   ship v2 clients.** Retirement removes the v1 arm, the v1 projections and
   `v1_frozen.rs`, and sets `SERVED` to v2 only. It adds no compatibility shim.

## Alternatives and trade-offs

- **v2 only at adoption.** Rejected to preserve support for existing v1 clients.
- **Grow both versions in parallel.** Rejected: it doubles every feature and
  its tests, and v1 is the version that is going away.
- **Answer 1 to a client that asks for 3 (the 2026-08-21 rule).** Rejected: that
  rule existed because v2 was a draft. Boss decided to follow the v2 standard,
  and the SDK router selects the highest configured arm at or below the ask.

## Failure semantics and ownership

The SDK router owns the selection and the `-32022` refusal. `ego-acp` (the
protocol kernel) owns `negotiate`, the router arms and the namespace helpers in
`ns.rs`; `ego-acp-durable` owns the projections and handlers for both versions.
A v1 golden change fails `v1_frozen` with a message that says v1 is frozen and
gets no new features.

## Consequences

- The [ACP deviation register](../integrations/acp-deviation-register.md) tracks the
  current namespaced surface and remaining gaps. The v2 lifecycle has since
  gained `session/close`, `session/delete`, and `session/set_config_option`.
  The [integration guide](../integrations/acp-extensions.md) records the
  current client contract.

## v1 defect fixes

Each entry changed the frozen v1 wire to fix a conformance defect, with the
golden in the same commit.

- 2026-12-29, story 1596-5d47: model options use the same explicit-effort and
  bound-account admission policy as model selection. First admission sends the
  existing standard `config_option_update` before generation, replacing the
  pre-run offer when its account becomes bound. This adds no capability, method,
  metadata key or projection variant; the initialize and projection goldens are
  unchanged. The real-CLI host contract covers the additional first-run update
  on both served versions.

- 2026-11-28, story 1225-14f2 (acp-tck ACP-AUTH-002): a v1 `initialize`
  advertises the `terminal` authentication method only when the client sets
  `clientCapabilities.auth.terminal`, as the v1 schema requires and v2 already
  did. `tests/golden/initialize_v1.json` (sent with `clientCapabilities: {}`)
  now has no terminal method.
- 2026-11-29, story 1231-2b81 (acp-tck ACP-LOAD-002, ACP-CLOSE-003,
  ACP-DELETE-002, ACP-ERROR-004): a v1 `session/load` streams the whole
  replay before it answers, as `session-setup.mdx` requires ("When all the
  conversation entries have been streamed to the Client, the Agent MUST
  respond"); `session/close` and `session/delete` of an unknown or malformed
  id answer the empty result, and `session/load` or `session/resume` of a
  malformed id or a deleted session answer `-32002` with `data.sessionId`, as
  the v1 `error.mdx`, `session-setup.mdx` and `session-delete.mdx` ask. No
  golden changed: neither golden covers replay order or unknown-id answers;
  `session_lifecycle.rs` pins them by requirement id.
- 2026-12-05, story 1325-cbff (Boss decision 8, remove compatibility layers
  for formats ego never shipped): the journal no longer records durable
  assistant deltas, so a v1 replay of `tests/golden/session_v1.jsonl` no
  longer contains the two `agent_message_chunk` lines that only those deltas
  produced. Live v1 streaming is unchanged. The golden lost those two lines
  and `v1_frozen.rs` carries the new fingerprint.
- 2026-12-20, story 1531-f243: exception for refused login refreshes. A v1
  `session/prompt` failure now reports `data.kind: auth_expired` instead of
  `usage`, with `data.provider` and, when assigned, `data.account` identifying
  the login. This lets a host distinguish a required login from other failures.
  The shared v1/v2 failure projection carries the fields; no frozen golden
  changed because neither golden covers a refused login refresh.

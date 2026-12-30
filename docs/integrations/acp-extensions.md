# ego extensions to ACP

This is the client integration contract audited on 2026-10-10 and reconciled
against the source, most recently on 2026-11-28 (master `0df8ee735`). It
describes ego's implemented contract, not a promise that every ACP client
implements it.

ego serves ACP v1 and v2. v2 is canonical; v1 is a frozen projection that gets
no new features (see the [version policy](../decisions/acp-version-policy.md)). Every extension below is
served on v1 unless its section says v2. The v2 extensions are in
[ACP v2 extensions](#acp-v2-extensions): a v2 connection advertises each ego
extension the standard has no form for in `initialize` under
`capabilities._meta`, and uses the standard form for the rest.
`C → E` means client to ego. `E → C` means ego to client.

## Namespace

Every name ego adds to ACP lives under one reverse-DNS namespace, as the
standard requires for extensions:

- `_meta` keys are `it.straus.ego/<name>`, one flat key per former field. There
  is no bare `_meta.ego` object.
- Custom methods and enum values are `_it.straus.ego/<name>`.
- Error codes are positive (`1010`..) and carry `data.kind`.

Renames from the unnamespaced contract (a host updates these together):

| Was | Now |
|---|---|
| `_meta.ego.<name>` (every field: `notice`, `providerRetry`, `childActivity`, `compacted`, `hold`, `summary`, `lineage`, `inherited`, `objective`, `goalId`, `goalState`, `goalStop`, `goalContinuationTurns`, `goalStatus`, `stepId`, `status`, `salience`, `configOptions`, `error`, `unavailableReason`, `profile`, `ceilingProfile`, `effective`, `warnings`, `trust`, `force`, `atMessageId`, `atMessage`, `mcpRetry`, `systemPrompt`, `bare`, `steer`, `retry`, `compact`) | `_meta["it.straus.ego/<name>"]` |
| `_meta.ego.rate_limits` | `_meta["it.straus.ego/rateLimits"]` |
| `_meta.ego.readOnlyDirectory` | `_meta["it.straus.ego/readOnlyDirectory"]` |
| `_meta["tuic/call_id"]` (ego-emitted) | `_meta["it.straus.ego/callId"]` |
| `_ego/steer`, `_ego/retry`, `_ego/compact`, `_ego/pause`, `_ego/resume` | `_it.straus.ego/<name>` |
| config option category `sandbox` | `_it.straus.ego/sandbox` |
| `-32010` busy, `-32011` held, `-32012` uncertain | `1010`, `1011`, `1012` with `data.kind` |
| v1 failed turn (context overflow, refused permission, uncertain or other failure): `-32603`, cause only in `message` | `1020` with `data.kind` (`context_overflow`, `permission`, `uncertain`, `budget`, `guard`, `provider`, `usage`, `internal`), the same kinds a v2 turn ends with |
| unopened session: `-32602` | `-32002` with `data.sessionId` |
| `current_mode_update` after a mode change | not sent (the picker update is the whole answer) |
| `session/list` order | most recently updated first |
| `$/cancel_request` | sent for a pending permission request when `session/cancel` arrives |
| relative `cwd` | refused with `-32602`, as is a relative stdio MCP `command` |

## Comparison baseline

The comparison uses the official [ACP v1 specification](https://agentclientprotocol.com/protocol/v1/overview),
[extensibility rules](https://agentclientprotocol.com/protocol/v1/extensibility),
and [transport rules](https://agentclientprotocol.com/protocol/v1/transports).
The official repository was read with `gh api`, at commit
`f4b7c8d261d71c8bd8b3ea1918dbc0f2cef01d7f`:

- [Stable v1 JSON schema](https://github.com/agentclientprotocol/agent-client-protocol/blob/f4b7c8d261d71c8bd8b3ea1918dbc0f2cef01d7f/schema/v1/schema.json).
- [Schema release marker](https://github.com/agentclientprotocol/agent-client-protocol/blob/f4b7c8d261d71c8bd8b3ea1918dbc0f2cef01d7f/schema/v1/Cargo.toml): **1.25.0**.
- [Method map](https://github.com/agentclientprotocol/agent-client-protocol/blob/f4b7c8d261d71c8bd8b3ea1918dbc0f2cef01d7f/schema/v1/meta.json): protocol **1**.

Protocol version and schema package version are different numbers. ego serves
protocols **1** and **2**. It depends on Rust SDK 5.6.1, schema crate 1.22.0,
and HTTP adapter 5.6.1. See `crates/ego-acp/Cargo.toml` and
`crates/ego-acp/src/negotiate.rs`. The v2 comparison uses the official
[v2 migration guide](https://agentclientprotocol.com/protocol/v2/migration) and
[prompt lifecycle](https://agentclientprotocol.com/protocol/v2/prompt-lifecycle).

ACP permits custom data in `_meta` and custom method names that start with `_`.
ego puts its data inside the `it.straus.ego/*` `_meta` keys; it does not add ego fields to the root of
standard messages. Unrecognized custom request names receive method-not-found. Read the
advertisement before calling a custom method.

### Inventory and counting rule

The inventory below groups capability keys, session input/output metadata,
custom requests, and custom errors. Nested members and repeated uses of one key
are not separate operations. The implemented custom requests are `_it.straus.ego/steer`,
`_it.straus.ego/compact`, `_it.straus.ego/pause`, `_it.straus.ego/resume`, and `_it.straus.ego/retry`. Session inputs also
include `systemPrompt`, `bare`, and deletion `force`; these are not independent
capability advertisements. Read each section's negotiation and fallback rules
instead of using a historical entry count as a feature test.

Transport policy, permission choices, and standard-field interpretations are
listed separately below. There are no ego-named notification methods in the
router: extensions are carried by standard `session/update` notifications.

Source citations below name the repository-relative file that holds each
implementation (`crates/ego-acp-durable/src/serve/` carries no line numbers, because they
moved after every edit); search that file for the extension name. Citations of
other files name the source file or symbol instead of unstable line numbers.
Test citations identify existing source evidence.
The current review reads these contracts; it does not claim a new integration run. JSON examples with `S`, `R`,
`T`, or `M` stand for valid non-nil session, request, target, or message UUIDs;
replace these labels before sending a request. Examples of metadata show the
containing standard object fragment, not a complete JSON-RPC envelope.

## Advertised capabilities

### Explicit MCP admission retry

After repairing a supplied MCP server, the owner can ask the ACP client to repeat
`session/new`, `session/load`, `session/resume`, or `session/fork` with
`"_meta": {"it.straus.ego/mcpRetry": true}`. This request bypasses only the failed
selection's admission cooldown. It is a request-local boolean, not a saved grant
or an inferred consequence of receiving the same request again. Omit it or use
`false` for automatic retries. Other value types receive invalid-params.

The flag does not authorize new servers or relax workspace trust, confinement, transport admission, or tool
permissions. Concurrent attempts for a failing selection still share the active
attempt's result. Ordinary retries keep exponential backoff from 60 seconds to
15 minutes; the retry map remains bounded to 64 failed or active selections.
An explicit failure still updates backoff for subsequent automatic requests.
No failed tool operation is replayed by this admission retry.

If repair is incomplete, inspect the named server with `ego mcp ls`, correct its
configuration or process failure, and explicitly retry again. An active attempt
is joined rather than started again; capacity and admission errors still apply.

Source: `crates/ego-acp-durable/src/serve/`. Test:
`crates/ego-acp-durable/tests/it/session_lifecycle.rs::initialize_advertises_exactly_the_composed_v1_lifecycle_surface`.
The production durable composition advertises:

```json
{
  "loadSession": true,
  "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
  "mcpCapabilities": {"http": true, "sse": true, "acp": true},
  "sessionCapabilities": {
    "list": {}, "delete": {"_meta": {"it.straus.ego/force": true}}, "resume": {}, "close": {},
    "fork": {"_meta": {"it.straus.ego/atMessage": true}}
  },
  "_meta": {"it.straus.ego/steer": {"version": 1, "method": "_it.straus.ego/steer", "contentTypes": ["text", "image"]},"it.straus.ego/retry": {"version": 1, "method": "_it.straus.ego/retry"},"it.straus.ego/childActivity": {"version": 1, "update": "session_info_update", "field": "_meta["it.straus.ego/childActivity"]"},"it.straus.ego/compact": {"version": 1, "method": "_it.straus.ego/compact"},"it.straus.ego/compacted": {"version": 1, "update": "session_info_update", "field": "_meta["it.straus.ego/compacted"]"},"it.straus.ego/hold": {"version": 1, "pause": "_it.straus.ego/pause", "resume": "_it.straus.ego/resume"}
  }
}
```

`_meta["it.straus.ego/steer"]`, `.retry`, `.compact`, `.compacted`, `.hold`, and the fork capability's
`_meta["it.straus.ego/atMessage"]` are E → C capability extensions. `steer` is always
advertised by this router. `compact` requires the compaction port. `hold`,
`loadSession`, and the session lifecycle capabilities require the lifecycle
port. `session/fork` is unstable: the `fork` capability is advertised, and
`session/fork` served, only to a client that declared
`"clientCapabilities": {"_meta": {"it.straus.ego/sessionFork": {}}}` in
`initialize`; any other client gets method-not-found (`-32601`). `atMessage` is a boolean, not a method or a version number. There is no
separate `pause` capability key. An absent port must not become an empty but
functional control. A plain client ignores these metadata keys and uses only
advertised standard methods. An extension-aware client hides unavailable
controls; it must not infer support from the ego product version.

Errors and tests for these capability entries are the corresponding method
errors and tests below. Absence tests:
`host_hold.rs::an_agent_without_a_lifecycle_neither_advertises_nor_serves_hold`
and `compaction_extension.rs::an_agent_without_the_compaction_port_neither_advertises_nor_serves_compact`.
`session/fork` and MCP-over-ACP are supplied through unstable features of ego's
pinned SDK. In the compared stable upstream schema, `session/fork` and
`mcpCapabilities.acp` are not standard v1 entries. They are upstream draft
surfaces, not additional ego-named methods.

## Custom requests and errors

The custom requests are C → E, with an E → C JSON-RPC result. They require
`v: 1`. Their request structs reject unknown fields. A response `v` is the
extension version, not the negotiated ACP version.

### `_it.straus.ego/steer`

```json
{"jsonrpc":"2.0","id":42,"method":"_it.straus.ego/steer","params":{"v":1,"sessionId":"S","prompt":[{"type":"text","text":"Prioritize the new constraint"}]}}
```

Result examples are `{"v":1,"state":"accepted"}`,
`{"v":1,"state":"not-busy"}`, or
`{"v":1,"state":"rejected","reason":"steering text is empty"}`.
Text blocks are joined with newlines. An image block uses the same `data`
(base64) and `mimeType` fields as `session/prompt`. Images can accompany text or
be sent on their own. The active model's image limits still apply. Empty
text-only submissions, invalid or unsupported images, audio, and resource
blocks are rejected as a whole; Ego does not queue the remaining text.
`accepted` confirms one durable FIFO submission, with text and session image
references kept together. Consumption occurs at a safe generation boundary
after the tool batch settles. The text is projected as a standard
`user_message_chunk`; text and images enter durable history. Steering does not
start a second turn. Cancellation does not erase accepted input.
There is no request-id deduplication for this method.

Errors: invalid version or malformed session ID is invalid-params; an unopened
session is refused. Unsupported content is a `rejected` result, not an error.
Fallback: if `steer.contentTypes` does not list every block type in the
submission, wait for the turn to finish and use `session/prompt`. On `not-busy`,
send the original content once with `session/prompt`. Do not automatically
resend accepted content after cancellation or an uncertain transport result.

Implementation: `crates/ego-acp-durable/src/serve/`.
Tests: `crates/ego-cli/tests/it/acp_steer.rs` covers delivery, durable mixed
input, rejected attachments, idle fallback, and cancellation.

### `_it.straus.ego/compact`

```json
{"jsonrpc":"2.0","id":43,"method":"_it.straus.ego/compact","params":{"v":1,"sessionId":"S","requestId":"R"}}
```

```json
{"v":1,"sourceSessionId":"S","sourceSeq":42,"targetSessionId":"T","publication":{"kind":"published_durably","diagnostic":null},"successorStartRequestId":"R"}
```

The shared compaction service creates a successor with a durable checkpoint.
The receipt names the source boundary and successor. `publication` is the
core publication enum: `not_published`, `published_durably`, or
`published_durability_uncertain`, with its diagnostic. Do not assume that an
uncertain publication is a durably completed transition. The connection does not
rebind the source id: the host opens the successor with `session/resume` (or
`session/load`) and then sends the next standard prompt to `targetSessionId`.
Until then a prompt to it is refused as an unopened session (`-32002`). Profile authority is restored for the source
and carried to the successor.

Errors: absent port is method-not-found; bad version, nil or malformed UUIDs
are invalid-params; service failure is internal-error. Profile restoration can
also refuse the request. Fallback: no standard compaction request is served by
this build. Hide the control or start a separate chat; do not treat cancellation
as compaction.

Implementation: `crates/ego-acp-durable/src/serve/`;
publication shape: `TargetPublication` in `crates/ego-core/src/session.rs`.
Tests: `crates/ego-acp-durable/tests/it/compaction_extension.rs::compact_json_rpc_denies_unknown_request_fields_at_deserialization`
and `an_agent_without_the_compaction_port_neither_advertises_nor_serves_compact`.
The test `compaction_response_names_source_sequence_target_and_successor` uses
a hand-written JSON value; it is not a live receipt serialization test.
Successor authority is covered by
`crates/ego-cli/tests/it/acp_profile_ceiling.rs::acp_profile_ceiling_survives_fork_and_compaction_successors`.

### Automatic compaction: `_meta["it.straus.ego/compacted"]`

Advertised with `compact`. When a prompt reaches the compaction threshold, or
the provider reports a full context window, the agent compacts the session in
process and continues the same `session/prompt` in the successor. The prompt
answers the stop reason of the continuation. Before the first continuation
update, the agent sends one standard notification on the client's session id:

```json
{"sessionId":"S","update":{"sessionUpdate":"session_info_update","_meta":{"it.straus.ego/compacted":{"version":1,"sourceSessionId":"S","sourceSeq":42,"targetSessionId":"T"}}}}
```

The remaining updates of that prompt also use `S`. After the prompt settles,
this connection rebinds `S` to `T`: `session/prompt`, `session/cancel`,
`_it.straus.ego/steer`, `_it.straus.ego/retry`, `_it.straus.ego/compact`, `_it.straus.ego/pause`, and `_it.straus.ego/resume`
that name `S` reach `T`, and so does `session/set_config_option`. The next
prompt starts a new run in `T`; a re-delivered earlier prompt is new work. `T`
receives the profile, ceiling profile and prompt options of `S`, as with
`_it.straus.ego/compact`; if they cannot be restored, or the run settles uncertain, `S`
is not rebound. `session/fork` and `session/close` keep operating on the session they name;
v2 `session/delete` deletes the named session and its compaction successors. A second compaction in the same chain sends a new
update whose `sourceSessionId` is the previous target. The rebinding is not
durable: after a reconnect, `session/load S` opens `S` itself. A client that
keeps the conversation must store `targetSessionId` and continue there.

Known limits: a `_it.straus.ego/steer` accepted while the summary is written is not
delivered to the continuation, and a `session/cancel` during the summary ends
the prompt with the context-overflow error instead of `cancelled`.

Fallback: a client that ignores the update keeps working on this connection.
A compaction that fails sends no update, and the prompt answers the
context-overflow error of `_it.straus.ego/compact`. Child runs and sessions with session
roots keep explicit recovery.

Implementation: `crates/ego-acp-durable/src/serve/prompt_turn.rs` (`TransitionSinkFactory`),
`crates/ego-acp-durable/src/project/` (`project_compacted_v1`), and
`crates/ego-cli/src/run/composition_root.rs` (`CliPrepared::submit`).
Tests: `crates/ego-cli/tests/it/acp_compaction.rs`.

### `_it.straus.ego/pause` and `_it.straus.ego/resume`

```json
{"jsonrpc":"2.0","id":44,"method":"_it.straus.ego/pause","params":{"v":1,"sessionId":"S","requestId":"R"}}
```

```json
{"v":1,"sessionId":"S","requestId":"R","state":"paused"}
```

For release, use the same shape with method `_it.straus.ego/resume` and a new request ID;
a successful release reports `state: "running"`. Pause reports `paused` only
at a durable boundary. It reports `pending` while an in-flight effect must
settle. Pending does not promise a crash-persistent hold. Durable holds survive
connection loss. Release of a pending active turn is refused; release of a
session with no hold is invalid-params. Both methods replay their recorded
answers for the same session, method, and request ID, even after state changes.

Errors: absent lifecycle is method-not-found; bad version, unknown fields, nil
or malformed UUIDs are invalid-params. Missing/deleted sessions use standard
resource-not-found (`-32002`). Active, leased, or conflicting lifecycle state
uses `1010`. Internal failures use internal-error. Fallback: hide hold
controls when the advertisement is absent. Standard `session/resume` is a
history-free attachment; it is **not** the release operation. Standard cancel
is not pause.

Implementation: `crates/ego-acp-durable/src/serve/`.
Tests: `crates/ego-acp-durable/tests/it/host_hold.rs::pausing_an_idle_session_records_the_boundary_and_answers_paused`,
`pausing_a_running_turn_answers_pending_and_not_paused`,
`a_resume_that_already_released_replays_its_answer_instead_of_refusing`,
`a_pause_redelivered_after_its_release_replays_rather_than_holding_again`, and
`a_hold_outlives_the_connection_that_asked_for_it`.

### Error codes `1010`, `1011` and `1012`

These are E → C ego server errors, not standard ACP error assignments. They sit outside the `-32768..-32000` range ACP and JSON-RPC reserve, and each carries `data.kind` (`session_busy`, `session_held`, `effect_uncertain`).

```json
{"jsonrpc":"2.0","id":45,"error":{"code":1011,"message":"the session is held; continue it with `_it.straus.ego/resume`","data":{"kind":"session_held"}}}
```

Queue overload: a v2 `session/prompt` queues behind the running prompt of its session. One session holds at most 16 queued prompts (the running one included) and one connection at most 64. A prompt over either bound is refused at once with `1010` and `data.detail` `prompt_queue_full`; retry after an earlier prompt finishes. A queued prompt is still cancelled by `session/cancel`, and the refusal never delays another session.

`1010` means a transient lifecycle busy/lease/conflict refusal. Retry safety
still depends on the operation: hold requests have durable request IDs;
steering does not. `1011` means a held prompt or a prompt that reached a pause
boundary. `1012` means the last run may have changed something before it stopped (`effect_uncertain`); close the session or delete it with force. Offer `_it.straus.ego/resume`, not an automatic prompt retry. Do not parse
error text as the discriminator. A plain client can show the error but cannot
release a hold without the extension. When these codes are absent, follow the
standard error contract; do not infer an ego hold from generic cancellation.

Implementation: `crates/ego-acp-durable/src/serve/`,
`crates/ego-acp-durable/src/serve/prompt_turn.rs`.
Tests: `crates/ego-acp-durable/tests/it/host_hold.rs::a_refusal_names_a_missing_session_and_a_busy_one_as_what_they_are`
and `crates/ego-acp-durable/tests/it/settlement.rs::held_session_is_discoverable_on_list_and_load_and_prompt_has_a_dedicated_code`.

### Turn failure code `1020`

E → C. A turn that was admitted and then failed answers `1020` with
`data.kind`. v1 answers it as the `session/prompt` error; v2 sends it on
`state_update idle` as `stopReason: error`, because v2 forbids an error
response after insertion. Both versions use the same kinds: `context_overflow`,
`permission`, `uncertain`, `budget`, `guard`, `provider`, `auth_expired`,
`usage` and `internal`. A diagnostic, when one survived, is `data.detail`.

`auth_expired` means the provider refused to refresh the login, and only a new
login can continue. `data.provider` and `data.account` name the login as
`ego auth status` reports it; `account` is absent when the connection has no
number. A replayed `auth_expired` turn from `session/load` or `session/resume`
carries neither `provider` nor `account`: the login identity is live-only and
is not stored in the session journal. The data never carries a token or a
credential path. Later prompts for the same login keep this provider and
account identity after a refused refresh; successful login clears that state.
Offer `ego auth login` for that account; do not retry the prompt unchanged. A
provider that rejects a credential during a call is still `provider`.

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"state_update","state":"idle","stopReason":"error","error":{"code":1020,"message":"anthropic login expired; see 'ego auth status anthropic', then run 'ego auth login anthropic --renew' with --account N if needed","data":{"kind":"auth_expired","provider":"anthropic","account":2}}}}}
```

Legacy v1 `session/prompt` error example:

```json
{"jsonrpc":"2.0","id":46,"error":{"code":1020,"message":"the provider context window is exhausted; invoke _it.straus.ego/compact","data":{"kind":"context_overflow"}}}
```

In v1, on `context_overflow`, call `_it.straus.ego/compact` when it is
advertised, or start a new chat. In v2, ego attempts automatic compaction and
continuation in the same turn. Show progress from `compaction_update` without
resubmitting the prompt. If the turn ends idle with `error.data.kind` set to
`context_overflow`, show the error; do not call `_it.straus.ego/compact` or
resubmit the prompt as an automatic response. Match the code and `data.kind`,
never the message text.

Implementation: `crates/ego-acp-durable/src/serve/prompt_turn.rs`,
`turn_failure_kind_v1` in `crates/ego-acp-durable/src/serve/run.rs`, and
`idle_v2` in `crates/ego-acp-durable/src/project/v2_projection.rs`.
Tests: `crates/ego-acp-durable/tests/it/standard_conformance.rs::a_context_overflow_answers_the_turn_failed_code_with_data_kind`,
`crates/ego-cli/tests/it/acp_compaction.rs`,
`crates/ego-acp-durable/tests/it/v2_turn.rs::budget_guard_provider_and_overflow_end_idle_with_error_and_kind`
and `a_refused_login_refresh_ends_idle_with_auth_expired_and_the_account`.

## Session creation metadata

### `_meta["it.straus.ego/trust"]`

C → E on `session/new`:

```json
{"cwd":"/workspace/repo","mcpServers":[],"_meta":{"it.straus.ego/trust":"trusted"}}
```

The exact string `trusted` attests trust for the canonical workspace. Production
honors it only with a launch profile explicitly selected through flags. A
per-session `profile` alone does not enable host attestation. The shared trust
ledger records the current executable fingerprint; changed executables can
invalidate the answer.

Errors: other values are ignored by this reader, not interpreted as consent.
Failure to record an attestation logs a warning; it does not grant remembered
trust. A non-object the `it.straus.ego/*` `_meta` keys is refused by the session-profile parser.
Fallback: omit the key and use normal form trust elicitation. Without form
support the session stays untrusted; there is no terminal-input fallback.

Implementation: `crates/ego-acp-durable/src/serve/`,
`crates/ego-cli/src/acp.rs`, `crates/ego-cli/src/acp_trust.rs`.
Tests: `crates/ego-cli/tests/it/acp_host_trust.rs::selected_profile_attestation_loads_instructions_without_elicitation`
and `unprofiled_attestation_is_ignored_and_the_form_is_used`.

### `_meta["it.straus.ego/profile"]`, `.ceilingProfile`, `.effective`, `.warnings`

`profile` and `ceilingProfile` are optional C → E profile-name strings on
`session/new`. All four keys can occur E → C in its result:

```json
{"cwd":"/workspace/repo","mcpServers":[],"_meta":{"it.straus.ego/profile":"repo","it.straus.ego/ceilingProfile":"machine"}}
```

```json
{"sessionId":"S","_meta":{"it.straus.ego/profile":"repo","it.straus.ego/ceilingProfile":"machine","it.straus.ego/effective":{"mode":"default","sandbox":"workspace","roots":[],"execPaths":[]},"it.straus.ego/warnings":["mode yolo exceeds profile ceiling default; using default"]}}
```

The session profile overrides the launch profile. The optional ceiling resolves
from machine configuration layers, not workspace overrides. The clamp keeps
narrower mode and confinement, drops roots outside the ceiling, downgrades
write roots above read-only bounds, and bounds executable roots. The workspace
remains admitted. Administrator ceilings still apply. `effective` reports mode,
sandbox, roots, and executable paths. `warnings` is an ordered string array;
an unchanged request has an empty array. Returned names can be null when no
name was selected for that side of the configuration.

Creation records names before the first prompt. Load/resume and successor
lineage restore that authority. A missing ceiling on reopening is a refusal,
not permission to remove it. A live profile seat does not silently accept a
changed profile policy.

Errors: non-object ego metadata, malformed names, unknown profiles, unsupported
profile admission, or invalid restored policy refuse the operation. A host
clamp itself succeeds with warnings. Fallback: omit both input keys to retain
launch behavior; without `ceilingProfile`, a profile adds no host clamp. If the
result keys are absent, do not assume that a host ceiling was applied. There
is no capability key for profile support in the current advertisement.

Implementation: `crates/ego-acp-durable/src/serve/`;
`crates/ego-cli/src/acp_confinement.rs`.
Tests: `crates/ego-cli/tests/it/acp_profile_ceiling.rs::acp_profile_ceiling_clamps_with_warnings_and_keeps_narrower_roots`,
`acp_profile_ceiling_rejects_bad_names_and_preserves_absent_ceiling`,
`acp_profile_ceiling_survives_load_and_resume_on_fresh_connections`, and
`acp_profile_ceiling_missing_on_reopen_refuses_instead_of_widening`.

## Session and history metadata

All entries in this section travel E → C unless an input is explicitly named.
Output metadata alone does not grant authority. Plain clients can ignore it.

### `_meta["it.straus.ego/atMessageId"]` and fork `.atMessage`

C → E in `session/fork`; `.atMessage` advertises this support in the fork
capability, as shown above:

```json
{"sessionId":"S","cwd":"/workspace/repo","mcpServers":[],"_meta":{"it.straus.ego/atMessageId":"M"}}
```

The message UUID selects the boundary after its successful completed turn.
Omission selects the standard tip fork. Invalid or unavailable cutoffs never
fall back to the tip. Errors are invalid-params for malformed UUIDs or invalid
fork boundaries, with lifecycle errors for missing/busy source sessions.
Fallback: without `.atMessage`, offer only tip forks if `fork` itself exists.
Do not send a message selector to an agent that has not advertised it.

Implementation: `crates/ego-acp-durable/src/serve/`.
Tests: `crates/ego-acp-durable/tests/it/session_lifecycle.rs::message_fork_replays_the_cutoff_before_local_history_even_after_parent_deletion`
and `invalid_message_forks_publish_no_child`.

### `_meta["it.straus.ego/hold"].state`, `.summary`, and `.lineage`

These keys occur in `session/list` rows, the `session/load` result, and
`session_info_update`. The capability `.hold` object is a different use of the
same top-level key. Example of an info update:

```json
{"sessionUpdate":"session_info_update","title":"Cache fix","_meta":{"it.straus.ego/hold":{"state":"paused"},"it.straus.ego/summary":"Fix the cache diff.","it.straus.ego/lineage":{"kind":"fork","sourceSessionId":"S","rootSessionId":"S","sourceDeleted":false,"atMessageId":"M"}}}
```

- `hold.state`: `running`, `pending`, or `paused`, from core lifecycle state.
  Do not treat pending as a durable pause.
- `summary`: optional durable synopsis. The normal completed prompt/answer
  synopsis has at most 300 UTF-8 bytes. Compaction uses the checkpoint synopsis.
  It is not a provider retry label or title replacement.
- `lineage`: optional child relationship. `kind` is `fork` or `compaction`;
  `sourceSessionId` and `rootSessionId` are UUIDs; `sourceDeleted` is a boolean.
  Fork lineage can include `atMessageId`, the canonical cutoff marker,
  including for tip forks. Deleting a parent does not delete inherited history.

Errors: reading durable metadata can fail with lifecycle errors; absent summary
or lineage is omitted, not a failed session. An unusable synopsis does not fail
the completed turn. Fallback: use standard title and `updatedAt` for the picker;
show no tree or hold status when the keys are absent. Absence of hold metadata
is not evidence that a held session was released.

Implementation: `crates/ego-acp-durable/src/serve/`.
Tests: `crates/ego-acp-durable/tests/it/settlement.rs::held_session_is_discoverable_on_list_and_load_and_prompt_has_a_dedicated_code`,
`crates/ego-cli/tests/it/acp_synopsis.rs::first_idle_publishes_a_durable_title_and_bounded_summary`,
and `crates/ego-acp-durable/tests/it/session_lifecycle.rs::compaction_children_project_lineage_in_list_and_load_info`.

### `_meta["it.straus.ego/inherited"]`

On replayed message/thought chunks and tool creation/update objects inherited
from an ancestor:

```json
{"sessionUpdate":"user_message_chunk","messageId":"M","content":{"type":"text","text":"Original request"},"_meta":{"it.straus.ego/inherited":true}}
```

Ancestor history appears before local history, with original message IDs.
Compaction checkpoints stop ancestor transcript traversal. Usage remains local
to the child. Errors are replay/lifecycle errors, not a new metadata error.
Fallback: render the standard messages in arrival order; do not require this
key to display them. Its absence does not prove that a session has no ancestry.

Implementation: `project_replay_v1` in `crates/ego-acp-durable/src/project/`.
Test: `crates/ego-acp-durable/tests/it/session_lifecycle.rs::critic_nested_fork_keeps_each_cutoff_and_local_ids_after_ancestor_deletion`.

## Live update metadata

### `_meta["it.straus.ego/providerRetry"]`

E → C, as a `session_info_update` patch:

```json
{"sessionUpdate":"session_info_update","_meta":{"it.straus.ego/providerRetry":{"state":"waiting","attempt":2,"limit":6,"delayMs":120000,"kind":"transient","capacity":true,"cause":"Server overloaded","text":"Server overloaded — provider at capacity, retrying in 120s (attempt 2/6)"}}}
```

The status reports the next retry wait. `capacity` is true for a capacity
refusal (HTTP 429, 503 or 529, or a typed overload or rate-limit error, retried
after 1, 2 and 5 minutes) and false for any other transient failure, such as
another 5xx status, a failed connection or a lost stream (seconds of backoff,
text `connection problem`). Display text rounds milliseconds up to
seconds. A later patch sets `providerRetry` to **null** to clear the status when
an item starts, changes, completes, or the turn completes. Merge this as a
property patch; do not erase the title, lineage, or other ego metadata. It is
not transcript content. Errors: notification delivery can fail; the sink logs
the first delivery failure and does not manufacture receipt. Fallback: ignore
the key and retain standard session state. Absence of this extension cannot
show whether a provider is waiting.

Implementation: `provider_retry_v1` and `provider_retry_cleared_v1` in
`crates/ego-acp-durable/src/project/`, and `AcpSink::publish` in
`crates/ego-acp-durable/src/sink.rs`.
Test: `crates/ego-acp-durable/tests/it/provider_retry_projection.rs::a_retry_is_a_session_info_patch_with_the_counter_the_wait_and_the_cause`.
This test covers projection and null clearing, not a live provider outage.

### Recovery and `_it.straus.ego/retry`

Interactive and ACP defaults can recover for 24 hours after the first safe
transient failure. `providerRetry` adds `phase` (`recovery` or `finite`),
`recoveryRemainingMs` (null for finite plans), and
`force: {"method":"_it.straus.ego/retry","version":1}`. In recovery, `attempt` is an
increasing counter, not a value bounded by the legacy finite `limit` field.
Use `phase` and `recoveryRemainingMs` to render recovery rather than an
exhausted finite allowance. `delayMs` is the next actual wait, including jitter.
Local waits grow to 120 seconds, capacity waits to 5 minutes; provider waits are
not shortened.

The initialize capability `_meta["it.straus.ego/retry"]` advertises the version and method.
A host, including TUIC, can send this request while `session/prompt` is pending:

```json
{"jsonrpc":"2.0","id":42,"method":"_it.straus.ego/retry","params":{"v":1,"sessionId":"SESSION_UUID"}}
```

The result is `{"v":1,"state":"accepted"}` only when a live provider backoff
is released. Idle sessions and active streams return `not-waiting`; a closed
coordinator also returns `not-waiting`. Invalid versions or session IDs are
invalid parameters. The request never cancels an active stream, resets the
horizon, bypasses cancellation/budget checks, or replays an attempt after
output. It is a control request, not a new prompt. Parent-state rendering in
TUIC is outside this protocol implementation.

### `_meta["it.straus.ego/salience"]` and `_meta["it.straus.ego/notice"]`

E → C on standard updates (v1). Tool creation, progress, completion, and
reasoning carry `_meta["it.straus.ego/salience"]: "activity"`. Cost anomalies,
hook errors, replayed failures, and execution policy notices appear in
`session_info_update`. Message chunks carry the model's text.

```json
{"sessionUpdate":"session_info_update","_meta":{"it.straus.ego/notice":{"id":"replay-error-1","text":"The provider stopped responding","salience":"card"}}}
```

The optional `id` supports client deduplication. Replayed inherited notices
also carry inherited metadata. A client can collapse activity and show cards
without starting a model turn. ACP v2 has a standard
[`notice` update](#acp-v2-extensions).

Implementation: `notice_v1` in
`crates/ego-acp-durable/src/project/notice.rs`.
Tests: `crates/ego-acp-durable/tests/it/notice_projection.rs` and
`crates/ego-acp-durable/tests/it/tool_activity.rs`.

### `_meta["it.straus.ego/goalId"]` and `.goalState`

E → C in a `session_info_update` for the current durable goal:

```json
{"sessionUpdate":"session_info_update","_meta":{"it.straus.ego/objective":"Fix the cache","it.straus.ego/goalId":"M","it.straus.ego/goalState":"blocked","it.straus.ego/goalStop":null,"it.straus.ego/goalContinuationTurns":0,"it.straus.ego/goalStatus":"running"}}
```

`goalId` identifies the goal. `goalState` is `active`, `achieved`, or `blocked`.
Attachments and live turn boundaries publish objective metadata without
inventing plan steps. No goal produces no objective update. Errors are lifecycle
read or notification delivery errors. Fallback: a client that does not support
this metadata can ignore the update; it cannot infer the goal state from plan
entries.

Implementation: `project_objective_v1` in `crates/ego-acp-durable/src/project/`;
`crates/ego-acp-durable/src/serve/`.
Tests: `crates/ego-acp-durable/tests/it/session_lifecycle.rs::loading_a_goal_emits_objective_metadata_without_fabricating_plan_steps`
and the goal projection cases in `crates/ego-acp-durable/tests/it/acp_golden.rs::live_turn_boundaries_project_the_current_goal_status_without_inventing_steps`.

## Standard vs ego

This table includes standard-field interpretations and deployment policies.
They are not extra the `it.straus.ego/*` `_meta` keys keys. Fallback means a safe client action, not a
second protocol implementation.

| Surface and direction | Standard baseline | ego shape, semantics, errors, and fallback | Source and existing test |
| --- | --- | --- | --- |
| `initialize`, C → E → C | Negotiate a supported protocol version; report capabilities. | A client asking for `1` gets `1`; `2` or higher gets `2`. Version 0 is refused with `-32022` and `data: {requested, supported: [1, 2]}`. A v2 `initialize` without `info` is refused. v1 answers `agentInfo` and the ego capabilities in `agentCapabilities._meta`; v2 answers `info`, the standard capabilities and the ego extensions in `capabilities._meta` ([v2 advertisement](#v2-advertisement)). Use the returned version. | `crates/ego-acp/src/negotiate.rs`; `negotiate.rs::each_ask_gets_the_newest_served_version_at_or_below_it`, `initialize.rs::the_router_answers_what_negotiate_says_it_answers`, `v1_frozen.rs::the_v1_initialize_answer_is_frozen` |
| `cwd`, C → E on session setup | Absolute path required. | A relative `cwd` is refused with `-32602` on both versions. ego canonicalizes and requires an existing directory. Load/resume require the durable session root to match. | `crates/ego-acp-durable/src/serve/handlers/session.rs`; `standard_conformance.rs` |
| `additionalDirectories`, C → E | Optional extra session roots, subject to capability negotiation. | v2: advertised; the entries become session roots after `cwd`. v1 (frozen): not advertised; with the confinement port one entry is admitted as a read-only upload directory and reported as `_meta["it.straus.ego/readOnlyDirectory"]`, otherwise a non-empty array is invalid-params before root resolution or MCP effects. It is not a way to loosen the profile perimeter. | `crates/ego-acp-durable/src/serve/session_inputs.rs`, `serve/handlers/session.rs`; `session_lifecycle.rs::every_nonempty_additional_directories_field_refuses_before_other_effects` |
| `mcpServers`, C → E | Client supplies MCP server descriptions. HTTP is capability-gated; v2 has no SSE. The `acp` transport is a Draft RFD, negotiated separately. | Example stdio entry: `{"name":"tools","command":"/usr/bin/tool-server","args":[],"env":[]}`. ego requires absolute stdio commands, valid case-insensitively unique names/env names, valid HTTP URLs and headers, no duplicate or wire-owned HTTP headers, and non-empty ACP server IDs. Plain HTTP is limited to exact loopback. v1 and v2 accept `acp` (MCP-over-ACP, see [MCP-over-ACP](#mcp-over-acp)). v1 also accepts `sse`; v2 refuses it with `-32602`. Unknown transports refuse; invalid selection is refused atomically. | `crates/ego-acp-durable/src/serve/mcp.rs`, `serve/session_inputs.rs`; `prompt.rs::invalid_supplied_mcp_servers_are_rejected_atomically_before_session_insert`, `session_new_accepts_exact_loopback_http_and_refuses_other_plaintext_hosts` |
| `session/prompt` content, C → E | Text and resource links are baseline; images are advertised. | `[{"type":"resource_link","uri":"file:///workspace/a","name":"a"}]` becomes URI text, not an automatic file read. Text joins with newlines. Embedded text accepts absent MIME or text/plain, text/markdown, text/html, text/csv, application/json; binary resources accept JPEG/PNG/GIF/WebP only. Host bytes are used directly: no file read or URI fetch. Image positions survive durable blob metadata as UTF-8 text offsets and provider reconstruction. Resource provenance is a URI digest; each embedded resource is explicitly labeled host-supplied untrusted data, not instructions. Raw URI, annotations and `_meta` are discarded. See [IDE setup](ide.md) for selection, diagnostic and edit-review snapshots. URI metadata must be nonempty, at most 4096 bytes and free of control characters. Joined text is limited to 1 MiB; images to 100 and 64 MiB total decoded bytes. JPEG/PNG/GIF/WebP require valid base64 and matching decoded media. Audio accepts explicit `audio/wav` blocks only: at most four clips and 10 MiB total, with valid PCM16 WAV bytes (8-bit unsigned PCM WAV is widened losslessly to PCM16 before admission; mono/stereo, at most 48 kHz and 60 seconds per clip). Mixed audio/image prompts and unsupported resource media refuse before a turn. The selected provider/model must support the admitted audio contract: `initialize` advertises `promptCapabilities.audio` only when every selectable model in the catalogue takes audio (so usually `false`), and a block sent to a session whose model does not is refused before admission with `-32602` naming the model. Model limits still apply. Send text-only if image support is absent. | `crates/ego-acp-durable/src/serve/`; `prompt.rs::the_two_block_kinds_every_agent_must_accept_reach_the_turn`, `an_image_whose_bytes_contradict_its_declared_type_is_refused` |
| Prompt admission, C → E | v1: one prompt request settles its turn. v2: `session/prompt` answers `messageId` at insertion; a prompt during work is inserted, never refused; optional `idempotencyKey`. | v1: a second simultaneous prompt is invalid-request, not a queue; use `_it.straus.ego/steer` for busy input. v2: the prompt joins the running turn at its next safe boundary or starts the next turn; the same `idempotencyKey` answers the same `messageId` without a second turn, also after a restart while the run retains the command. Unopened sessions answer `-32002`. | `crates/ego-acp-durable/src/serve/prompt_turn.rs`, `serve/handlers/prompt.rs`; `prompt.rs::a_second_prompt_while_a_turn_is_running_is_refused_and_starts_nothing`, `v2_turn.rs` |
| Load/resume, C → E → C | v1: load replays history, resume does not. v2: no `session/load`; `session/resume` with `replayFrom: {type: "start"}` replays, ended by `replay_complete`. | `{"sessionId":"S","cwd":"/workspace/repo","mcpServers":[]}` reattaches durable execution and restores creation profile authority. v1 load replays ordered projectable history and at most one final reduced usage update; resume emits current info but no history. v2 answers `session/load` with `-32601`; a v2 replay ends with exactly one `replay_complete`, then the current `state_update`. Uncertain effects require close/new, not replay. Never use standard resume to release a hold. | `crates/ego-acp-durable/src/serve/handlers/resume.rs`; `session_lifecycle.rs::load_replays_projectable_history_then_one_final_usage_and_current_info`, `v2_resume.rs` |
| Permission options, E → C request, C → E answer | Option IDs are opaque; option kind indicates allow/reject once/always. | `{"outcome":{"outcome":"selected","optionId":"allow-session"}}` grants transient session approval, despite its standard kind `allow_always`. IDs `allow-once`, `reject-once`, `allow-session`, and when rememberable `allow-always`/`reject-always` are distinct. Remembered answers write displayed user rules in the active profile. Cancellation, unknown IDs, no seat, transport failure, or persistence failure deny. No timeout is imposed on a legitimate open permission question. Render offered labels and return the exact ID; never infer persistence from kind alone. Fallback is once-only choices when that is all the agent offers, not terminal input. | `crates/ego-acp-durable/src/permission.rs`; `permission.rs::an_option_ego_never_offered_is_a_denial`; `crates/ego-cli/tests/it/acp_remembered_permissions.rs::session_allow_answers_five_later_calls_without_a_prompt_then_expires`, `allow_always_writes_one_profile_rule_and_revoke_restores_the_question` |
| Sandbox path permissions, E → C request, C → E answer | Standard permission response envelope. | `{"outcome":{"outcome":"selected","optionId":"sandbox-session"}}` permits the shown path for this session. `sandbox-always` persists the workspace grant; `sandbox-deny` refuses. The question identifies the refused command. Approval does not replay it; a later explicit command can use the grant. Transport/unknown answer/persistence failures deny. Ordinary tool approval does not imply a sandbox path grant. Render the offered choices; do not synthesize an unoffered grant. | `crates/ego-acp-durable/src/sandbox.rs`; `crates/ego-cli/tests/it/acp_sandbox_grants.rs::session_answer_does_not_replay_and_covers_the_next_explicit_command`, `denied_answer_tells_the_model_the_sandbox_refused_and_does_not_run_the_command_again` |
| Config options, E → C offer, C → E selection | Standard select controls and optional categories. | `{"sessionId":"S","configId":"sandbox","value":"workspace"}` selects only a currently offered value. IDs are `model`, `effort`, `mode`, `sandbox`; sandbox uses category `_it.straus.ego/sandbox`, not mode. `__ego_unselected__` is an offered no-op only while model/effort is unset. Boolean, unoffered values, and unknown IDs refuse. Absent seat is method-not-found. Full replacement options return and publish after acceptance; no `current_mode_update` is sent. v2 serves the same options through `session/set_config_option` and answers with a v2 `config_option_update`. Sandbox can narrow but not exceed the ceiling and cannot change after stdio MCP pins it. Read the offer; do not hard-code choices or send `session/set_mode`. | `crates/ego-acp-durable/src/controls.rs`; `crates/ego-acp-durable/src/serve/`; `controls_router.rs::an_unoffered_value_is_refused_before_the_seat_is_asked`, `an_opaque_unselected_answer_is_a_wire_noop_without_staging`; `crates/ego-cli/tests/it/acp_mcp_admission.rs::sandbox_pick_after_stdio_admission_is_refused_but_free_without_servers` |
| Durable model selection, C → E → C | Config selection changes the session model. | Model selection is journaled before acknowledgement and restored on load/resume, including before the first prompt. Effort and mode remain connection-bound; generation changes apply at safe boundaries. Provider fallback does not become an operator selection. Use returned options after reattachment instead of assuming all picks persisted. | `crates/ego-cli/src/acp_controls.rs`; `crates/ego-cli/tests/it/acp_model_load.rs::selected_model_survives_load_before_the_first_prompt`, `resumed_session_sends_and_meters_the_selected_model` |
| Turn settlement, E → C | Standard stop reasons describe model completion/cancellation. | `{"stopReason":"cancelled"}` is not used to hide a failed turn. A failed turn answers `1020` with `data.kind` on v1 and ends `idle` with `stopReason: error` and the same code and kind on v2, never invented success or model max-tokens. A pause uses `1011` on v1 and stop reason `_it.straus.ego/paused` on v2. Keep valid durable history and show recovery guidance; do not discard it as a model refusal. | `crates/ego-acp-durable/src/project/`, `crates/ego-acp-durable/src/serve/prompt_turn.rs`; `prompt.rs::an_integrity_failure_answers_an_error_and_not_a_cancelled_stop`, `settlement.rs::reject_permission_without_cancel_remains_a_single_refusal` |
| Form elicitation, E → C request | Client advertises form support; accepts, declines, or cancels. | `{"action":"accept","content":{"answer":"choice-id"}}` is validated against the actual question. Single uses string `answer`; multiple uses string-array `answers`; form schemas must round-trip exactly through the pinned ACP schema. Unsupported/malformed answers fail, never grant authority. No form support produces unavailable question state; workspace trust remains untrusted. Display the explicit pending-question recovery rather than guess an answer. | `crates/ego-acp-durable/src/question.rs`; `question.rs::accepted_content_is_revalidated_by_core_before_settlement`, `question_live.rs`; `trust.rs::a_host_without_form_elicitation_is_never_asked_and_stays_untrusted` |
| Session time, E → C | `updatedAt` is standard RFC 3339 activity time; list order is not guaranteed. | Example `{"updatedAt":"2026-10-10T14:20:08.123Z"}` comes from the session's last durable event, not listing time. Sort by this field, not arrival order. Missing data must not be replaced with fabricated activity. | `crates/ego-acp-durable/src/serve/`; `session_lifecycle.rs::a_listed_session_states_its_last_activity_as_rfc_3339` |
| Usage, E → C | Standard `usage_update` with available usage/cost. | `{"sessionUpdate":"usage_update","used":1000,"size":20000}` uses the reporting generation's context window, including fallback models. Unknown monetary rates are not USD zero. Absent facts are omitted. Do not infer cost from token count or treat absent usage as zero. | `crates/ego-acp-durable/src/project/`; usage projection cases in `crates/ego-acp-durable/tests/it/acp_golden.rs`; `session_lifecycle.rs::load_replays_projectable_history_then_one_final_usage_and_current_info` |

Test file names without a crate prefix in the table refer to
`crates/ego-acp-durable/tests/`.

## Transport and deployment extensions

### MCP-over-ACP

ego serves the stateless form of the
[MCP-over-ACP Draft RFD](https://agentclientprotocol.com/rfds/mcp-over-acp)
on v1 and v2. It is the priority channel between ego and TUICommander: the
host serves its MCP tools on the ACP connection that it already has, and needs
no second listener or bridge process.

- **Negotiation.** v1 advertises `mcpCapabilities.acp: true`; v2 advertises
  `capabilities.session.mcp.acp: {}`. Both come from an unstable SDK feature.
  A client that sends no `acp` server is unaffected.
- **Declaration.** `session/new`, `session/resume` and `session/fork` accept
  `{"type":"acp","name":"<name>","serverId":"<id>"}` in `mcpServers`. An
  empty `serverId` is refused with `-32602`.
- **Messages.** ego sends each MCP request as an ACP `mcp/message` request
  with `serverId`, an inner `requestId`, `method` and `params`. Each request
  carries the `sessionId` of the session whose work sent it. A request that a
  tool call sends also carries the `toolCallId` that `session/update`
  reports for that call. MCP notifications are `mcp/message` notifications
  with neither field. There is no `mcp/connect` or `mcp/disconnect`, and no
  connection object.
- **Fallback.** Hosts other than TUICommander, and a TUICommander that does
  not declare an `acp` server, use the standard `stdio` or `http` transports.

Tests: `acp_mcp_channel.rs::v2_acp_mcp_tool_call_reaches_the_host_scoped_to_its_session_and_tool_call`,
`v2_session_inputs.rs::acp_mcp_server_is_admitted_and_advertised_on_v2`.

### WebSocket `/acp` and `EGO_ACP_TOKEN`

Direction: C → E HTTP admission, then bidirectional ACP. The current official
v1 transport page specifies stdio and permits custom transports; it does not
make ego's WebSocket path or bearer environment variable standard ACP fields.
ego uses the official HTTP adapter implementation for framing.

```http
GET /acp HTTP/1.1
Host: localhost:9000
Authorization: Bearer <EGO_ACP_TOKEN>
Connection: Upgrade
Upgrade: websocket
Sec-WebSocket-Version: 13
Sec-WebSocket-Key: <valid WebSocket key>
```

Network listeners require a non-empty `EGO_ACP_TOKEN` before serving, including
loopback TCP. Exactly one Authorization header must match the bearer bytes.
There is no newline JSON token preface and no ACP `authenticate` exchange for
this credential. Authentication happens before the ACP router factory.
Authenticated requests to another path get 404; non-GET/non-upgrade admission
gets 400; missing/wrong/duplicate credentials get 401. The adapter owns the
remaining WebSocket handshake validation. Local sockets use admitted OS peer
identity; stdio uses the launched process channel.

Fallback: if this transport is unavailable, launch `ego acp` over stdio or use
an admitted local socket. Do not try unauthenticated TCP or send the token in
ACP metadata. `--allow-public-bind` does not replace authentication.

An authenticated LAN connection uses the selected sandbox ceiling, just like a
local connection. `--sandbox` takes precedence over configuration and the
platform default. A public address does not downgrade `adaptive` or `off` to
`workspace`. The host can only choose values within that ceiling and the
backend's measured capabilities; profile and administrator limits still apply.
`adaptive` remains platform-dependent. Selecting `off` does not grant workspace
trust or disable explicit permission denies or Plan mode.

`--allow-public-bind` approves network reachability for this listener process,
not anonymous access or wider run authority. Every TCP connection still needs
the token, and a missing token or missing bind consent refuses startup before a
socket opens. To restore a tighter ceiling, stop the listener and restart it
with `--sandbox workspace` or `--sandbox ro`. To remove LAN reachability, restart
without a public bind and use stdio, loopback or an admitted local socket.

Implementation: `crates/ego-acp-durable/src/auth.rs`;
`crates/ego-acp-durable/src/serve/`.
Tests: `crates/ego-acp-durable/tests/it/auth.rs::empty_acp_secret_is_refused_and_debug_is_redacted`,
`crates/ego-acp-durable/tests/it/listener_transport.rs::tcp_authentication_rejects_missing_wrong_and_non_websocket_requests_before_factory`
and `authenticated_websocket_initialize_uses_the_sdk_client`.

### Listener resource bounds

Direction: deployment configuration controls incoming connections. These are
not JSON-RPC fields or negotiated capabilities. Example:

```sh
ego acp --listen 127.0.0.1:9000 --max-connections 8 --connection-lifetime 1h --max-ingress-bytes 16777216
```

Defaults are 32 simultaneous connections, 24-hour lifetime, and 128 MiB total
incoming bytes per connection. A permit lasts through the WebSocket upgrade.
The shared connection gate waits for capacity; lifetime and byte exhaustion
close the affected connection, not the listener. Zero bounds are invalid
configuration. No ACP error receipt is promised for transport exhaustion.
Fallback: reconnect, renegotiate, and reconcile session state using load/resume.
Do not automatically replay an uncertain effect or an accepted steer request.

Implementation: `crates/ego-listen/src/limits.rs`;
`crates/ego-acp-durable/src/serve/`.
Tests: `crates/ego-acp-durable/tests/it/listener_transport.rs::authenticated_websocket_factory_is_fresh_and_the_permit_survives_http_101`,
`connection_lifetime_closes_one_connection_but_the_listener_survives`, and
`ingress_shutdown_closes_only_the_exhausted_connection`.

## Not implemented

The router does not implement:

- Client filesystem `fs/read_text_file` and `fs/write_text_file`, and client
  `terminal/*` effects. ego executes through its own rooted tools instead.
- Audio formats other than WAV, mixed audio/image prompts and arbitrary binary
  resource media.
- `session/set_mode`: use the advertised mode config option.
- Dedicated model/provider configuration routes such as draft
  `providers/list`, `providers/set`, and `providers/disable`. They are not a
  way to redirect ego's provider base URL.
- Next-edit suggestions and document synchronization.
- URL elicitation. Client form support is the only elicitation capability
  captured by this adapter.
- Permission amendments that return replacement tool arguments. The ACP
  permission seat grants or denies; it does not implement core's amendment
  vocabulary.
- On v2: `_it.straus.ego/steer`, by design. A v2 `session/prompt` sent while
  a turn works is inserted at the next safe boundary, which is the standard
  form of steering; a v2 client gets `-32601` for the custom method.

Trusted skill commands are advertised through standard `available_commands_update`
notifications and dispatched through the shared skill-command path. This does not
make every terminal slash control available to an ACP client.

Evidence: the v1 and v2 arms in `crates/ego-acp-durable/src/serve/handlers/router/`;
`crates/ego-acp/src/negotiate.rs`; `crates/ego-acp-durable/src/controls.rs`,
`question.rs` and `permission.rs`.

## ACP v2 extensions

A v2 connection uses the standard form wherever one exists. Where none
exists, it uses ACP's extension mechanism only: `_meta` keys
`it.straus.ego/<name>`, methods and enum values `_it.straus.ego/<name>`.

### v2 advertisement

The agent's v2 `initialize` answer lists each served extension in
`capabilities._meta`, one namespaced key with a `version`, present exactly
when the port that serves it exists (the production composition has all of
them):

```json
{"capabilities": {"_meta": {
  "it.straus.ego/retry": {"version": 1, "method": "_it.straus.ego/retry"},
  "it.straus.ego/providerRetry": {"version": 1, "update": "session_info_update", "field": "_meta[it.straus.ego/providerRetry]"},
  "it.straus.ego/compact": {"version": 1, "method": "_it.straus.ego/compact", "update": "compaction_update"},
  "it.straus.ego/hold": {"version": 1, "pause": "_it.straus.ego/pause", "resume": "_it.straus.ego/resume", "stopReason": "_it.straus.ego/paused", "update": "session_info_update", "field": "_meta[it.straus.ego/hold]"},
  "it.straus.ego/goal": {"version": 1, "update": "session_info_update", "field": "_meta[it.straus.ego/objective]"},
  "it.straus.ego/sessionInfo": {"version": 1, "fields": ["hold", "summary", "lineage"]},
  "it.straus.ego/inherited": {"version": 1},
  "it.straus.ego/sessionInputs": {"version": 1, "fields": ["mcpRetry", "profile", "ceilingProfile", "trust"]},
  "it.straus.ego/rateLimits": {"version": 1, "update": "session_info_update", "field": "_meta[it.straus.ego/rateLimits]"}
}}}
```

`compact` needs the compaction port; `hold`, `goal`, `sessionInfo` and
`inherited` the lifecycle port; `profile` and `ceilingProfile` the
confinement port; `trust` the trust port; `rateLimits` a quota reader.
v1-only entries (`steer`, `childActivity`, `compacted`) never appear on v2.

### v1 extension to v2 form

| v1 extension | v2 form | Kind |
| --- | --- | --- |
| `_it.straus.ego/retry` | the same method and result (`accepted`, `not-waiting`, `rejected`) | namespaced |
| `_meta["it.straus.ego/providerRetry"]` on `session_info_update` | the same key and value on the v2 `session_info_update`, whose `_meta` is a patch by top-level key; `null` clears the wait. Schema 1.22.0 has no retry state or retry field | namespaced |
| `_it.straus.ego/compact` | the same request; the answer is `{v, sessionId, compactionId, sourceSeq, publication}` with the client's session id, and standard `compaction_update` notifications pair `in_progress` with `completed`, `failed`, or `cancelled` under the same request-derived `compactionId` before the answer. The session id keeps driving the successor | namespaced method, standard update |
| automatic compaction, `_meta["it.straus.ego/compacted"]` | standard `compaction_update` in the same session id | standard |
| `_it.straus.ego/pause`, `_it.straus.ego/resume` | the same requests and idempotent results, with `sessionId` the client's id; each success is followed by `session_info_update` with `_meta["it.straus.ego/hold"]: {state}`. A pause that waits for a turn answers `pending`; the turn ends with `hold {state: paused}` and `state_update idle` with stop reason `_it.straus.ego/paused` | namespaced |
| `1011` on a prompt to a held session | the same refusal of `session/prompt`, before insertion (see below) | namespaced error |
| `_meta["it.straus.ego/hold"]`, `.summary`, `.lineage` on list rows, load and `session_info_update` | the same keys on v2 `session/list` rows and on the `session_info_update` a v2 `session/resume` sends after its response; lineage is the named session's | namespaced |
| goal keys (`objective`, `goalId`, `goalState`, `goalStop`, `goalContinuationTurns`, `goalStatus`) | the same flat keys on `session_info_update`, at every turn start and end and after a resume. Not a `plan_update`: a goal is not a plan step | namespaced |
| `_meta["it.straus.ego/inherited"]` on replayed chunks and tool calls | the same key on replayed `user_message`, `agent_message`, chunks, `tool_call_update` and `plan_update`; a replayed `_it.straus.ego/card` carries it in its `_meta` field | namespaced |
| `_meta["it.straus.ego/trust"]`, `.profile`, `.ceilingProfile` on `session/new`; `.effective`, `.warnings` in its result | the same input keys on v2 `session/new` and the same result keys in its `_meta`. A requested profile without a confinement port is refused with `-32602`, as on v1 | namespaced |
| `_meta["it.straus.ego/mcpRetry"]` | the same key on v2 `session/new` and `session/resume` | namespaced |
| `_meta["it.straus.ego/rateLimits"]` | the same key on `session_info_update` | namespaced |
| child activity, `_meta["it.straus.ego/childActivity"]` | standard `subagent_update` and `state_update.background` | standard |
| `_meta["it.straus.ego/readOnlyDirectory"]` | standard `additionalDirectories` session roots | standard |
| `_it.straus.ego/steer` | a standard `session/prompt` during work, inserted at the next safe boundary | standard |

A requested v2 compaction announces `in_progress` immediately before invoking the
compaction service. Every announced start has one terminal update, including an
unnecessary/no-publication result or a service error. Typed cancellation is
`cancelled`; other errors are `failed` with the diagnostic. Errors still receive
the existing JSON-RPC error response. Invalid or unavailable requests rejected
before service invocation do not announce a start. Progress uses notifications,
not model-conversation entries, and does not change the prompt-cache prefix.
Frozen v1 retains its existing completion-only behavior (story 1595-724d).

On provider context overflow, ego attempts to compact and continue the same v2 turn.
For automatic recovery, `compaction_update` starts at `in_progress` and ends at
`completed`, `failed`, or `cancelled` under the same `compactionId`. The host
shows progress and does not resubmit the prompt. A terminal `state_update` with
`stopReason: error` and `error.data.kind: context_overflow` means automatic
recovery did not complete. Show its human-readable error; do not parse the text
or send another prompt. A cancelled recovery ends with `stopReason: cancelled`.
A v2 client that resumes from the start under the same session ID receives the
conversation across compaction boundaries in order.

### A prompt to a held session

v2 inserts a prompt sent during work rather than refusing it. A held session
is different: an operator stopped it, durably, and the hold is what keeps
new work from starting until `_it.straus.ego/resume`. Inserting the prompt
would answer a `messageId` for a message the session cannot journal or run
while held, and v2 forbids an error after insertion. So `session/prompt` to
a paused session is refused before insertion with
`{"code": 1011, "data": {"kind": "session_held"}}`, the v1 code. A prompt
sent while a pause is still `pending` (the turn has not reached its
boundary) is inserted as usual and joins that turn.

Known limit: a v2 `session/list` row reads the hold of the listed session;
after an explicit or automatic compaction the hold lives on the successor,
which only the `session_info_update` of a resume reports.

### Other namespaced v2 values

| Name | Direction and place | Meaning |
| --- | --- | --- |
| `it.straus.ego/cardReplay` | C → E, `capabilities._meta` (or the request `_meta`) of `initialize`, value `{"version": 1}` | Opt in to durable failure and cost cards inside a `session/resume` replay. Standard notices are never replayed. |
| `_it.straus.ego/card` | E → C, custom `session/update` variant inside a replay, only after the opt-in | `{id, text, severity, action}` of one durable card. |
| `it.straus.ego/noticeId` | E → C, `_meta` of a standard `notice` | Stable ID for deduplicating hook and cost notices. |
| `it.straus.ego/stepId`, `it.straus.ego/status`, `it.straus.ego/reason` | E → C, `_meta` of a `plan_update` entry (plan id `worklist`) | On every entry: the worklist step id and ego's step status. A `blocked` or `waiting` step shows as standard `pending`, so its real status and optional reason are only here. An empty worklist is `plan_removed`. |
| `it.straus.ego/parentToolCallId`, `it.straus.ego/durable` | E → C, `_meta` of a `subagent_update` | The tool call that started the child, and whether the child is a durable session. |
| `it.straus.ego/mcpTool` | E → C, `_meta` of the tool call in a `session/request_permission` subject, only for an MCP call | `{server, tool}`: the MCP server and the tool that the call names, as separate values. The arguments are in `rawInput` of the `tool_call_update` with the same `toolCallId`. For a collapsed `call_tool` dispatch, `tool` is `call_tool` and the inner tool name is in `rawInput`. Read this key, not the title. |
| `_it.straus.ego/paused` | E → C, `stopReason` of `state_update idle` | The turn stopped at a pause boundary. |
| `1020` with `data.kind` | E → C, `error` of `state_update idle` with `stopReason: error` | A turn that failed after insertion; see [Turn failure code `1020`](#turn-failure-code-1020). |

A background sandbox measurement on `session/new` publishes its terminal
readiness in a standard `config_option_update` to the latest attached client.
If the measurement has already completed successfully, `session/resume` reads
the current configuration options. The background wait expires after two
minutes and reports failed readiness. A failure also emits a standard
`notice`. The server retains one undelivered notice per affected session in
memory until delivery after a successful `session/resume`, session deletion or
server shutdown. A restart loses those notices. Delivery is a live update
after the resume response, separate from transcript and card replay.

Other v2 behavior is standard: `messageId` and `idempotencyKey` on
`session/prompt`, `state_update` with `background`, `tool_call_update` with
`diff.changes[]`, agent-owned terminals with `capabilities.cancel` and
`tool_call/cancel`, `compaction_update` in the same session id, a sandbox denial
as a `command` permission subject, and root confirmation as a form elicitation.

Ego manages provider credentials with `ego auth` in the terminal. Its v2
`initialize` response does not advertise authentication methods.

Implementation: `crates/ego-acp-durable/src/project/v2_*.rs`,
`crates/ego-acp-durable/src/serve/handlers/sessions_v2.rs`,
`crates/ego-acp-durable/src/serve/handlers/extensions_v2.rs` and
`extensions_v2` in `crates/ego-acp-durable/src/serve/capabilities.rs`.
Tests: `crates/ego-acp-durable/tests/it/v2_turn.rs`, `v2_resume.rs`, `v2_updates.rs`,
`v2_extensions.rs`.

## Session initialization prompt

`session/new` accepts `_meta["it.straus.ego/systemPrompt"]` and `_meta["it.straus.ego/bare"]`:

```json
{"cwd":"/workspace/repo","mcpServers":[],"_meta":{"it.straus.ego/systemPrompt":{"mode":"append","text":"Use concise answers"},"it.straus.ego/bare":true}}
```

`systemPrompt` requires `mode` (`append` or `replace`) and string `text`.
Append extends the launch prompt; replace replaces it and its launch append.
`@file` resolves from the session workspace. Empty text is valid. Malformed
fields and unknown fields inside `systemPrompt` refuse creation. `bare` must
be boolean; a session cannot undo launch-wide bare mode. Bare and explicit
instructions conflict. Omitted values retain launch defaults.

These fields are implemented, not planned. They have no separate capability
advertisement. The stable prefix retains the selection across turns; creation
selections survive restart before the first prompt. Launch-wide `ego acp
--system TEXT --bare` is also implemented. See the
[session initialization guide](acp.md#session-initialization-prompt) for details.

Sources: `session_prompt` in `crates/ego-acp-durable/src/serve/` and
`crates/ego-cli/tests/it/acp_system_prompt.rs`, including
`per_session_prompt_is_isolated_and_stable_across_turns` and
`creation_prompt_selections_survive_restart_before_first_prompt`.

### Session deletion

Both ACP versions refuse direct deletion of a child task's session with
`-32602`, including requests that set force. ACP v1 `session/list` can still
include child sessions. ACP v2 reports children through the parent session.

`sessionCapabilities.delete` advertises the standard `session/delete` method.
Its `_meta["it.straus.ego/force"]: true` capability advertises explicit uncertain-run deletion:

```json
{"jsonrpc":"2.0","id":45,"method":"session/delete","params":{"sessionId":"S","_meta":{"it.straus.ego/force":true}}}
```

Omit `_meta["it.straus.ego/force"]` (or use `false`) for normal deletion. It must be a
boolean. Success returns `{}`. Deletion is a durable tombstone: the target
leaves both CLI and ACP lists, but its history remains for descendant replay.
On v2, the compaction successors of the target are tombstoned too, deepest
first, before the target; forks stay available. This is not atomic: a refusal
can leave some successors deleted while the target remains for a retry. v1
`session/delete` and `ego rm` delete only the target. Other sessions are
unchanged. Repeated deletion succeeds.

A live run or writer lease returns `1010`; a held session returns `1011`.
Neither can be overridden with force. Release a hold before deletion. An
uncertain run returns `1012` unless force is explicitly true. Invalid IDs or
force types return `-32602`; missing sessions return `-32002`; store or
publication failures return `-32603`. Force acknowledges uncertainty; it does
not claim the external effect was resolved.

## Child activity (negotiated version 1)

The agent advertises `agentCapabilities._meta["it.straus.ego/childActivity"]` with `version: 1`,
`update: "session_info_update"`, and `field: "_meta[it.straus.ego/childActivity]"`.
The client opts in on `initialize` with
`clientCapabilities._meta["it.straus.ego/childActivity"]: {"version": 1}`.
Absent, malformed, and unknown versions receive no child updates. ACP protocol
version remains 1. This is metadata on the standard `session/update`, not a new
standard variant, custom notification method, tool call, or human wait.

Each `session/update.params.sessionId` is the exact parent session. The
`update.sessionUpdate` discriminator is `session_info_update`; its
`_meta["it.straus.ego/childActivity"]` value has one of these shapes:

- Lifecycle: `{"version":1,"kind":"lifecycle","turnId":T,"itemId":I,"child":C,"phase":{"phase":"started"}}`.
- Settlement: the same identity with `phase: {"phase":"settled","outcome":"completed"}`.
  Outcomes are `completed`, `failed`, `interrupted`, or `cancelled`; cancellation is never success.
- Turn retraction: `{"version":1,"kind":"clear","turnId":T,"scope":"foreground"}`.
  Clear only foreground children of that turn, including omitted settlements.
  A durable child can outlive its parent turn, including parent cancellation;
  retain it until its exact settlement or session retraction. Do not invent an outcome.
- Session close/delete retraction: `{"version":1,"kind":"clear","turnId":null}`.
  Clear the whole session roster. Transport exit also retires its attachment.
- Load/resume snapshot: `{"version":1,"kind":"snapshot","children":[{"turnId":T,"itemId":I,"child":C}]}`.
  Resume includes the current durable child roster without message or usage
  history. Parent completion does not remove a still-active durable child.
  Replace the session roster, including when the array is empty. Historical
  starts and settlements are not delivered as new child activity.

`C` is the exact public `ChildIdentity`: `{"kind":"durable","invocation":UUID,"run":{"session_id":UUID,"nonce":UUID}}`
or `{"kind":"foreground","turn":UUID}`. No durable identity is invented for
foreground execution. Key a child by the parent session, parent turn, item, and
complete typed child identity; do not key it by a label. Duplicate starts upsert,
and settlements remove only their exact identity. Ignore a lifecycle for an
already cleared foreground turn. Durable children remain eligible for later settlement.
A child frame never grants permission or answers a question.
Private task text, results, diagnostic text, and human answers are absent.

Replay uses the durable lifecycle projection and excludes inherited children.
Foreground task lifecycle is live-only; a process restart cannot recover a
foreground identity that was never durable. A durable snapshot does not claim
that such a task survived the process. Existing permission and elicitation RPCs
remain their only human-request owners and are not replayed by this extension.

## Hands-on intervention

ACP v2 clients may declare `capabilities._meta["it.straus.tuicommander/intervention"] = true` together with form elicitation. For an `ask_question` intervention, ego sends a session-scoped standard `elicitation/create` with an empty form and `_meta["it.straus.tuicommander/intervention"] = { kind, target }`. The target is an existing terminal session ID or preview file path. Accept means Done, Decline means Skip, and Cancel is not completion. The model's `ask_question` schema includes `intervention` and its hands-on guidance only when the session's ACP v2 host declares this opt-in and form elicitation support. Without both, including on ACP v1 and the CLI, the model receives the ordinary question schema with no `intervention` field or hands-on guidance; no intervention request is offered. Ordinary questions retain their existing behavior. This is capability gating, not a fallback that opens a terminal or preview through an ordinary form.

# ACP and TUICommander

ACP lets a host own the conversation UI while εgo owns durable execution, policy,
and evidence. TUICommander is one host; an ACP connection itself is not proof of
full compatibility with every host capability.

For an installation-free custom-agent setup and editor context recipe, see
[IDE setup over native ACP](ide.md).

For wire shapes, fallback rules, source citations, and capability boundaries, see
[ego extensions to ACP](acp-extensions.md).
For pinned standard TypeScript, Python, and Rust libraries and runnable clients,
see [Drive ego with standard ACP client libraries](acp-clients.md).

## Launch and transport

For stdio, the host launches executable `ego` with argument `acp`. Protocol stdout
is reserved for ACP; diagnostics stay off that stream. `--listen ENDPOINT` selects
a local socket or an admitted network endpoint. Local sockets authenticate through
OS peer identity; network ACP uses the implemented official WebSocket adapter and
transport authentication (`EGO_ACP_TOKEN`) at `/acp`, not a custom token preface
on newline JSON-RPC.

Launch options include `-C`, `--session-dir`, `--profile`, `--instructions`,
`--system`, `--append-system`, `--output-style`, `--bare`, `--tools`/`--no-tools`,
`--no-hooks`, `--read-only-dir`, `--allow`/`--deny`, `--exclusive-read-only` and
`--env-allow`. `docs/reference/cli.md` lists every option of the installed build. `--sandbox` is
the weakest confinement a session may choose, not an unconditional host grant.
`--allow-public-bind` alone does not establish network authentication.

ACP listener defaults are 32 simultaneous connections, 24-hour connection
lifetime, and 128 MiB cumulative ingress per connection. `--max-connections`,
`--connection-lifetime`, and `--max-ingress-bytes` tighten these explicit bounds.
Source: [listener limits](../../crates/ego-listen/src/limits.rs).

## Background agent tasks in ACP v2

A background `task` belongs to the open session, not to the prompt that launched
it. The parent can report `state_update: idle` while its child is still running,
and the host may immediately submit another prompt. When eligible child work
settles, ego queues one result-consuming continuation through the session's
ordinary FIFO admission and reports `running`, then `idle`. The continuation
is not a human message and needs no additional protocol method. Completions
already consumed by another turn do not buy a second model generation.

Queued human prompts retain FIFO priority. Cancelling a turn revokes that turn's
completion wakes, not work started by an earlier completed turn. A paused session
retains results without generating; releasing its hold checks them again. Closing
the session revokes admission, cancels and joins its retained child executions.
Resume uses the existing durable child recovery path rather than repeating an
admitted child effect; uncertain recovery remains explicit.

The runtime identity advertises background completion wakes for interactive
sessions and ACP v2. One-shot `ego run` retains its final background drain, and
ACP v1 retains its frozen behavior. Idle compaction remains suppressed while a
background task is undelivered. Forced context compaction replaces the context
in place: the same session retains the task's original request, authority and
execution, without launching a replacement child.

A background command (`exec` with `background=true`) does not have this lifetime: ego
stops it when the turn ends. The runtime facts tell the model so when the client
names itself in `initialize`.

## Headless multi-turn stdio

ACP is the only headless machine conversation protocol. Launch `ego acp` on
macOS or Linux and keep its stdin and stdout open across turns. There is no
separate `--input-format stream-json` mode. `ego run --output jsonl` emits events
for a one-shot run; those events are not ACP input frames.

Stdio uses UTF-8 JSON-RPC 2.0, one complete JSON object per newline, with no
`Content-Length` header. Flush each outgoing frame. Read stdout continuously,
even while a prompt response is pending: the agent streams `session/update`
notifications and can issue requests that need a host answer before it can
continue. Keep stderr separate from protocol stdout.

The following is an illustrative ACP v1 exchange, not a recorded provider run.
`SESSION`, `CALL`, and `PERMISSION_ID` stand for runtime IDs. Initialization and
session creation results include other negotiated capabilities and controls
omitted here; clients must read the actual responses.

Host → agent: initialize, then wait for its response before creating a session.

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}
```

Agent → host: the result selects `protocolVersion: 1` and advertises capabilities.
Host → agent, after that response:

```jsonl
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/workspace/repo","mcpServers":[]}}
```

Agent → host: use `result.sessionId` from response 2 for both prompts below.
The first prompt includes an attachment with the host's text content, not a
request for ego to fetch a URI.

Host → agent:

```jsonl
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"SESSION","prompt":[{"type":"text","text":"Summarize these notes"},{"type":"resource","resource":{"uri":"untitled:notes","mimeType":"text/plain","text":"The build is offline."}}]}}
```

Agent → host, after any streamed updates:

```jsonl
{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}
```

Host → agent: a second turn in the same session.

```jsonl
{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"SESSION","prompt":[{"type":"text","text":"Check the notes against the workspace"}]}}
```

If policy requires approval, the agent → host request has this shape. The
actual title, call ID, request ID, and offered options come from the live request;
this example shows only the one-use choices.

```jsonl
{"jsonrpc":"2.0","id":"PERMISSION_ID","method":"session/request_permission","params":{"sessionId":"SESSION","toolCall":{"toolCallId":"CALL","title":"Read workspace notes"},"options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"},{"optionId":"reject-once","name":"Reject once","kind":"reject_once"}]}}
```

Host → agent: answer that exact agent-originated ID, preserving its JSON type.
Only send this response when such a request is pending; select an option it
actually offered. A declined host dialog can instead answer with
`{"outcome":{"outcome":"cancelled"}}` as the result.

```jsonl
{"jsonrpc":"2.0","id":"PERMISSION_ID","result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}}
```

Host → agent, while prompt 4 is still pending: cancel the current turn.

```jsonl
{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"SESSION"}}
```

Cancellation has no request ID and gets no separate response. The pending prompt
settles after cancellation reaches the run; a turn that already completed can
still have returned `end_turn`. For a cancelled run, agent → host:

```jsonl
{"jsonrpc":"2.0","id":4,"result":{"stopReason":"cancelled"}}
```

### Attachments, flow control, and shutdown

- Text attachments use `resource` blocks as above. `resource_link` carries a
  named URI reference, not the referenced bytes. Images use `image` blocks with
  `mimeType` and base64 `data`; consult negotiated prompt capabilities and model
  support. Unsupported content and malformed parameters are refused rather than
  silently omitted. When audio is advertised, `audio` blocks accept explicit
  `audio/wav` with valid base64 WAV bytes, at most four clips and 10 MiB total.
  Mixed audio/image prompts are refused; the selected model must support audio.
  Existing attachment fixtures are in
  [prompt tests](../../crates/ego-acp-durable/tests/it/prompt.rs).
- Keep one prompt in flight per session. Wait for its response before the next
  ordinary prompt; do not treat write completion as turn completion. Dispatch
  cancellation and permission responses independently while a prompt runs.
- Bound the host's own outgoing queue and respect pipe write backpressure.
  Drain stdout concurrently to avoid a full pipe preventing an approval request
  or prompt response from reaching the host. Do not copy listener-only limits
  onto stdio or assume an unbounded prompt queue is supported.
- Invalid prompt parameters return a JSON-RPC error. Match responses by ID and
  inspect `error` rather than assuming every response has `result`. Do not
  replay a prompt blindly after a transport error: the work might have started.
- An unavailable durable session returns `ResourceNotFound`. For a missing or
  quarantined lookup, `error.message` names the session ID and filesystem store
  root, and `error.data` is an object with `sessionId` and `storeRoot`. The ID is
  the failed lookup, which can be a catalogue candidate or ancestor rather than
  the selected chat. `storeRoot` is the absolute session-storage path, not the
  workspace cwd; a non-filesystem store reports `null`. Keep these diagnostics
  when reporting a failure. Do not recreate the session implicitly or treat an
  optional catalogue failure as proof that another attached chat is missing.
- EOF closes the ACP connection; it does not submit another prompt. ego then
  cancels the running turns, stops their commands and settles the sessions, as
  for `SIGTERM`, and exits with code 0. For an
  orderly shutdown, cancel pending work when needed, answer pending host
  requests, drain the prompt settlement, then close stdin and reap the process.
  Do not use EOF as a substitute for a correlated cancellation response.

The offline [headless stdio tests](../../crates/ego-cli/tests/it/acp_headless_stream.rs)
launch the real `ego acp` process against the existing local provider fixture:
multiple turns, embedded text, malformed parameters, and EOF. The existing
[settlement tests](../../crates/ego-cli/tests/it/acp_settlement.rs) cover permission
answers, cancellation, and another prompt after a cancelled streaming turn.
These fixtures use no paid calls and do not prove live host compatibility.
The CLI's stdio composition uses the SDK `Stdio` transport in
[acp.rs](../../crates/ego-cli/src/acp.rs).

## Sessions, permissions, and controls

ACP sessions map to the durable core. Host sessions can load/list/resume/fork and
use supported lifecycle controls advertised by this build. A host's trust answer
belongs to its session. Permission UI maps prepared-call approval onto current
session/user rule authority; unsupported or malformed replies refuse with evidence.
Session-wide allowance is transient and still cannot raise system ceilings.

Model, effort, mode, confinement, queue/steering, pause/resume, and compaction are
capability-negotiated controls. εgo advertises namespaced extensions during
initialization. See the [extension contract](acp-extensions.md) for wire names
and capabilities.
`ego doctor --json` reports the local ACP surface without opening a hosted run.

`_it.straus.ego/compact` identifies the successor for later prompts on v1.
On v2 the session keeps its client-visible ID and reports compaction through
`compaction_update`. Standard tip forks and εgo's CLI completed-message
fork selector have different surfaces; do not assume all CLI flags are ACP fields.
Subscription usage is reported without pretending that an unknown monetary rate
is USD 0.

## Prompt settlement and recovery

On v2, `session/prompt` acknowledges insertion with `messageId`. The final
idle `state_update` reports completion, cancellation, failure, or a pause.
Its optional `usage` uses schema 1.22.0's `unstable_end_turn_token_usage` field:
completed foreground work, not the cumulative session total. It sums the new
local ledger attempts across every generation and billed retry of this command,
including local helper/compaction roles; child sessions' token ledgers remain
separate. Cache reads and both cache-write retention categories are included in
input tokens; the two write categories share `cachedWriteTokens`. Reported
reasoning is `thoughtTokens`, already included in output, not added twice.
Cancel, error and pause report the same known work already billed at settlement.
A missing attempt report or an ambiguous zero bookkeeping row omits the entire
usage field rather than claiming zero; definitely-unsent entries are known zero.
Overflow in required token totals also omits usage; an unknown or overflowing
reasoning breakdown omits only `thoughtTokens`. Internal background commands,
unadmitted prompts,
idempotency repeats and load/resume snapshots report no new usage, so replay
cannot add another charge. V1 is unchanged.

`usage_update` remains context occupancy (`used`/`size`), not billed tokens.
It is absent unless both occupancy and context size are known. Its optional
`cost` is the known cumulative session money, and is omitted when pricing or
provider cost is unknown, or currencies cannot be settled; no price is invented.
Cost omission retains the host's last reported value under ACP's patch rules;
it does not assert a new zero charge or make an unknown estimate authoritative.

V2 `session/delete` settles foreground work and keeps the registration until
its deletion is durably published. An idle registration can borrow only its own
retained writer under the exclusive turn guard; foreign or busy writers remain
excluded. Explicit force acknowledges uncertain effects, not active writers or
a session hold. Failed publication does not release the registration. Successful
deletion releases its retained writer; later resume is refused as deleted.

A `session/cancel` that finds nothing in flight reports the current idle state,
without a stop reason. A prompt that repeats an `idempotencyKey` starts no turn:
it gets the original `messageId`, and an idle state with `end_turn` when nothing
is in flight.
On v1, the `session/prompt` response settles the turn. It returns `end_turn`,
`cancelled`, or a correlated JSON-RPC error.

A prompt sent to a held session is refused with `1011`. Release the hold using
the advertised `_it.straus.ego/resume` control. For context overflow, v2
reports its automatic recovery with `compaction_update`. V1 can report an
error with `_it.straus.ego/compact` guidance.

Source owners: [prompt dispatch](../../crates/ego-acp-durable/src/serve/prompt_turn.rs),
[durable settlement mapping](../../crates/ego-acp-durable/src/serve/run.rs), and
[v2 stop-reason projection](../../crates/ego-acp-durable/src/project/v2_projection.rs).
[Packaged stdio tests](../../crates/ego-cli/tests/it/acp_settlement.rs) cover
cancellation during a permission wait or stream, durable holds after reconnect,
a known HTTP 400 followed by another prompt, and restart after a killed
generation. This documentation change reads those tests; it does not rerun them
or replace the live host matrix.

## Host verification boundary

The accepted TUICommander proof boundary is the packaged production backend API
and its named instance, not a hand-written client fixture or a screenshot. Source
and deterministic adapter tests document behavior, but this documentation task
does not complete the outstanding final host/product proof.

Sources: [ACP composition](../../crates/ego-cli/src/acp.rs),
[ACP adapter crate](../../crates/ego-acp-durable/src/),
[permission adapter](../../crates/ego-cli/src/acp_permission.rs),
and [host proof tests](../../crates/ego-cli/tests/tuicommander_host_094.rs).

## Session profile ceiling

A host can select a session profile in `session/new` and bound it by its machine
profile. Names resolve through the existing ego config layers; this does not
import `.tuic.json`. The host passes the names from that file and its machine
selection:

```json
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/workspace/repo","mcpServers":[],"_meta":{"it.straus.ego/profile":"repo","it.straus.ego/ceilingProfile":"machine"}}}
```

`profile` overrides the launch profile for this session. `ceilingProfile` is
optional and resolves from machine layers (system, user, environment), even if
the workspace is trusted. A repository cannot redefine the ceiling profile.
Omitting both fields preserves the existing launch behavior. Omitting only the
ceiling selects the requested profile without adding a host restriction.
Malformed names and unknown profiles refuse creation.

The effective mode and sandbox retain the narrower value. Extra roots are
compared after canonicalization using the system root-ceiling rule: roots
outside the machine perimeter are dropped; write access above a read-only
bound becomes read-only. Additional executable read roots are also bounded.
The workspace remains admitted. Administrator ceilings in `/etc/ego/config.toml`
still apply above the host clamp and retain their existing refusal semantics.

A successful result includes the `it.straus.ego/*` `_meta` keys with the selected names, effective
values and warnings. For a repository profile with `mode="yolo"`, `sandbox="off"`
and an extra root outside a workspace-only machine profile:

```json
{"sessionId":"<uuid>","_meta":{"it.straus.ego/profile":"repo","it.straus.ego/ceilingProfile":"machine","it.straus.ego/effective":{"mode":"default","sandbox":"workspace","roots":[],"execPaths":[]},"it.straus.ego/warnings":["mode yolo exceeds profile ceiling default; using default","sandbox off exceeds profile ceiling workspace; using workspace","root /outside exceeds profile ceiling; dropped"]}}
```

Warnings are strings in request-field order (mode, sandbox, roots, executable
roots); an unchanged request has an empty array. Creation succeeds after a host
clamp. Later controls cannot exceed the admitted ceiling, and prompt preparation
carries both profile names in durable run selections. Deferred confinement
measurement still publishes the standard `config_option_update` after creation.

Creation writes the profile names into the durable session log header, before
the first prompt. The manifest projects these names from that header.
`session/load` and `session/resume` restore this creation authority and durable
run selections before measuring confinement or admitting MCP servers. Forks and
compacted successors inherit the same names through durable session lineage,
including successors with no run records yet. A missing or invalid ceiling
refuses reopening; it never becomes an absent ceiling. Reattaching to a live
profile seat also refuses changed profile policy instead of replacing its
pinned authority.

## Session initialization prompt

`ego acp --system "Use concise answers" --bare` sets launch defaults. As in
`ego run`, `--system` replaces workspace instructions, `--append-system` appends
to the selected prompt, and `--bare` disables ambient discovery. `--bare` with
`--instructions` is refused. Explicit prompt text still works in bare mode.
The agent identity and runtime facts retain the existing CLI behavior.

A host can select a prompt for one `session/new` request:

```json
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/workspace/repo","mcpServers":[],"_meta":{"it.straus.ego/systemPrompt":{"mode":"append","text":"Use concise answers"},"it.straus.ego/bare":true}}}
```

`systemPrompt` requires `mode` (`append` or `replace`) and string `text`.
Append extends the launch prompt, including its launch-wide append text.
Replace substitutes the session text for the launch prompt and its append text.
Both modes accept `@file`, resolved against the session workspace, as CLI flags
do. An empty string is valid. Invalid modes, types, missing fields, and unknown
fields inside `systemPrompt` refuse creation. `bare` must be a boolean.

Omitted fields preserve launch defaults. A session can enable bare mode but
cannot undo launch-wide `--bare` with `bare:false`. A session bare selection
also conflicts with launch-wide `--instructions`. These selections belong only
to the created session and remain in its stable system prefix across turns;
they do not become user messages. Run selections retain them for a later load
or fork after the session has started its run.

On the first prompt for a resumed session in a new agent process, Ego compares
its newly assembled system text with the stored text. Changed text starts a new
system prefix immediately; unchanged text keeps the stored prefix byte for byte.
The conversation's messages and durable history remain. A changed prefix can
cause the provider to discard earlier retained reasoning once; it also renews
the frozen tool and skill prefix. Ordinary later prompts in the same process
keep the stored system text. Compaction adopts current instruction files and
memory, including current launch `@file` contents, as before. Literal launch role
text stays fixed in the process arguments; restart the agent process to change
it. A fork with no turns of its own keeps its inherited prefix. Session
replacement and bare selections still control which launch instructions
contribute to the assembled text.

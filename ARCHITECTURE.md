# ego — Architecture

## Compaction identity contract (2026-12-14)

Compaction replaces provider context, not the conversation. Manual, automatic,
headless and ACP compaction append one `ContextCompacted` fact to the same
leased event log and retain the UUID, evidence CAS, cumulative accounting,
authority and owned background work. Replay starts at the latest checkpoint;
display and export retain the complete original transcript. Request identity is
recorded in that event for idempotent retry, including after process restart.
Only new conversations and explicit forks create a new UUID. Shipped v12+
logs and existing successor sessions remain readable without rewriting them.
Older successor-creation descriptions below apply only to those shipped logs;
the current write contract is this section.


Date: 2026-08-19; M5 contract freeze: 2026-09-03. Status: **ratified by
Boss** after adversarial review
and triage.
Resolves the eight open questions of `SPEC.md` §4. Evidence citations refer to
the dossier in `docs/`. Statements labelled M5 target are required final
behavior, not claims about the current binary. See the
[0.4.0 release notes](docs/release-notes/0.4.0.md) for the scope of that release.

## 0. Product stance

ego is a **super-compact, scripting-first, pure-CLI harness**. Its identity is Unix: prompt in, events out,
meaningful exit codes, composable with pipes. Every host surface — interactive
terminal, one-shot, JSONL stream, ACP — is a *view over the same event stream*.
That single sentence is the architecture; everything below is its consequence.

## 1. The event model (the load-bearing decision)

State is a **reduction over an append-only event log**:

```
SessionTitleChanged | SessionDeleted | HostContextAppended | McpTaskResultDelivered | SessionPauseRequested | SessionPaused |
SessionPauseObserved | SessionResumed | SessionSelectionsSelected | GoalSet | GoalTransitioned |
ProtocolFilterVariablesSaved |
ContextRequested | ContextRequestConsumed | ContextCooldown |
GoalAllowanceInherited | GoalCheckConfigured | GoalContinuation | GoalUpdated | GoalCheckStopped | PlanUpdated | WorklistContinuation |
PromptQueued | HostCommandQueued | QueuedHostCommandRemoved | PromptDeliveryExpedited | QueuedSkillStarted | PromptRetracted | UserPrompt | CheckpointContinued |
AssistantMessageStarted | AssistantMessage | ReasoningDelta | ReasoningState | ProviderContent |
ContextCommandStarted | CommandCaptureStarted | BatchMemberStarted |
ToolCallStarted | ToolCallDelta | ToolCallCompleted | ToolCallMeasured |
DetachedExecStarted | DetachedExecOutput | DetachedExecSettled | QuestionRequested |
QuestionSettled | QuestionMemberSettled | PermissionRequested | PermissionAmended |
PermissionDecided | SessionRootGranted | PermanentRootGrantPending | PermanentRootGranted | RootRevoked | TaskProfileSelected | GenerationStarted | FallbackDecision | ExecutionObserved |
ExecutionMeasured | JudgeResponse | SandboxResidualDecided | SandboxOwnerGranted | AttemptSettled |
CostAnomaly | UsageUpdated | UsageCorrected | ContextWindowUpdated | ProviderLimitsObserved | TurnCompleted |
PinsChanged | CompactionSeeded | ContextCompacted | Compacted | Forked | HookCatalogueAdmitted |
HookLifecycleReached | HookInvocationStarted | HookInvocationSettled |
SubagentRequested | SubagentSpawned | SubagentSettled |
BackgroundTaskRequested | SubagentCompletionDelivered |
SkillCatalogueAdmitted | SkillInstructionAdmitted | SkillResourceAdmitted |
Error
```

88 variants in the current schema, and this list is exhaustive by contract.
The current `EventKind` (`crates/ego-core/src/event/domain.rs`) implements all
87, including the session-metadata, pause and goal, question, detached-exec,
hook, subagent, background-task, skill, and clean-session compaction lifecycles.
A turn publishes text chunks
live and writes one assembled `AssistantMessage` per item, at its close. When
the same generation opens another item first, a text-free
`AssistantMessageStarted` gives the message item its place in the log. A
codec v12 log from ego 0.5.0 can hold `AssistantDelta` chunks; each decodes as
`AssistantMessageStarted`, and the item's `AssistantMessage` carries the text.
`SessionSelectionsSelected` records the admitted model, mode and sandbox so
resume retains those selections unless the user passes explicit new flags.
`TaskProfileSelected` records the actual foreground child execution profile on
its parent task item. It projects to public `GenerationProfileSelected`, as does
`GenerationStarted` when it carries a profile (without a task item). The attempt
identity remains internal; `GenerationStarted` without a profile and
`AttemptSettled` have no public projection.
`ExecutionObserved` records an admitted execution authority.
`ProtocolFilterVariablesSaved` records private, write-once variables for a
configured filter and session instance before provider dispatch. The session
journal compares revisions and appends before acknowledging a local preparation
exchange. Resume replays those values; new session identities do not reuse them.
The same configured executable transforms response bytes in a persistent,
read-only, sequenced stream before provider decoding. Response filter failures
are local and retain possibly-sent delivery.
See [the v1 exchange](docs/integrations/protocol-filter.md#capture-a-session-variable-once).
`ExecutionMeasured` records a capability measurement as evidence only (§3.4).
The enum and this list are compared by hand at each milestone close.
Story 096 added the durable display-name and soft-delete transitions listed
above. M5 further extends the same event log for durable goal transitions; the
accepted lifecycle, replay, fork, compaction, and projection semantics are
fixed in
the engineering decision “session metadata and goals are durable state”.
The current enum includes the goal lifecycle and plan/context-control events
listed above. The source enum and
`crates/ego-core/tests/it/architecture_docs.rs` bind this list and its count to code.

- `SessionState::apply(&mut self, &Event)` is a **pure, sync** function.
- Legacy in-place compaction, clean-session compaction lineage, and forking are
  events *in* logs, not operations *on* them.
- Every event carries a monotonic sequence number, stable event/turn/item IDs,
  a causal parent ID, a timestamp and a producer identity — required the
  moment hooks, subagents and concurrent tool calls exist.
- Busy input is durable state, not terminal state. `PromptQueued { id, text }`
  records acceptance; `PromptDeliveryExpedited { through }` records monotonic
  `Esc` intent through one FIFO tail; and `UserPrompt.queued_prompt` is the sole
  consumption record. Recovery replays queued IDs without that correlation and
  preserves expedited intent, exactly once. FIFO comes from event sequence.
  Acceptance, expedited intent, and correlated consumption each reach stable
  storage before their UI, interruption, or next-request effect is exposed.
  `HostCommandQueued` records a host command in the same FIFO ledger.
  `QueuedHostCommandRemoved` clears it on execution or interrupt, and
  `PromptRetracted` recalls it when it is the tail.

**One semantic model, four serialisations** (R3 of the review: schema
*identity* across surfaces does not survive contact with compatibility):

| Representation | Contract |
| --- | --- |
| `DomainEvent` | exhaustive internal reducer input; evolves freely with core |
| `StoreRecord` | durable envelope: session ID, sequence, causal IDs, codec version, integrity checksum, versioned payload |
| `PublicEvent` | privacy-filtered, stable JSONL DTO with its own compatibility policy (`CLI.md` §4.2) |
| ACP adapters | capability-aware projections onto canonical ACP v2 and the frozen ACP v1 surface |

Each has golden fixtures and projection or codec tests; a new internal event
never becomes public automatically. The semantics stay single-sourced — that is
what keeps the harness compact — while storage, scripting API and ACP evolve
independently.

## 2. Crate layout (resolves §4.1)

| Crate | Responsibility |
| --- | --- |
| `ego-core` | Harness: conversation types, consumer ports, turns, permissions, sessions, skills, hooks, compaction, and builtin tool catalogue |
| `ego-ai` | Provider wire formats, credentials, usage, delivery certainty, and model catalogues |
| `ego-tools` | Builtin tools and real I/O: guarded filesystem, process, and HTTP backends |
| `ego-tool-catalogue` | Shared builtin tool registry metadata used by the harness and tool implementations |
| `ego-cli` | `ego` binary, composition, configuration, interactive UI, headless runs, and subcommands |
| `ego-acp` | ACP wire types, protocol constants, and version negotiation independent of the harness |
| `ego-acp-durable` | ACP routing, transports, and durable session handlers |
| `ego-a2a` | Agent2Agent discovery; no run dispatch |
| `ego-listen` | Shared inbound endpoint admission and listener lifecycle |
| `ego-mcp` | MCP protocol ownership and inbound/outbound adapters |
| `ego-test-support` | Shared integration-test support under `crates/ego-cli/tests/support` |

**Ports belong to the consumer** (R5 of the review — the original layout had
`ego-core` depending on `ego-ai` for its fundamental types, which breaks at the
first integration). `ego-core` owns the provider-neutral conversation model
(`GenRequest`, messages, tool descriptors, usage) and a narrow `Generator`
port; `ego-ai` *implements* that port and owns `Http`, wire formats,
credentials and provider tables. M2 replaces `Http`'s OS implementation with
the shared core-owned guarded byte-transport port while leaving provider wire
semantics in `ego-ai`. The binary wires implementations in.

The [workspace manifest](Cargo.toml) and member manifests own the dependency
graph. Listener I/O lives in `ego-listen`, separate from protocol semantics.
`ego-mcp` must not depend on `ego-tools`: the protocol owns the narrow port and
the outer OS crate implements it.

Rules:

- **`ego-core` opens no sockets and no files.** It sees the world through the
  traits in §3. `serde`, `tokio` (sync/time only), `futures` — yes;
  `reqwest`, `rusqlite`, `rmcp` — no.
- `ego-ai` owns provider HTTP semantics behind the core-owned guarded
  byte-transport port (§3.1); it never exposes its provider client to a sibling.
- `ego-tools` is where real I/O lives: guarded HTTP, filesystem tools, duplex
  process spawning, and sandbox backends. It implements `ego-core`'s neutral
  traits and the MCP-specific consumer ports owned by `ego-mcp`; it does not
  import `rmcp`, parse MCP frames, or own MCP lifecycle state.
- `ego-mcp` adapts current rmcp tools into `ego-core::Tool` objects and its
  resources/prompts into the core-owned `ContextSource`. It owns what rmcp does not provide
  (`docs/crate-design.md` §1): immutable admitted snapshots, access policy,
  startup/reload admission, truthful health, input validation posture, and
  foreign-domain egress integration. It selects MCP 2026-07-28 explicitly and
  enters the workspace only after the accepted MCP ADR's SDK release gate.
- `ego-acp` owns protocol constants, wire types and version negotiation and
  resolves independently of `ego-core`. `ego-acp-durable` owns SDK routing,
  transports, request handlers and event projection over the core run controller.
  The CLI composes each connection through `ego_acp_durable::serve::router`.
  Session creation, close and delete share durable operations across v1 and v2.
  V1 load and resume share attachment and retain their distinct replay ordering.
  Server integration tests and wire fixtures live in `ego-acp-durable/tests`.

The provider, agent, and CLI responsibilities have separate crates. The MCP
and ACP integration surfaces also have their own crates so their heavyweight
dependencies stay out of the core.

## 3. Core traits

### 3.1 Provider layer (`ego-ai`)

Use few **wire formats** for many **providers**.

```rust
/// One implementation per API shape, and a mapping is told nothing about
/// which provider it is serving.
///
/// The target is six providers end-to-end; the mappings are fewer, and how
/// many is decided by measurement rather than by a vendor's badge — see
/// the engineering decision “a shared shape is not a shared contract” §9
/// and `crates/ego-ai/tests/it/conformance.rs`. Ollama is the worked example: it
/// speaks the openai-completions shape everywhere except the output-ceiling
/// field, fails conformance check 1 on that one difference, and therefore has
/// its own mapping — which shares the family's whole decoder rather than
/// copying it.
trait WireFormat: Send + Sync {
    /// A target, not a provider row: a base, opaque headers, and no id. §2 of
    /// that ADR is this signature — a mapping that could ask who it is
    /// serving is a mapping that will eventually branch on the answer.
    fn build_request(&self, target: &RequestTarget, req: &GenRequest)
        -> Result<HttpRequest, RequestRefused>;
    /// The whole response, including a non-200, because a refusal is part of
    /// the protocol and every mapping must say the same three things about
    /// one (`wire::failed`).
    fn decode(&self, response: Result<HttpResponse, HttpError>,
              cost: Option<Arc<dyn ProviderCost>>) -> BoxStream<'static, AiEvent>;
}

/// A provider is a table row, not an integration — and it selects rather
/// than holds.
struct ProviderRow {
    id: String,
    /// Scheme, host and any prefix; the *mapping* owns the path.
    base: Url,
    /// A variable name and a header name. Never a secret: M5 resolves one
    /// non-cloneable zeroizing credential owner for the run.
    credential: CredentialStrategy,
    /// What turns one of this provider's model ids into a `ResolvedModel`:
    /// read from what an operator supplied, or asked of a daemon. The
    /// resolved model owns the selected wire because authenticated facts may
    /// select different current contracts within one provider.
    resolver: &'static dyn ModelResolver,
    /// Whether this provider states a monetary figure on the wire, and how to
    /// read it. `None` is a claim, not a gap.
    cost: Option<Arc<dyn ProviderCost>>,
}

struct ResolvedModel {
    model: ModelId,
    capabilities: ModelCapabilities,
    wire: &'static dyn WireFormat,
}

/// Transport seam: one method, reqwest impl. Also where `--offline` lives,
/// because a host string is not a socket and the check belongs to whatever
/// owns the socket.
trait Http: Send + Sync {
    fn execute(&self, req: HttpRequest)
        -> BoxFuture<'static, Result<HttpResponse, HttpError>>;
}
```

**Wire adapters translate; the shared stage decides.** A mapping turns its
wire's bytes into normalized `AiEvent`s and states what the wire said, such as
"this usage report does not partition its input total". It does not decide
what a malformed answer means. Every decision that does not depend on the wire
format lives once, outside the adapters: `wire::policy` owns the one notice
that replaces incoherent usage, the generator's `ToolNames` stage ends a
generation on a call with no id and turns a missing or undeclared tool name
into failed tool feedback, and the turn runs calls only after `Stop(ToolUse)`,
so every mapping emits the calls of a failed response and none of them runs.
`crates/ego-ai/src/wire/policy_contract.rs` runs one malformed answer through
every mapping and requires one outcome. A check that names a provider, or that
two mappings could make differently, is a defect (story 838).

**What is deliberately *not* on the row**, each because it belongs to a model
rather than to a provider: a model catalogue (hosted facts are supplied per
model, local ones measured from the daemon), a thinking-level map and a cache
retention (both are `ModelCapabilities` fields, resolved per model), and a
pricing revision (one revision on a row would assert a single table priced
every model under it, which is false as soon as two models are priced from
different places).

A provider row is configuration, **not** proof that models sharing an HTTP
shape have equivalent conversation semantics (I5): a versioned
`ModelCapabilities` record — tool/schema limits, parallel tool calls,
reasoning-state carryover, context/output ceilings, cancel semantics, cache
behaviour, transport — is resolved per generation and persisted in the run
manifest; fallback chains check conversation compatibility and explicitly
transform or drop provider-private reasoning state before switching. Unknown
cost stays unknown and raises one durable, visible notice per session and
model. A configured monetary cap checks recorded response spend only. Admission
refuses the next request once that spend exceeds the cap; equality still admits.
No pre-request worst-case monetary reservation exists. A sequential stream can
overshoot by one request; a shared concurrent gate can additionally receive all
charges from requests already in flight when the cap is crossed. Unknown cost
is not added as zero or as an estimate. Missing prices do not refuse generation;
the notice states that the cap cannot cover unpriced spend.

M5 adds two public mappings without merging contracts: the OpenAI API-key row uses
the public Responses endpoint, while `openai-codex` retains its distinct
private subscription contract; Gemini uses stable v1 Interactions, never the
`v1beta` route. Published mappings become selectable after deterministic
conformance; live entitled-model recordings remain separately reported
evidence. Cost conformance enumerates every selectable profile and requires a
third independent decoder path. The accepted selectability amendment is
the engineering decision “a published contract is enough to offer a row”.
Provider resolution also converges every source on the one non-cloneable,
zeroizing lifetime in
the engineering decision “provider credentials share one zeroizing lifetime”;
catalogue, model, event, manifest, and diagnostic records remain secret-free.

The subscription mapping uses admitted WebSocket sessions and sends
`response.create`. A completed response can supply a connection-local
`previous_response_id` and an exact new-input suffix; changed session identity,
settings or history invalidates continuation. A definitely-unsent connection
failure can fall back to HTTP SSE; a possibly-sent request cannot. Encrypted
reasoning uses opaque provider state, not a second conversation store. Sources:
the session transport,
the subscription wire mapping, and
`crates/ego-cli/src/provider_http.rs`. This shipped transport does not establish
live cache-parity or latency targets.

Retry safety depends on **delivery certainty** — `DeliveryCertainty { DefinitelyUnsent, PossiblySent }`
tracked per attempt, deciding whether a retry is safe or might double-bill.
In M5 one core turn coordinator owns every attempt: `--retry N` permits at
most N additional attempts on the same model after a transient failure that
was `DefinitelyUnsent` or showed no output, waiting with exponential backoff
(the engineering decision “transient failures that showed nothing are retried”);
ordered fallback re-resolves current catalogue facts and
must prove capability and request expressibility before a fresh attempt.
Possibly-sent work that showed output never retries, and possibly-sent work
never falls back automatically. Each attempt
keeps its own identity, admission, digest, settlement, usage, and cost; the
turn folds them without rewriting history. The complete failure contract is
the engineering decision “one turn owns every retry and fallback attempt”.

Per-generation usage and cost are first-class outputs of `parse_stream`, not an
afterthought — the CLI's `--budget` and ACP's `UsageUpdate` both feed off them.

**Local models are a first-class provider class, not a footnote.** Ollama,
LM Studio, vLLM and llama.cpp-server are all rows in the provider table on the
openai-completions shape, working from M0 with `auth: None`. Beyond the table:
`ego models` queries the local daemon's catalogue live (`/v1/models`,
`/api/tags`) instead of a generated file. `ego doctor` and `/doctor` observe one
redacted health snapshot that may include bounded loopback liveness. It reports
what is *configured* rather than what is admitted, because admission starts
servers, and it reports the model catalogue as `not_checked` rather than
enumerate a provider. `--offline` asserts no non-loopback egress — enforced at
the `Http` seam, not by convention — which is also the air-gapped posture for
the server deployment. Cost accounting reports
zero-cost usage rather than pretending local tokens are billable.

### 3.2 Tools (`ego-core`, resolves §4.3)

**Dynamic dispatch.** MCP tools are dynamic by nature; a static registry macro
would buy nanoseconds against a network round-trip measured in seconds, and cost
a second registration mechanism. One trait, boxed — with **enforced** rather
than declared effects (R1 of the review: a declaration-only `intent()` lets
`run()` drift from what was approved):

```rust
trait Tool: Send + Sync {
    fn descriptor(&self) -> ToolDescriptor;      // name, description, JSON Schema
    fn prepare(&self, params: Value, ctx: &PrepareCtx)
        -> Result<PreparedCall, ToolError>;      // canonical ops, not prose
    fn execute(&self, call: PreparedCall, io: &dyn GuardedIo)
        -> BoxFuture<'_, Result<ToolResult, ToolError>>;
}
```

- `PreparedCall` contains **canonical operations**: resolved paths (symlinks
  chased at prepare time), argv/cwd/env/redirections, exact network endpoints,
  foreign tool identity plus invocation digest, and the mutation plan. The
  permission engine classifies every operation, seals the resulting scoped
  `Permit` inside `GuardedEffects`, and every actual fs/process/network/foreign
  operation goes through `GuardedIo` — tools never hold raw `Env` or a
  `Permit`. The canonical form is also what the judge model evaluates in `auto`
  mode (§3.4): structure, not shell strings.
- Builtin tools use a `Typed<P: JsonSchema + DeserializeOwned>` adapter: params
  derive their schema via `schemars`, parse errors become model feedback.
- MCP tools validate params against the server-provided schema with
  `jsonschema` before dispatch,
  and are labelled honestly as a **remote trust domain**. The exact tool
  identity is the user-facing authority; its captured transport remains bound
  to the sealed permit and subject to explicit denies and hard ceilings, but it
  does not create a second approval. Downstream effects of an authorized tool
  are delegated and never presented as locally confined. Resources and prompts retain their protocol semantics through
  `ContextSource`; they are not synthetic provider-callable tools.
- `ToolResult` is **evidence, not a string**:
  content blocks + provenance + a stored full-output reference. Truncation
  (head *and* tail) happens in core; a builtin `read_tool_result` tool reads
  the rest on demand.
- The three load-bearing internals get their own modules with bounded scope:
  `edit`, `truncate`, `mutation_queue` (serialising concurrent writes). This is
  where a harness is won or lost. **`edit` is not
  diff-based and `similar` is not its dependency** — this line said both until
  2026-08-23. Exact-string replacement needs no diff algorithm; `similar` is
  `ego-cli`'s, used by `render/diff.rs` to *show* a change to a human, which is
  what a diff library is for. A later fuzzy-matching tool may want it in
  `ego-tools`; this one does not.

### 3.3 The environment seam (`ego-core`)

```rust
trait Env: Send + Sync {
    fn fs(&self) -> &dyn Fs;      // read, write, glob, stat
    fn spawn(&self, cmd: Command, confinement: &Confinement) -> BoxFuture<Spawned>;
}
// Tools do NOT receive Env; they receive GuardedIo, a permit-checking facade
// over it (§3.2). Env is held by the loop and by GuardedIo's implementation.

trait Clock: Send + Sync {        // event/time.rs — the only reader of wall time
    fn now(&self) -> Timestamp;   // injectable for replay determinism
}
// A port of its own, and not `Env::clock() -> Instant` as this section said
// until M0b. An `Instant` is monotonic and opaque: it cannot produce the UTC
// millisecond an `Envelope.ts` is. The turn loop needs a clock and nothing
// else from the environment, and a port it can satisfy with one type is
// cheaper than an `Env` it would have to stub.
// The turn loop owns this transition.

trait SessionStore: Send + Sync {
    fn append(&self, id: &SessionId, ev: &Event) -> Result<()>;
    fn read(&self, id: &SessionId) -> Result<BoxStream<Event>>;
    fn list(&self) -> Result<Vec<SessionMeta>>;
}

trait Host: Send + Sync {         // the conceptual UI boundary
    fn request_permission(&self, req: PermissionRequest)
        -> BoxFuture<'_, PermissionDecision>;   // includes Amend(command)
    fn deliver(&self, batch: &[Event]);         // coalesced, docs/03 §2.3
    fn elicit(&self, req: Elicitation) -> BoxFuture<'_, ElicitationResponse>;
}
```

Event delivery to hosts is **batched/coalesced** in core (tuicommander's
`batched_conversation_stream` lesson) so no host reimplements it.
Implementations use narrow consumer-owned ports for these methods. Story
045-d05a realizes `elicit` as the typed `Elicitor` port; it does not add a
second human-input boundary.

### 3.4 Permissions and sandbox (`ego-core` policy, `ego-tools` enforcement; resolves §4.4)

One subsystem, designed together, bounded by
Boss's principle: **security that gets switched off protects no one** — usable
defaults, every control individually disableable, `--yolo` one flag away,
non-relaxable ceilings only from an administrator's `/etc/ego`. Prompt fatigue
is a security bug. Saved-session re-admission is shared core policy for ACP,
CLI (`ego resume <id>`, `ego continue`) and the terminal (`/resume [id]`,
`/continue`). The session log retains the last admitted execution observation
(`ExecutionObserved`). A capability measurement that admits no run, such as the
ACP confinement offers, is journaled as `ExecutionMeasured` evidence and never
becomes the saved authority (story 396).
Before resumed effects or session hooks, the current backend and authority are
measured again. Equal measurements proceed; provably narrower authority is
re-admitted automatically; potentially wider authority requires explicit human
consent. Narrower means: the level is within the saved level (`ro`, `workspace`,
`adaptive`, `off`, narrowest first), offline stays offline, the workspace is the
same and, unless the saved level was `off`, the adaptive perimeter is the same
and the execution paths, runtime roots and roots lie inside the saved ones. The
core writes the consent question and its decision to the session log
(`PermissionRequested`, `PermissionDecided`) for every caller, and appends the
new `ExecutionObserved` only after admission. Headless callers cannot approve
it. A refused change does not replace the saved authority. Sessions saved before observations were recorded acquire
an initial measured baseline; their previous authority cannot be reconstructed.
Four axes:

1. **Mode** — `plan` (read-only, ends in an approval gate) · `default`
   (free reads, prompts for uncovered writes, honors allow rules and retains
   coordinator bounded admission) · **`auto`** (bounded analysis/judge, below) ·
   `accept-edits` (auto-approves workspace file writes, not execution, network,
   opaque tools or writes outside the workspace) · `yolo` (bypass ordinary approvals).
   `edits` remains an input alias for accept-edits. Snapshot v1 retains its historical
   spelling only inside content-addressed authority bytes for saved-session resume.
   Direct `/mode <name>`, the picker and Shift+Tab stage the same generation-owned
   selection. Cycle order is plan, default, auto, accept-edits, yolo; modals ignore
   Shift+Tab. During a turn, cycle intents queue and resolve from the owner's last
   accepted staged mode, not stale editor status. Drafts remain intact. System
   max_mode and fixed confinement remain unchanged. No approval mechanism is added.
2. **Rules** — persistent, scoped (project/user), with **stable IDs**,
   listable and revocable without the original context, storable without
   executing (`rules remember`). Rules are a **formal grammar with a canonical AST** (R9), matched
   against `PreparedCall` structure — argv, resolved paths, endpoints — never
   against rendered shell strings; `ego rules explain <tool> <args>` shows the
   canonical intent, the matching rule ID and any unenforced remainder without
   executing. Grammar published before persistent rules ship (M1 gate).
3. **Judge** — the `auto` backend: an unresolved sensitive action is evaluated
   by a configured judge model receiving a content-minimal projection of the canonical `PreparedCall`;
   verdict allow / deny / escalate-to-human, with the reasoning recorded in
   the audit event. The judge is decoupled from the main model
   (`permissions.judge = "openai/gpt-6-luna"` or `ollama/qwen3`
   for private/air-gapped loops) — just another `Generator` call with its own
   budget line. Judge unavailable or uncertain ⇒ ask the human; headless ⇒
   exit 3.
   Deterministic risk orders high, unknown, bounded, low; high always reaches
   the human seat and a model cannot lower it. Process names never establish
   safety. Auto settles deterministic low/bounded native operations without a
   paid judge after the mode stage. Reusable analysis binds full executable content, platform identity,
   interpreter/script observations, native argv, captured cwd/environment,
   generation policy, measured confinement/backend/capabilities, workspace
   trust and judge/prompt revision. Recompute risk and policy on every hit;
   cache opinions only, mint fresh permits and record fresh call audits.
   The bounded private `$EGO_HOME/permission-analysis/v1.json` document uses
   atomic StoreIo publication and a short merge lease, with process-local
   generation coalescing. Cache failure is diagnostic/miss. Incomplete identity
   cannot support reusable allow. The guarded process path launches the
   captured target/environment and revalidates identity before spawn; one
   automatic re-observation returns through policy. Repeated movement executes
   nothing. Pathname races after the final check and runtime dynamic loading
   are not claimed to be eliminated. See the 2026-09-13 auto-permission ADR.
4. **Execution backends** — OS confinement of tool subprocesses behind a
   trait sized for growth (I4):

```rust
trait ExecutionBackend: Send + Sync {
    fn capabilities(&self) -> ExecCaps;      // what it DEMONSTRABLY enforces
    fn prepare(&self, ws: &Workspace, policy: &Confinement) -> Prepared;
    fn spawn(&self, p: &Prepared, cmd: Command) -> BoxFuture<Spawned>;
}
```

Backends: `landlock` on Linux (runtime ABI feature-detection, explicit
handled-rights); **Seatbelt on macOS** via generated profile + `sandbox-exec`
(deprecated but functional — a bet that other agent sandboxes also make); **null on Windows** in
v1 (honestly labelled: no confinement); rootless OCI containers post-v1.
Approval frequency keys on **per-operation demonstrated capability**, never on
a backend's name; a requested-but-unavailable guarantee fails closed (R2).

Levels, narrowest first: `ro`, `workspace`, `adaptive`, `off`. `adaptive` is
the default where the backend demonstrates it (macOS Seatbelt today); elsewhere
a fresh session selects `workspace`. An explicit level keeps its meaning and no
saved config is rewritten. `adaptive` reads and executes broadly, because a
usable sandbox is a permissive one, but the credential floors (SSH, AWS, GnuPG,
netrc, keychains, browser profiles, provider and ego credentials, `.env*`
outside the workspace) stay closed. Writes reach the workspace, the configured
roots and a toolchain set (Cargo, rustup, git common directory,
`TMPDIR`, pnpm and npm caches) that the host captures from the operator
environment before any child runs (`AdaptivePerimeter`). A write outside that
perimeter is a residual write. In permission mode `auto` with a configured
judge, the same judge may open that one path for the session
(`SandboxResidualDecided`); with `permissions.judge = "none"`, in another mode,
or when the judge gives no opinion, the human is asked; headless ⇒ exit 3. No
rule, judge or human grant lifts a floor. Permission mode and sandbox level are
independent. See the 2026-10-10 sandbox-auto ADR.
The transport structurally supporting an authorized opaque foreign tool is not
a second user decision: its exact route or process remains permit-bound, while
the tool's unobservable downstream effects are outside Ego's confinement.

Launcher precondition: launchers of ego and applications that host `ego-tools`
must not leak inheritable file descriptors numbered 3 or higher. They must
close those descriptors or set close-on-exec (`FD_CLOEXEC`) before launching
the host. Ego does not sweep or close launcher-inherited descriptors and adds
no unsafe code for that purpose. The null backend can pass leaked descriptors
to sandbox-off children; the Linux Landlock helper fails closed with
`unexpected inherited file descriptor N`, which prevents `ro` and `workspace`
execs from starting. In the 2026-09-29 `rb-run` incident (story 224-0e9d),
inheritable lock descriptors 8 and 9 caused both symptoms. The launcher was
subsequently fixed. See `CLI.md` §3 for the operator requirement.

Confinement boundaries (R2): in-process tools are confined by the
permit-checking `GuardedIo`, subprocesses by the backend, and **egress policy
is enforced at all four exits** — provider HTTP, MCP transports, hooks, and
spawned commands — which is what makes `--offline` a guarantee. Spawned
commands receive the **real environment by default** (Boss): credentials in
env are what make the agent useful; permits govern effects, not knowledge.
Env filtering is opt-in only. The narrow taint rule (secret source → network
sink) **asks** by default, never silently blocks; secret redaction applies to
exports, logs and telemetry, never to the working env.
Amend-before-approve is in the `PermissionDecision` enum from day one. A
refusal may carry the human's words (`DenyWithInstruction`): the call is then
answered with them as a failed tool result and the run continues, while a bare
`Deny` still ends it. The terminal modal presents the call compactly and keeps
operations, widenings and exact parameters behind a details key (`CLI.md` §6).

### 3.5 Subagents, skills, hooks (`ego-core`)

- **Subagents**: isolated sub-loops over the same core; the child's final
  message is a return value by contract. Parent/child communication is events
  in both logs; full per-child authority registries are needed only if v1 usage
  proves the need.
- **Skills**: strict `SKILL.md` instructions from system, user, or trusted
  project roots. Bounded model-visible descriptors are announced like admitted
  MCP metadata; bodies and rooted read-only resources load only on a typed
  user/model invocation. One immutable catalogue, source-tagged authority, the
  canonical permission engine, and durable rendered-content digests prevent a
  skill from self-granting or changing underneath resume. Current Agent Skills
  frontmatter, including the extension fields of other agents, is implemented or refused by field name; shell
  injection is never a skill capability. Executable agent files (`CLI.md` §5) reuse configuration
  and permission mechanisms but remain top-level run inputs, not skills.
- **Hooks**: one asynchronous `Hook` port owns the current stable
  subset of lifecycle points, in the context shape that other agent CLIs share, that εgo actually produces.
  Configured `command`, `http`, `mcp_tool`, and `prompt` handlers are adapters
  over that port and reuse, respectively, `GuardedExec` plus confinement,
  guarded HTTP plus egress, the admitted MCP snapshot plus foreign-tool path,
  and the ordinary generator plus its accounting. A hook may veto, request the
  ordinary escalation path, or attach bounded source-tagged feedback; it cannot
  grant a permit or relax system rules, sandbox, offline, budget, judge, MCP
  admission, or egress. Unsupported lifecycle owners and deprecated or
  experimental fields and handlers fail admission explicitly. M1 finalizes
  stable identity, source/digest, and typed start/settlement evidence only; M4
  builds the strict catalogue, runner, four adapters, and inspection surfaces.
  See the hook compatibility analysis and the accepted hook ADR.
  External memory integrations use configured hooks, not an embedded vendor bridge. Ego also has one opt-in built-in memory (Boss, 2026-11-02, rule of story 853-a59c): with `memory = true` in the user configuration, or `--memory` for one run, each workspace has one user-readable Markdown file under `$EGO_HOME/memory/`, limited to 16 KiB, read at session start and at `/refresh` and appended to the system prompt. Only the user and the harness `memory` tool change it; plan mode refuses a write, every other mode applies it without a prompt, and the call is visible in the transcript and in `/context`. `session.started` lists the file (path, digest, size), never its text. Off by default; a project or local configuration file cannot turn it on; with it off, no memory file is read or written.

### 3.6 Extensibility posture (plugins without a plugin system)

Boss's constraint: plugins are desirable but must not complicate the core.
Resolution — v1 ships **four out-of-process extension surfaces** that already
exist in the design: MCP servers (tools are the tool plugin API; resources and
prompts are the external context API), configured hooks (lifecycle,
subtractive and able to block), skills (behaviour), and executable agent files
(`CLI.md` §5). In-process
extension is the **library API itself**: every port `ego-core` owns is a trait
an embedder implements (`Tool`, `Hook`, `Generator`, `Host`, `Env`,
`ExecutionBackend`; `WireFormat` and `ModelResolver` live in `ego-ai`), so
any Rust embedder supplies custom implementations without ego knowing.

**"Registry" was the wrong word and this corrects it.** A port is selected by
*value*: a row holds a `&'static dyn ModelResolver`, and its resolved model
holds the selected `&'static dyn WireFormat`. An embedder that adds a protocol
supplies those values through its row and resolver. A registry — a name, a
table, and a lookup that can fail — buys
exactly one thing that this does not: it lets a profile be written in a
*file*, because a file can hold a name and cannot hold a trait object. That
file does not exist yet, so the table would have one caller, be populated by
the same constructors it serves, and live in the same crate. It arrives with
the file, and nothing built now has to be undone for it
(the engineering decision “a shared shape is not a shared contract” §3,
amended 2026-08-22).

A dynamic loader (WASM or dylib) is
**explicitly deferred**: it would add an ABI/runtime burden now, and the
dyn-registry design means it can be bolted on later as "a loader that fills the
same registries" — no redesign, so deferring costs nothing.

## 4. Async model (resolves §4.2)

**Tokio, multi-thread, Send futures — but all decision logic is pure and sync.**

- The ACP SDK 2.0 is Send-based on multi-thread tokio; rmcp and reqwest are tokio-native. A sync core would
  bridge against the entire dependency ecosystem.
- The testability argument for a sync core is answered differently: the
  reducer, the permission classifier, truncation, compaction selection — the
  logic that needs dense unit tests — are pure sync functions. The async layer
  is thin orchestration, tested with `#[tokio::test]` against fake `Http`/
  `Env`/`Host`.
- Structured concurrency: the loop owns its tasks; no detached `tokio::spawn`
  in core. Cancellation is a `CancellationToken` surfaced as first-class
  operations (cancel now; pause/resume mid-turn as an ego extension, since ACP
  lacks it).

## 5. Session storage (resolves §4.5)

**JSONL event log + JSON manifest, per session directory. No SQLite in v1.**

```
~/.ego/sessions/<id>/
    manifest.json      # bounded rebuildable cache: catalogue + current evidence
    events.jsonl       # the log; first line is a versioned header record
    snapshot.json      # a replay checkpoint carrying its source sequence
    lease              # the writer lease: PID + heartbeat, advisory-locked
```

Prompted compaction never rewrites one of these directories. Its accounted,
tool-less generation is journalled in the source session; success creates a new
directory whose first semantic event records the source ID, source sequence,
prompt revision, and generated context checkpoint. The checkpoint is the sole
conversation artifact carried from the source. The source log remains
append-only and independently resumable.

Rationale: the state is *already* an event log (§1) — an append-only JSONL file
is its natural serialisation, portable and greppable, and replay is just
re-reading it. But JSONL is a **format choice, not a transaction model** (R4):
the store ships with an explicit durability protocol, not with optimism:

- one **writer lease** per session, with defined conflict behaviour (CLI and
  ACP attaching to the same session must not interleave);
- monotonic sequence numbers and per-record checksums (`StoreRecord`, §1);
- defined **tail repair** for a half-written final line on crash;
- atomic manifest replacement and a documented fsync policy;
- lifecycle metadata appends retain whole-image atomic publication: sync the
  source log, clone the validated prefix into a disposable scratch file, check its length and final record,
  append the new record, sync the scratch, rename, then sync the directory.
  Filesystems without cloning copy the prefix; a clone that does not match the
  validated prefix falls back to full-image replacement. JSONL bytes and
  publication uncertainty classes are unchanged;
- the leased writer atomically publishes an owner-only **snapshot** every 500
  applied events. The cache binds its source sequence and reduced state to the
  exact log prefix with a checksum. A fresh writer verifies the repaired log
  and rebuilds its evidence indexes from it while reducing only events after
  the checkpoint. An absent, corrupt, or stale checkpoint triggers full
  reduction;
- **content-addressed blobs** for large tool results and attachments, with
  reference counts and GC;
- a **run manifest** per session (I6): a non-authoritative, atomically
  rebuildable bounded projection of catalogue metadata and current evidence.
  Its existing `evidence` arrays retain only the latest generation admission,
  latest Main admission, latest run context, and one CI context when needed to
  preserve prose redaction (at most two contexts and two admissions).
  Existing full-history manifests remain readable. Complete ordered physical
  evidence stays in `events.jsonl`; readers needing history rebuild it from the
  log, not the manifest. Unknown or undecodable evidence in the valid log
  prefix still fails that rebuild closed. Catalogue-only evidence admissions
  that leave this projection unchanged do not republish it;
- fault-injection tests at every crash point. **This suite is the gate**: if
  JSONL cannot pass it cleanly, the engine becomes SQLite behind the same
  `SessionStore` trait — decided by evidence, not taste.

The header records the codec version. This build writes v13 and reads v12,
which ego 0.5.0 shipped; appending to a v12 log keeps its header and existing
bytes. Opening a log with an unsupported version reports an error before
writing to it. The catalogue scans manifests with an
mtime cache. If that is ever slow, the fix is an index file. Accepted manifests are recent and match
`id` and `workspace_root`.

Display names and goals are authoritative ordered log events, never mutable
manifest fields. The manifest and ACP session-info notification are rebuildable
projections. Metadata-only `ego resume` operations take the normal writer lease
and expected revision but do not start a model turn; fork and compaction carry
the ratified lineage state explicitly. See
the engineering decision “session metadata and goals are durable state”.

## 6. Terminal approach (resolves §4.6)

**Primary-buffer line renderer + `reedline`. No alternate screen, mouse
capture, or ratatui in v1.** The terminal owns transcript scrolling, selection,
and copy. Output therefore behaves like shell output, survives copy-paste, and
works over ssh and in CI logs. Full capability is not traded for that
simplicity: the interactive surface keeps a live multiline composer, native
status line, keyboard menus, questions, model selection, a local LIFO draft
stash, durable FIFO busy-turn steering, and an ordinary FIFO only for
non-steerable or idle-transition cases.

The interactive `Host` owns the terminal as one surface. Reedline's external
printer accepts the renderer's bounded output batches while the editor remains
live, then repaints the exact composer and ephemeral chrome below the appended
transcript. The renderer never writes around it. Headless and protocol hosts
continue to consume the same events without terminal chrome. A future
full-screen front-end would still be a different `Host`, not a core change.
TUICommander's production ACP backend is the external host client; its visual
workspace is a separate TUICommander product surface and is not currently an
ego capability claim (`SPEC.md` §3).

The surface ships with an **ownership contract** (R12): exactly one component
writes terminal bytes; transcript output is append-only; status, menus, and the
composer are the only ephemeral rows; every redraw preserves the in-progress
buffer; input and rendered events cross bounded channels with explicit
backpressure; every interactive state has a plain non-TTY representation; and
golden-transcript tests cover narrow widths, resize, wide graphemes, and
interleaved input/output. The decision “The surface keeps the seat live”
supersedes the earlier sequential-seat implementation decision.

The native terminal publishes bounded activity metadata through its existing
OSC emitter. Public schema 19 adds typed `ChildLifecycle` metadata alongside
the existing parent item projection. Durable children carry run and invocation
identity and publish after journal reduction; foreground children carry their
actual child turn identity and publish at the execution owner. Neither event
exposes child task or result content. The terminal modal owner alone opens
and settles human waits.

## 7. ACP integration (resolves §4.7)

Every ACP transport serves v1 and v2 through the same SDK router. The
[accepted ACP version decision](docs/decisions/acp-version-policy.md)
sets v2 as canonical and freezes v1 to defect fixes. The router answers 1 to
a request for 1, 2 to a request for 2 or higher, and refuses version 0.
New behavior uses standard v2 forms when available. Extensions use
`it.straus.ego/<name>` in `_meta` and `_it.straus.ego/<name>` for custom methods
and enum values.

The [ACP integration guide](docs/integrations/acp-extensions.md) specifies
capability negotiation per connection, wire shapes, and client fallbacks.
The [deviation register](docs/integrations/acp-deviation-register.md) records
the standard gaps each extension fills. ACP DTOs stay inside the adapter
crates. The durable backend projects shared core services, with protocol
fixtures and real-host validation in the separate TUICommander client. An
ACP-owned turn uses the connected host as its permission seat.

On v2, `session/resume` handles durable reattachment and replay, prompts
during work use standard `session/prompt`, and compaction uses standard
`compaction_update`. Explicit compaction and durable, session-bound pause
and release are negotiated through `_it.straus.ego/compact`,
`_it.straus.ego/pause`, and `_it.straus.ego/resume`. Without the hold
capability, the host leaves those controls unavailable.
The accepted system-only prompt snapshot and volatile host placement are
recorded in the engineering decision “conversation fork cache prefix”; tool
admission remains current on every generation.

## 8. Sequencing (resolves §4.8)

Each milestone ends demonstrable. Resequenced after the review (R6): the
contracts most likely to reshape everything land **before** the first write
tool, and an ACP projection spike runs early so public types are exercised by
a second consumer before they ossify. The seven review gates (docs/08, final
section) are M0a's exit criteria.

| M | Content | Demo / exit criteria |
| --- | --- | --- |
| **M0a — contracts** | The four event representations with golden fixtures (§1); stable ID/ordering scheme; single-writer durable store passing fault-injection; crate DAG with `Generator` port and fakes for `Generator`/`GuardedIo`/`Host` (also the eval seam, U3); `ModelCapabilities` record; strict trusted-config loading; `tracing` spans throughout. | The seven docs/08 gates pass; `cargo test` proves replay, projection and crash-recovery on synthetic logs. |
| **M0b — vertical slice** | `ego-ai`: openai-completions (**anthropic-messages deferred** — plan Open Question 4, answered 2026-08-21: one wire format proves the seam, and no Anthropic credential exists to verify a second end to end), streaming, usage, delivery certainty. Loop + reducer + resume. **Read-only tools** (read, grep, glob) via `GuardedIo`. AGENTS.md discovery (trust-gated, I2). Line UI + headless `--output json/jsonl` + exit codes. **ACP spike**: one prompt + updates driven from a host. | `ego "explain this failing test"` interactively; `ego run --output json … \| jq` in a script; kill → `ego resume`; the same session driven over ACP. |
| **M1 — safety, writes, judge, interactive control** | prepare/permit/execute in anger: write/edit/bash tools; permission grammar + canonical AST + stable-ID rules + `rules explain`; modes incl. `auto` (judge model) and plan; landlock + Seatbelt backends with per-operation capability accounting; egress policy at all four exits; truncation; **minimum viable compaction**; narrow taint (ask-only). Finalize durable hook identity, admitted source/digest, typed invocation start/settlement, feedback reference, and crash uncertainty without building a partial loader or handler. Complete the final keyboard interaction contract directly: live composer over streaming output, status line, slash/action menus, model picker, `AskQuestion`, draft stash, durable pending steers, and phase-safe interruption. Bring forward the shared current-model catalogue: supplied hosted facts plus authoritative provider/local discovery feed resolution, `ego models`, `/model`, and `Option-P` through one projection. | Fix-the-failing-test end to end while the operator edits and queues multiple follow-ups: hook evidence replays with exact identity and uncertain external settlement fails according to its pre-effect or observer boundary; near-zero prompts under workspace sandbox with the judge on; `ego models --json` and the picker expose the same selectable rows; model and effort change from `Option-P`; busy input is delivered FIFO after the complete durable sibling tool batch, a no-tool final forces its follow-up, and `Esc` remains truthful through every active phase; same task on the null backend shows escalation; `--offline` verified at every exit. |
| **M2 — MCP, both directions** | Outbound MCP 2026-07-28 through a release-gated rmcp 3.x: stdio + stateless Streamable HTTP over core-owned guarded transports, explicit discovery/per-request metadata/standard headers, current CIMD OAuth, tools plus `ContextSource` resources/prompts, cache hints, tool-list subscriptions, and MRTR; one immutable admitted tool capture per generation; snapshots refresh atomically from add/rm/login/reload/config/TTL/list changes; failed refresh retains last-good and truthful health; foreign direct and collapsed meta-tools require every exact opaque tool identity, with their invocation transports sealed into the same permit rather than separately approved. Bring the final rooted `RunController` and leases forward from M4. **`ego mcp-server`** (I1): stdio with the explicit 2025-03-26, 2025-06-18, and 2025-11-25 handshake set, run/continue/cancel/status tools and sanitized resources; no MCP Tasks or server prompts. | A current static or collapsed MCP server reloads without changing an active generation, every selected inner operation crosses permission and guarded transport, a failed refresh retains last-good, and another agent delegates a scoped run to εgo over 2025-11-25; exact-Luna proves cancellation before and after the first outbound HTTP event on a released SDK. |
| **M3 — sessions in full** | Full compaction (intent, latest results, blockers, verification state survive), fork, replay/export (`--sanitize`), catalogue polish, budgets incl. judge budget line, final tagged codec-8 physical evidence and rebuildable manifest, `[profile.ci]` contract (U1). `--ephemeral` is refused before effects. Exact context overflow settles without blind retry. One deterministic target-log-backed transition serves `/compact`, headless `ego compact`, the ACP `_it.straus.ego/compact` extension, and a fifth served MCP tool, `compact`; it adds no transition journal or `RunCommand` mode; a turn that reaches `compaction.threshold` (default 90, 1-99, Boss, 2026-11-02, story 851-0b8f) invokes the same transition for an interactive session. Later opt-in exceptions (Boss, 2026-11-02, rule of story 853-a59c: an optional feature is an option the user turns on): with `compaction.idle = true`, interactive CLI sessions invoke the same transition once per known prompt-cache deadline while idle (story 803); with `compaction.headless = true`, a headless `ego run` or `ego resume` that reaches the threshold or overflows its context window compacts and continues in the successor instead of exiting 4 (story 850-9beb). Both are off by default (`CLI.md`, automatic compaction). | `--budget`, `ego fork`, compaction across a context-overflow task from every supported host, including response-loss confirmation and later Main adoption; a CI job consumes the sanitized run bundle. |
| **M4 — subagents, skills, hooks** *(complete)* | Sub-loops with context isolation over M2's existing `RunController` IDs/leases (U2); strict Agent Skills `SKILL.md` frontmatter (with the extension fields of other agents), system/user/project admission, progressive disclosure, typed user/model invocation, `/skills` rescan, durable digest/rendered content, and fail-closed fork/hook fields; one strict source-bound hook catalogue and deterministic runner over the `Hook` port; stable `command`, `http`, `mcp_tool`, and `prompt` adapters through their real safety owners; `/hooks` and read-only `ego hooks ls`; executable agent files remain top-level run inputs. | A model sees only admitted skill descriptors, invokes one through the typed Skill operation, and cannot widen tools/sandbox/offline/budget; user-only/model-only visibility, reload failure, resume/compaction, and fork ownership are proven; `/hooks` and `ego hooks ls --json` project the same immutable catalogue, unsupported/deprecated/experimental hook inputs fail by exact name, a pre-effect hook blocks a forbidden commit without granting authority, adapter settlement is durable, an executable `.ego` file runs as a shebang script, and parallel subagents hold distinct leases. |
| **M5 — final product** | Complete the 17 baseline commands and 24 selected actions; persist config/rules, session metadata, and goals; ship delivery-safe retry/fallback; give provider credentials one zeroizing lifetime; remove the deprecated xAI API-key candidate; add public OpenAI Responses and stable Gemini v1 Interactions through the existing catalogue and deterministic conformance gate; complete the canonical ACP v2 lifecycle and negotiated host controls, and keep the v1 projection frozen; generate CLI reference/completions from the ratified grammar. | The complete product passes deterministic gates and the real-host matrix in the separate-repository TUICommander ACP client, including lifecycle, model/config changes, permission, pause/resume, streaming, and cumulative usage/cost. Published OpenAI and Gemini mappings are selectable after deterministic conformance per the 2026-09-07 amendment; live check 5 and real-host evidence remain distinct claims, never grounds for a legacy fallback. |

Order rationale: contracts before code that would freeze them; safety before
the first write lands in anger; permissions before MCP because the permit
model must exist when foreign tools arrive; MCP before subagents so MCP tools
are first-class inside sub-loops; ACP *spike* early (host neutrality is
tested, not assumed) but ACP *completeness* last. A per-milestone CLI
availability table in `CLI.md` keeps documented flags honest — no flag ships
before its contract.

## 9. Risks

1. **Seatbelt deprecation** — `sandbox-exec` may break in a future macOS.
   Mitigation: it is one `Sandbox` impl; the null backend + classifier is the
   documented fallback. Other agent sandboxes share this exposure.
2. **ACP contract churn** — the upstream protocol and draft capabilities can
   change. Keep dated primary-source audits, isolate ACP DTOs in the ACP
   adapter crates, and require deterministic plus real-host matrices before a
   served version or capability changes.
3. **Final-product scope** — M5 is large. Its phases order dependencies and
   evidence only; scope pressure does not cut required final behavior or create
   a reduced release.
4. **Attribution** — attribute verbatim third-party prompt sections in `NOTICE`
   as required by their license.

Tool catalogue evidence binds cold compaction to the source request's ordered
provider-visible descriptors. The session log stores one catalogue per content
digest; generation admission records only that digest. The catalogue does not
grant tool execution authority. Historical journals without it retain explicit
best-effort cold compaction. Sanitized export exposes digest and tool count,
not descriptions or schemas.

### Negotiated ACP child activity

On v2, standard `subagent_update` and `state_update.background` report
child activity. The frozen v1 projection uses session-info metadata and
requires explicit client opt-in. Live
`PublicEvent::ChildLifecycle` supplies exact native parent/item/child identity
and closed outcomes. Durable attachment replay includes the same child
projection and produces one current roster snapshot. Turn completion retracts foreground children, while durable children can outlive
the parent turn. Session close retracts the whole roster; permission and question RPCs retain
their existing owners. The terminal emitter and terminal child rows do not change.
The [ACP extension contract](docs/integrations/acp-extensions.md#child-activity-negotiated-version-1)
defines the wire shapes and recovery limits.

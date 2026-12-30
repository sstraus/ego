# ACP deviation register

Snapshot for story 1318-1d48, audited on 2026-12-05 against
[the v2-first decision](../decisions/acp-version-policy.md),
the pinned SDK and Ego's server. The
[integration guide](acp-extensions.md) defines client wire
shapes, capability negotiation, and fallbacks.

The version in each row is the ACP protocol version. New features target
v2. Changes to the frozen v1 projection require a defect fix. Capability
entries are conditional where the corresponding port or client opt-in is
required.

## Custom methods and enum values

| Wire name | ACP | Reason and standard gap |
| --- | --- | --- |
| `_it.straus.ego/steer` | 1 | Adds durable input to work already in progress. V1 has no prompt queue during a turn. V2 uses standard `session/prompt` during work. |
| `_it.straus.ego/retry` | 1, 2 | Releases a live provider retry wait on explicit operator action. ACP has no control to wake a provider backoff. |
| `_it.straus.ego/compact` | 1, 2 | Requests a durable context checkpoint explicitly. V1 has no compaction operation. V2 standardizes progress and results in `compaction_update`, and the custom method supplies the request. |
| `_it.straus.ego/pause` | 1, 2 | Persists a hold at a safe boundary. Standard cancellation ends work and provides no durable hold. |
| `_it.straus.ego/resume` | 1, 2 | Releases a durable hold. Standard `session/resume` reattaches to a session and provides no hold release. |
| `_it.straus.ego/sandbox` | 1, 2 | Config option category for the sandbox picker. The standard categories have no sandbox-specific role. |
| `_it.straus.ego/paused` | 2 | Idle stop reason for a turn stopped by an operator hold. ACP has no paused stop reason. |
| `_it.straus.ego/card` | 2 | Custom `session/update` variant for durable failure and cost cards in replay. Standard notices are live-only. |

## Metadata and capabilities

Every name in this table is a key inside `_meta`. Status and payload members
inside the values use their enclosing key's contract.

| Wire key | ACP | Use, reason, and standard gap |
| --- | --- | --- |
| `it.straus.ego/steer` | 1 | Agent capability advertises busy-turn steering and its accepted content types. V1 has no busy-turn prompt queue. |
| `it.straus.ego/retry` | 1, 2 | Agent capability advertises the provider backoff release method. ACP has no retry control capability. |
| `it.straus.ego/providerRetry` | 1, 2 | Reports or clears live provider backoff details. V2 also advertises this update in agent capabilities. ACP has no structured provider retry state. |
| `it.straus.ego/compact` | 1, 2 | Agent capability advertises explicit compaction and, on v2, its standard update. ACP has no capability for requesting compaction. |
| `it.straus.ego/compacted` | 1 | Negotiates automatic compaction delivery and reports the successor checkpoint. V1 has no compaction update. V2 uses standard `compaction_update`. |
| `it.straus.ego/hold` | 1, 2 | Advertises pause/release and reports durable hold state on session metadata. ACP has no hold lifecycle. |
| `it.straus.ego/childActivity` | 1 | Negotiates child activity and reports the live or recovered roster and outcomes. V1 has no child update. V2 uses `subagent_update` and `state_update.background`. |
| `it.straus.ego/sessionFork` | 1, 2 | Client opts in to the unstable `session/fork` method. ACP has no standard client opt-in for that method. |
| `it.straus.ego/atMessage` | 1, 2 | Fork capability advertises support for historical forks. The standard capability has no flag for a fork boundary. |
| `it.straus.ego/atMessageId` | 1, 2 | Fork input selects a completed message boundary. The draft fork input has no message selector. |
| `it.straus.ego/force` | 1, 2 | Delete capability and request flag for explicitly discarding a session with an uncertain effect. ACP deletion has no acknowledgement of effect uncertainty. |
| `it.straus.ego/cardReplay` | 2 | Client opts in to replaying durable cards, so ordinary replay consumers keep the standard stream. ACP has no notice replay capability. |
| `it.straus.ego/notice` | 1 | Sends hook errors and durable cards outside the assistant transcript. V1 has no distinct notice update. |
| `it.straus.ego/noticeId` | 2 | Gives a standard notice a stable ID for client deduplication. The notice has no ID field. |
| `it.straus.ego/salience` | 1 | Marks tool and reasoning activity for the host's presentation. V1 has no activity salience field. |
| `it.straus.ego/callId` | 1 | Correlates projected tool calls with host MCP dispatch. A v1 ACP tool call ID alone does not carry the dispatch identity. The draft v2 MCP request carries `toolCallId`. |
| `it.straus.ego/parentToolCallId` | 2 | Links a subagent update to its spawning tool call. Standard `subagent_update` has no parent tool call field. |
| `it.straus.ego/mcpTool` | 2 | Names the MCP server and tool of a permission request. A standard tool call has a name and a title but no MCP server field. |
| `it.straus.ego/durable` | 2 | Tells the host whether the child is durable or foreground-only. Standard `subagent_update` does not distinguish the two. |
| `it.straus.ego/sessionInfo` | 2 | Advertises `hold`, `summary`, and `lineage`. ACP session metadata has no capability for those fields. |
| `it.straus.ego/summary` | 1, 2 | Reports a saved synopsis in session metadata. The standard title field is a label and ACP has no synopsis field. |
| `it.straus.ego/lineage` | 1, 2 | Reports fork and compaction ancestry, including a known boundary. ACP session metadata has no ancestry field. |
| `it.straus.ego/inherited` | 1, 2 | Marks replayed history inherited from a source session, and advertises the marker on v2. ACP has no history provenance marker. |
| `it.straus.ego/goal` | 2 | Advertises durable goal updates. ACP plans cover steps and provide no persistent session-goal capability. |
| `it.straus.ego/objective` | 1, 2 | Reports the persistent goal text. ACP has no session objective field. |
| `it.straus.ego/goalId` | 1, 2 | Identifies the persistent goal across updates. ACP has no goal identifier. |
| `it.straus.ego/goalState` | 1, 2 | Reports durable goal lifecycle state. ACP turn and plan states have no goal lifecycle. |
| `it.straus.ego/goalStop` | 1, 2 | Carries the reason a goal is waiting or stopped. ACP turn stop reasons do not describe goals. |
| `it.straus.ego/goalContinuationTurns` | 1, 2 | Reports the number of continuation turns consumed by the goal. ACP has no per-goal continuation counter. |
| `it.straus.ego/goalStatus` | 1, 2 | Exposes whether goal pursuit is running, waiting or stopped. ACP has no session-goal progress status. |
| `it.straus.ego/stepId` | 1, 2 | Gives a worklist step stable identity across plan replacements. ACP plan entries have no step ID. |
| `it.straus.ego/status` | 1, 2 | Preserves Ego worklist states such as blocked, waiting and cancelled when the standard projection uses pending. The ACP status enum lacks those distinctions. |
| `it.straus.ego/reason` | 2 | Carries the optional explanation for a worklist step's state. ACP plan entries have no status reason. |
| `it.straus.ego/rateLimits` | 1, 2 | Reports shared provider subscription quota, and advertises the update on v2. Standard usage tracks consumption and cost and has no provider quota snapshot. |
| `it.straus.ego/sessionInputs` | 2 | Advertises MCP retry and the available profile and trust inputs. The standard session capabilities have no entries for those policies. |
| `it.straus.ego/mcpRetry` | 1, 2 | Explicitly retries an admitted session MCP selection after repair, bypassing its cooldown. ACP has no MCP admission retry intent. |
| `it.straus.ego/trust` | 1, 2 | Accepts a workspace-trust attestation from the host. ACP has no session input for a host's trust decision. |
| `it.straus.ego/profile` | 1, 2 | Selects the named Ego confinement profile and reports the selection. ACP session setup has no profile field. |
| `it.straus.ego/writeScope` | 1, 2 | Negotiates an opt-in immutable source-folder write ceiling with version 1 capability and canonical `session/new` acknowledgement. ACP has no source-write ceiling input. This safety correction also covers the frozen v1 host path, which otherwise retains repository-wide write access. See [write scope](../write-scope.md). |
| `it.straus.ego/ceilingProfile` | 1, 2 | Selects and reports the profile that bounds session choices. ACP has no operator profile ceiling field. |
| `it.straus.ego/effective` | 1, 2 | Reports the resolved mode, sandbox, roots and executable paths after profile admission. ACP has no resolved confinement snapshot. |
| `it.straus.ego/warnings` | 1, 2 | Reports profile constraints applied during admission. The standard creation response has no profile warning field. |
| `it.straus.ego/configOptions` | 1, 2 | Reports the readiness of options that depend on asynchronous sandbox measurement. Standard option lists have no pending or failed state. V2 delivers terminal readiness to the latest attached client through standard `config_option_update`, including a failed result if the background wait times out. |
| `it.straus.ego/error` | 1, 2 | Provides the diagnostic for a failed measurement in an option update. The standard update has no error field. |
| `it.straus.ego/unavailableReason` | 1, 2 | Explains why a configured sandbox choice is unavailable while preserving the choice's identity. Standard options have no structured unavailability reason. |
| `it.straus.ego/readOnlyDirectory` | 1 | Reports the extra directory admitted specifically for read-only uploads under the frozen v1 projection. V1 has no field for that effective grant. V2 uses standard `additionalDirectories` session roots. |
| `it.straus.ego/systemPrompt` | 1 | Selects per-session prompt instructions. V1 has no session system-prompt input. V2 uses the standard `systemPrompt` with append support. |
| `it.straus.ego/bare` | 1 | Allows a per-session bare launch where supported. ACP has no session input for suppressing Ego's normal instruction discovery. |

## Withdrawn v2 authentication

Story 1277-8c54 withdrew the v2 authentication advertisement and both
`auth/login` and `auth/logout` RPC handlers. Direct calls return
method-not-found (`-32601`). The earlier implementation checked shared provider
credentials without establishing connection-local authentication, leaving
logout with no connection state to end. ACP v2 has standard authentication
methods. Ego's gap is an implementation of that paired, connection-scoped
contract. Provider credential management stays with terminal `ego auth`.
V1 retains its existing `authenticate` surface.

The upstream [draft MCP-over-ACP transport](acp-extensions.md#mcp-over-acp)
is served on both versions through the SDK draft types. It uses upstream
names, including `mcp/message`. The [integration guide's error reference](acp-extensions.md#error-codes-1010-1011-and-1012)
covers Ego's numeric protocol errors.

## Source evidence

The inventory follows the wire types and negotiation in
`crates/ego-acp/src/{wire,negotiate,ns}.rs`, the router, capability ads and
handlers under `crates/ego-acp-durable/src/serve/`, live and replay projections under
`crates/ego-acp-durable/src/project/`, and the CLI profile response from
`crates/ego-cli/src/acp_confinement.rs`. Presence in capability comments or
historical guides was checked against registration, metadata sites, and the
production composition.

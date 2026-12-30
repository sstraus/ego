# ego command reference

Generated from the clap definitions in `crates/ego-cli/src/cli.rs`.
Do not edit: `crates/ego-cli/tests/it/reference.rs` regenerates and compares it.

`ego PROMPT` with no subcommand starts an interactive session.

## `ego`

```text
Usage: ego [OPTIONS] [PROMPT] [COMMAND]
```

Run an agent, from one command line.

- `ego run` — Run an agent from a prompt, headless.
- `ego resume` — Continue a stored session.
- `ego continue` — Continue a stored session.
- `ego fork` — Fork a session at its tip or after the completed turn containing a message.
- `ego rewind` — Restore the files a session changed after a completed turn, then fork the conversation there.
- `ego rm` — Delete a stored session (history is retained for descendants).
- `ego compact` — Compact a session into its deterministic successor.
- `ego export` — Export a session locally or as a structurally sanitized bundle.
- `ego ls` — List sessions (this workspace; --all for every one).
- `ego usage` — Report usage, context and cost for this workspace.
- `ego models` — List models and manage their usage notes.
- `ego hooks` — Inspect the admitted system and user hook catalogue.
- `ego doctor` — Report a read-only redacted health snapshot of this installation.
- `ego checkpoint` — Preview or selectively restore session-owned Git file checkpoints.
- `ego setup` — Review provider readiness and configure saved user settings in an interactive terminal.
- `ego acp` — Serve the Agent Client Protocol on stdio or an endpoint.
- `ego a2a` — Serve Agent2Agent discovery information on a local or loopback endpoint.
- `ego auth` — Manage provider credentials.
- `ego mcp` — Manage configured MCP servers.
- `ego config` — Manage stored user configuration.
- `ego roots`
- `ego rules` — Inspect and manage persistent permission rules.
- `ego mcp-server` — Serve scoped ego runs over MCP on stdio.
- `ego worktree` — Inspect or clean up a retained local worktree.
- `ego build-recipes` — Inspect, disable, enable or delete the learned build-output recipes of this workspace.

- `--account <N>` — Select an account by its stable number within the provider
- `--allow <RULE>` — Allow rule, e.g. 'read(src/**)'. Repeatable
- `--allow-dir <PATH[:ro|rw]>` — Allow this run to reach one existing canonical absolute directory, read-only unless `:rw`. Not stored; `ego roots add` stores a root Repeatable.
- `--append-system <APPEND_SYSTEM>` — Append to the system prompt. `@file` reads it from a file
- `--artifact-dir <ARTIFACT_DIR>` — Override the sanitized run-artifact root for profile `ci`
- `--attach <IMAGE_PATH|HTTPS_IMAGE_URL>` — Add exact image bytes as ordered context before the prompt text Repeatable.
- `--bare` — No ambient discovery, even in a trusted workspace Default: `false`. Conflicts: `--instructions`.
- `--budget <BUDGET>` — Hard cap: '2.5$' or '400k' tokens
- `--context-clear` — Permit the model to discard conversation history using clear Default: `false`.
- `--context-interval <CONTEXT_INTERVAL>` — Minimum completed turns between model-requested transitions Default: `10`.
- `--deny <RULE>` — Deny rule, e.g. 'write(**)'. Repeatable
- `-C <DIR>` — Run as if started in DIR
- `--fallback <P/M>` — Ordered provider/model candidate used after a delivery-safe failure Repeatable.
- `-f, --file <FILE>` — Read the instruction and its invocation configuration from an agent file Conflicts: `<PROMPT>`.
- `--goal <GOAL>` — Set a checked session objective
- `--goal-turns <GOAL_TURNS>` — Optional maximum automatic goal continuation turns
- `-h, --help` — Print help
- `--input-format <INPUT_FORMAT>` — Read UTF-8 JSON lines {"prompt":"..."} from stdin; run each turn in the same headless session Values: `jsonl`. Conflicts: `<PROMPT>`, `--file`.
- `--instructions <INSTRUCTIONS>` — Use this instruction file instead of discovering one
- `--max-output-tokens <MAX_OUTPUT_TOKENS>` — Maximum generated tokens per request
- `--max-turns <MAX_TURNS>` — Cap the turns this run may take
- `--mcp <NAME|@FILE>` — Select an effective server by name, even one marked enabled = false, or attach a strict invocation-scoped JSON MCP server Repeatable.
- `--mcp-only` — Attach only the servers that --mcp selects; enabled configured servers stay detached Default: `false`.
- `--memory` — Keep a memory file for this workspace that the model can add to Default: `false`.
- `--mode <MODE>` — Permission mode: plan|default|auto|accept-edits|yolo (alias: edits)
- `-m, --model <MODEL>` — provider/model slug, e.g. ollama/qwen3
- `--no-checkpoints` — Do not save file checkpoints before writes during this run Default: `false`.
- `--no-color` — Never emit ANSI colour, whatever the terminal claims to support Default: `false`.
- `--no-context-tool` — Disable model-requested context transitions Default: `false`.
- `--no-hooks` — Run with every hook off for this invocation; configuration is unchanged Default: `false`.
- `--no-session-compression` — Do not compress old sessions in the background during this run Default: `false`.
- `--no-skill-safety-check` — Skip the skill safety review for this launch without changing permissions Default: `false`.
- `--no-tools` — Offer no builtin tools; run/resume also disable MCP. ACP still permits host-admitted MCP tools Default: `false`. Conflicts: `--tools`.
- `--offline` — No non-loopback egress from ego's own HTTP transport Default: `false`.
- `--output <OUTPUT>` — text|json|jsonl Values: `text`, `json`, `jsonl`.
- `--output-style <NAME>` — Select a trusted prompt-only style: concise, explanatory, or NAME from EGO_HOME/output-styles/NAME.md
- `--plain` — Append plain output without terminal styling or live retry updates Default: `false`.
- `--plan` — Shorthand for --mode plan Default: `false`.
- `--profile <PROFILE>` — Layer [profile.NAME] from config
- `--proxy <http://HOST[:PORT]>` — Explicit HTTP CONNECT proxy for provider HTTPS (no ambient proxy discovery)
- `--proxy-ca <FILE>` — Additional PEM trust anchor for provider HTTPS through --proxy only
- `-q, --quiet` — Suppress progress and diagnostics on stderr; stdout is unaffected Default: `false`.
- `--read-only-dir <DIR>` — Grant reads of one existing canonical absolute upload directory
- `--retry <RETRY>` — Additional delivery-safe attempts for each candidate
- `--sandbox <SANDBOX>` — Filesystem confinement: ro|workspace|adaptive|off; off = no confinement, credentials included
- `--schema <SCHEMA>` — JSON Schema the final answer must validate against; `@file` or inline
- `--schema-retries <SCHEMA_RETRIES>` — How many times to re-prompt on a schema mismatch Default: `2`.
- `--session <SESSION>` — Named session: created or attached
- `--session-dir <SESSION_DIR>` — Override the store location
- `--session-id <SESSION_ID>` — A session id supplied by the caller
- `-c, --set <K=V>` — Dotted-path config override, value parsed as TOML Repeatable.
- `--system <SYSTEM>` — Replace the system prompt. `@file` reads it from a file
- `--thinking <THINKING>` — off|minimal|low|medium|high|xhigh|max
- `--timeout <TIMEOUT>` — Wall clock, e.g. '90s' or '10m'
- `--tools <TOOLS>` — Restrict the builtin tools to this comma-separated list Repeatable.
- `--trust-development-programs` — Trust this workspace and future edits to its current named programs; remember the grant Default: `false`. Conflicts: `--bare`, `--trust-workspace`.
- `--trust-workspace` — Trust this launch's workspace without asking; remember the answer Default: `false`. Conflicts: `--bare`.
- `--var <KEY=VALUE>` — Supply one declared agent-file template variable. Requires --file Repeatable. Conflicts: `<PROMPT>`.
- `-V, --version` — Print version
- `--vim` — Use Vim normal/insert editing in the interactive composer Default: `false`.
- `--worktree <BRANCH>` — Create a retained managed worktree on this explicitly approved new branch Conflicts: `--session`, `--session-id`.
- `--write-scope <DIR>` — Limit source writes to DIR; requires an enforcing sandbox
- `--yolo` — Shorthand for --mode yolo Default: `false`.
- `<PROMPT>` — The prompt. `-` reads it from stdin

## `ego run`

```text
Usage: ego run [OPTIONS] [PROMPT]
```

Run an agent from a prompt, headless.

- `<PROMPT>` — The prompt. `-` reads it from stdin

Options identical to those of `ego` (see its section for their help and constraints): `--account`, `--allow`, `--allow-dir`, `--append-system`, `--artifact-dir`, `--attach`, `--bare`, `--budget`, `--context-clear`, `--context-interval`, `--deny`, `-C`, `--fallback`, `--file`, `--goal`, `--goal-turns`, `--help`, `--input-format`, `--instructions`, `--max-output-tokens`, `--max-turns`, `--mcp`, `--mcp-only`, `--memory`, `--mode`, `--model`, `--no-checkpoints`, `--no-color`, `--no-context-tool`, `--no-hooks`, `--no-session-compression`, `--no-skill-safety-check`, `--no-tools`, `--offline`, `--output`, `--output-style`, `--plain`, `--plan`, `--profile`, `--proxy`, `--proxy-ca`, `--quiet`, `--read-only-dir`, `--retry`, `--sandbox`, `--schema`, `--schema-retries`, `--session`, `--session-dir`, `--session-id`, `--set`, `--system`, `--thinking`, `--timeout`, `--tools`, `--trust-development-programs`, `--trust-workspace`, `--var`, `--worktree`, `--write-scope`, `--yolo`.

## `ego resume`

```text
Usage: ego resume [OPTIONS] [ID] [PROMPT]
```

Continue a stored session.

- `--accept-authority-delta` — Accept the authority change shown for this resume, without a question. Applies to this resume only Default: `false`. Conflicts: `--name`, `--goal-operation`.
- `--answer <QUESTION_ID=JSON>` — Settle a pending question. Repeat for multiple sibling questions Repeatable.
- `--fork` — Fork this session and run the prompt in the fork. A busy source forks at the last successful turn Default: `false`. Conflicts: `--queue`, `--answer`, `--title`, `--name`, `--goal-operation`.
- `--goal-operation <GOAL_OPERATION>` — Read or change goal metadata without starting a turn: show, stop, set=TEXT, achieve, resume, block=REASON Conflicts: `--name`, `<PROMPT>`, `--answer`, `--title`, `--rank`, `--queue`, `--fork`, `--input-format`, `--file`, `--var`, `--attach`, `--model`, `--account`, `--offline`, `--proxy`, `--proxy-ca`, `--sandbox`, `--thinking`, `--read-only-dir`, `--write-scope`, `--system`, `--bare`, `--append-system`, `--output-style`, `--instructions`, `--tools`, `--no-tools`, `--no-hooks`, `--no-skill-safety-check`, `--allow`, `--deny`, `--profile`, `--trust-workspace`, `--trust-development-programs`, `--artifact-dir`, `--schema`, `--schema-retries`, `--retry`, `--fallback`, `--budget`, `--max-output-tokens`, `--goal`, `--no-context-tool`, `--context-clear`, `--context-interval`, `--goal-turns`, `--max-turns`, `--timeout`, `--mcp`, `--mcp-only`, `--allow-dir`, `--mode`, `--plan`, `--yolo`, `--set`, `--quiet`, `--no-color`, `--plain`, `--vim`, `--memory`, `--no-session-compression`, `--no-checkpoints`.
- `--name <NAME>` — Read or change the session title without starting a turn: show, set=TEXT, clear Conflicts: `--goal-operation`, `<PROMPT>`, `--answer`, `--title`, `--rank`, `--queue`, `--fork`, `--input-format`, `--file`, `--var`, `--attach`, `--model`, `--account`, `--offline`, `--proxy`, `--proxy-ca`, `--sandbox`, `--thinking`, `--read-only-dir`, `--write-scope`, `--system`, `--bare`, `--append-system`, `--output-style`, `--instructions`, `--tools`, `--no-tools`, `--no-hooks`, `--no-skill-safety-check`, `--allow`, `--deny`, `--profile`, `--trust-workspace`, `--trust-development-programs`, `--artifact-dir`, `--schema`, `--schema-retries`, `--retry`, `--fallback`, `--budget`, `--max-output-tokens`, `--goal`, `--no-context-tool`, `--context-clear`, `--context-interval`, `--goal-turns`, `--max-turns`, `--timeout`, `--mcp`, `--mcp-only`, `--allow-dir`, `--mode`, `--plan`, `--yolo`, `--set`, `--quiet`, `--no-color`, `--plain`, `--vim`, `--memory`, `--no-session-compression`, `--no-checkpoints`.
- `--queue` — Wait while another process owns the session, then run the prompt headless. Waiting counts toward --timeout Default: `false`. Conflicts: `--answer`.
- `--rank <N>` — Select the Nth session in this workspace's `ego ls` order (1 = first) Conflicts: `--title`, `--name`, `--goal-operation`, `--fork`.
- `--title <TITLE>` — Resume the session of this workspace whose title is exactly TITLE Conflicts: `--name`, `--goal-operation`.
- `<ID>` — Session UUID; omit it for the terminal picker or headless latest in this workspace
- `<PROMPT>` — The prompt. `-` reads it from stdin

Options identical to those of `ego` (see its section for their help and constraints): `--account`, `--allow`, `--allow-dir`, `--append-system`, `--artifact-dir`, `--attach`, `--bare`, `--budget`, `--context-clear`, `--context-interval`, `--deny`, `-C`, `--fallback`, `--file`, `--goal`, `--goal-turns`, `--help`, `--input-format`, `--instructions`, `--max-output-tokens`, `--max-turns`, `--mcp`, `--mcp-only`, `--memory`, `--mode`, `--model`, `--no-checkpoints`, `--no-color`, `--no-context-tool`, `--no-hooks`, `--no-session-compression`, `--no-skill-safety-check`, `--no-tools`, `--offline`, `--output`, `--output-style`, `--plain`, `--plan`, `--profile`, `--proxy`, `--proxy-ca`, `--quiet`, `--read-only-dir`, `--retry`, `--sandbox`, `--schema`, `--schema-retries`, `--session-dir`, `--set`, `--system`, `--thinking`, `--timeout`, `--tools`, `--trust-development-programs`, `--trust-workspace`, `--var`, `--vim`, `--write-scope`, `--yolo`.

`ego continue` shares the saved-session admission and options of `ego resume`.
In the terminal use `/resume [ID]` or `/continue`. Current execution authority
is measured before effects: narrower authority is automatic; potentially
wider authority requires explicit human consent. Headless callers cannot
be asked; `--accept-authority-delta` allows the change shown for this one
resume and nothing later.

With terminal stdin and stdout, `ego resume ID "next task"` opens the
interactive seat, submits the task once, and accepts further messages.
Explicit `--output` (including `text`), stdin `-`, `--answer`, an agent file,
or profile `ci` selects the headless driver. Redirected stdin or stdout
also selects headless execution. `EGO_PROFILE=ci` has the same effect.

Headless execution never asks for permission: an unresolved approval exits 3.
Pre-approve only the required operations in trusted CI profile configuration:

```toml
[profile.ci]
model = "ollama/qwen3"
session_dir = "/absolute/ci-sessions"
artifact_dir = "/absolute/ci-artifacts"

[profile.ci.permissions]
allow = ["exec(seq 1 3)"]
```

Pre-create both roots outside the workspace and outside each other.
Supply a non-interactive provider credential when the model requires one.
Then run `ego resume ID "next task" --profile ci --instructions ci.md`.
Allow rules grant policy approval; sandbox and system ceilings still apply.

## `ego continue`

```text
Usage: ego continue [OPTIONS] [ID] [PROMPT]
```

Continue a stored session.

- `--accept-authority-delta` — Accept the authority change shown for this resume, without a question. Applies to this resume only Default: `false`. Conflicts: `--name`, `--goal-operation`.
- `--answer <QUESTION_ID=JSON>` — Settle a pending question. Repeat for multiple sibling questions Repeatable.
- `--fork` — Fork this session and run the prompt in the fork. A busy source forks at the last successful turn Default: `false`. Conflicts: `--queue`, `--answer`, `--title`, `--name`, `--goal-operation`.
- `--goal-operation <GOAL_OPERATION>` — Read or change goal metadata without starting a turn: show, stop, set=TEXT, achieve, resume, block=REASON Conflicts: `--name`, `<PROMPT>`, `--answer`, `--title`, `--rank`, `--queue`, `--fork`, `--input-format`, `--file`, `--var`, `--attach`, `--model`, `--account`, `--offline`, `--proxy`, `--proxy-ca`, `--sandbox`, `--thinking`, `--read-only-dir`, `--write-scope`, `--system`, `--bare`, `--append-system`, `--output-style`, `--instructions`, `--tools`, `--no-tools`, `--no-hooks`, `--no-skill-safety-check`, `--allow`, `--deny`, `--profile`, `--trust-workspace`, `--trust-development-programs`, `--artifact-dir`, `--schema`, `--schema-retries`, `--retry`, `--fallback`, `--budget`, `--max-output-tokens`, `--goal`, `--no-context-tool`, `--context-clear`, `--context-interval`, `--goal-turns`, `--max-turns`, `--timeout`, `--mcp`, `--mcp-only`, `--allow-dir`, `--mode`, `--plan`, `--yolo`, `--set`, `--quiet`, `--no-color`, `--plain`, `--vim`, `--memory`, `--no-session-compression`, `--no-checkpoints`.
- `--name <NAME>` — Read or change the session title without starting a turn: show, set=TEXT, clear Conflicts: `--goal-operation`, `<PROMPT>`, `--answer`, `--title`, `--rank`, `--queue`, `--fork`, `--input-format`, `--file`, `--var`, `--attach`, `--model`, `--account`, `--offline`, `--proxy`, `--proxy-ca`, `--sandbox`, `--thinking`, `--read-only-dir`, `--write-scope`, `--system`, `--bare`, `--append-system`, `--output-style`, `--instructions`, `--tools`, `--no-tools`, `--no-hooks`, `--no-skill-safety-check`, `--allow`, `--deny`, `--profile`, `--trust-workspace`, `--trust-development-programs`, `--artifact-dir`, `--schema`, `--schema-retries`, `--retry`, `--fallback`, `--budget`, `--max-output-tokens`, `--goal`, `--no-context-tool`, `--context-clear`, `--context-interval`, `--goal-turns`, `--max-turns`, `--timeout`, `--mcp`, `--mcp-only`, `--allow-dir`, `--mode`, `--plan`, `--yolo`, `--set`, `--quiet`, `--no-color`, `--plain`, `--vim`, `--memory`, `--no-session-compression`, `--no-checkpoints`.
- `--queue` — Wait while another process owns the session, then run the prompt headless. Waiting counts toward --timeout Default: `false`. Conflicts: `--answer`.
- `--rank <N>` — Select the Nth session in this workspace's `ego ls` order (1 = first) Conflicts: `--title`, `--name`, `--goal-operation`, `--fork`.
- `--title <TITLE>` — Resume the session of this workspace whose title is exactly TITLE Conflicts: `--name`, `--goal-operation`.
- `<ID>` — Session UUID; omit it for the terminal picker or headless latest in this workspace
- `<PROMPT>` — The prompt. `-` reads it from stdin

Options identical to those of `ego` (see its section for their help and constraints): `--account`, `--allow`, `--allow-dir`, `--append-system`, `--artifact-dir`, `--attach`, `--bare`, `--budget`, `--context-clear`, `--context-interval`, `--deny`, `-C`, `--fallback`, `--file`, `--goal`, `--goal-turns`, `--help`, `--input-format`, `--instructions`, `--max-output-tokens`, `--max-turns`, `--mcp`, `--mcp-only`, `--memory`, `--mode`, `--model`, `--no-checkpoints`, `--no-color`, `--no-context-tool`, `--no-hooks`, `--no-session-compression`, `--no-skill-safety-check`, `--no-tools`, `--offline`, `--output`, `--output-style`, `--plain`, `--plan`, `--profile`, `--proxy`, `--proxy-ca`, `--quiet`, `--read-only-dir`, `--retry`, `--sandbox`, `--schema`, `--schema-retries`, `--session-dir`, `--set`, `--system`, `--thinking`, `--timeout`, `--tools`, `--trust-development-programs`, `--trust-workspace`, `--var`, `--vim`, `--write-scope`, `--yolo`.

`ego continue` is the same command as `ego resume`; the section of `ego resume` describes both.

## `ego fork`

```text
Usage: ego fork [OPTIONS] <SOURCE>
```

Fork a session at its tip or after the completed turn containing a message.

- `--at <ITEM_ID>` — Fork after the completed turn containing this message
- `-C <DIR>` — Run as if started in DIR
- `-h, --help` — Print help (see more with '--help')
- `--output <OUTPUT>` — text|json|jsonl Values: `text`, `json`, `jsonl`.
- `--session-dir <SESSION_DIR>` — Override the store location
- `<SOURCE>` — Stored session ID to fork Required.

## `ego rewind`

```text
Usage: ego rewind [OPTIONS] --at <ITEM_ID> <SOURCE>
```

Restore the files a session changed after a completed turn, then fork the conversation there.

- `--at <ITEM_ID>` — A user or assistant message of the turn to return to Required.
- `-C <DIR>` — Run as if started in DIR
- `-h, --help` — Print help
- `--output <OUTPUT>` — text|json|jsonl Values: `text`, `json`, `jsonl`.
- `--session-dir <SESSION_DIR>` — Override the store location
- `<SOURCE>` — Stored session ID to rewind Required.

## `ego rm`

```text
Usage: ego rm [OPTIONS] [SOURCE]
```

Delete a stored session (history is retained for descendants).

- `-C <DIR>` — Run as if started in DIR
- `--expired` — Permanently remove sessions not opened within `sessions.retention_days` (30 by default). Open and held sessions stay. Requires --yes Default: `false`. Conflicts: `--force`.
- `--force` — Acknowledge an uncertain prior run; does not replace deletion confirmation and is not a general override Default: `false`.
- `-h, --help` — Print help
- `--incompatible` — Permanently remove sessions with an unsupported stored format. Requires --yes Default: `false`. Conflicts: `--force`, `--expired`.
- `--session-dir <SESSION_DIR>` — Override the store location
- `--yes` — Supply deletion confirmation without prompting; required without terminal stdin Default: `false`.
- `<SOURCE>` — Stored session ID to delete; history needed by descendants is retained Conflicts: `--incompatible`, `--expired`.

## `ego compact`

```text
Usage: ego compact [OPTIONS] <SOURCE>
```

Compact a session into its deterministic successor.

- `--budget <BUDGET>` — Hard spend ceiling, as for run
- `-C <DIR>` — Run as if started in DIR
- `-h, --help` — Print help
- `--max-output-tokens <MAX_OUTPUT_TOKENS>` — Maximum generated tokens per request
- `--output <OUTPUT>` — text|json|jsonl Values: `text`, `json`, `jsonl`.
- `--request-id <REQUEST_ID>` — Reuse this request UUID for a deterministic retry
- `--session-dir <SESSION_DIR>` — Override the store location
- `<SOURCE>` — Stored session ID to compact Required.

## `ego export`

```text
Usage: ego export [OPTIONS] <SOURCE>
```

Export a session locally or as a structurally sanitized bundle.

- `--after <SEQ>` — Only emit transcript events after this session-local sequence
- `-C <DIR>` — Run as if started in DIR
- `--file <PATH>` — Write to PATH instead of stdout; its parent must exist. Refuse symlinks, non-regular targets and existing files with different bytes; identical bytes are accepted
- `--follow` — Follow committed local transcript events until stopped Default: `false`.
- `--format <FORMAT>` — Transcript format; JSONL is stdout-only and cannot be combined with --file Default: `md`. Values: `md`, `json`, `jsonl`, `transcript`.
- `-h, --help` — Print help
- `--sanitize` — Remove private content structurally; exports are unsanitized by default Default: `false`.
- `--session-dir <SESSION_DIR>` — Override the store location
- `<SOURCE>` — Stored session ID to export Required.

## `ego ls`

```text
Usage: ego ls [OPTIONS]
```

List sessions (this workspace; --all for every one).

- `--all` — Every session in the store, not just this workspace's Default: `false`.
- `-C <DIR>` — Run as if started in DIR
- `-h, --help` — Print help
- `--output <OUTPUT>` — text|json|jsonl Values: `text`, `json`, `jsonl`.
- `--session-dir <SESSION_DIR>` — Override the store location

## `ego usage`

```text
Usage: ego usage [OPTIONS]
```

Report usage, context and cost for this workspace.

- `--all-roles` — Keep role rows that recorded no activity in the text table Default: `false`.
- `-C <DIR>` — Run as if started in DIR
- `-h, --help` — Print help
- `--json` — Emit the exact versioned usage-report object Default: `false`.
- `--period <PERIOD>` — all|Ns|Nm|Nh Default: `all`.
- `--session <ID>` — Report only this stored session
- `--session-dir <SESSION_DIR>` — Override the store location

## `ego models`

```text
Usage: ego models [OPTIONS]
       ego models <COMMAND>
```

List models and manage their usage notes.

- `ego models set-purpose` — Set when to use a model

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `--json` — Emit the exact versioned snapshot object Default: `false`.
- `--provider <PROVIDER>` — Restrict enumeration and output to one admitted provider
- `--refresh` — Refresh the selected discoverable provider slices Default: `false`.

## `ego models set-purpose`

```text
Usage: ego models set-purpose <MODEL> <TEXT>
```

Set when to use a model

- `-h, --help` — Print help
- `<MODEL>` — Full provider/model ID Required.
- `<TEXT>` — Usage guidance. Pass an empty string to clear the purpose Required.

## `ego hooks`

```text
Usage: ego hooks <COMMAND>
```

Inspect the admitted system and user hook catalogue.

- `ego hooks ls` — List the admitted hook catalogue without changing configuration

- `-h, --help` — Print help

## `ego hooks ls`

```text
Usage: ego hooks ls [OPTIONS]
```

List the admitted hook catalogue without changing configuration

- `-h, --help` — Print help
- `--json` — Emit the exact versioned hook-listing object Default: `false`.

## `ego doctor`

```text
Usage: ego doctor [OPTIONS]
```

Report a read-only redacted health snapshot of this installation.

- `-h, --help` — Print help
- `--json` — Emit the exact versioned health snapshot Default: `false`.
- `--offline` — Skip every provider network probe Default: `false`.
- `--probe-network` — Probe the network reachability of each configured provider, like `doctor_network = true` Default: `false`.

## `ego checkpoint`

```text
Usage: ego checkpoint [OPTIONS] <SESSION> <COMMAND>
```

Preview or selectively restore session-owned Git file checkpoints.

- `ego checkpoint preview` — List checkpoint IDs, paths, effects, and external-change conflicts as JSON
- `ego checkpoint restore` — Restore one selected checkpoint; external changes are never forced
- `ego checkpoint close` — Close checkpoint ownership and delete the session's private Git ref

- `-C, --directory <DIRECTORY>` — Workspace that owns the session Default: `.`.
- `-h, --help` — Print help
- `<SESSION>` — Session that owns the checkpoints Required.

## `ego checkpoint preview`

```text
Usage: ego checkpoint <SESSION> preview
```

List checkpoint IDs, paths, effects, and external-change conflicts as JSON

- `-h, --help` — Print help

## `ego checkpoint restore`

```text
Usage: ego checkpoint <SESSION> restore <CHECKPOINT>
```

Restore one selected checkpoint; external changes are never forced

- `-h, --help` — Print help
- `<CHECKPOINT>` — Checkpoint ID to restore Required.

## `ego checkpoint close`

```text
Usage: ego checkpoint <SESSION> close
```

Close checkpoint ownership and delete the session's private Git ref

- `-h, --help` — Print help

## `ego setup`

```text
Usage: ego setup [OPTIONS]
```

Review provider readiness and configure saved user settings in an interactive terminal.

- `-C, --directory <DIRECTORY>` — Resolve effective settings for this workspace
- `-h, --help` — Print help
- `--profile <PROFILE>` — Edit one user profile rather than the base user settings

## `ego acp`

```text
Usage: ego acp [OPTIONS]
```

Serve the Agent Client Protocol on stdio or an endpoint.

- `--allow-dir <PATH[:ro|rw]>` — Allow this process's sessions to reach PATH (read-only by default; :rw for writes). Repeatable; not stored Repeatable.
- `--allow-public-bind` — Serve on an address reachable from outside this machine Default: `false`.
- `--connection-lifetime <CONNECTION_LIFETIME>` — Maximum lifetime of one listener connection: 90s, 10m or 2h (runtime default: 24h)
- `--env-allow <NAME>` — Keep this environment variable under --exclusive-read-only. Repeatable
- `--exclusive-read-only` — Serve an unattended read-only session that no configuration layer or host request can widen: no tools, hooks, skills, commands or MCP servers, and an environment cleared to an allow-list Default: `false`. Conflicts: `--tools`, `--no-tools`, `--allow`, `--deny`, `--profile`.
- `-h, --help` — Print help (see more with '--help')
- `--listen <LISTEN>` — Serve on a socket path or address instead of stdio
- `--max-connections <MAX_CONNECTIONS>` — Maximum simultaneous listener connections (runtime default: 32)
- `--max-ingress-bytes <MAX_INGRESS_BYTES>` — Maximum cumulative bytes read from one listener connection (runtime default: 134217728 bytes)
- `--sandbox <SANDBOX>` — The weakest confinement a session may select: ro|workspace|adaptive|off; off = no confinement, credentials included

Options identical to those of `ego` (see its section for their help and constraints): `--allow`, `--append-system`, `--bare`, `--deny`, `-C`, `--instructions`, `--no-hooks`, `--no-skill-safety-check`, `--no-tools`, `--output-style`, `--profile`, `--read-only-dir`, `--session-dir`, `--system`, `--tools`, `--write-scope`.

Prompt flags use the same composition as `ego run`. For example:

```sh
ego acp --system @agent-prompt.txt --append-system "Use concise answers" --bare
```

`--bare` and `--instructions` conflict. ACP hosts can also pass per-session
settings: the `it.straus.ego/systemPrompt` `_meta` key (`mode` and `text`) and `it.straus.ego/bare` in `session/new`.
See [session initialization prompt](../integrations/acp.md#session-initialization-prompt)
for the wire example and launch-default precedence.

## `ego a2a`

```text
Usage: ego a2a [OPTIONS] --listen <LISTEN>
```

Serve Agent2Agent discovery information on a local or loopback endpoint.

- `--allow-public-bind` — Serve on an address reachable from outside this machine Default: `false`.
- `-C <DIR>` — Run as if started in DIR. `ego a2a` keeps no sessions, so it takes no `--session-dir`
- `-h, --help` — Print help (see more with '--help')
- `--listen <LISTEN>` — Where to serve: a socket path, or an address such as `127.0.0.1:8080` Required.
- `--sandbox <SANDBOX>` — The weakest confinement a session may select: ro|workspace|adaptive|off; off = no confinement, credentials included

## `ego auth`

```text
Usage: ego auth [OPTIONS] <COMMAND>
```

Manage provider credentials.

- `ego auth providers` — List built-in provider sign-in and import capabilities without account access
- `ego auth usage` — Read subscription quota without generating a model response
- `ego auth login` — Authenticate and store a provider credential
- `ego auth import` — Import a key or static OAuth token from bounded piped stdin
- `ego auth rename` — Change only the selected account's display label
- `ego auth token` — Export the current credential for one explicitly selected account to a pipe
- `ego auth logout` — Remove a stored provider credential
- `ego auth remove` — Delete a saved account and its local credential without reusing its number
- `ego auth status` — Show credential type and expiry, never token values

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help

## `ego auth providers`

```text
Usage: ego auth providers [OPTIONS] --json
```

List built-in provider sign-in and import capabilities without account access

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `--json` — Emit the versioned supported-provider catalogue as JSON Required. Default: `false`.

## `ego auth usage`

```text
Usage: ego auth usage [OPTIONS] [PROVIDER]
```

Read subscription quota without generating a model response

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `--json` — Print quota and provider issues as JSON Default: `false`.
- `<PROVIDER>` — Limit the read to one stored provider

## `ego auth login`

```text
Usage: ego auth login [OPTIONS] [PROVIDER]
```

Authenticate and store a provider credential

- `--account <N>` — Select an account by its stable number within the provider
- `--device` — Prefer device-code OAuth login when the provider offers it Default: `false`.
- `-h, --help` — Print help
- `--json` — Emit authorization progress and results as JSON lines Default: `false`.
- `--method <METHOD>` — Choose API-key registration or OAuth for a provider offering both Values: `api-key`, `oauth`.
- `--renew` — Renew a saved account instead of creating a new account Default: `false`.
- `<PROVIDER>` — Provider to authenticate

## `ego auth import`

```text
Usage: ego auth import [OPTIONS] --kind <KIND> <PROVIDER>
```

Import a key or static OAuth token from bounded piped stdin

- `--account <N>` — Select an account by its stable number within the provider
- `--expires-at <EXPIRES_AT>` — Known OAuth-token expiry, in Unix seconds
- `-h, --help` — Print help
- `--json` — Emit a secret-free credential import result Default: `false`.
- `--kind <KIND>` — Credential kind supplied through piped stdin Required. Values: `api-key`, `oauth-token`.
- `--name <NAME>` — Display label for the imported account
- `<PROVIDER>` — Provider whose credential to import Required.

## `ego auth rename`

```text
Usage: ego auth rename [OPTIONS] --name <NAME> <PROVIDER>
```

Change only the selected account's display label

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `--json` — Emit a secret-free account rename result Default: `false`.
- `--name <NAME>` — New display label for the selected account Required.
- `<PROVIDER>` — Provider whose saved account to rename Required.

## `ego auth token`

```text
Usage: ego auth token [OPTIONS] [PROVIDER]
```

Export the current credential for one explicitly selected account to a pipe

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `<PROVIDER>` — Provider whose selected account to export

## `ego auth logout`

```text
Usage: ego auth logout [OPTIONS] [PROVIDER]
```

Remove a stored provider credential

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `--json` — Emit a secret-free JSON result Default: `false`.
- `<PROVIDER>` — Provider whose credential to remove

## `ego auth remove`

```text
Usage: ego auth remove [OPTIONS] <PROVIDER>
```

Delete a saved account and its local credential without reusing its number

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `--json` — Emit a secret-free account deletion result Default: `false`.
- `<PROVIDER>` — Provider whose saved account to delete Required.

## `ego auth status`

```text
Usage: ego auth status [OPTIONS] [PROVIDER]
```

Show credential type and expiry, never token values

- `--account <N>` — Select an account by its stable number within the provider
- `-h, --help` — Print help
- `--json` — Print versioned local credential presence without secret metadata Default: `false`.
- `<PROVIDER>` — Provider whose credential status to show

## `ego mcp`

```text
Usage: ego mcp <COMMAND>
```

Manage configured MCP servers.

- `ego mcp add` — Add or replace one complete server entry
- `ego mcp rm` — Remove, mask, or reveal one configured server entry
- `ego mcp ls` — List configured and admitted MCP state
- `ego mcp login` — Authorize a public OAuth client with an explicit registration strategy
- `ego mcp reload` — Reconcile every configured server, or one named server
- `ego mcp revoke-skills` — Withdraw remote skill consents for a server, or for one of its skills

- `-h, --help` — Print help

## `ego mcp add`

```text
Usage: ego mcp add <NAME> --stdio [--cwd <DIR>] [--inherit-env <NAME>]... [--skills] -- <COMMAND> [ARG]...
       ego mcp add <NAME> --http <URL> [--profile <current|legacy-sse>] [--auth <none|oauth>] [--allow-insecure-loopback] [--oauth-host <URL>]... [--skills]
```

Add or replace one complete server entry

- `--allow-insecure-loopback` — Consent to plaintext HTTP for this server on loopback or the owner network Default: `false`. Conflicts: `--stdio`.
- `--auth <AUTH>` — HTTP authentication mode Values: `none`, `oauth`. Conflicts: `--stdio`.
- `--cwd <DIR>` — Working directory for the stdio child Conflicts: `--http`.
- `-h, --help` — Print help
- `--http <URL>` — Configure a Streamable HTTP transport Conflicts: `--stdio`.
- `--inherit-env <NAME>` — Environment variable inherited by the stdio child. Repeatable Conflicts: `--http`.
- `--oauth-host <URL>` — Extra OAuth origin that may host this server's authorization, token or registration endpoint when it differs from the issuer's. Repeatable Conflicts: `--stdio`.
- `--profile <PROFILE>` — Explicit HTTP wire profile; never selected by fallback Values: `current`, `legacy-sse`. Conflicts: `--stdio`.
- `--skills` — Discover and offer this server's remote skills (SEP-2640). Loading one still asks for consent bound to its exact version Default: `false`.
- `--stdio` — Configure a subprocess transport. Its command follows literal `--` Default: `false`. Conflicts: `--http`.
- `<NAME>` — Name of the server to configure Required.

## `ego mcp rm`

```text
Usage: ego mcp rm <NAME>
```

Remove, mask, or reveal one configured server entry

- `-h, --help` — Print help
- `<NAME>` — Name of the configured server Required.

## `ego mcp ls`

```text
Usage: ego mcp ls [OPTIONS]
```

List configured and admitted MCP state

- `-h, --help` — Print help
- `--json` — Emit the typed machine-readable projection Default: `false`.
- `--mcp <NAME|@FILE>` — Also list this invocation's `--mcp` selection (NAME or @FILE); it is not probed Repeatable.

## `ego mcp login`

```text
Usage: ego mcp login [OPTIONS] <NAME>
```

Authorize a public OAuth client with an explicit registration strategy

- `--account <ACCOUNT>` — Account bound to the credential to refresh
- `--callback-port <CALLBACK_PORT>` — Loopback port registered with the authorization server (0 selects a free port) Default: `0`.
- `--cimd <CIMD>` — Published HTTPS client metadata document URL Conflicts: `--client-id`, `--dcr`.
- `--client-id <CLIENT_ID>` — Operator-issued public client ID Conflicts: `--cimd`, `--dcr`.
- `--dcr` — Explicitly use issuer-advertised dynamic registration Default: `false`. Conflicts: `--client-id`, `--cimd`.
- `-h, --help` — Print help
- `--issuer <ISSUER>` — Issuer bound to the credential to refresh
- `--refresh` — Refresh an existing issuer/resource/account-bound credential without interaction Default: `false`.
- `<NAME>` — Name of the configured server Required.

## `ego mcp reload`

```text
Usage: ego mcp reload [NAME]
```

Reconcile every configured server, or one named server

- `-h, --help` — Print help
- `<NAME>` — Server to reconcile; omit to reconcile all servers

## `ego mcp revoke-skills`

```text
Usage: ego mcp revoke-skills [OPTIONS] <NAME>
```

Withdraw remote skill consents for a server, or for one of its skills

- `-h, --help` — Print help
- `--uri <URI>` — Withdraw only the consent for this SKILL.md URI
- `<NAME>` — Server whose remote skill consents are withdrawn Required.

## `ego config`

```text
Usage: ego config <COMMAND>
```

Manage stored user configuration.

- `ego config capabilities` — Inspect managed owner transaction capabilities as JSON
- `ego config snapshot` — Read stored values and their opaque owner revision as JSON
- `ego config batch` — Atomically publish a bounded set of typed managed edits
- `ego config get` — Read one exact stored value
- `ego config set` — Store one strictly typed TOML value
- `ego config unset` — Remove one exact stored value
- `ego config ls` — List the exact stored managed projection
- `ego config edit` — Edit the complete user document in the selected external editor

- `-h, --help` — Print help

## `ego config capabilities`

```text
Usage: ego config capabilities
```

Inspect managed owner transaction capabilities as JSON

- `-h, --help` — Print help

## `ego config snapshot`

```text
Usage: ego config snapshot [OPTIONS]
```

Read stored values and their opaque owner revision as JSON

- `-h, --help` — Print help
- `--profile <NAME>` — Select the named user profile

## `ego config batch`

```text
Usage: ego config batch [OPTIONS]
```

Atomically publish a bounded set of typed managed edits

- `-h, --help` — Print help
- `--if-revision <REVISION>` — Apply only if the owner revision matches
- `--profile <NAME>` — Select the named user profile
- `--set <KEY=TOML_VALUE>` — Set a key to a TOML value Repeatable.
- `--unset <KEY>` — Remove a stored key Repeatable.

## `ego config get`

```text
Usage: ego config get [OPTIONS] <KEY>
```

Read one exact stored value

- `-h, --help` — Print help
- `--json` — Emit JSON output Default: `false`.
- `--profile <NAME>` — Select the named user profile
- `<KEY>` — Managed configuration key Required.

## `ego config set`

```text
Usage: ego config set [OPTIONS] <KEY=TOML_VALUE>
```

Store one strictly typed TOML value

- `-h, --help` — Print help
- `--profile <NAME>` — Select the named user profile
- `<KEY=TOML_VALUE>` — Managed key and its TOML value Required.

## `ego config unset`

```text
Usage: ego config unset [OPTIONS] <KEY>
```

Remove one exact stored value

- `-h, --help` — Print help
- `--profile <NAME>` — Select the named user profile
- `<KEY>` — Managed configuration key Required.

## `ego config ls`

```text
Usage: ego config ls [OPTIONS]
```

List the exact stored managed projection

- `--effective` — Show the effective run perimeter instead of stored values Default: `false`.
- `-h, --help` — Print help
- `--json` — Emit JSON output Default: `false`.
- `--profile <NAME>` — Select the named user profile

## `ego config edit`

```text
Usage: ego config edit
```

Edit the complete user document in the selected external editor

- `-h, --help` — Print help

## `ego roots`

```text
Usage: ego roots <COMMAND>
```

- `ego roots add` — Add or update one user perimeter root
- `ego roots rm` — Remove a root by its stored spelling
- `ego roots ls` — List roots stored in the selected user target

- `-h, --help` — Print help

## `ego roots add`

```text
Usage: ego roots add [OPTIONS] <PATH>
```

Add or update one user perimeter root

- `--access <ACCESS>` — Access granted to this root Default: `read`. Values: `read`, `read-write`.
- `-h, --help` — Print help
- `--profile <PROFILE>` — Select the named user profile
- `<PATH>` — Path of the perimeter root Required.

## `ego roots rm`

```text
Usage: ego roots rm [OPTIONS] <PATH>
```

Remove a root by its stored spelling

- `-h, --help` — Print help
- `--profile <PROFILE>` — Select the named user profile
- `<PATH>` — Path of the perimeter root Required.

## `ego roots ls`

```text
Usage: ego roots ls [OPTIONS]
```

List roots stored in the selected user target

- `-h, --help` — Print help
- `--json` — Emit JSON output Default: `false`.
- `--profile <PROFILE>` — Select the named user profile

## `ego rules`

```text
Usage: ego rules <COMMAND>
```

Inspect and manage persistent permission rules.

- `ego rules ls` — List the effective system and selected user rules
- `ego rules allow` — Persist one allow predicate
- `ego rules deny` — Persist one deny predicate
- `ego rules revoke` — Remove one predicate ID from both selected user lists
- `ego rules remember` — Derive persistent rules from one prepared builtin call
- `ego rules explain` — Explain one prepared builtin call without running it

- `-h, --help` — Print help

## `ego rules ls`

```text
Usage: ego rules ls [OPTIONS]
```

List the effective system and selected user rules

- `-h, --help` — Print help
- `--json` — Emit JSON output Default: `false`.
- `--profile <NAME>` — Select the named user profile

## `ego rules allow`

```text
Usage: ego rules allow [OPTIONS] <RULE>
```

Persist one allow predicate

- `-h, --help` — Print help
- `--profile <NAME>` — Select the named user profile
- `<RULE>` — Permission rule to store Required.

## `ego rules deny`

```text
Usage: ego rules deny [OPTIONS] <RULE>
```

Persist one deny predicate

- `-h, --help` — Print help
- `--profile <NAME>` — Select the named user profile
- `<RULE>` — Permission rule to store Required.

## `ego rules revoke`

```text
Usage: ego rules revoke [OPTIONS] <ID>
```

Remove one predicate ID from both selected user lists

- `-h, --help` — Print help
- `--profile <NAME>` — Select the named user profile
- `<ID>` — Identifier of the rule to revoke Required.

## `ego rules remember`

```text
Usage: ego rules remember [OPTIONS] <EFFECT> <TOOL> <ARGS_JSON>
```

Derive persistent rules from one prepared builtin call

- `-C <DIR>` — Resolve the call in this workspace
- `-h, --help` — Print help
- `--profile <NAME>` — Select the named user profile
- `--yes` — Confirm the proposed rules without a prompt Default: `false`.
- `<ARGS_JSON>` — Tool arguments as a JSON object Required.
- `<EFFECT>` — Rule effect to remember Required.
- `<TOOL>` — Builtin tool name Required.

## `ego rules explain`

```text
Usage: ego rules explain [OPTIONS] <TOOL> <ARGS_JSON>
```

Explain one prepared builtin call without running it

- `-C <DIR>` — Resolve the call in this workspace
- `-h, --help` — Print help
- `--json` — Emit JSON output Default: `false`.
- `--profile <NAME>` — Select the named user profile
- `<ARGS_JSON>` — Tool arguments as a JSON object Required.
- `<TOOL>` — Builtin tool name Required.

## `ego mcp-server`

```text
Usage: ego mcp-server [OPTIONS]
```

Serve scoped ego runs over MCP on stdio.

- `--allow-mode <ALLOW_MODE>` — Also let clients select this mode. The configured mode is always allowed Repeatable.
- `--allow-model <P/M>` — Also let clients select this model. The configured model is always allowed Repeatable.
- `--allow-root <DIR>` — Also let clients run in DIR. The directory given with -C (or the current one) is always allowed Repeatable.
- `-C <DIR>` — Run as if started in DIR
- `-h, --help` — Print help
- `--max-concurrent-runs <MAX_CONCURRENT_RUNS>` — Runs that may execute at once Default: `1`.
- `--max-resource-bytes <MAX_RESOURCE_BYTES>` — Largest resource body returned to a client, in bytes Default: `65536`.
- `--retained-requests <RETAINED_REQUESTS>` — Finished requests kept for status and resource reads Default: `16`.
- `--session-dir <SESSION_DIR>` — Override the store location

## `ego worktree`

```text
Usage: ego worktree <COMMAND>
```

Inspect or clean up a retained local worktree.

- `ego worktree show` — Inspect a durable local worktree receipt without starting a model
- `ego worktree cleanup` — Remove only a clean worktree whose commits are integrated; retain its branch

- `-h, --help` — Print help

## `ego worktree show`

```text
Usage: ego worktree show <RECEIPT>
```

Inspect a durable local worktree receipt without starting a model

- `-h, --help` — Print help
- `<RECEIPT>` — ID of the retained worktree receipt Required.

## `ego worktree cleanup`

```text
Usage: ego worktree cleanup <RECEIPT>
```

Remove only a clean worktree whose commits are integrated; retain its branch

- `-h, --help` — Print help
- `<RECEIPT>` — ID of the retained worktree receipt Required.

## `ego build-recipes`

```text
Usage: ego build-recipes <COMMAND>
```

Inspect, disable, enable or delete the learned build-output recipes of this workspace.

- `ego build-recipes ls` — List the recipes of this workspace
- `ego build-recipes show` — Print one recipe as JSON
- `ego build-recipes disable` — Stop using one recipe; it stays stored
- `ego build-recipes enable` — Use one disabled recipe again
- `ego build-recipes rm` — Delete one recipe

- `-h, --help` — Print help

## `ego build-recipes ls`

```text
Usage: ego build-recipes ls
```

List the recipes of this workspace

- `-h, --help` — Print help

## `ego build-recipes show`

```text
Usage: ego build-recipes show <ID>
```

Print one recipe as JSON

- `-h, --help` — Print help
- `<ID>` — Recipe ID, as `ego build-recipes ls` prints it Required.

## `ego build-recipes disable`

```text
Usage: ego build-recipes disable <ID>
```

Stop using one recipe; it stays stored

- `-h, --help` — Print help
- `<ID>` — Recipe ID, as `ego build-recipes ls` prints it Required.

## `ego build-recipes enable`

```text
Usage: ego build-recipes enable <ID>
```

Use one disabled recipe again

- `-h, --help` — Print help
- `<ID>` — Recipe ID, as `ego build-recipes ls` prints it Required.

## `ego build-recipes rm`

```text
Usage: ego build-recipes rm <ID>
```

Delete one recipe

- `-h, --help` — Print help
- `<ID>` — Recipe ID, as `ego build-recipes ls` prints it Required.


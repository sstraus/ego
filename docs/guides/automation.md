# Automation and agent files

Read this page in the [hosted user guide](https://ego.tuicommander.com/docs/guides/automation.html).

Headless runs put the harness into a script: an explicit prompt enters, structured
output and an exit status leave. They never stop to ask for trust or permission.
Choose the model, instructions, permitted effects, and limits explicitly.

## A bounded pipeline

```sh
printf '%s\n' 'Reply with one sentence about what a coding harness does.' | \
  ego run -m ollama/gemma4:e4b-mlx --thinking off --no-tools --timeout 30s --output json -
```

Replace the model with one your installation can resolve. To clear configured
extra roots, save `ego config set 'roots=[]'` in your user configuration first.
Select `--sandbox workspace` explicitly when you need that confinement level;
the macOS default is adaptive and can derive additional roots. Under strict
confinement, an absent root declaration grants no extra home-tree access. `-` selects stdin as
prompt. JSON writes one final object; JSONL writes live versioned public events;
text writes the answer with diagnostics on stderr. `--quiet` suppresses stderr
progress, not the result. [CLI reference](../reference/README.md) lists exits.

Headless is untrusted/bare by default. To use an instruction file, select it with
`--instructions FILE`; do not combine that with `--bare`. Tool requests outside
available authority stop with the recorded reason. `--allow` is a rule, not
workspace trust; `--no-tools` restricts the catalogue.

## Limits, schemas, retries, and images

| Control | Purpose |
| --- | --- |
| `--timeout 30s`, `--max-turns N` | Bound elapsed work or turns |
| `--max-output-tokens N` | Limit generated tokens per request, under model and system ceilings |
| `--budget 20k` / `--budget '2.5$'` | Bound tokens or money; money caps cover known recorded spend only |
| `--schema @FILE` or inline schema | Validate the final answer; the validated object becomes the result |
| `--schema-retries N` | Re-prompt after mismatch, then fail if still invalid |
| `--retry N`, repeatable `--fallback PROVIDER/MODEL` | Retry or change provider only after a delivery-safe failure |
| `--attach PATH_OR_HTTPS_URL` | Supply exact ordered image bytes before prompt text, under image capabilities and guarded URL retrieval |

Context overflow is a typed provider failure, not output truncation. It is not
blindly retried; compact the source with its explicit lifecycle operation.
Ambiguous delivery and effects are not proof that nothing ran. See
[uncertainty](../concepts/README.md).

## Executable agent files

An agent file packages invocation flags and a prompt; a skill adds instructions
inside an already-running session. They use the same bounded strict YAML envelope
but have different lifecycles.

An agent file can use `#!/usr/bin/env -S ego run --file`, standalone `---` YAML
delimiters, and a Markdown prompt body. The frontmatter must start with
`version: 1`; a file without it is refused. The other keys are optional:

| Key | Value | Same as |
| --- | --- | --- |
| `model` | `provider/model` string | `--model` |
| `effort` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max` | `--thinking` |
| `mode` | `plan`, `default`, `auto`, `accept-edits` or `yolo` | `--mode` |
| `sandbox` | `ro`, `workspace`, `adaptive` or `off` | `--sandbox` |
| `allow` | List of permission rules | `--allow` |
| `deny` | List of permission rules | `--deny` |
| `schema` | Inline JSON Schema, or `@FILE` relative to the agent file | `--schema` |
| `vars` | List of variable names used as `{{name}}` in the body | |
| `tools`, `roots` | Lists; accepted only in named task definitions | |

`ego run --file` refuses `tools` and `roots`; they are tool and root ceilings
for named task definitions, which also cannot set `allow` or `schema`. Flags on
the command line override the values in the file.

`ego run --file FILE --var NAME=VALUE` supplies declared variables. The loader
rejects unknown and duplicate fields, and variables that are declared, used in
the body and supplied must match exactly. An argv prompt and `--file` conflict,
and so do `--file` and `-`; piped stdin is appended to the body as a fenced
block of context. Variables do not turn text into shell evaluation.

A complete example, `fix-tests.ego`:

```markdown
#!/usr/bin/env -S ego run --file
---
version: 1
model: ollama/gemma4:e4b-mlx
effort: medium
mode: accept-edits
sandbox: workspace
allow: ["exec(cargo test *)"]
deny: ["exec(git push *)"]
schema: "@fix-tests.schema.json"
vars: [package]
---
Run the tests of the {{package}} package, fix any failure, and report the result.
```

and `fix-tests.schema.json` next to it:

```json
{"type":"object","required":["passed","summary"],"additionalProperties":false,
 "properties":{"passed":{"type":"boolean"},"summary":{"type":"string"}}}
```

```sh
chmod +x fix-tests.ego
./fix-tests.ego --var package=my-crate --output json
```

## Goals

A goal keeps the same executor working at ordinary idle boundaries, within a
continuation budget. The executor records completion with evidence, a known wait,
or the action it needs from the operator. No separate model or command evaluates
the goal. Intermediate progress reports do not verify it.

```sh
ego run --goal 'All tests in crates/parser pass' --goal-turns 10 \
  --allow 'exec(cargo test *)' --output json 'Fix the failing parser tests.'
```

- `--goal TEXT` sets an operator goal. `/goal TEXT` (or `/goal set TEXT`) sets
  one interactively and starts its first work turn.
- `--goal-turns N` sets the initial automatic continuation limit (default 20).
  Use `0` to stop after the first work turn. Automatic continuations also count
  toward `--max-turns`. An exhausted model-owned goal can receive 20 more turns
  with `/goal resume`; an operator-owned goal cannot use that operation.
- A known wait does not spend another automatic turn. New user input or owned
  background evidence can release it. A request for operator action stops the
  goal; use `/goal set TEXT` to start a new goal after resolving it.
- `/goal show`, `/goal stop` and `/goal achieve` inspect, cancel or settle the
  goal. `ego resume ID --goal-operation show|stop|achieve` does the same without
  starting a turn.

## CI posture

`--profile ci` or `EGO_PROFILE=ci` explicitly selects the CI contract; ambient
`CI` does not. The profile requires explicit instructions, a headless prompt and
credential source, and pre-existing absolute session/artifact roots disjoint from
each other and the workspace. An admitted outcome publishes one canonical sanitized
bundle, independently of stdout's JSONL stream. Admission failures publish none.
Full keys and invariants are in [configuration](../reference/configuration.md).

Sources: [agent-file parser](../../crates/ego-cli/src/agent_file.rs),
[schema validator](../../crates/ego-cli/src/schema.rs),
[prompt ownership](../../crates/ego-cli/src/prompt.rs), and
[agent-file tests](../../crates/ego-cli/tests/it/agent_file.rs).

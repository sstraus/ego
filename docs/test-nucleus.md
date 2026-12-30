# Test nucleus

The nucleus is the short list of contracts whose tests stay mandatory. Outside it, tests are
not written by default. A test outside the nucleus that breaks because of an intended change
is deleted, not rewritten. Approved by Boss on 2026-12-11 (method and scope); Boss approves every change to this file.

The evidence comes from the history analysis of 2026-12-11, window from 2026-09-15:
`~/Gits/personal/orchestrator/reports/ego/2026-12-11-test-value.md`. In short:

- **Failure episodes:** 134 classified agent test-failure episodes produced 3 real regression
  catches (4 episodes), against 38 cases where an existing test was wrong and 27 flaky or
  environment-bound runs.
- **Escaped bugs:** of 140 bugs that reached a release, 8 broke existing behaviour and 93 were
  cases of new work that nobody asserted. A test file already existed in 118 of them.
- **Near-miss:** on 2026-12-05 codec v13 refused every v12 log written by 0.5.0. No test held a
  released log; a person noticed on master.

The skill `test-janitor` maintains this file.

## Entries

Each entry names a contract, the paths that hold its tests, and the evidence that admitted it.

### N1 Guards: cheap repo-wide invariants

| Contract | Tests | Evidence |
|---|---|---|
| A change to any serialized session-state type bumps the snapshot version | `snapshot_version_guards_*` in `crates/ego-tools/src/store/snapshot.rs`, `crates/ego-tools/tests/it/session_codec_snapshot.rs` | 1 A catch (2026-12-05: a changed state type without a version bump) |

`architecture_docs.rs` (event list against the enum), the `docs/reference/cli.md` freshness check
and `catalogue-check` are not in this group: they caught no regression (4 C, 3 E). They stay
as generated-artifact checks or go, at Boss's choice.

### N2 Seams: producer/consumer contracts

Test the semantics at the seam, not only its wiring. Inputs and failure cases come from the
contract, written before the code.

| Contract | Paths | Evidence |
|---|---|---|
| What reaches the provider: history replay, call ids, captures recorded as local steps, foreign provider state dropped, replayed arguments bounded, capacity versus error classification | `crates/ego-cli/tests/it/custom_commands.rs`, `crates/ego-core/tests/common/context_window.rs`, `crates/ego-ai/tests/it/{conformance,invariants}.rs`, the provider-request tests of `crates/ego-core/tests/it/turn.rs` | A catch: 4 `custom_commands` tests and the TUIC host replay caught #1325 sending a capture as a provider tool call without an id. Escapes #88/#89 (foreign reasoning state failed every turn after a provider switch), #68, #137 |
| ACP host contract with TUICommander: the frozen v1 surface, v2 standard lifecycle (new, load, resume, fork, close, delete ordering), settlement, and busy/idle as the host sees it | `crates/ego-acp-durable/tests/it/{v1_frozen,standard_conformance}.rs`, `crates/ego-cli/tests/tuicommander_host_094.rs`, `crates/ego-cli/tests/it/tuicommander_compatibility_092.rs`, the maintainer ACP conformance runner | CONTRACT_BREAK #59 (ACP recovery lost in an integration). Detectable host escapes: #7, #46, #106, #113 (idle announced while compaction or background work ran), #65 (acp-tck). A golden here changes only with an entry in the v1-frozen or ACP decision record |
| Configuration and policy precedence survives composition: profiles, accounts, instructions, rule publication | `crates/ego-cli/tests/it/{effective_perimeter,credential_override_receipts}.rs`, `crates/ego-core/tests/it/{policy_control_paths,policy_control_path_aliases,project_grants}.rs` | CONTRACT_BREAK #18 (integration dropped account and instruction precedence), #107 (yolo writes and administrator denials not retained) |

### N3 Irreversible: durable formats, authority, secrets, destructive operations

| Contract | Paths | Evidence |
|---|---|---|
| Shipped durable formats stay readable: session log codec v12 onward, continuation journals, suspended sessions | `tests/fixtures/shipped/**` with `SHA256SUMS`, `crates/ego-tools/tests/it/{shipped_fixtures,codec12_log}.rs`, `crates/ego-core/tests/it/codec.rs` | Repository rule. Near-miss 2026-12-05: codec v13 refused 12,513 sessions of 0.5.0 (`91be16bd2`). Frozen fixtures are never rewritten |
| Permission decisions, confinement and sandbox perimeters: rules, owner floor, roots and receipts, read-only proof, protected write floors, Seatbelt, bwrap and Landlock | `crates/ego-core/src/permit/**` tests, `crates/ego-core/tests/it/{permit,permit_privacy,owner_administration,system_perimeter,shell_disclosure_paths}.rs`, `crates/ego-core/tests/ui/*` (authority types cannot be forged), `crates/ego-tools/src/exec/{seatbelt,bwrap,privacy}_tests.rs`, `crates/ego-tools/tests/{exec_contract,config_floor_admission}.rs`, `crates/ego-cli/tests/it/{sandbox_read_perimeter,session_confinement_drift,acp_sandbox_grants}.rs` | A catch (read-only root grant, 2026-11-09). CONTRACT_BREAK #39 (read-only proof lost). About 25 detectable escapes in permit, roots and sandbox (#0, #8, #12, #119, #122, #123, #129, #134, #143, #147, #148); platform ones (#3 backslash owner floor, #49 bwrap mount order, #115 Landlock) need the Linux and Windows CI lanes |
| Credentials and secrets: isolation per account and provider, masking, judge redaction, OAuth bearer binding | `crates/ego-core/tests/it/{credential_defaults,credential_read_grants,credential_security,judge_credentials,judge_credential_redaction}.rs`, `crates/ego-tools/tests/it/{secret_inventory,secret_masking}.rs`, `crates/ego-ai/tests/it/azure_credential_binding.rs`, account isolation tests in `crates/ego-cli` | Irreversible. Escapes #73 (cloud credentials not isolated), #54 (OAuth 401 not bound to its bearer), #51 (privacy owners and links) |
| Destructive file and session operations: checkpoint restore and rewind, session delete and retention, worktree removal | `crates/ego-tools/src/checkpoint/restore/tests.rs`, `crates/ego-tools/tests/it/checkpoint_contract.rs`, `crates/ego-cli/tests/it/rewind.rs`, `crates/ego-cli/src/rewind/journal_tests.rs`, `crates/ego-tools/src/store/retention/tests.rs`, `crates/ego-cli/tests/it/worktree.rs` | Irreversible. Escapes #57 (late save overwritten during restore), #28 (forks expired after their sources), #16 and #74 (Windows file identity and worktree removal) |

### N4 External input: provider wire formats

| Contract | Paths | Rule |
|---|---|---|
| Provider request and stream decoding | `crates/ego-ai/tests/goldens/**`, `crates/ego-ai/tests/fixtures/**`, `crates/ego-ai/tests/it/deprecated_spellings.rs` | Only fixtures recorded from the real endpoint, with provenance and date. `VendorSchemaDerived` files are documentation-derived and are replaced by a recording when a credential exists. Retired-field tests stay (repository rule). Escape #165 was fixed with a captured payload |

The CLI goldens in `crates/ego-cli/tests/goldens/{render,launch,plan}` and `public_golden.rs` are
not part of the nucleus: they are regenerated by the code under test.

## Outside the nucleus

Not written by default. They are deleted when they break on an intended change, and reduced
by `test-janitor` area by area.

| Area | Evidence |
|---|---|
| `crates/ego-cli/tests/live_surface_pty` (PTY suite) | A 0, D 7, C 7; 47.6k lines of churn, 436 of 1,041 touches were test-only repairs. Its escapes are terminal and UX, which the smoke check covers |
| `crates/ego-cli/src/{repl,render,terminal,output}` inline tests and the render, launch and plan goldens | 14.7k lines of churn, 92% followed code; 15 UX_VISUAL escapes passed them |
| `crates/ego-acp-durable` and `crates/ego-acp` outside the host contract | A 0, C 24, B 10 |
| `crates/ego-core/tests/it/turn.rs` outside the provider-request and permission cases | 60k lines of churn; B 10, C 7, E 5 |
| `crates/ego-cli/tests/it` outside the files named above, `crates/ego-mcp` (except OAuth credentials) | 63k lines of churn, 75–77% followed code; no A catch |
| `architecture_docs.rs`, `reference.rs`, `grammar.rs` and other source-text tests | C 4, E 3; doc and generated-artifact drift, not behaviour |
| Files named after a critic or round (13 files, about 75 tests), ignored golden writers, test-only `#[cfg(test)]` hooks in production (132) | Kill list of `test-janitor` |
| `e2e/security-friction`, `evals/` | Evaluations, not tests; not in CI |

## Release smoke check

Run this before publishing a candidate, on the release binary (`make release-local`). Escaped bugs
there were platform, provider or terminal behaviour, which unit tests did not catch.

1. Real providers: `just smoke <providers>` for every family with a credential (OpenAI API and
   Codex subscription, Anthropic, OpenRouter, Gemini, xAI, Copilot, DeepSeek, ollama). Check the
   catalogue against current provider notices: fast mode, speed tiers, pricing.
2. Resume a real session written by the previous release, and one written by the release before it.
3. Interactive terminal on macOS: model picker, composer, clipboard image paste, busy Ctrl+C keeps
   the terminal raw, Ctrl+Z with the Kitty keyboard, `/clear`, `/compact` during a turn, queued
   prompts, status and usage rows, a custom command with a shell capture.
4. ACP with TUICommander, v1 and v2: new, load, resume, fork, close and delete; busy stays busy
   through compaction and background work; a permission dialog; cancel one tool; the maintainer ACP conformance runner.
5. Sandbox on macOS (Seatbelt) and Linux (bwrap and Landlock): cargo and pnpm in the workspace, a
   write outside the workspace asks, read-only roots stay read-only, network off.
6. Windows: paths with backslashes and spaces, PATHEXT, a custom command through cmd.exe,
   worktree create and remove, Alt-code input.
7. MCP: an OAuth server (login, expired token), auto-attach, `/tools` lists admitted tools.

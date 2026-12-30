# Design limits

Check this record before filing an ego bug. Add an entry when a reported behavior is verified as part of the design, not a defect. State what was observed, why it is intentional, a practical workaround if one exists, the source location or commit, and the date. Update an entry if the design changes.

## Windows idle Ctrl+Enter remains a newline

- **Observed:** Native Windows LF records are parsed as Enter with Control, the same key event used for Ctrl+Enter. Treating that event as idle submission caused seven multiline/paste/echo/history PTY regressions in the 0.6.0 candidates after `a0b92389b`.
- **Why by design:** Preserve complete multiline drafts on Windows: Ctrl+Enter steers only while work is busy and inserts a newline when idle, including when a turn ends before the key arrives. Other platforms retain idle Ctrl+Enter submission. The coordinator approved this platform-specific behavior on December 30, 2026 (#1605-7e3b).
- **Workaround:** Press Enter to submit the idle Windows draft; do not rely on Ctrl+Enter to submit after a busy-to-idle transition.
- **Source:** `crates/ego-cli/src/repl/seat/edit_mode.rs`; native Windows key-record capture and PTY regression logs reviewed for #1605-7e3b; regression commit `a0b92389b`.
- **Date:** 2026-12-30.

## Provider-selected reasoning sessions require a current reader

- **Observed:** ego 0.5.9 refuses a copied session that contains `provider_default`, with an unknown-variant error at the physical record. It does not silently select another effort or send a generation request.
- **Why by design:** This internal value records provider-selected reasoning when the model offers no selectable effort. Older sessions remain readable by current ego. The session codec and event versions do not change.
- **Workaround:** Open these sessions with a version that supports provider-selected reasoning.
- **Source:** Story #1566-1a84; native 0.5.9 evidence in `~/Gits/.tmp/1566/older-reader-refusal.json`.
- **Date:** 2026-12-26.

## Session image replay uses a product budget, not a measured provider limit

- **Boundary:** Replayed image payloads use a conservative 4 MiB decoded-byte product budget. At each chronological budget crossing, oldest images become text markers until retained bytes fall to half the budget, keeping earlier projected blocks stable as subsequent images consume that headroom. The newest image is retained even when it alone exceeds the budget. Stored evidence is not erased. Native attachments and tool images share the budget. Per-image support checks run before this replay, then model-specific count and total-byte limits apply to its survivors; the historical image count cannot shift the replay starting point. Native attachments still reserve the model budget.
- **Evidence:** The first investigation recorded a successful full request with 18 images and 4,866,529 raw image bytes. A later history with 7,090,901 raw image bytes failed on 2026-12-23 (#1539-8097). The failed transport mode and its exact wire size were not established.
- **Open limit:** The conservative 4 MiB product budget leaves margin below the successful image load; it is not a threshold measured between the successful and failed loads. It is not a measured provider limit. The budget does not bound the newest image or non-image history and does not establish provider acceptance. On 2026-12-25, nine live samples on the Responses WebSocket binding bracketed size-associated send failure: 6,171,040 raw bytes answered, while 6,361,817 raw bytes was the smallest failed sample (broken pipe during send). Its per-image product ceiling is the largest passing source, 6,171,040 raw bytes; this is not a claimed exact backend or protocol maximum and does not identify the failing server/network layer (#1551-f2d7).
- **Per-image byte ceiling:** The shared replay ceiling is the smallest of the model’s declared raw limit, its base64-byte limit converted to raw bytes with `(limit / 4) * 3`, and the transport’s raw-image allowance, when present. A live Messages response on 2026-12-25 refused 11,078,740 base64 bytes for an 8,309,055-byte source against a 10,485,760-byte maximum; the next text-only turn repeated that refusal on unchanged ego (#1551-f2d7). New native attachments above it receive a source-named refusal; old native attachments and tool evidence become source-named receipts. This covers byte limits, not every unsupported format or dimension after a model switch (#1553-d728).
- **Source:** `crates/ego-core/src/generator/capabilities.rs`.
- **Date:** 2026-12-25.

## Owned completions do not renew an exhausted goal allowance

- **Observed (2026-12-10):** A background process settled after its goal reached
  the automatic-continuation limit. The completion wake collected and journaled
  its result, but did not start another model turn.
- **Intent:** Evidence delivery is not a new operator grant. The turn boundary
  collects owned evidence before applying `automatic_work_stopped`
  (`crates/ego-core/src/turn/lifecycle.rs`, `crates/ego-core/src/goal/continuation.rs`;
  admission guard `85492acf7`). A new operator request or allowance is needed
  for further work. The native host sees owned work as busy and the stopped goal
  as awaiting the operator, not plain idle or a failure (#1474-b86c, #1483-0394);
  direct coordinator mail remains model-owned. A Blocked goal remains terminal,
  but does not veto a new owned-result turn; consuming that result does not resume
  the goal or renew its allowance (#1563-95c6).
- **Evidence:** a maintainer investigation distinguishes the completed wake from
  the missing host error signal.

## Offline measurement requires a working unconfined host control

- **Observed (2026-12-24, #1546-7db4):** Three MCP-reporting tests could not start their offline turn because the non-loopback TCP control timed out. Native socket samples and Application Firewall logs showed queued inbound flows for the actual probe-listener executable. `socketfilterfw --getappblocked` reported permitted before those flows could complete, including when queried with the resolved binary path.
- **Boundary:** Offline admission requires an acknowledged unconfined TCP/UDP exchange on loopback and a usable non-loopback address before measuring isolation. An unavailable control means the guarantee is not verifiable on that host; it is not evidence that the backend permits networking. Ego does not admit an unverified offline run, even with `--sandbox off`.
- **Host precondition and remedy:** An unanswered macOS Application Firewall prompt for a new worktree binary can hold its incoming probe traffic. The worktree binary was allowed at 16:18:54 on December 24, 2026, and the three tests then passed. Answer that firewall prompt, then resume validation from the same worktree so the retry uses the same binary path. Check the actual listener process, its resolved executable, and its control exchange, not just a permission query. Changing sandbox level cannot repair an unconfined control; do not silently skip the MCP-reporting assertions.
- **Source:** `crates/ego-tools/src/exec/probe.rs` (`OfflineProbe::controls`, `select_nonloopback`); `crates/ego-cli/src/run/port_adapters.rs` (`unmet_confinement`); native investigation and retained host logs for #1546-7db4.

## Windows has no confined execution backend

- **Observed:** A native Windows interactive launch with explicit `--sandbox workspace` refuses startup before any provider request, reporting that no confinement backend can demonstrate the required read/write guarantees. The retained story 732 producer-cluster capture proves this refusal after project trust; permission mode `yolo` does not bypass it.
- **Why by design:** `confinement_backend` names a backend only for macOS and Linux. Missing capabilities become a usage error, not an unconfined continuation. Explicit `ro`, `workspace`, and offline guarantees must not be reported as enforced on Windows.
- **Workaround:** An owner may explicitly select `--sandbox off` when unconfined execution is acceptable; granting a root or approving a tool does not add a backend.
- **Source:** `crates/ego-cli/src/run/port_adapters.rs`; `tests/it/windows_unconfined_admission.rs`; `~/Gits/.tmp/results/ego-732-pty-producer-clusters.raw.stderr.log` on `ef0d6b8a0c6a52842b8fbc8f1e4c50aa34f821a5`.
- **Date:** 2026-12-10.

## Windows executable identity uses the 64-bit native file index

- **Boundary:** Windows executable observation uses the safe `winapi-util` 0.1.11 handle-information wrapper, which queries `GetFileInformationByHandle`. Its volume serial number plus 64-bit file index is the native identity, alongside SHA-256, file size, attributes, creation/write times and named/resolved path checks. This is not the 128-bit `FileIdInfo` identity; the 64-bit index is not guaranteed unique on ReFS. ReFS identity/replacement behavior has not been verified natively.
- **Why by design:** The coordinator approved the existing safe wrapper for #732-5e09 rather than introducing an unsafe-code exception or changing the workspace lint. Native information errors and unavailable required timestamps leave identity incomplete, never reusable allow. The no-follow resolved-leaf handle rejects reparse points, and observation excludes concurrent write/delete handles. These checks do not pin all ancestor directories or remove the path-based interval between revalidation and process creation. The wrapper does not expose metadata change time; fresh-approval metadata checks therefore use creation/write times, and final spawn still rehashes content.
- **Workaround:** Use an executable on a filesystem with stable 64-bit file indices, such as NTFS; no equivalent uniqueness guarantee is claimed for ReFS. A future 128-bit adapter requires a separately approved safe boundary.
- **Source:** `crates/ego-tools/src/exec/identity.rs`, `identity_windows.rs`; Microsoft `BY_HANDLE_FILE_INFORMATION` documentation; coordinator decision on December 9, 2026.
- **Date:** 2026-12-09.

## A launch without a known vendor or with unnumbered accounts does not choose between them

- **Observed:** A launch without an account selector can report `multiple anthropic accounts match` when two matching saved accounts exist.
- **Why by design:** `select_connection` chooses an explicit stable account ID, the sole matching account, or, for a known vendor, the account with the lowest owner-visible number from `ego auth status VENDOR` (#1463-7544). Display labels and map iteration never decide which identity receives a conversation, so a vendor with an unnumbered matching account, or a launch without a vendor, stays ambiguous.
- **Workaround:** Give the launch an owner-chosen `--account N`, or run `ego auth status VENDOR` so that every account has a number. A global `connection` default applies to one vendor only.
- **Source:** `crates/ego-core/src/config/connection.rs` (`select_connection`); `docs/reference/configuration.md`, "Named account connections".
- **Date:** 2026-12-06; updated 2026-12-08.

## An uncertain append can prevent session finalization

- **Boundary:** A store error can arrive after a journal record was written. Finalization refuses to return state while the record's durability is unresolved. It reports the original append error without replaying the append or claiming the record is durable.
- **Workaround:** Resolve the reported store error and use the `ego resume ID` command shown in the diagnostic to reopen the saved journal before repeating an action.
- **Source:** `SharedJournal::try_into_state` in `crates/ego-core/src/turn/journal.rs` (#1190-7d39).
- **Date:** 2026-11-23.

## An Auto tool proposal is not a preview

- **Observed:** A live Auto judge returned `allow` for a synthetic file read despite an explicit request for review only; the runtime then executed the read. The verdict was fresh, not reused from cache.
- **Boundary:** Executable tool calls go through execution admission. If the Auto judge authorizes the call, no second question is required. Natural-language review wording is not a runtime no-effect control; this does not make the judge's mistaken authorization expected behavior.
- **Workaround:** For review without effects, inspect the proposed command without submitting it as an executable tool call. Read-only confinement alone does not block reads.
- **Source:** `TurnLoop` judge settlement in `crates/ego-core/src/turn/mod.rs`.
- **Date:** 2026-11-20.

## Auto mode admits recognized development commands

- **Boundary:** Auto mode can admit recognized development commands such as `make`, `just`, and `npm run` without consulting the permission judge. Project runners can execute workspace recipes and scripts. Git commits can run hooks, including hooks found through an owner-set `core.hooksPath` inside the worktree. `git commit -F <file>` and `git commit --template <file>` can read files to supply commit message text.
- **Why by design:** The development workflow treats these as routine operations and relies on the run's sandbox and roots to confine their effects.
- **Workaround:** Use Default mode when working in a checkout where recipes, scripts, commit hooks or commit message file reads need review.
- **Source:** `crates/ego-core/src/permit/dev_commands.rs` and `crates/ego-core/src/permit/grant.rs` (#961-8b4e, restated in #1264-0cc4).
- **Date:** 2026-12-05.

## Image publication requires filesystem no-clobber support

- **Observed:** The image filesystem adapter propagates an error if its atomic create-only publication cannot run. It never falls back to replacing the target. This is verified in source; no unsupported volume was tested.
- **Why by design:** The no-overwrite promise takes priority over producing an image on every filesystem. On Unix, the pinned `tempfile` 3.27.0 adapter uses a no-replace rename where available and, for selected unsupported-operation errors, a hard-link fallback. Failure of those operations is returned to the caller.
- **Workaround:** Select an output directory on a filesystem that supports the required operation. The image-generation request can complete before publication fails; this boundary does not cancel or retry that request.
- **Source:** `PreparedReplacement::commit_new` in `crates/ego-tools/src/fs.rs`; dependency `tempfile` 3.27.0, `src/file/imp/unix.rs`, `persist`. No specific filesystem or network volume is classified as supported or unsupported by this evidence.
- **Date:** 2026-11-10.

## Turn metadata and host activity

- **Observed:** Rich turn events do not by themselves make a host show a turn as busy.
- **Why by design:** The host activity signal is separate from native turn metadata. Ego emits a coarse busy signal at turn start and idle at turn completion.
- **Workaround:** When diagnosing an activity indicator, inspect the coarse activity signals as well as the turn events; do not infer host state from metadata alone.
- **Source:** `crates/ego-cli/src/run/interactive_driver.rs`, `Announce::signal`.
- **Date:** 2026-11-06.

## Ctrl+B promotes exec, not arbitrary tool calls

- **Observed:** Pressing `Ctrl+B` while the Working row names `call_tool` reports `no running exec to background`.
- **Why by design:** The shortcut promotes an admitted foreground `exec` process to the session-owned detached-exec registry. It does not detach an arbitrary MCP tool request; the row names the current model-requested tool, not an executable process.
- **Workaround:** For a command, request `exec` with `background=true` or promote an active foreground `exec` with `Ctrl+B`. For a standalone agent, request `task` with `background=true`. MCP Tasks require the opt-in and support from the server; they do not make `Ctrl+B` promote a live call.
- **Source:** `CLI.md`, sections on foreground `exec`, background tasks and the interactive surface; `crates/ego-cli/src/repl/seat/action_execution.rs`, `HostCommand::Background`.
- **Date:** 2026-11-06.

## Approval does not change confinement

- **Observed:** A command can still be refused after approval or in `yolo` mode.
- **Why by design:** Permission mode and operating-system confinement are separate authorities. Approval does not lift the sandbox, and `yolo` does not switch it off.
- **Workaround:** Inspect `/config perimeter` and the refused path; select an appropriate sandbox and roots when starting the session.
- **Source:** [Permissions and confinement](guides/permissions.md#permission-modes); commit `7c1a6714e`.
- **Date:** 2026-11-06.

## No approval prompt in headless work

- **Observed:** Headless work exits with status 3 when a required approval is unavailable rather than asking a person.
- **Why by design:** Headless work has no interactive approval seat.
- **Workaround:** Arrange the appropriate permission before starting the headless run, or use an interactive session.
- **Source:** [Permissions and confinement](guides/permissions.md#permission-modes); commit `b15759c63`.
- **Date:** 2026-11-06.

## Remembered shell commands are exact

- **Observed:** A remembered permission for a shell command does not match a different script, even when the scripts run similar commands.
- **Why by design:** The rule records the exact rendered argument list, including the script; it is not a general grant for the shell or commands inside it.
- **Workaround:** Preview and approve the new invocation with `ego rules remember`, or use the interactive approval prompt.
- **Source:** [Permissions and confinement](guides/permissions.md#rules-and-remembered-decisions); commit `7c1a6714e`.
- **Date:** 2026-11-06.

## A configuration error never stops ego, and never widens authority

Decided 2026-11-08. A configured root that no longer exists, or cannot be
resolved, is skipped or narrowed with one note on stderr and one in the model's first request;
ego starts. The limit is authority: an entry that restricts keeps restricting through its
nearest existing canonical ancestor plus the missing tail, and only entries that would grant
access are dropped. Other configuration errors (an unparsable file, an unknown key) keep their
own handling; this contract covers perimeter roots only.

## A permanent root approval is verified from its original session journal

- **Observed:** A saved root with a `consent` receipt is admitted only when `JsonlStore::resume` reads the receipt's source journal and finds a `PermanentRootGranted` record with the exact path, access and revision. Two failures stay distinct, and both leave the root unadmitted. `receipt journal could not be verified: REASON` means the journal could not be read (unsupported codec version, missing or damaged journal, I/O error); the approval may still be valid. `has no matching committed receipt` means the journal was read and holds no exact approval; only then is `ego roots rm` and a new approval the right action.
- **Why by design:** Admission fails closed on both. A diagnostic that calls an unreadable journal "missing" would tell the owner to revoke a valid approval and approve it again. The reason carries no journal values, because decoder text can hold private content.
- **Case on record (2026-12-05):** The owner's nine reported roots hold receipts in existing codec v12 journals. They read as absent when a build could not decode v12 (the build wrote codec 13 and refused older logs). Reading codec 12 again (story 1325-cbff) admits all nine without changing `config.toml` or any journal. Receipt verification depends on that reader: removing codec 12 support from `OLDEST_READABLE_CODEC_VERSION` makes every receipt in a v12 journal report `could not be verified` until the journal is migrated or the root is approved again.
- **Workaround:** Run an ego build that reads the journal's codec. Do not remove or re-approve a root that reports `could not be verified` until the original session journal is checked.
- **Source:** `crates/ego-cli/src/run/profile_roots.rs` (`admit_noted`), `crates/ego-core/src/store/codec.rs` (`OLDEST_READABLE_CODEC_VERSION`), `crates/ego-cli/tests/it/effective_perimeter.rs` (`receipt_journal_errors_are_not_reported_as_missing_approvals`).
- **Date:** 2026-12-05.

## Session cost is not reconciled with provider invoices

- **Observed:** `ego usage` reports recorded session cost, but it does not show the amount that the provider invoice charges for that session.
- **Why by design:** The audited provider cost APIs aggregate by organization, workspace, API key, actor and model, with time buckets. They do not identify an ego session, so a session share of an invoice can only be guessed. Ego records the cost that the provider reports in a response when the wire carries it, or prices the recorded token usage at response time. Recorded cost is never repriced.
- **Workaround:** To compare with an invoice, use an API key or workspace that only ego uses, and compare totals for the same period in the provider console.
- **Source:** `crates/ego-core/src/cost.rs`; audit of the provider cost APIs.
- **Date:** 2026-11-08.

## Auto-mode judge evidence and selection

- **Observed:** An unset `permissions.judge` follows the main model and can use a small model. Judge evidence includes at most 256 roots and the 50 most recent session answers. A cross-provider judge sees a structural command skeleton instead of raw argv.
- **Why by design:** Following the main model avoids imposing a separate model choice. Root and precedent limits bound prompt size. The cross-provider projection limits disclosure of command arguments to another provider. Session approval fingerprints are separate from the bounded judge precedents.
- **Workaround:** Set `permissions.judge` to an explicit provider/model when a different judge is needed. For missing context or arguments, review the resulting question and provide the necessary authority through the normal approval flow.
- **Source:** `crates/ego-core/src/permit/judge.rs`, `crates/ego-core/src/permit/session_approvals.rs`.
- **Date:** 2026-11-08.

## The ego administration check recognises direct use only

- **Observed:** A model can still change ego's configuration through a script or an interpreter that calls `ego` itself, such as `python3 -c`, `node -e` or a shell script in the workspace, through `cargo run -- roots add`, through `sudo -u user ego`, or through an alias or a renamed binary.
- **Why by design:** The check reads the argv and shell command lines for `ego` in the position where a program runs, through launchers such as `env`, `nice`, `timeout` and `xargs`, nested `sh -c`, `eval`, command substitutions and here-documents. It is a policy against direct use, not a sandbox: the process that a script starts is not known before it runs. An unknown program is asked about anyway, and the control files of ego are protected paths for sandboxed processes.
- **Workaround:** Keep the sandbox on and the user configuration directory out of writable roots. Review an interpreter or script that mentions `ego` before approving it.
- **Source:** `crates/ego-core/src/permit/owner_administration.rs`.
- **Date:** 2026-11-09.

## The terminal host owns the scrollback viewport

- **Observed:** When the operator scrolls the terminal back and presses Down, ego does not move the view back to the input. ego has no Down action for this.
- **Why by design:** ego paints its input inline on the primary screen, so the scrollback and its display offset belong to the terminal host. No standard control sequence lets an application scroll the host viewport without writing rows. The supported host, TUICommander, already handles this: while its view is scrolled back, a Down with no modifier jumps to the bottom and is not sent to ego. ego's draft, caret, menu and history do not change. At the bottom, Down goes to ego, and ego keeps its menu, multiline and history behavior. Other terminal hosts were not verified.
- **Workaround:** In TUICommander, press Down or Cmd+End, or type a key: input also returns the view to the bottom. In another host, use the host's scroll-to-bottom command.
- **Source:** `tuicommander/src/components/Terminal/CanvasTerminal.tsx` (keydown handler and `writePty`); `crates/ego-cli/src/repl/seat/edit_mode.rs`.
- **Date:** 2026-11-14.

## Long exec answers show the last 4 KiB, not every diagnostic

- **Observed:** When the text of an `exec` stream is longer than 4 KiB after progress folding, the model answer shows only its last 4 KiB and a `read_tool_result` reference. This applies to every UTF-8 output, build or not, and to failures. On recorded failing test runs the answer kept every failing test name from the final summary and the exit code, but not most panic messages: 0 of 2, 0 of 9 and 1 of 7. A stream above 64 KiB is first cut to its first and last 32 KiB, so the middle of a long log is never in the answer.
- **Why by design:** The answer is bounded so that a long build cannot fill the context. The complete stdout and stderr stay in the session evidence, and the exit status stays visible. Line rules that are learned for one command apply only to successful runs, and on long recorded outputs their 6 KiB bound falls back to the complete answer. A selection of diagnostics from the whole log needs a reviewed contract and an owner decision first.
- **Workaround:** Read the complete output with `read_tool_result` (32 KiB pages), or run a narrower command, for example one test filter.
- **Source:** `crates/ego-core/src/exec_output.rs`, `crates/ego-core/src/permit/tool.rs` (`compact_process_progress`), `crates/ego-tools/src/exec/process.rs` (`BoundedPreview`); CLI.md section 7.5.
- **Date:** 2026-11-14.

## Empirical cache learning excludes helper-interleaved cohorts

- **Observed:** The three-cycle cache learner resets on an admitted judge, goal-check, hook or compaction request in the same session. Mirrored child request starts also reset the empirical cohort, even when their accounting records omit cache metadata.
- **Why by design:** A helper can refresh or replace the same provider prefix. Its request does not carry the main request's continuity proof, so combining observations across it would not establish one comparable cohort. Mirrored child starts represent actual requests and can refresh a shared lineage prefix.
- **Workaround:** Use a known provider TTL or an explicit profile TTL when helper-interleaved sessions need an idle deadline. Such a fallback is not empirical evidence.
- **Source:** `SessionState` `GenerationStarted` reducer.
- **Date:** 2026-11-14.

## Empirical cache learning needs full-input transport proof

- **Observed:** Incremental connection-local continuations and requests without actual dispatch metadata do not contribute to the session cache lifetime estimate. Mixing HTTP, fresh WebSocket and reused full-input WebSocket dispatches resets the cohort.
- **Why by design:** The logical input hash does not prove that a connection-local continuation has the same cache retention as a full-input request. The adapter records the actual dispatch mode in the settled journal; it does not predict the mode before the send. Three similar cold gaps also need a nearby confirmed hit before any idle deadline is published.
- **Limits:** A confirmed hit must report cache reads that cover the entire previous input total. Partial positive reads reset the cohort, including reads only one token short. If the provider reports cached input in blocks, this strict rule can prevent learning; cached-token granularity and convergence on the subscription endpoint have not been measured. Together with excluded steady-state continuations, this can leave `cache=unknown` indefinitely. No practical convergence claim is made without a live trace. The estimate assumes comparable full-input requests populate or renew the cache, applies only to the observed transport mode, and can be inflated by an unobserved actor that resends the same prefix. It is not a provider guarantee. Forward wall-clock changes can also inflate observed gaps; only backward changes are rejected.
- **Workaround:** A known request TTL or explicit profile TTL remains authoritative. No model or transport equivalence or token-block tolerance is inferred to make an estimate appear.
- **Source:** `CacheTransport`, `CacheLifetimeLearning`, adapter dispatch and attempt settlement.
- **Date:** 2026-11-14.

## Only `/compact` and `/fork` carry session roots to another session

- **Observed:** `/compact`, automatic compaction (interactive and headless) and `/fork` carry the source's session roots. `/clear`, `/new` and session selection proceed without them: the new or selected session asks again when it needs a root.
- **Why by design:** The process policy and OS guard were admitted for the source. A successor may reuse them only when its own journal holds the same `SessionRootGranted` receipts, written in the successor's seed in the same atomic publication that creates it. A root revoked before the change is not carried. A fresh or selected session has no such receipt, so it re-enters full admission, which rebuilds the policy from its own journal. `/clear` and `/new` from a session without session roots keep the faster in-process start.
- **Workaround:** Use `/compact` or `/fork` to keep the grants. Owner sandbox grants travel with compaction as before. A provider switch forks with the same roots, because they are filesystem authority independent of the account.
- **Source:** `crates/ego-cli/src/run/driver_runtime.rs`, `crates/ego-core/src/session.rs` (`with_session_roots`), `crates/ego-tools/src/store/jsonl_store.rs` (seed validation).
- **Date:** 2026-11-26.

## A new interactive input phase does not retain the previous provider socket

- **Observed:** After a completed turn leaves the native seat waiting for input, the next input phase binds a new generator to its cancellation token and effect ports. The first Codex request in that phase is a full request on a fresh WebSocket, even if the encoded model, system text and tools have not changed. Subsequent requests inside that phase can continue on that socket.
- **Consequence:** The provider can still read a cached prefix on the full request. A lower read ratio does not by itself establish a local prefix invalidation; the footer reports cumulative token-weighted cache reads, not the last request's read ratio.
- **Boundary:** Reusing the socket across phases requires a connection owner independent of the prior turn's cancellation token, deadline and effect ports. Reusing the existing transport object would inherit the prior turn's authority.
- **Source:** `crates/ego-cli/src/run/driver_runtime.rs`, `crates/ego-cli/src/model.rs`, `crates/ego-ai/src/codex_session.rs`. Local journal evidence in the 2026-11-21 native task/cache report.

## An external login does not rebind an open session

- **By design:** Saving an account in another process does not change an open
  session's binding or authorize sending its history to that account.
- **Explicit selection:** Reopen `/model` in an unbound session to select an
  eligible saved account, including one saved after startup. The confirmed
  selection binds the session and its subsequently admitted background tasks;
  it does not change the configured default. A cross-provider selection in the
  terminal starts a separate fork; it does not rebind the original session.

<a id="subscription-image-access-is-not-bound-to-named-accounts"></a>

## Subscription image preparation uses the selected named login

- **Boundary:** Image preparation binds the selected connection's bearer to
  the fixed ChatGPT image route before image network permission is evaluated.
  An expiring built-in OAuth login is refreshed through the model credential
  flow. The prompt is sent only after the image request has been authorized.
- **Limits:** Image preparation cannot refresh while offline. For a login
  backed by an external credential command or plugin, renew through that
  credential source.
- **Workaround:** Check the selected login with `ego auth status openai-codex`
  and renew that account if necessary.
- **Source:** `crates/ego-cli/src/image_access.rs` and
  `crates/ego-cli/src/auth.rs::subscription_image_headers`.
- **Date:** 2026-12-05.

## Vertex Gemini ADC refresh

- Built-in refresh supports Google user ADC with OpenID access. It verifies the account through Google's UserInfo endpoint before saving the token.
- The selected connection still reads the current ADC file. Set `GOOGLE_APPLICATION_CREDENTIALS` to the matching local file before refreshing a connection. Existing valid stored tokens remain bound to the original Google identity until expiry.
- A configured credential command owns identity verification for the tokens it supplies.

## Remote MCP skill instructions persuade within existing permissions

- **Observed:** After the owner consents to a remote MCP skill, its instructions can ask the model to run commands or call tools, and a call that the session's rules, mode or earlier approvals already allow runs without a new question. Revoking the consent stops new loads; instructions already in the conversation stay until compaction or clear.
- **Why by design:** Remote skill content gets no authority of its own: no tools, hooks, model, approvals or rules (SEP-2640 "no implicit permission grants"). The consent question states that the instructions may ask the model to run commands, so loading is the explicit per-skill approval, and every suggested call still passes the normal permission pipeline. A separate exec gate that overrides yolo, the Auto judge and remembered rules while remote text is in context is not implemented.
- **Workaround:** Load remote skills in `default` mode without broad remembered exec rules, choose "Load for this invocation" for skills you have not reviewed, and use `/compact` or `/clear` after revoking a consent.
- **Source:** `crates/ego-core/src/turn/remote_skill.rs`, `crates/ego-core/src/remote_skill.rs` (#1207-b227).
- **Date:** 2026-11-29.

## Sessions with hands-on interventions cannot be opened by ego 0.5.2 or earlier

- **Observed:** An intervention is persisted in `QuestionRequested.request.intervention`; ego 0.5.2 and earlier reject that unknown field when decoding the session.
- **Why by design:** The durable question grammar uses `deny_unknown_fields`. New binaries retain read compatibility with shipped sessions, but older binaries cannot understand the new intervention field (#3422-1dd8).
- **Workaround:** Continue that session with an intervention-capable binary; do not downgrade a binary that must open it. Sessions without interventions omit the field and are unaffected by this addition.
- **Source:** `crates/ego-core/src/question.rs` (`QuestionRequest`); recorded 2026-12-09.

## Side questions on the OpenAI Codex Responses WebSocket route

- **Observed:** Named side lanes returned `Unsupported parameter: stream_id` on
  the subscription route. A serialized unnamed side continuation on the Platform
  Responses WebSocket probe evicted its parent; the next main request returned
  `previous_response_not_found`. These are distinct recorded route observations,
  not proof that all OpenAI endpoints reject branching.
- **Why by design:** `/side` reports `not available here` on the Codex Responses
  WebSocket mapping before any side request. The main conversation is untouched;
  Ego does not substitute full-context replay, retries, or `store=true`. Other
  mappings retain their existing side behavior.
- **Source:** Recorded route probes for #1480, on 2026-12-20 and 2026-12-24.
- **Date:** 2026-12-24.

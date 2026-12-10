# Rust crate evaluation

Versions were verified against crates.io on 2026-08-19 unless a later dated
audit is stated. MCP was re-audited against the official release, exact tag
source, issue, and draft correction on 2026-08-25; skill-support candidates
were re-audited on 2026-08-24.

## 1. MCP — `rmcp` 3.1.4, selected

The official Model Context Protocol Rust SDK (`modelcontextprotocol/rust-sdk`).
Release commit `4a738b9`, published 2026-08-20 and reported PGP-verified by
GitHub; the annotated `rmcp-v3.1.4` tag object itself is unsigned. Rust 1.88,
Apache-2.0.
This is the sole serious client/server candidate and replaces a local wire
implementation.

RMCP 3.x contains the breaking MCP 2026-07-28 model: discovery lifecycle,
per-request metadata, standard HTTP headers, MRTR result unions, cache hints,
transport-neutral subscriptions, stateless HTTP, and current authorization.
The dated upstream conformance run reports 40/40 server and 32/32 client core
scenarios. εgo's outbound client selects `ProtocolVersion::V_2026_07_28` and
the `Discover` lifecycle explicitly. Its inbound stdio server separately pins
`V_2025_11_25`; it does not
enable `LATEST`, `Auto`, or a second served revision.

M2 admitted `rmcp` 3.1.4 only through εgo's guarded injection seam. Issue 1193
remains real, so εgo does not call the SDK's hanging pre-first-event
`RequestHandle::cancel` path: the owned guarded request/body effect receives
cancellation and timeout instead. The focused runtime contracts cover both
sides of the first response event.

Feature flags read from the upstream `Cargo.toml`, confirming coverage of
everything fx implements by hand:

| Need | Feature |
| --- | --- |
| MCP client | `client` |
| Elicitation | `elicitation` |
| stdio / child process servers | `transport-child-process`, `which-command` |
| Streamable HTTP client | `transport-streamable-http-client`, `-reqwest`, `-unix-socket` |
| Streamable HTTP server | `transport-streamable-http-server`, `server-side-http` |
| SSE parsing | `client-side-sse` |
| OAuth | `auth` (via `oauth2`), `auth-client-credentials-jwt` |
| Tool schemas | `schemars` |
| Tower integration | `tower` |
| SEP-2322 request-state integrity | `request-state` (HMAC-SHA256 seal/open) |
| Macros for tool definitions | `macros` |

Not provided by rmcp, and therefore still ego's to design (fx has all four):
per-server **access policy**, **startup admission** (deciding whether a
configured server is allowed to start at all), **health tracking** across
reconnects, and validation posture for tool inputs beyond schema derivation.

The M2 architecture audit discharged the second gate through injected
protocol-neutral HTTP and duplex-stdio transports. `ego-mcp` owns MCP bytes and
state but does not regain raw `reqwest` or child-process ownership. The core
ports and `ego-tools` adapters are specified in
the transport boundary described in [the architecture](../ARCHITECTURE.md).
This produces one intentional sibling edge, `ego-tools -> ego-mcp`: the outer
OS crate implements narrow consumer ports declared by `ego-mcp`. The reverse
edge remains forbidden, and `ego-tools` contains no `rmcp` or MCP framing logic.

The 2026-08-25 exact-tag audit found arbitrary async read/write injection for
stdio but no protocol-neutral byte-transport HTTP hook. The accepted result is
the guarded custom HTTP seam, not a local duplicate SSE/JSON-RPC transport;
that keeps the SDK's protocol types while εgo retains byte-effect authority.

## 2. ACP — `agent-client-protocol` 2.0.0

3,788,671 downloads, published 2026-07-23, repo `agentclientprotocol/rust-sdk`.
The higher-level runtime crate providing client and agent APIs; the lower-level
type surface is `agent-client-protocol-schema`. Current stable ACP **protocol**
version is `1` (crate version and protocol version are deliberately decoupled).

This gives ego editor integration (Zed and others) for roughly the cost of
implementing the trait. fx wrote its own ACP server in `src/acp/`; we should not.

## 3. Provider layer — build it

Rejected, with reasons:

- **`genai` 0.7.0-beta.19** (315,795 downloads, 2026-08-18). Multi-provider, and
  already proven in tuicommander at 0.6-beta. But it is beta on the critical
  path and it abstracts away precisely the details a coding agent needs:
  cache breakpoints, partial tool-call streaming, per-generation usage and cost,
  retry safety.
- **`rig-core` 0.42.0** (2,248,084 downloads, 2026-08-17). A full agent framework
  — providers plus embeddings plus RAG plus tools. Opinionated: its agent loop
  competes with ours, and most of its surface would go unused.
- **`async-openai` 0.41.3** (7,345,539 downloads, 2026-07-31). Excellent for
  OpenAI specifically, but it is one API shape out of the ten we need.
- **`llm` 1.3.8** — last published 2026-04-19, far less traction.

The design uses a small set of native effects: a handful of
wire formats plus a provider table, on `reqwest` + `eventsource`-style SSE
parsing + `serde`. Estimated at ~1500 lines for the shapes that matter
(openai-completions, openai-responses, anthropic-messages, google-generative-ai),
which between them cover OpenRouter, OpenAI, Groq, Together, Fireworks, DeepSeek,
xAI, Ollama, vLLM, LM Studio, Anthropic and Gemini.

## 4. Terminal

- **`ratatui` 0.30.2** (44,739,404 downloads, 2026-06-19) — full-screen TUI.
- **`reedline` 0.50.0** (3,031,698 downloads, 2026-08-15) — the Nushell line
  editor: history, completions, keybindings, multiline.

The design decision is closed: εgo uses the primary-buffer Reedline surface,
not a full-screen TUI. `ratatui` remains unselected; the current vendored
`reedline` dependency is 0.51.0.

- **`portable-pty` 0.9.0** — only needed if ego must drive other interactive
  programs. tuicommander already depends on it.

## 5. Supporting crates

| Crate | Version | Use |
| --- | --- | --- |
| `schemars` | 1.2.2 | JSON Schema derivation for tool params; also an rmcp feature |
| `jsonschema` | 0.49.9 | validating model-produced tool inputs against MCP server schemas |
| `arc-swap` | 1.9.2 | atomically publishing complete immutable MCP and skill catalogue snapshots |
| `notify` | 8.2.0 | invalidation/debounce for configuration and skill changes; never direct publication |
| `yaml-rust2` | 0.12.0 | maintained YAML parser beneath the closed, bounded `SKILL.md` frontmatter loader |
| `similar` | 3.2.0 | rendered textual diffs; exact-string `edit` is not diff-based |
| `ignore` | 0.4.33 | gitignore-aware traversal |
| `globset` | 0.4 | glob matching. **Taken as `0.4`, not `0.4.20`:** that release raised its own floor to Rust 1.88 and this workspace declares 1.86, so the exact pin forced cargo past our own MSRV gate. Built with `literal_separator(true)` |
| `regex` | 1.12 | the `grep` builtin's matcher. **Used instead of `grep-regex` below:** `GuardedIo` opens the files and hands the tool a `&str` per line, so ripgrep's byte-oriented searcher would have to be either bypassed or adapted down to a few percent of itself |
| `grep-searcher` / `grep-regex` / `grep-matcher` | 0.1.x | ripgrep internals; already in tuicommander. Not used by the `grep` builtin — see `regex` above |
| `tiktoken-rs` | unselected | a tokenizer candidate; no tokenizer dependency is currently admitted |
| `tree-sitter` | 0.26.12 | structural code understanding, if semantic search is wanted |
| `landlock` | 0.4.7 | Linux sandboxing (14M downloads — this is the mainstream choice) |
| `keyring` | 4.1.6 (`v1`) | Current native OS credential set/get/delete boundary for MCP; fixed namespace and failure semantics |
| `rusqlite` | unselected | JSONL is the selected session store |
| `gix` | unselected | future Git integration candidate |
| `clap` | 4.6.6 | CLI |
| `tokio` / `tokio-stream` | 1.x / 0.1.19 | async runtime |

No slash-command framework or skill framework is selected. The final action
registry is a small typed table over existing services, and the final skill
loader is a small closed decoder over `yaml-rust2`. Skill bodies remain opaque
Markdown, so the existing `pulldown-cmark` renderer is not reused as a parser
and no new Markdown dependency is added.

Note: `birdcage` (sandboxing) was checked and rejected — last published 2024-04-19,
129k downloads. `landlock` is the live option on Linux; macOS has no maintained
crate equivalent and `sandbox-exec` is deprecated-but-functional, which is the
open question in `SPEC.md` §4.4.

## 6. What this buys us

fx hand-wrote its MCP stack (34 files), its ACP server (8 files), its HTTP and
SSE layer (`gateway/client.zig`, 4026 production lines) and its JSON-Schema
subsystem (5 files). In Rust, `rmcp` + `agent-client-protocol` + `reqwest` +
`schemars` + `jsonschema` replace all of it.

What is left to actually write is the part that is genuinely ours: the provider
wire formats, the agent loop, the permission model, the session layer, and the
tools.

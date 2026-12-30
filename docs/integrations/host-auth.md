# Host-driven provider authentication — 1600-3489, 1601-56d0

## Supported-provider catalogue — 1603-b519

`ego auth providers --json` describes built-in authentication methods eligible
for lasting host account-management offers, using static build policy.
It returns one newline-terminated JSON object, not JSON-lines login events:

```json
{"v":1,"providers":[{"id":"openai","name":"OpenAI","methods":[{"id":"device_oauth","kind":"oauth","route":"openai-codex"},{"id":"browser_oauth","kind":"oauth","route":"openai-codex"},{"id":"api_key","kind":"api_key","route":"openai"}]}]}
```

This abbreviated example shows only the OpenAI family. Version `v: 1` has:

- `providers`: family rows sorted lexically by stable `id`; `name` is display text.
- `methods`: offered transports in fixed `device_oauth`, `browser_oauth`,
  `oauth_token`, `api_key` order, omitting methods not offered.
- Each method has an `id`, resulting/imported credential `kind` (`oauth` or
  `api_key`), and the exact command `route`. A family ID is not a substitute for
  that route: OpenAI subscription methods use `openai-codex`, not `openai`.

| Method ID | Existing structured operation |
| --- | --- |
| `device_oauth` | `ego auth login ROUTE --json --device`; consume device events and completion |
| `browser_oauth` | `ego auth login ROUTE --json`; consume `authorization_url`, send a bare code or callback URL on bounded stdin, then close stdin |
| `oauth_token` | `ego auth import ROUTE --kind oauth-token --json`; credential on bounded stdin |
| `api_key` | `ego auth import ROUTE --kind api-key --json`; credential on bounded stdin |

JSON browser login does not listen for a local callback, including on the OpenAI
route. The host must return the code or callback URL. OpenRouter's browser method
is `browser_oauth` but produces `kind: "api_key"`. GitHub Copilot's device method
uses `route: "github-copilot"`; its device event provider is `github-copilot`.

Current built-in families are `anthropic`, `github-copilot`, `kimi-coding`,
`minimax`, `nous`, `openai`, `openrouter`, and `xai`. Discovery and execution share
browser/import support policy and the device-flow validator. The explicit full
v1 expected output lives in `crates/ego-cli/tests/it/auth_providers.rs`.

Accepted direct imports and catalogue offers are not identical. The single import
policy records whether each accepted method is offered. OpenAI's pasted
subscription access-token import cannot renew and is not offered: the OpenAI row
contains `device_oauth`, `browser_oauth` and `api_key`, but no `oauth_token`.
Direct `ego auth import openai-codex --kind oauth-token --json` remains supported
unchanged. Anthropic's token from the official token command remains offered.
Consumers derive offers only from the catalogue; they need no provider-specific
exception list. This eligibility is static product policy, not user enablement
or a promise of entitlement.

Discovery returns before configuration, account or credential-store loading and
makes no provider HTTP requests. It does not inspect saved accounts, credential
environment values, or user policy. Account/login selectors are invalid for this
command. `auth list --json` and `auth status --json` remain saved-account inventory;
`models --json` remains model/source inventory.

Support does **not** imply entitlement, an account, enabled policy, a permission
grant, or authority to mutate an account. In particular Anthropic browser support
is listed even when execution is disabled: the existing explicit user-only
`auth.anthropic.oauth_login_enabled` opt-in is still required. Discovery neither
reads nor changes that setting.

The catalogue describes built-in implementations, not the credential source that
a particular launch will select. If a configured `credential_command` or an
`ego-auth` plugin is selected instead of the built-in flow, structured device or
browser login fails with `unsupported_login_flow`. Discovery does not load that
configuration or discover plugins, so a listed method is not a promise that the
current launch can execute it.

Consumers must require this versioned producer contract and fail closed on an
unsupported version or failed command. Version 0.5.12 does not implement it and
has no structured catalogue-absence signal; do not infer a fallback provider list
from process failure, help text or error prose.

## Scope and evidence

A parent process drives the existing CLI and uses the existing named-account
store, OAuth HTTP seam and refresh lock. There is no daemon, IPC endpoint,
provider terms change or implicit account selection. The host contract was
agreed with its consuming process on December 30, 2026.

Source inspection found that accounts have provider-local stable numbers and
internal connection IDs; the existing JSON status inventory is version 1.
OAuth expiry is stored in milliseconds internally. Host JSON always uses Unix
seconds. The only existing external token variable for the subscription
Responses route is `OPENAI_CODEX_ACCESS_TOKEN`.

## Commands and frozen output

`ego login` and `ego logout` are short forms of `ego auth login` and
`ego auth logout`. Existing interactive commands retain their output.

```sh
ego login openai-codex --device --json
ego auth token openai --connection SELECTED_ID
ego auth token openai --account 1
ego auth list --json
ego auth status openai --account 1 --json
ego logout openai --connection SELECTED_ID --json
```

A new login assigns an account number; `--account N --renew` renews an existing
account. The device event has `account:null` because publication has not happened.
JSON device login does not open a browser, ask for a method or read a terminal.
Providers without a device/user-code grant are refused.

One flushed JSON object per line, in order:

```json
{"type":"device_code","provider":"openai","account":null,"verification_uri":"https://example.invalid/device","user_code":"PUBLIC-CODE","expires_at":1800000000,"interval":5}
{"type":"pending","provider":"openai"}
{"type":"success","provider":"openai","connection":"openai_oauth_1","account":1,"name":"openai"}
```

A slow-down pending event also contains `interval` in seconds. Verification URLs
may already contain the public user code. No device credential, authorization
code, verifier, access token or refresh token is emitted by login.

Token success is exactly one JSON object. `--account N` or `--connection ID` is
mandatory, even when only one account exists. Terminal stdout is refused before
reading credentials. The caller must treat the stdout pipe as secret material.

```json
{"provider":"openai","connection":"openai_oauth_1","account":1,"env":"OPENAI_CODEX_ACCESS_TOKEN","access_token":"<secret>","expires_at":1800000000}
```

API-key and static OAuth accounts use the same shape. Unknown/no expiry is
`null`; a route with no existing token environment contract has `env:null`.
API keys use their existing provider key variable. Hosts must not invent an
expiry or variable when either is null. The command never exports a refresh token.

Status/list preserve `{ "v":1, "credentials":[...] }` and add `name`
(label or null for an orphan), `kind` (`oauth` or `api_key`), `route`
(runtime provider route, null for an orphan), and `expires_at` (seconds or null)
to each existing nonsecret presence record. Logout returns
`{ "type":"success", "provider":..., "connection":..., "account":...,
"removed":true|false }`. Orphan cleanup by internal connection ID has no
provider/account metadata.

On machine-readable execution failure stdout contains one final object and the
process exits nonzero; stderr is diagnostic only:

```json
{"type":"error","error":{"code":"refresh_uncertain","message":"an earlier refresh may have rotated this credential; sign in again"}}
```

Stable distinctions include `expired_login` (local/static expiry or expired
device challenge), `revoked_login` (refused saved grant), `denied_login` (owner
declined a challenge), and `refresh_uncertain` (unknown refresh outcome).
Selection, local-store, output and transport preparation failures have separate
codes where known; other failures use `auth_failed` with fixed, secret-free prose.

## Browser authorization and pasted input

```sh
ego login anthropic --json
ego login openrouter --json
ego login openai-codex --json
ego login anthropic --connection SELECTED_ID --renew --json
```

Without `--device`, JSON login uses the existing browser flow and emits:

```json
{"type":"authorization_url","provider":"anthropic","authorization_uri":"https://example.invalid/authorize?..."}
```

The host opens the public URL, writes the pasted authorization code or callback
URL to the process's stdin, and closes stdin. Intake is bounded to 64 KiB,
requires UTF-8 and rejects empty/multiline/control input after outer whitespace
is trimmed. Machine mode does not bind a loopback listener or launch a local
browser. PKCE verifier and expected state stay in the login process; a supplied
callback state must match. A bare pasted code is bound through PKCE. Success is
`{type:"success",provider,connection,account,name}`; failures use the same fixed
secret-free error envelope as device login.

Anthropic browser login remains explicitly enabled by
`auth.anthropic.oauth_login_enabled = true` in the host's private user config.
Use the typed base-user management command, never hand-edit account/secret files:

```sh
ego config set auth.anthropic.oauth_login_enabled=true
ego config batch --set auth.anthropic.oauth_login_enabled=true
```

The batch command emits its existing JSON transaction result. The value must be
a TOML bool; profile/project writes are refused. Importing a static token does
not enable that flow. OpenRouter authorization
issues an API key, which Ego stores as a key account, not a fictional refreshable
OAuth token. OpenAI subscription authorization uses route `openai-codex` and
canonical JSON vendor `openai`; `openai` itself is the API-key route.

## Write-only secret intake and account labels

```sh
ego auth import anthropic --kind oauth-token --name Work --expires-at 1800000000 --json
ego auth import openai --kind api-key --name Work --json
ego auth import openai-codex --kind oauth-token --json
ego auth import openrouter --kind api-key --connection SELECTED_ID --json
ego auth rename anthropic --connection SELECTED_ID --name Personal --json
```

The secret is raw piped stdin, never an argument or environment variable. The
host must close the pipe. Total input is at most 64 KiB; the trimmed credential
must be a single value without whitespace or controls. API keys additionally
retain existing validation: 8..4096 printable ASCII bytes. Static OAuth accepts
unknown expiry (`null`) or a future `--expires-at` in Unix seconds. API key plus
expiry is refused; overflow and past expiry are refused rather than ignored.
These checks validate intake, not provider acceptance or entitlement.

Exact replacement requires `--connection ID` or `--account N` and preserves the
stable connection/account identity and existing label unless `--name` is given.
It cannot change the credential kind, route or an environment-owned source.
Invalid input does not replace the old credential. New accounts get a fresh
connection ID and provider-local number. Labels require 1..128 characters with
no controls. Rename uses a locked compare-and-publish user-config mutation and
never changes credentials or account identity. Both commands return the same
secret-free success shape with `name` as login; `--json` selects machine errors.

To delete an exact saved account and its credential, not only log it out:

```sh
ego auth remove anthropic --connection SELECTED_ID --json
```

`--account N` is also supported. JSON deletion requires an explicit selector and
returns `{type:"success",provider,connection,account,name,removed:true}`. The
existing locked account-removal boundary refuses an account still referenced by
a configured provider instance. Logout removes only its credential, retaining
account metadata and its stable reserved number.

Anthropic API keys export `ANTHROPIC_API_KEY`; Anthropic OAuth exports
`CLAUDE_CODE_OAUTH_TOKEN`. OpenAI static subscription tokens export
`OPENAI_CODEX_ACCESS_TOKEN`. OpenRouter supports key import and its existing
browser key issuance; it has no static OAuth-token import or refresh flow.

## Existing per-account model inventory

```sh
ego models --provider openai-codex --connection SELECTED_ID --json
ego models --provider openai --account 1 --json
ego models --provider anthropic --connection SELECTED_ID --json
ego models --provider openrouter --connection SELECTED_ID --refresh --json
```

This is the existing catalogue API, not an auth-specific model DTO:

```json
{"v":2,"models":[{"slug":"openrouter/vendor/model-id"}],"sources":[{"provider":"openrouter"}]}
```

The example omits additional model/source fields. `slug` is a string; split on
the **first** slash only to get provider route and model ID. Model IDs may
contain further slashes. The exact account controls credentials and the durable
model cache. `--account` requires `--provider`; use the matching route and exact
account, not a display label. OpenAI API-key and subscription routes differ as
shown above. The existing catalogue may enumerate remotely when its account
cache is absent or `--refresh` is supplied. Supplied facts, availability,
unsupported sources and source failures remain visible in the snapshot; a model
entry alone is not proof of usable credentials or entitlement.

A successful process exits zero and returns the v2 snapshot. A source may be
`live`, `cached`, `static`, `failed` or `unsupported` inside a successful snapshot;
inspect each source's `state`, optional `error`, `warnings` and freshness metadata.
A command-level failure exits nonzero and emits the existing `models:` diagnostic
on stderr, not the authentication `{type:"error",error:{code,message}}` envelope.
Hosts must handle the process exit status before decoding stdout as a snapshot.

## Refresh durability and isolation

All refresh callers share the existing per-account lock. For built-in OAuth only,
under that lock and before dispatch, the lock sidecar is synced with a one-way revision of that account's
credential. The journal contains no credential bytes. A process death, dropped
response or failed publication leaves that revision fenced. A later process
must not dispatch another refresh for the same revision. A different published
credential supersedes the old revision. Known successful publication clears the
fence. Definitely-unsent transport failures and received non-2xx responses clear
the fence and permit retry; unreadable 2xx responses remain fenced. Credential
programs/plugins retain their own retry contract and are not fenced.

The account store's existing compare-and-publish rule still prevents a refresh
from overwriting a concurrent login/logout. Refused grants retain the shipped
expired-slot encoding. No shipped auth entry schema or fixture is rewritten.

Authentication refusal logging now records provider and status, never an
endpoint-controlled body: such a body may echo access or refresh credentials.
Machine errors do not forward process stderr, store parser diagnostics or
endpoint prose.

## Validation and remaining gaps

The 1601 continuation is developed with tests written but not run, per the
December 30, 2026 release method. Only formatting is checked before the combined
0.6.0 wave; its binary is the artifact the host must consume. There is no
separate 1600 release build or 1601 runtime acceptance claim.

The earlier 1600 scoped `ego-cli`/`ego-ai` linter passed. The single targeted
`host_account_token_contract` test passed against a local fake provider,
covering simultaneous refresh, account isolation, API-key/static OAuth output,
expiry/refusal, lost response and durable reopening. Thirteen isolated public
CLI checks passed, including separate-process durable-fence reads, JSON local
inventory/removal, numeric/exact account selection and terminal-stdout refusal.
All credentials were synthetic and all homes private. No live credential store,
real sign-in, paid request or live-provider canary was used. Full-suite validation
belongs to integration, not this scoped implementation check.

No release, installed binary replacement, push or trunk merge is authorized.
The consuming host owns final live device sign-in and container delivery.

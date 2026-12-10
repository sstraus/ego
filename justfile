# Local checks reuse recipes from `.github/workflows/ci.yml`.
# The workflow's `gate` aggregate job also requires the selected platform jobs
# and additional static, smoke and cross-target checks. A local `just gate`
# passes only its recipe dependencies, not that CI aggregate or a release gate.
#
# On this machine `cargo` resolves to the mbx shim when
# `~/Library/Application Support/mbx/bin` is on PATH, which is how concurrent
# builds share one artifact cache instead of holding every core. Nothing here
# depends on that: the recipes call `cargo`, and the shim is a PATH decision.
#
# Note on comments below: `just` takes the single comment line immediately above
# a recipe as its `--list` description. Anything longer is separated by a blank
# line so that `just --list` stays readable.

# List the recipes rather than running something.
default:
    @just --list

# Local checks only, cheapest failure first; not the CI `gate` aggregate job.
gate: portable-paths-check fmt-check catalogue-check lint test

# Local gate plus the Windows cfg check; requires the target and a cross C compiler.
gate-cross: gate lint-windows

python := if os() == "windows" { "python" } else { "python3" }

# Needs Python 3.11 for tomllib; the generator uses the standard library only.

# Fail if the builtin model catalogue is not what its generator writes.
catalogue-check:
    {{ python }} -B scripts/catalogue.py check

# Refuse a release whose CHANGELOG.md section is missing, incomplete or not moved.
changelog-check *args:
    {{ python }} -B scripts/test-check-changelog.py
    {{ python }} -B scripts/check-changelog.py release --history {{ args }}

# Check the Discord changelog messages the stable release workflow posts.
discord-changelog-check:
    {{ python }} -B scripts/test-discord-changelog.py

# Reject owner-specific filesystem literals in production source and test evidence.
portable-paths-check:
    {{ python }} -B scripts/test-check-portable-paths.py

# Rewrite formatting in place.
fmt:
    cargo fmt --all

# Fail if anything is unformatted.
fmt-check:
    cargo fmt --all -- --check

# The workspace already denies `unsafe_code` and all of clippy in
# `[workspace.lints]`. `-D warnings` is what makes the remaining lint-level
# warnings fail the run rather than scroll past in a log nobody opens.

# Clippy over every target, warnings fatal.
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Compile ego-tools' Windows cfg with warnings fatal (GNU cross toolchain on Linux).
lint-windows target="x86_64-pc-windows-gnu":
    cargo clippy -p ego-tools --lib --locked --target {{ target }} -- -D warnings

# `cargo test` and not `cargo nextest`, because this recipe is the CI gate too
# and a runner should not need a second tool installed to reproduce it.

# The full suite, the way CI runs it.
test:
    {{ python }} -B scripts/run-gate-command.py cargo test --workspace --no-fail-fast

# The two slices CI runs as separate jobs, so one can be retried alone. Together
# they cover what `test` covers; the terminal suite is the slow one.
test-rest:
    {{ python }} -B scripts/test-gate.py --skip live_surface_pty

# Run the vendored editor wake regression with the shipping workspace graph.
test-editor-wake:
    {{ python }} -B scripts/run-gate-command.py cargo test --locked -p ego-cli --test idle_editor_wake

# The terminal suite alone.
test-pty:
    {{ python }} -B scripts/test-gate.py --only live_surface_pty

# Local iteration only, deliberately not part of `gate`: nextest's
# process-per-test model is what makes it fast and also what makes it a
# different execution model from the one CI reports on.

# Fast local run, optionally filtered to one test name.
t filter="":
    cargo nextest run --workspace {{ if filter == "" { "" } else { "-E test(" + filter + ")" } }}

# Build the local release binary without installing it.
local:
    cargo build --release -p ego-cli --bin ego

# Kept out of `gate` because it depends on a fetched advisory database, so it
# fails for reasons that have nothing to do with the commit under test.

# Licence and advisory policy from deny.toml.
audit:
    cargo deny --all-features check

# Every live check is `#[ignore]`d *and* gated on `EGO_SMOKE` naming its
# provider, so a bare `cargo test` cannot trigger one. `ollama` is the only
# provider that is free and needs no credential, which is why it is the default
# and the only one CI ever runs.

# Live provider check; costs money for any provider but ollama.
smoke providers="ollama":
    EGO_SMOKE={{ providers }} cargo test -p ego-cli --test it -- --ignored smoke::

# `check` and not `test`: this answers "does the promised toolchain compile
# this?", which is all `rust-version` claims.

# Compile the workspace with the MSRV the manifest promises.
msrv:
    rustup run `just _msrv` cargo check --workspace --all-targets

# The single source of the MSRV, read by `msrv` and by the CI job so a version
# pinned in two files cannot disagree with itself.

# Print rust-version from Cargo.toml.
_msrv:
    @grep -m1 '^rust-version' Cargo.toml | sed -E 's/.*"(.+)".*/\1/'

# Check public command examples against an already-built ego binary before export.
public-docs-check binary docs_root:
    {{ python }} -B scripts/check-public-docs.py --binary "{{ binary }}" --docs-root "{{ docs_root }}"

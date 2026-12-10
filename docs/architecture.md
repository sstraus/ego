# Architecture

The architecture explains where policy lives, where real effects occur, and why
a host integration cannot bypass the same admission used by the CLI.

[ARCHITECTURE.md](../ARCHITECTURE.md) remains the canonical design and roadmap;
it stays at the repository root so existing project authorities remain stable.
[SPEC.md](../SPEC.md) records product scope and [CLI.md](../CLI.md) records the
command language. Implementation evidence comes from source and tests.

See the canonical [crate layout](../ARCHITECTURE.md#2-crate-layout-resolves-41)
for workspace responsibilities and dependency rules.

Follow [concepts](concepts/README.md) for the work lifecycle,
[permissions](guides/permissions.md) for authority, and
[integrations](integrations/README.md) for host boundaries.

## Terminal editor dependency

Ego pins local copies of Reedline and Crossterm for prompt geometry, editor
wakes, and bounded terminal queries. Ego supplies input policy and prompt
content through the editor's interfaces. Replace the pins when released
dependencies provide equivalent interfaces and pass the terminal regression
tests. The [Reedline patch notes](../vendor/reedline/EGO_PATCHES.md) and
[Crossterm patch notes](../vendor/crossterm/EGO-PATCH.md) record the contracts.

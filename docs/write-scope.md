# Source-folder write ceiling

`ego run --write-scope DIR ...` narrows source writes for that session. The option
is default-off: ordinary sessions retain the repository-wide workspace behavior.
`DIR` must resolve to an existing directory inside the selected workspace.
Relative CLI paths resolve against that workspace; ACP requires an absolute path.
The canonical target is pinned, and retargeting the saved path refuses admission.

This is a ceiling, not a grant. Plan mode, read-only confinement, protected files,
configured denials and other authority floors still apply. Native writes and OS
command writes outside the ceiling are refused even when an ordinary approval,
adaptive grant or same-repository worktree discovery would otherwise allow them.
Reads keep their existing authority; the ceiling does not grant additional reads.

The repository's verified common Git metadata directory remains writable under
existing permissions. Explicit runtime cache and scratch exceptions remain, but
an exception overlapping an out-of-scope checkout refuses scoped admission.
External MCP servers are not contained by this option. It prevents accidental
source writes through Ego-owned paths, not hostile-program effects outside those
boundaries. Scoped command execution requires an enforcing backend: sandbox off
and unavailable backend containment refuse rather than silently fall back.

## Resume, fork and child runs

The selected canonical folder is retained in durable session selections and in
ACP creation metadata before the first prompt. Resume without the flag retains
it, including in a new process. Forks, historical forks, compaction successors and
child runs inherit it. A narrower launch scope intersects with the saved one;
an omitted or broader launch cannot lift the ceiling, and disjoint scopes refuse.
Generic sandbox readmission cannot authorize removal or widening of the ceiling.
Rewind checks the saved ceiling before restoring any checkpoint source file.

## ACP negotiation

Before requesting the ceiling, require this agent capability in the negotiated
protocol's capability `_meta`:

```json
{"it.straus.ego/writeScope":{"version":1,"acknowledgement":"session/new"}}
```

Send a `session/new` request with an absolute `cwd` and this metadata:

```json
{"_meta":{"it.straus.ego/writeScope":{"root":"/absolute/workspace/checkout"}}}
```

Require the same key in the successful response `_meta`, containing the effective
canonical `root`. Do not dispatch a prompt if the capability or acknowledgement
is absent, or if the returned root is not the expected canonical folder. An older
agent may ignore unknown metadata; the host must not mistake that for protection.
Malformed, relative, missing-directory and nonintersecting requests are refused.
A process-level scope and a session request intersect; neither can widen the other.
A host cannot change a session's immutable scope through the sandbox picker.

The extension is available on both ACP projections to protect existing v1 hosts
as well as v2 clients. V2 additionally lists `writeScope` in session inputs.

# Persistent external protocol filters

An external executable that supports the resident lifecycle can retain its
interpreter, compiled code and module-owned rules between ordinary Ego turns:

```toml
[protocol_filter]
command = "/absolute/path/to/ego/tools/protocol-filter/dlp.py"
resident = true
timeout_ms = 10000
```

The included DLP executable supports this mode using CPython. Its shebang selects
the interpreter; no interpreter is bundled into Ego. The sibling `resident.py`
module must remain next to it. Python functions and module-owned compiled regexes
load once. Each attempt creates a new mapping and response parser; they are
released before the completion acknowledgement. Dynamic regex caches are purged
between attempts because generated patterns can contain captured originals.
This retains one interpreter heap; it does not offer a fresh VM heap or erase
freed memory. A failed policy process is retired, never resumed or reused.

`resident` defaults to false. Legacy executables retain the v1 stdin-EOF and
successful-exit contract. There is no inferred capability or fallback. A policy
must opt in through both its implementation and owner configuration. The private
Anthropic CPython policy supports the same lifecycle in its own repository; no
private policy is embedded here.

## Ownership and protocol

A model source owns the worker registry across generations. One exclusive lease
serves one attempt at a time; frames and response mappings cannot interleave.
Distinct paths or timeouts select distinct slots. The running process retains
its admitted code; use immutable revision-specific executable paths if worker
replacement must also pin an exact revision.

The host sends `{"version":2,"direction":"start"}` and requires exactly
`{"version":2,"ready":true}` before sending ordinary v1 frames. After the last
frame, it sends `{"version":2,"direction":"finish","attempt_id":"..."}` and
requires `{"version":2,"finished":"..."}` with that identity before reuse.
Provider identities match the v1 hello. A one-frame MCP/hook egress lease has a
fresh host-owned completion identity, acknowledged after its v1 policy result.
Explicit `{"version":2,"direction":"shutdown"}` between attempts is supported
by the Python policies and acknowledged with `{"version":2,"shutdown":true}`.

Every exchange and lease acquisition observes cancellation and bounded deadlines.
Invalid completion, failed policy execution and timeouts retire the worker.
Source disposal cancels idle owned process trees and awaits their cleanup receipt;
unconfirmed cleanup is diagnosed without payload bytes. Host cleanup does not
need the policy's cooperation or a daemon. The interpreter is a trusted external
program subject to the existing external-filter authority; this is not a sandbox
for arbitrary user-supplied Python code.

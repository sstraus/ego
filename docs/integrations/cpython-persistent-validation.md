# Persistent CPython on master

## Scope and implementation

Boss requested a real persistent CPython implementation on master so the comparison with Monty includes retained compilation on both sides. Master now supports explicitly selected resident external filters, without Monty dependencies. The included DLP policy keeps one CPython process, its loaded functions and module-owned compiled regexes. The private CPython policy implements the same lifecycle in its own repository; its transform policy is unchanged. No source was installed or written to `~/.ego`.

The host registry is owned by a model source across turns. Exclusive leases prevent frame/state mixing. Explicit v2 startup and per-attempt completion controls wrap unchanged v1 policy frames; legacy mode stays the default. Provider completion identities match the hello. One-frame MCP/hook egress receives a fresh host-owned completion identity. Errors, cancellation and timeouts retire the process. Source disposal waits for owned idle-process cleanup.

Each CPython call creates fresh request/response locals; DLP mappings are discarded before completion. Dynamic regex caches are purged because generated patterns can capture originals. The interpreter/module heap remains resident: there is no fresh VM heap, heap erasure guarantee, Monty-equivalent memory quota or arbitrary-code sandbox. Immutable revision-specific paths pin code across worker replacement.

## Validation

- Release build of master passed with `mbx build --offline --locked --release --bin ego`.
- Existing DLP v1 checks: 9 passed. Existing private v1 policy checks: 6 passed. Private resident identity/reuse checks: 2 passed after the final lifecycle change.
- Direct persistent DLP proof: two independent mappings, previous placeholder not restored by the next attempt, safe egress allowed, synthetic secret egress refused, completion and shutdown acknowledged.
- Actual Ego: 20 JSONL turns per input size (1 KiB and 256 KiB), for each of DLP and private CPython. Each cell records one worker PID, all expected replies, and no worker alive after exit. DLP checks the synthetic credential is absent from every provider request and restored in every response. Equivalent Monty paths also pass.
- Master negative probes: invalid completion exits 2, cancellation exits 130, timeout exits 2; every case records zero provider requests and no surviving worker. The initial negative run exceeded its 25-second fixture deadline while the first benchmark startup was also slow. The single rerun with a 45-second fixture deadline passed; no production fix was inferred from that fixture timeout.
- Source formatting and diff checks pass. No broad suite or additional production tests outside the nucleus were introduced.

## Comparison with actual resident policies

A seeded alternating-order probe measures 200 attempts per payload using the actual shipped CPython and native Monty private executables. Both processes are retained, and both use the same v2 pipe exchange and supplied v1 state. This replaces the earlier exploratory Python wrapper as the private-policy execution comparison. It excludes Ego journaling/provider latency; actual host reuse is established separately above.

```chart
Private resident worker warm P50 (ms)
Payload    CPython  Monty
1KiB       0.712    0.804
256KiB     20.615   5.897
```

```chart
Private resident worker warm P95 (ms)
Payload    CPython  Monty
1KiB       1.168    1.401
256KiB     22.518   8.320
```

```chart
Private process RSS after 200 attempts (MiB)
Payload    CPython  Monty
1KiB       21.234   11.188
256KiB     26.203   28.312
```

CPython is slightly faster for the small private request; Monty is substantially faster for the large request. Memory depends on workload; neither runtime wins universally. These are policy-plus-native-host results, not isolated instruction-speed measurements. Cold initialization, amortized means and raw samples are retained in the JSON receipt.

## Actual Ego session benchmark and limits

`tools/protocol-filter/bench-resident.py` runs actual Ego sequential JSONL turns against a synthetic loopback SSE provider. Input grows the conversation each turn, so a 256 KiB added prompt reaches roughly 5 MiB provider requests by turn 20; it is not a fixed-256-KiB policy microbenchmark. Timings include Ego startup, journals, full history, filter request/response framing and local provider SSE delivery.

The first CPython DLP startup took roughly 28 seconds while other probes were active. Later runs show material machine-load drift in whole-turn timing; the matched-host private Monty repeat and small DLP follow-up do not establish stable end-to-end speed ratios. Those full receipts are preserved as functional/lifecycle and memory evidence. Do not select a runtime from the unpaired whole-turn medians. The interleaved worker probe above reduces order/load bias for the private policy, but it does not replace a representative paired end-to-end workload study. Existing DLP request-only measurements remain diagnostic; no new equally controlled DLP whole-product speed claim is made here.

RSS includes the whole Ego and filter processes, live conversation history and allocator-retained pages; it is not bytecode-only memory or evidence of a leak. Both persistent CPython routes can retain substantially more pages after the growing large-history session than after the fixed-input worker probe. No real-provider image acceptance, concurrent-session throughput or cross-platform result is established. MCP/hook egress policy behavior was verified directly; a full real MCP host transaction was not added to this local trace.

## Use and artifacts

Configure the absolute DLP or private Python script path with `resident = true`; retain its sibling `resident.py`. `resident = false` remains the default legacy lifecycle. See `docs/integrations/resident-protocol-filters.md`.

Runnable master candidate: `/private/tmp/ego-cpython-host`. Its SHA256 is `e415a785643c4dffcb71059119c097140666303b18ce16802132e696ca65bebe`; size 88604048 bytes (84.5 MiB). No Python interpreter is bundled. The previous Monty candidate is a different branch and includes isolated Python orchestration as well; its whole-branch size difference is not a VM-only number.

Reproduce host sessions with `python3 -B tools/protocol-filter/bench-resident.py --ego /absolute/path/to/ego --policy /absolute/path/to/filter --output receipt.json`, adding `--dlp` for masking/restoration checks. The private repository's `tools/bench-resident.py --monty /absolute/path/to/native-filter --output receipt.json` runs the seeded alternating worker probe. All receipts, hashes and relevant logs are preserved locally in `/Users/stefano.straus/Gits/personal/ego/internals/2026-12-22-cpython-persistent-evidence/`.

The native-client compatibility guard and the Monty allocator performance gate retain their previous unresolved status. Neither story is closed. No push, merge of the Monty branch, installation or provider call was performed.

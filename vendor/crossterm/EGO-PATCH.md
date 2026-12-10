# Crossterm 0.29.0 source pin

Baseline is the published crates.io package, VCS revision
`36d95b26a26e64b0f8c12edfe11f410a6d56a812`. The [MIT license](LICENSE) is
included. The Cargo cache marker, package lockfile, and upstream CI files are
omitted. Two redundant pairs of parentheses in the Unix window-size code were
removed in `1874b203f`.

## Input and wake API

- Both Unix parsers emit the first of two consecutive Escape bytes as a key
  and keep the second as the start of its own sequence. A cancellation key
  and cursor reply can arrive in one tty read. Consuming both Escape bytes
  leaked the remaining reply bytes into the edit buffer. Shared tests cover
  coalesced and split replies, arrow keys, and repeated Escape keys (#523-d897).
- With `event-stream`, `crossterm::event::wake()` publishes a coalescing
  wake request that survives an idle gap. It can wake the registered input
  source without taking the reader lock. The new
  `crossterm::event::poll_interruptible(Option<Duration>)` registers the
  source before checking the request. It returns `true` for terminal input
  and `false` on wake or timeout. This lets the editor sleep until input or
  producer work arrives. The Unix mio source retains the other readiness
  tokens from the same poll so a wake or resize does not drop key readiness
  (#1020-f0b1).
- The Unix tty backend rechecks readiness and the remaining wait after a
  partial read. The mio backend re-arms read readiness before returning any
  parsed event so a paste spanning several read buffers can finish without
  another readiness edge (#578-2ad6).

- The Windows key decoder emits composed BMP Alt-code text as a `Press`,
  matching the surrogate text path. The character arrives only on the Alt
  release record; emitting it as `Release` makes the editor discard it.
  Ordinary physical key releases keep their existing kind. The native
  `native_whitespace_event_boundary` regression checks one U+2003 press and
  unchanged space press/release pairs (#732-5e09).

## Terminal query deadlines and editor recovery

On Unix, `cursor::position()` removes old cursor-position reports (CPRs)
before writing the device status request (`ESC [ 6 n`). The event reader
filters queued reports and takes one finite snapshot of kernel input using
`FIONREAD`. Both parsers retain incomplete sequences. The snapshot keeps key,
paste, and resize events in order, and continuous paste cannot extend it.
The mio source clears stale tty readiness and re-arms after the snapshot, so
the next poll cannot block on a read for bytes already drained (#578-2ad6,
#1020-f0b1).

After flushing the request, Crossterm uses a single 2-second response deadline.
Unrelated wakes can cause an empty poll and leave the remaining budget intact.
Deadline expiry yields `io::ErrorKind::TimedOut`. Polling errors propagate
instead of restarting the wait (#811-94a1, #732-5e09). The duration applies
to the response wait after the pre-query drain and write.

Reedline uses that result according to who owns the cursor:

- Initial discovery on a tty recovers from `TimedOut` by scrolling a fresh
  line at the bottom and using its known coordinates. Other errors still
  propagate. A host command or external break keeps terminal ownership and
  resumes the same painter, so a missing report does not end a question
  owner (#811-94a1, #813-f467, #598-8a03).
- Host acceptance and successful prompt erasure retain the anchor they
  established. Receipt geometry follows wraps, tab stops, line feeds, and
  bottom-row scrolling. An explicit invalidation marks the anchor for
  rediscovery after another process owns the tty (#807-9774, #809-12f4).
- A resize with a reply calculates the origin from the previously painted
  frame. Just after acceptance or erasure, the reported row already is the
  next origin. Without a reply, the cached frame follows the height change
  and is clamped inside the resized screen. A refused erase preserves the
  old geometry for that repair (#808-1e9b, #814-82fe, #1028-e0ae).
- External output flushes before measuring the next anchor, with a stale row
  estimate as fallback. A repaint can recheck a stale anchor and keep the
  estimate if no reply arrives. Composer-only synchronized paints resolve
  any required query before beginning the synchronized update (#043,
  #1049-25be).

The Unix keyboard enhancement check is a separate query. It shares a
200 ms budget between waiting for enhancement flags and optionally draining
primary device attributes. Each matching read follows a successful poll.
Absent flags return unsupported, and a missing attributes reply does not
discard flags that arrived (#805-3ea3).

## Removing the pin

Keep this pin until a released replacement provides the input and wake
contract used by [Reedline](../reedline/EGO_PATCHES.md) and passes the Escape,
stale-report, paste, and query-deadline regressions. A replacement must also
pass the native Windows Alt-code composed-text regression while preserving
ordinary physical key releases. The Escape correction alone does not satisfy
those conditions.

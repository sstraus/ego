"""Explicit retained-process lifecycle; payload state belongs to each attempt."""
import json
import re
import sys

MAX_FRAME = 22_435_160


def read():
    line = sys.stdin.buffer.readline(MAX_FRAME + 1)
    if not line.endswith(b"\n") or len(line) > MAX_FRAME:
        raise ValueError("missing or oversized resident frame")
    return line


def emit(value):
    sys.stdout.buffer.write(json.dumps(value, separators=(",", ":")).encode() + b"\n")
    sys.stdout.buffer.flush()


def serve(attempt):
    """Compile/import once, then discard attempt locals before completion ACK."""
    first = read()
    if json.loads(first) != {"version": 2, "direction": "start"}:
        attempt(first, False)
        return
    emit({"version": 2, "ready": True})
    while True:
        line = read()
        if json.loads(line) == {"version": 2, "direction": "shutdown"}:
            emit({"version": 2, "shutdown": True})
            return
        try:
            identity = attempt(line, True)
        finally:
            # Dynamic substitution patterns may contain captured originals.
            # Keep module-owned compiled rules, discard the global regex cache.
            re.purge()
        # One-frame egress has no identity in v1. Its fresh host-owned lease
        # supplies the identity in this completion control; provider attempts
        # must match the identity already supplied in their hello.
        finish = json.loads(read())
        if (not isinstance(finish, dict)
                or set(finish) != {"version", "direction", "attempt_id"}
                or finish["version"] != 2 or finish["direction"] != "finish"
                or not isinstance(finish["attempt_id"], str) or not finish["attempt_id"]
                or (identity is not None and finish["attempt_id"] != identity)):
            raise ValueError("invalid resident completion")
        emit({"version": 2, "finished": finish["attempt_id"]})

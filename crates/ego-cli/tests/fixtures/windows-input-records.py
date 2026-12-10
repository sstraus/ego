"""Read real console records before terminal-event decoding for story 732."""

import ctypes as c
from ctypes import wintypes as w
import json
import time


class Key(c.Structure):
    _fields_ = [("down", w.BOOL), ("repeat", w.WORD), ("vk", w.WORD),
                ("scan", w.WORD), ("char", w.WCHAR), ("control", w.DWORD)]


class Event(c.Union):
    _fields_ = [("key", Key), ("storage", c.c_byte * 16)]


class Record(c.Structure):
    _fields_ = [("kind", w.WORD), ("event", Event)]


assert c.sizeof(Key) == 16 and c.sizeof(Record) == 20
api = c.WinDLL("kernel32", use_last_error=True)
api.GetStdHandle.argtypes = [w.DWORD]
api.GetStdHandle.restype = w.HANDLE
api.GetConsoleMode.argtypes = [w.HANDLE, c.POINTER(w.DWORD)]
api.SetConsoleMode.argtypes = [w.HANDLE, w.DWORD]
api.ReadConsoleInputW.argtypes = [w.HANDLE, c.POINTER(Record), w.DWORD, c.POINTER(w.DWORD)]
api.WaitForSingleObject.argtypes = [w.HANDLE, w.DWORD]
api.WaitForSingleObject.restype = w.DWORD


def checked(result):
    if not result:
        raise c.WinError(c.get_last_error())


handle = api.GetStdHandle(-10 & 0xFFFFFFFF)
mode = w.DWORD()
checked(api.GetConsoleMode(handle, c.byref(mode)))
# Match crossterm's raw-input mask; do not enable a different input protocol.
checked(api.SetConsoleMode(handle, mode.value & ~7))
try:
    print("\x1b[?2004hRAW-PROBE-READY", flush=True)
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        result = api.WaitForSingleObject(handle, 100)
        if result == 258:
            continue
        if result != 0:
            raise RuntimeError(f"console wait returned {result}")
        record = Record()
        count = w.DWORD()
        checked(api.ReadConsoleInputW(handle, c.byref(record), 1, c.byref(count)))
        if record.kind != 1:
            print(f"RAW-PROBE-OTHER {record.kind}", flush=True)
            continue
        key = record.event.key
        print("RAW-PROBE-KEY " + json.dumps({"down": bool(key.down), "repeat": key.repeat,
              "vk": key.vk, "scan": key.scan, "char": ord(key.char), "control": key.control}), flush=True)
        if key.down and key.char == "Z":
            print("RAW-PROBE-DONE", flush=True)
            break
    else:
        raise TimeoutError("native input sentinel not received")
finally:
    print("\x1b[?2004l", end="", flush=True)
    checked(api.SetConsoleMode(handle, mode.value))

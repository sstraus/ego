#!/usr/bin/env python3
"""Offline real-Ego resident comparison; synthetic loopback SSE, no account use."""
import argparse
import base64
import http.server
import json
import os
from pathlib import Path
import re
import select
import statistics
import subprocess
import tempfile
import threading
import time

SECRET = "ghp_" + "Z" * 36
CAPABILITIES = '''[model."anthropic/resident-probe".capabilities]
schema_version = 6
max_context_tokens = 10000000
max_output_tokens = 1024
supports_parallel_tool_calls = false
reasoning_carryover = "unsupported"
reasoning_efforts = { only = ["off"] }
default_reasoning_effort = "off"
cancel = "cooperative"
cache = "none"
transport = "sse"
image_input = "unsupported"
audio_input = "unsupported"
'''


def rss(pid):
    return int(subprocess.check_output(["/bin/ps", "-o", "rss=", "-p", str(pid)],
                                      text=True).strip()) * 1024


def measure(args, size):
    requests = []

    class Provider(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers["content-length"]))
            requests.append(body)
            if args.dlp and SECRET.encode() in body:
                raise AssertionError("synthetic credential reached provider")
            placeholder = re.search(rb"__EGO_DLP_[0-9a-f]{32}(?:_[0-9]+)?__", body)
            text = "LOCAL_PROBE_" + str(len(requests))
            if args.dlp:
                if not placeholder:
                    raise AssertionError("DLP placeholder missing")
                text += " " + placeholder[0].decode()
            events = [
                ("message_start", {"type": "message_start", "message": {
                    "id": "synthetic", "type": "message", "role": "assistant",
                    "model": "resident-probe", "content": [], "stop_reason": None,
                    "stop_sequence": None, "usage": {"input_tokens": 8, "output_tokens": 0}}}),
                ("content_block_start", {"type": "content_block_start", "index": 0,
                                         "content_block": {"type": "text", "text": ""}}),
                ("content_block_delta", {"type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": text}}),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ("message_delta", {"type": "message_delta", "delta": {
                    "stop_reason": "end_turn", "stop_sequence": None},
                    "usage": {"output_tokens": 2}}),
                ("message_stop", {"type": "message_stop"}),
            ]
            data = "".join("event: " + kind + "\ndata: " + json.dumps(value) + "\n\n"
                           for kind, value in events).encode()
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="ego-resident-comparison-") as temp:
            root = Path(temp)
            home = root / "home"
            home.mkdir()
            work = root / "work"
            work.mkdir()
            trace = root / "spawns.jsonl"
            wrapper = root / "filter"
            if args.policy == "builtin:dlp":
                config = '[protocol_filter]\nbuiltin = "dlp"\ntimeout_ms = 30000\n'
            else:
                wrapper.write_text('#!/usr/bin/python3\nimport os,json\nwith open(' +
                    repr(str(trace)) + ',"a") as f:f.write(json.dumps({"pid":os.getpid()})+"\\n")\n' +
                    'os.execv(' + repr(args.policy) + ',[' + repr(args.policy) + '])\n')
                wrapper.chmod(0o700)
                config = '[protocol_filter]\ncommand = ' + json.dumps(str(wrapper)) + \
                         '\nresident = true\ntimeout_ms = 30000\n'
            (home / "config.toml").write_text(config)
            (home / "models.toml").write_text(CAPABILITIES)
            env = {"PATH": os.environ["PATH"], "HOME": str(home), "EGO_HOME": str(home),
                   "ANTHROPIC_API_KEY": "offline-dummy-key",
                   "ANTHROPIC_BASE_URL": "http://127.0.0.1:" + str(server.server_port)}
            argv = [args.ego, "--offline", "--sandbox", "off", "--model",
                    "anthropic/resident-probe", "--thinking", "off", "--no-tools",
                    "--no-hooks", "--input-format", "jsonl", "--output", "jsonl",
                    "--max-turns", str(args.turns), "--timeout", "60s", "--trust-workspace"]
            first = time.perf_counter_ns()
            process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, env=env, cwd=work, bufsize=0)
            buffered = bytearray()
            elapsed = []
            try:
                for index in range(args.turns):
                    begin = first if index == 0 else time.perf_counter_ns()
                    prompt = "Synthetic local prompt " + "x" * size + (" " + SECRET if args.dlp else "")
                    process.stdin.write((json.dumps({"prompt": prompt}) + "\n").encode())
                    process.stdin.flush()
                    deadline = time.monotonic() + 65
                    while True:
                        while b"\n" not in buffered:
                            remaining = deadline - time.monotonic()
                            if remaining <= 0 or not select.select([process.stdout], [], [], remaining)[0]:
                                raise TimeoutError("Ego result timeout")
                            chunk = os.read(process.stdout.fileno(), 65536)
                            if not chunk:
                                raise RuntimeError("Ego exited before result: " + process.stderr.read().decode())
                            buffered.extend(chunk)
                        line, _, rest = buffered.partition(b"\n")
                        buffered = bytearray(rest)
                        event = json.loads(line)
                        if event.get("type") == "result":
                            if not event.get("ok") or "LOCAL_PROBE_" not in event.get("result", ""):
                                raise AssertionError(event)
                            if args.dlp and SECRET not in event["result"]:
                                raise AssertionError("DLP response was not restored")
                            break
                    elapsed.append(time.perf_counter_ns() - begin)
                spawns = [json.loads(line) for line in trace.read_text().splitlines()] if trace.exists() else []
                memory = {"ego_rss_bytes": rss(process.pid),
                          "filter_rss_bytes": sum(rss(item["pid"]) for item in spawns)}
                process.stdin.close()
                process.stdin = None
                _, stderr = process.communicate(timeout=10)
                if process.returncode != 0:
                    raise AssertionError(stderr.decode())
                for item in spawns:
                    try:
                        os.kill(item["pid"], 0)
                    except ProcessLookupError:
                        continue
                    raise AssertionError("worker survived Ego exit")
                if len(requests) != args.turns or len(spawns) != (0 if args.policy == "builtin:dlp" else 1):
                    raise AssertionError("unexpected request or worker count")
                warm = elapsed[1:]
                return {"input_bytes_per_turn": size, "turns": args.turns,
                        "first_turn_ns": elapsed[0], "warm_p50_ns": statistics.median(warm),
                        "warm_p95_ns": statistics.quantiles(warm, n=100, method="inclusive")[94],
                        "turn_ns": elapsed, "provider_body_bytes": [len(x) for x in requests],
                        "worker_spawns": spawns, "workers_alive_after_exit": [], **memory}
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ego", required=True)
    parser.add_argument("--policy", required=True, help="Absolute executable or builtin:dlp")
    parser.add_argument("--dlp", action="store_true")
    parser.add_argument("--turns", type=int, default=20)
    parser.add_argument("--payload-bytes", type=int, nargs="+", default=[1024, 262144])
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.turns < 3:
        parser.error("at least three turns are required")
    result = {"scope": "Actual Ego JSONL turns, retained workers, growing conversation, synthetic loopback SSE",
              "ego": args.ego, "policy": args.policy, "dlp": args.dlp, "cells": {}}
    for size in args.payload_bytes:
        result["cells"][str(size)] = measure(args, size)
        args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()

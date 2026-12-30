"""Offline native filter protocol tests; synthetic values only."""
import base64
import json
from pathlib import Path
import re
import subprocess
import unittest

FILTER = Path(__file__).with_name("dlp.py")
SECRET = "dlp-fixture@example.test"


def envelope(body, direction="request", values=None, sequence=0, eof=False, status=200):
    frame = {"version": 1, "direction": direction, "provider": "anthropic",
             "model": "test", "session_id": "session-one", "turn_index": 0,
             "generation_id": "generation",
             "attempt_id": "attempt", "body_base64": base64.b64encode(body).decode(),
             "state": {"revision": 0 if values is None else 1, "values": values or {}}}
    if direction == "response":
        frame.update(sequence=sequence, eof=eof, status=status)
    return frame


CREDENTIALS = [
    "ghp_" + "A" * 36, "github_pat_" + "B" * 82,
    "ghs_12345_eyJhbGciOiJSUzI1NiJ9.payloadsignature.signaturevalue",
    "glpat-" + "C" * 20, "npm_" + "D" * 36,
    "pypi-" + "E" * 40, "xoxb-" + "1234567890-" * 2 + "abcdefghijklmnop",
    "AIza" + "F" * 35, "AKIA" + "G" * 16, "ASIA" + "H" * 16,
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJzeW50aGV0aWMifQ.c3ludGhldGljc2lnbmF0dXJl",
    "sk_live_" + "I" * 24,
]
# One sample for every alternative of every rule. A new rule or alternative
# needs its sample here, or nothing checks its start literal in long strings.
LEAKS = CREDENTIALS + [
    "-----BEGIN RSA PRIVATE KEY-----\nc3ludGhldGlj\n-----END RSA PRIVATE KEY-----",
    "sk-" + "J" * 24, SECRET,
    *(prefix + "K" * 24 for prefix in (
        "gho_", "ghu_", "ghr_", "gloas-", "gldt-", "glrt-", "glrtr-", "glcbt-",
        "xoxa-", "xoxp-", "xoxr-", "xoxs-", "sk_test_", "rk_live_", "rk_test_")),
    "postgres://developer:synthetic-db-pass@db.example.test/app",
    "Authorization: Bearer opaque-bearer-token",
    "proxy-authorization: Basic c3ludGhldGljOnBhc3N3b3Jk",
    "https://storage.example.test/file?X-Amz-Signature=synthetic-signature&part=1",
    # The last two use U+017F and U+212A, which `re.I` accepts as s and k.
    *("%s=opaque-%02d-value" % (field, index) for index, field in enumerate((
        "DB_PASSWORD", "passwd", "pwd", "secret", "TOKEN", "api_key", "apikey",
        "access_key", "secret_access_key", "secret_key", "client_secret", "private_key",
        "_authToken", "_auth", "x-api-key", "api-key", "\u017fecret", "api_\u212aey"))),
]


RUN = subprocess.run


class Exchange:
    """One filter process: hello, one request, then that request's response.

    The mapping lives only in this process, so a response test must send the
    request first and build its frames from the placeholders it returned.
    """

    def __init__(self):
        self.process = subprocess.Popen([str(FILTER)], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        hello = {key: value for key, value in envelope(b"").items()
                 if key not in {"body_base64", "state"}}
        hello.update(direction="hello", generation_role="main", wire_format="AnthropicMessages")
        assert self.send(hello) == {"version": 1, "request": True, "response": True}

    def send(self, frame):
        self.process.stdin.write(json.dumps(frame).encode() + b"\n")
        self.process.stdin.flush()
        line = self.process.stdout.readline()
        return json.loads(line) if line else None

    def request(self, body):
        return self.send(envelope(body))

    def respond(self, chunks, status=200):
        """Send response chunks, then EOF; return the restored bytes."""
        frames = [envelope(chunk, "response", sequence=i, status=status)
                  for i, chunk in enumerate(chunks)]
        frames.append(envelope(b"", "response", sequence=len(frames), eof=True, status=status))
        restored = b"".join(base64.b64decode(self.send(frame)["body_base64"]) for frame in frames)
        self.finish()
        return restored

    def finish(self):
        self.process.stdin.close()
        stderr = self.process.stderr.read()
        code = self.process.wait()
        self.process.stdout.close()
        self.process.stderr.close()
        assert (code, stderr) == (0, b""), (code, stderr)


def masked_text(output):
    return base64.b64decode(output["body_base64"]).decode()


def placeholders(text):
    return set(re.findall(r"__EGO_DLP_[0-9a-f]{32}__", text))


def sse(events):
    return b"".join(b"data: " + json.dumps(v).encode() + b"\n\n" for v in events)


class DlpTest(unittest.TestCase):
    # Catches: developer credentials leaking from pasted files/logs, an original
    # written to filter state, or a later process needing an earlier token.
    def test_developer_leaks_are_masked_without_state_in_every_process(self):
        secrets = CREDENTIALS
        pasted = ("\n".join(secrets) + '\nexport DATABASE_PASSWORD="synthetic db password"'
                  '\n//registry.npmjs.org/:_authToken=opaque-npm-credential'
                  '\naws_secret_access_key=opaque-aws-secret'
                  '\nAuthorization: Bearer opaque-bearer-token'
                  '\nAuthorization: Basic c3ludGhldGljOnBhc3N3b3Jk'
                  '\nx-api-key: synthetic-api-header'
                  '\n{"Authorization":"Bearer synthetic-json-header"}'
                  '\npostgres://developer:synthetic-db-pass@db.example.test/app'
                  '\nhttps://storage.example.test/file?X-Amz-Signature=synthetic-signature&part=1')
        body = json.dumps({"messages": [{"role": "user", "content": pasted},
                           {"role": "assistant", "content": [{"type": "tool_use",
                            "id": "request-one", "name": "send_request", "input": {
                                "headers": {"Authorization": "Bearer synthetic-structured-header"}}}]}],
                           "metadata": {"client_secret": "synthetic-json-secret"}}).encode()
        # The second process gets no state from the first and must mask alone.
        for process in ("first", "later"):
            with self.subTest(process=process):
                exchange = Exchange()
                output = exchange.request(body)
                exchange.respond([])
                masked = masked_text(output)
                self.assertEqual({}, output["state_writes"])
                for original in secrets + ["synthetic db password", "opaque-npm-credential",
                        "opaque-aws-secret", "opaque-bearer-token", "c3ludGhldGljOnBhc3N3b3Jk",
                        "developer:synthetic-db-pass", "synthetic-signature", "synthetic-json-secret",
                        "synthetic-api-header", "synthetic-json-header", "synthetic-structured-header"]:
                    self.assertNotIn(original, masked)
                self.assertIn("db.example.test/app", masked)
                self.assertIn("&part=1", masked)
                self.assertIn('"Authorization":"Bearer __EGO_DLP_',
                              json.loads(masked)["messages"][0]["content"])

    # Catches: a rule whose start literal is missing from the candidate scan,
    # which masks a short string and leaves the same leak in a long string.
    def test_long_strings_mask_every_rule_like_short_strings(self):
        filler = "plain words " * 60

        def masked(contents):
            exchange = Exchange()
            output = exchange.request(json.dumps({"messages": [
                {"role": "user", "content": content} for content in contents]}).encode())
            exchange.respond([])
            return [re.sub(r"__EGO_DLP_[0-9a-f]{32}__", "<masked>", message["content"])
                    for message in json.loads(masked_text(output))["messages"]]

        short = masked(LEAKS)
        for leak, text in zip(LEAKS, short):
            self.assertIn("<masked>", text, leak)
        self.assertEqual([filler + "\n" + text for text in short],
                         masked([filler + "\n" + leak for leak in LEAKS]))

    # Catches: discovery after an earlier string, or within the same string,
    # leaving an opaque copy of a newly discovered credential outbound.
    def test_new_secret_masks_all_occurrences_regardless_of_discovery_order(self):
        secret = "opaquePass123"
        value = {"messages": [
            {"role": "assistant", "content": "Saved value: " + secret},
            {"role": "user", "content": "DB_PASSWORD=" + secret
             + "\nRepeated value: " + secret}]}
        exchange = Exchange()
        output = exchange.request(json.dumps(value).encode())
        exchange.respond([])
        masked = masked_text(output)
        self.assertNotIn(secret, masked)
        self.assertEqual({}, output["state_writes"])
        messages = json.loads(masked)["messages"]
        placeholder = messages[0]["content"].removeprefix("Saved value: ")
        self.assertEqual("DB_PASSWORD=" + placeholder + "\nRepeated value: " + placeholder,
                         messages[1]["content"])

    # Catches: the original secret or a dlp key being journaled, and a response
    # that leaves the placeholder in place.
    def test_round_trip_restores_a_secret_while_state_writes_stays_empty(self):
        body = json.dumps({"messages": [{"role": "user", "content": SECRET},
                                        {"role": "user", "content": "again: " + SECRET}]}).encode()
        exchange = Exchange()
        output = exchange.request(body)
        masked = masked_text(output)
        self.assertEqual({}, output["state_writes"])
        self.assertNotIn(SECRET, masked)
        # The same secret twice in one request is one token for that response.
        tokens = placeholders(masked)
        self.assertEqual(1, len(tokens))
        token = tokens.pop()
        restored = exchange.respond([sse([{"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "echo " + token}}])])
        self.assertIn(json.dumps("echo " + SECRET).encode(), restored)
        self.assertNotIn(token.encode(), restored)

    # Catches: overlapping URL and assignment patterns saving a placeholder
    # inside another mapping, so text/tool restoration leaves a masked URL.
    def test_overlapping_url_assignment_restores_original_text_and_tool_value(self):
        original = 'DATABASE_PASSWORD="https://dev:rainbow-secret@db.example.test"'
        body = json.dumps({"messages": [{"role": "user", "content": original}]}).encode()
        exchange = Exchange()
        masked = json.loads(masked_text(exchange.request(body)))["messages"][0]["content"]
        self.assertNotIn("rainbow-secret", masked)
        events = [
            {"type": "content_block_delta", "index": 0,
             "delta": {"type": "text_delta", "text": masked}},
            {"type": "content_block_delta", "index": 1,
             "delta": {"type": "input_json_delta", "partial_json": json.dumps({"content": masked})}},
        ]
        restored = exchange.respond([sse(events)])
        values = [json.loads(line[6:])["delta"] for line in restored.splitlines()
                  if line.startswith(b"data: ")]
        self.assertEqual(original, values[0]["text"])
        self.assertEqual({"content": original}, json.loads(values[1]["partial_json"]))

    # Catches: masking a short captured password that equals a provider role;
    # the filter must refuse the request without returning corrupted bytes.
    def test_short_secret_role_collision_fails_closed(self):
        body = json.dumps({"messages": [{"role": "user", "content": "DB_PASSWORD=user"}]}).encode()
        exchange = Exchange()
        self.assertIsNone(exchange.request(body))
        exchange.process.stdin.close()
        self.assertEqual(b"", exchange.process.stderr.read())
        self.assertEqual(1, exchange.process.wait())
        exchange.process.stdout.close()
        exchange.process.stderr.close()

    # Catches: a broad entropy matcher corrupting normal development data, or
    # response restoration rewriting provider accounting and cache counters.
    def test_public_development_data_and_provider_usage_are_preserved(self):
        value = {"messages": [{"content": "commit " + "a" * 40
                  + " https://docs.example.test/path?part=1 /tmp/config.env"}],
                 "max_tokens": 128, "temperature": 0.5}
        exchange = Exchange()
        output = exchange.request(json.dumps(value).encode())
        self.assertEqual({}, output["state_writes"])
        self.assertEqual(value, json.loads(masked_text(output)))
        events = [{"type": "message_start", "message": {"usage": {
            "input_tokens": 123, "cache_creation_input_tokens": 456,
            "cache_read_input_tokens": 789, "output_tokens": 1}}},
            {"type": "message_delta", "usage": {"output_tokens": 42},
             "delta": {"stop_reason": "end_turn"}}]
        restored = exchange.respond([sse(events)])
        self.assertEqual(events, [json.loads(line[6:]) for line in restored.splitlines()
                                 if line.startswith(b"data: ")])

    # Catches: a non-200 provider error leaking a placeholder instead of
    # restoring the original across response transport chunks.
    def test_non_200_error_restores_a_split_placeholder(self):
        body = json.dumps({"messages": [{"role": "user", "content": SECRET}]}).encode()
        exchange = Exchange()
        placeholder = json.loads(masked_text(exchange.request(body)))["messages"][0]["content"]
        error = json.dumps({"error": {"message": placeholder}}).encode()
        midpoint = len(error) // 2
        restored = exchange.respond([error[:midpoint], error[midpoint:]], status=400)
        self.assertEqual({"error": {"message": SECRET}}, json.loads(restored))
        self.assertNotIn(placeholder.encode(), restored)

    # Catches: secrets leaking in outbound bytes, and fragmented text/tool data
    # restoring without JSON escaping or across SSE and transport chunks.
    def test_in_process_mapping_restores_split_text_and_tool_arguments(self):
        body = json.dumps({"messages": [{"role": "user", "content": SECRET}]}).encode()
        exchange = Exchange()
        output = exchange.request(body)
        self.assertNotIn(SECRET, masked_text(output))
        placeholder = json.loads(masked_text(output))["messages"][0]["content"]
        events = []
        def event(value):
            events.append(("event: " + value["type"] + "\ndata: " + json.dumps(value) + "\n\n").encode())
        event({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
        for part in (placeholder[:17], placeholder[17:]):
            event({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": part}})
        event({"type": "content_block_stop", "index": 0})
        event({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "t", "name": "write", "input": {}}})
        arguments = json.dumps({"content": placeholder})
        for part in (arguments[:23], arguments[23:]):
            event({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": part}})
        event({"type": "content_block_stop", "index": 1})
        # Every physical SSE frame is split across transport frames too.
        raw = b"".join(events)
        restored = exchange.respond([raw[i:i+31] for i in range(0, len(raw), 31)])
        text = ""
        arguments = ""
        for line in restored.splitlines():
            if line.startswith(b"data: "):
                value = json.loads(line[6:])
                delta = value.get("delta", {})
                text += delta.get("text", "")
                arguments += delta.get("partial_json", "")
        self.assertEqual(SECRET, text)
        self.assertEqual({"content": SECRET}, json.loads(arguments))
        self.assertNotIn(placeholder.encode(), restored)


class EgressTests(unittest.TestCase):
    # Catches: a recognizable or labelled secret leaving the machine in an MCP
    # call or hook payload, or the check writing filter state.
    def test_egress_rejects_recognized_secrets_and_keeps_state_read_only(self):
        for direction in ("mcp_call", "hook_payload"):
            for body, rejected in (({"query": SECRET}, True),
                                   ({"transcript": "prefix " + SECRET + " suffix"}, True),
                                   ({"password": "new-unmapped-password"}, True),
                                   ({"prompt": "password=not-yet-captured"}, True),
                                   ({SECRET: "public"}, True),
                                   ({"query": "public"}, False)):
                with self.subTest(direction=direction, body=body):
                    frame = envelope(json.dumps(body).encode(), direction)
                    del frame["generation_id"]
                    del frame["attempt_id"]
                    frame["destination"] = "owned-loopback-fixture"
                    result = RUN([str(FILTER)], input=json.dumps(frame).encode() + b"\n",
                                 capture_output=True, check=True)
                    self.assertEqual(b"", result.stderr)
                    output = json.loads(result.stdout)
                    self.assertEqual(rejected, output.get("reject", False))
                    if rejected:
                        self.assertNotIn("body_base64", output)
                    else:
                        self.assertEqual(body, json.loads(base64.b64decode(output["body_base64"])))
                        self.assertEqual({}, output["state_writes"])
                        self.assertEqual([], output["identity_headers"])
                        self.assertEqual(0, output["expected_revision"])


if __name__ == "__main__":
    unittest.main()

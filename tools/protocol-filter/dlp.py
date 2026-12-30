#!/usr/bin/python3
"""Offline provider and request-only egress DLP example for Ego's v1 filter.

Rules cover recognizable credentials and labeled secrets in JSON string
values and pasted developer files/logs. This is not a complete secret detector.
Originals stay in each attempt: resident mode retains compiled code and regexes,
then discards the mapping/response state before the next attempt. Legacy mode
exits after one attempt. Nothing is written to filter state or the journal.
"""
import base64
import json
import re
import sys
import uuid

MAX_BYTES = 16 * 1024 * 1024
SECRET = re.compile(
    r"-----BEGIN (?P<label>(?:(?:RSA|EC|DSA|OPENSSH|ENCRYPTED) )?PRIVATE KEY)-----"
    r"[\s\S]*?-----END (?P=label)-----"
    r"|\bsk-[A-Za-z0-9_-]{16,}"
    r"|\b(?:gh[pousr]_|github_pat_)[A-Za-z0-9_.-]{16,}"
    r"|\b(?:glpat-|gloas-|gldt-|glrt-|glrtr-|glcbt-)[A-Za-z0-9_-]{16,}"
    r"|\b(?:npm_|pypi-)[A-Za-z0-9_-]{16,}"
    r"|\bxox[baprs]-[A-Za-z0-9-]{16,}"
    r"|\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}"
    r"|\bAIza[A-Za-z0-9_-]{20,}"
    r"|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b"
    r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}"
    r"|\b[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+\b"
)
# Keep delimiters, names and hosts readable. Values, rather than complete
# assignments, become placeholders so the same credential reuses one token.
FIELD = (r"(?:[A-Za-z][A-Za-z0-9]*_)*(?:password|passwd|pwd|secret|token|"
         r"api_?key|access_?key|secret_?access_?key|secret_?key|client_?secret|"
         r"private_?key|_?authToken|_auth|x-api-key|api-key)")
SENSITIVE_FIELD = re.compile(r"(?:" + FIELD + r"|(?:proxy-)?authorization)", re.I)
CONTEXT = [
    re.compile(r"\b[A-Za-z][A-Za-z0-9+.-]*://(?P<secret>[^/\s\"'<>@]+:[^/\s\"'<>@]*)@"),
    re.compile(r"\b(?:proxy-)?authorization[\"']?\s*[:=]\s*[\"']?(?:Bearer|Basic)\s+"
               r"(?P<secret>[A-Za-z0-9._~+/-]+=*)", re.I),
    re.compile(r"[?&](?:" + FIELD + r"|X-Amz-(?:Signature|Security-Token)|sig|signature)="
               r"(?P<secret>[^&\s\"'<>#]+)", re.I),
    re.compile(r"(?<![\w])" + FIELD + r"[\"']?\s*[:=]\s*(?:"
               r'"(?P<double>(?:\\.|[^"\\])*)"'
               r"|'(?P<single>[^']*)'"
               r"|(?P<bare>[^\s\"'`,;}&]+))", re.I),
]
# Candidate-first scanning. `re` tries a rule at every position, about 10 ms
# per MiB and rule. A literal search finds the few positions where a rule can
# start, then the unchanged rule matches there: spans stay exact. A rule edited
# above needs its start literals edited here.
SCAN_MIN = 512
RUN_LIMIT = 4096
SECRET_STARTS = ("-----BEGIN ", "sk-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_",
                 "glpat-", "gloas-", "gldt-", "glrt-", "glrtr-", "glcbt-", "npm_", "pypi-",
                 "xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-", "sk_live_", "sk_test_",
                 "rk_live_", "rk_test_", "AIza", "AKIA", "ASIA", "eyJ")
FIELD_STARTS = ("passw", "pwd", "secret", "token", "key", "_auth")
ALNUM = "abcdefghijklmnopqrstuvwxyz0123456789"
EMAIL_LOCAL = frozenset(ALNUM + ALNUM.upper() + ".!#$%&'*+/=?^_`{|}~-")
SCHEME = frozenset(ALNUM + ALNUM.upper() + "+.-")
FIELD_WORD = frozenset(ALNUM + "_")
FIELD_CHARS = FIELD_WORD | {"-"}


def fold(text):
    """Lower-case ASCII letters as `re.I` compares them, at unchanged offsets."""
    folded = text.replace("\u0130", "i").lower().replace("\u017f", "s").replace("\u0131", "i")
    return folded if len(folded) == len(text) else None


def occurrences(text, literal):
    index = text.find(literal)
    while index >= 0:
        yield index
        index = text.find(literal, index + 1)


def run_start(text, end, allowed):
    start = end
    while start and text[start - 1] in allowed:
        start -= 1
    return start


def secret_starts(text):
    starts = set()
    for literal in SECRET_STARTS:
        starts.update(occurrences(text, literal))
    # An email starts anywhere in the local-part run before its "@".
    for at in occurrences(text, "@"):
        start = run_start(text, at, EMAIL_LOCAL)
        if at - start > RUN_LIMIT:
            return None
        starts.update(range(start, at))
    return starts


def url_starts(text):
    starts = set()
    for index in occurrences(text, "://"):
        start = run_start(text, index, SCHEME)
        if index - start > RUN_LIMIT:
            return None
        starts.update(range(start, index))
    return starts


def authorization_starts(text):
    folded = fold(text)
    if folded is None:
        return None
    starts = set()
    for index in occurrences(folded, "authorization"):
        starts.add(index)
        if index >= 6 and folded.startswith("proxy-", index - 6):
            starts.add(index - 6)
    return starts


def assignment_starts(text):
    folded = fold(text)
    if folded is None:
        return None
    starts = set()
    for literal in FIELD_STARTS:
        for index in occurrences(folded, literal):
            start = run_start(folded, index, FIELD_CHARS)
            if index - start > RUN_LIMIT:
                return None
            # The rule needs a non-word character before its first character.
            starts.update(p for p in range(start, index + 1)
                          if p == 0 or folded[p - 1] not in FIELD_WORD)
    return starts


STARTS = {SECRET: secret_starts, CONTEXT[0]: url_starts,
          CONTEXT[1]: authorization_starts, CONTEXT[3]: assignment_starts}


def scan(rule, text):
    """Yield exactly the matches of `rule.finditer(text)`."""
    find = STARTS.get(rule) if len(text) >= SCAN_MIN else None
    starts = find(text) if find is not None else None
    if starts is None:
        yield from rule.finditer(text)
        return
    pos = 0
    for start in sorted(starts):
        if start >= pos:
            match = rule.match(text, start)
            if match:
                yield match
                pos = match.end()


def substitute(rule, replacement, text):
    """`rule.sub(replacement, text)` for a callable replacement."""
    out = []
    pos = 0
    for match in scan(rule, text):
        out += (text[pos:match.start()], replacement(match))
        pos = match.end()
    return "".join(out) + text[pos:] if out else text


def new_token():
    return "__EGO_DLP_" + uuid.uuid4().hex + "__"


def walk(value, transform, field_transform=None, key_check=None):
    if isinstance(value, str):
        return transform(value)
    if isinstance(value, list):
        return [walk(v, transform, field_transform, key_check) for v in value]
    if isinstance(value, dict):
        if key_check is not None:
            for key in value:
                key_check(key)
        if any(SECRET.search(k) for k in value):
            raise ValueError("sensitive JSON object key is unsupported")
        return {k: field_transform(v) if field_transform is not None
                and isinstance(v, str) and SENSITIVE_FIELD.fullmatch(k)
                else walk(v, transform, field_transform, key_check) for k, v in value.items()}
    return value


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def decode_body(frame):
    body = base64.b64decode(frame["body_base64"], validate=True)
    if len(body) > MAX_BYTES:
        raise ValueError("body limit")
    return body


def controls(body):
    # Refuse rather than silently change model settings, roles, block tags,
    # tool declarations or schemas when a captured value collides with them.
    def blocks(content):
        if not isinstance(content, list):
            return None
        return [({k: v for k, v in block.items()
                  if k not in {"text", "input", "content"}},
                 blocks(block.get("content"))) for block in content]

    return ({k: v for k, v in body.items() if k not in {"messages", "system", "metadata"}},
            blocks(body.get("system")),
            [({k: v for k, v in message.items() if k != "content"},
              blocks(message.get("content"))) for message in body.get("messages", [])])


def context_secret_group(match):
    return next(g for g in ("secret", "double", "single", "bare")
                if g in match.re.groupindex and match.group(g) is not None)


def request(frame):
    """Mask one request. Return the output frame and the in-process mapping."""
    inverse = {}
    # A value discovered by its label can also occur bare in another field
    # (for example a password echoed in assistant prose). Mask every occurrence
    # in this request, whatever the discovery order. Shield existing tokens.
    def replay(text):
        if not inverse:
            return text
        choices = list(inverse.values()) + sorted(inverse, key=len, reverse=True)
        return re.sub("|".join(re.escape(s) for s in choices),
                      lambda m: inverse.get(m.group(), m.group()), text)

    def save(original):
        if not original or original in inverse.values():
            return original
        # An assignment may contain an already masked URL or token. Map its
        # complete original, never a nested placeholder requiring recursion.
        known = {placeholder: value for value, placeholder in inverse.items()}
        original = re.sub(r"__EGO_DLP_[0-9a-f]{32}__",
                          lambda m: known.get(m.group(), m.group()), original)
        if original not in inverse:
            if len(original.encode()) > 4096:
                raise ValueError("secret exceeds placeholder limit")
            inverse[original] = new_token()
        return inverse[original]

    def mask(text):
        text = replay(text)
        for rule in CONTEXT:
            def replace(match):
                group = context_secret_group(match)
                start, end = match.span(group)
                return (match.string[match.start():start] + save(match.group(group))
                        + match.string[end:match.end()])
            text = substitute(rule, replace, text)
        # A URL's masked userinfo can resemble an email. Never wrap a token in
        # another token: that would require recursive, order-dependent restore.
        text = substitute(SECRET, lambda m: m.group() if "__EGO_DLP_" in m.group()
                          else save(m.group()), text)
        return replay(text)

    original = json.loads(decode_body(frame))
    masked = walk(original, mask, save)
    # Discovery can occur in a later field than an earlier bare occurrence.
    masked = walk(masked, replay)
    if controls(original) != controls(masked):
        raise ValueError("masking would change provider control fields")
    body = encode(masked)
    return ({"version": 1, "body_base64": base64.b64encode(body).decode(),
             "identity_headers": [], "expected_revision": frame["state"]["revision"],
             "state_writes": {}},
            {placeholder: value for value, placeholder in inverse.items()})


def egress(frame):
    # Remote effects must not consume recognizable secrets. Refuse rather than
    # turn a tool argument into a different, potentially unsafe action. This
    # process never saw the provider mapping, so it checks by rule only.
    def check(text):
        if next(scan(SECRET, text), None) is not None:
            raise ValueError("secret in external payload")
        for rule in CONTEXT:
            for match in scan(rule, text):
                field(match.group(context_secret_group(match)))
        return text

    def field(text):
        if text and not re.fullmatch(r"__EGO_DLP_[0-9a-f]{32}__", text):
            raise ValueError("sensitive external field")
        return text

    try:
        walk(json.loads(decode_body(frame)), check, field, check)
    except ValueError:
        return {"version": 1, "reject": True,
                "notices": ["DLP blocked a secret in an external tool or hook payload"]}
    return {"version": 1, "body_base64": frame["body_base64"],
            "identity_headers": [], "expected_revision": frame["state"]["revision"],
            "state_writes": {}}


class Response:
    def __init__(self, frame, originals):
        self.originals = originals
        self.saved_state = frame["state"]
        self.buffer = b""
        self.pending = {}
        self.sequence = 0
        self.status = frame["status"]

    def restore(self, text, channel, argument=False, final=False):
        text = self.pending.pop(channel, "") + text
        out = []
        i = 0
        while i < len(text):
            remaining = text[i:]
            complete = next((t for t in self.originals if remaining.startswith(t)), None)
            if complete is not None:
                original = self.originals[complete]
                out.append(json.dumps(original, ensure_ascii=False)[1:-1] if argument else original)
                i += len(complete)
            elif not final and any(t.startswith(remaining) for t in self.originals):
                self.pending[channel] = remaining
                if len(self.pending) > 64:
                    raise ValueError("too many pending content blocks")
                break
            else:
                out.append(text[i])
                i += 1
        return "".join(out)

    def event(self, raw):
        # Buffer complete physical SSE events; token fragments are then carried
        # by content-block index, independently of HTTP chunk boundaries.
        lines = raw.replace(b"\r\n", b"\n").split(b"\n")
        data = [line[5:].lstrip(b" ") for line in lines if line.startswith(b"data:")]
        if not data:
            return raw + b"\n\n"
        value = json.loads(b"\n".join(data))
        kind = value.get("type")
        index = value.get("index", 0)
        prefix = b"".join(line + b"\n" for line in lines if not line.startswith(b"data:"))
        extra = b""
        if kind == "content_block_delta":
            delta = value["delta"]
            if delta.get("type") == "text_delta":
                delta["text"] = self.restore(delta["text"], (index, "text"))
            elif delta.get("type") == "input_json_delta":
                delta["partial_json"] = self.restore(delta["partial_json"], (index, "argument"), argument=True)
        elif kind == "content_block_start":
            value["content_block"] = walk(value["content_block"],
                lambda s: self.restore(s, (index, "initial"), final=True))
        elif kind == "content_block_stop":
            for channel, pending in list(self.pending.items()):
                if channel[0] != index:
                    continue
                del self.pending[channel]
                argument = channel[1] == "argument"
                delta = {"type": "input_json_delta" if argument else "text_delta",
                         "partial_json" if argument else "text": pending}
                extra += b"event: content_block_delta\ndata: " + encode(
                    {"type": "content_block_delta", "index": index, "delta": delta}) + b"\n\n"
        return extra + prefix + b"data: " + encode(value) + b"\n\n"

    def frame(self, frame):
        if frame["sequence"] != self.sequence or frame["state"] != self.saved_state:
            raise ValueError("response identity changed")
        self.sequence += 1
        self.buffer += decode_body(frame)
        if len(self.buffer) > MAX_BYTES:
            raise ValueError("response event buffer limit")
        out = bytearray()
        # Non-200 errors are bounded JSON rather than SSE.
        if self.status != 200:
            if frame["eof"]:
                value = walk(json.loads(self.buffer),
                             lambda s: self.restore(s, (0, "error"), final=True))
                out.extend(encode(value))
                self.buffer = b""
        else:
            while True:
                delimiter = re.search(br"\r?\n\r?\n", self.buffer)
                if delimiter is None:
                    break
                raw = self.buffer[:delimiter.start()]
                self.buffer = self.buffer[delimiter.end():]
                out.extend(self.event(raw))
            if frame["eof"]:
                if self.buffer.strip():
                    out.extend(self.event(self.buffer))
                self.buffer = b""
                if self.pending:
                    raise ValueError("unfinished response content block")
        if len(out) > MAX_BYTES:
            raise ValueError("response output limit")
        return {"version": 1, "sequence": frame["sequence"],
                "body_base64": base64.b64encode(out).decode()}


def attempt(line, resident=False):
    hello = json.loads(line)
    if hello.get("direction") in {"mcp_call", "hook_payload"}:
        if (not line.endswith(b"\n") or hello.get("version") != 1
                or set(hello) != {"version", "direction", "provider", "model", "session_id",
                                  "turn_index", "destination", "body_base64", "state"}):
            raise ValueError("invalid v1 egress input")
        sys.stdout.buffer.write(encode(egress(hello)) + b"\n")
        sys.stdout.buffer.flush()
        if not resident and sys.stdin.buffer.read(1):
            raise ValueError("unexpected input after egress")
        return
    if (not line.endswith(b"\n") or hello.get("version") != 1
            or hello.get("direction") != "hello" or hello.get("wire_format") != "AnthropicMessages"
            or hello.get("generation_role") not in {"main", "judge", "goal_check", "compaction", "subagent", "hook"}
            or set(hello) != {"version", "direction", "provider", "model", "generation_role", "wire_format",
                              "session_id", "turn_index", "generation_id", "attempt_id"}):
        raise ValueError("invalid v1 hello")
    sys.stdout.buffer.write(b'{"version":1,"request":true,"response":true}\n')
    sys.stdout.buffer.flush()
    line = sys.stdin.buffer.readline(22_435_161)
    frame = json.loads(line)
    if frame["version"] != 1 or frame["direction"] != "request":
        raise ValueError("expected request after hello")
    output, originals = request(frame)
    sys.stdout.buffer.write(encode(output) + b"\n")
    sys.stdout.buffer.flush()
    line = sys.stdin.buffer.readline(22_435_161)
    frame = json.loads(line)
    if frame["direction"] != "response":
        raise ValueError("expected response after request")
    response = Response(frame, originals)
    while True:
        sys.stdout.buffer.write(encode(response.frame(frame)) + b"\n")
        sys.stdout.buffer.flush()
        if frame["eof"]:
            if not resident and sys.stdin.buffer.read(1):
                raise ValueError("unexpected input after EOF")
            break
        line = sys.stdin.buffer.readline(22_435_161)
        frame = json.loads(line)

    return hello["attempt_id"]


def main():
    from resident import serve
    serve(attempt)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, UnicodeError, OSError):
        # Do not print secrets or raw provider bytes on error.
        raise SystemExit(1) from None

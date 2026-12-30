#!/usr/bin/env python3
"""Story 1576-a8f1: real ACP v2, isolated home and a loopback provider.

Usage: python3 crates/ego-cli/tests/acp_background_probe.py /absolute/path/to/ego EVIDENCE_DIR
No credentials, installed binary, window, or external provider is used.
"""
from collections import deque
import fcntl
import http.server
import json
import os
import queue
from pathlib import Path
import signal
import subprocess
import sys
import threading
import time
import uuid

mode = sys.argv[3] if len(sys.argv) > 3 else "full"
checkpoint = '\n'.join([
    '# Objective', 'Keep the retained commands alive and inspect their completion.',
    '# Binding constraints and preferences', 'No extra authority.',
    '# Completed work and evidence', 'Two real commands are retained.',
    '# Work in progress', 'Both commands wait for their release files.',
    '# Decisions and rationale', 'Use the same session owner.',
    '# Blockers and uncertainty', 'None.',
    '# Ordered next steps', 'Observe completion without restarting commands.',
    '# Critical references', 'Release files in the workspace.',
])

binary = str(Path(sys.argv[1]).resolve())
root = Path(sys.argv[2]).resolve()
root.mkdir(parents=True, exist_ok=False)
for name in ('home', 'work', 'tmp'):
    (root / name).mkdir()
requests = []
usage_reports = deque()
usage_history = []
updates = []
answers = {}
condition = threading.Condition()
write_lock = threading.Lock()
children = set()
commands = deque([('initial-0', True, 7), ('initial-1', True, 8)])


def wait(predicate, label, timeout=30):
    end = time.monotonic() + timeout
    with condition:
        while not predicate():
            left = end - time.monotonic()
            assert left > 0, f'timeout: {label}'
            condition.wait(min(left, .05))


def alive(pid):
    status = subprocess.run(['ps', '-o', 'stat=', '-p', str(pid)],
                            capture_output=True, text=True).stdout.strip()
    return bool(status) and not status.startswith('Z')


def group_alive(pgid):
    # The native exec owner creates a process group whose id is the shell pid.
    return subprocess.run(['pgrep', '-g', str(pgid)], capture_output=True).returncode == 0


class Provider(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['content-length'])))
        with condition:
            requests.append(body)
            (root / 'provider.json').write_text(json.dumps(requests, indent=2))
            condition.notify_all()
        base = {'id': 'fixture', 'object': 'chat.completion.chunk', 'created': 1,
                'model': 'fixture-chat'}
        delta = {'role': 'assistant', 'content': 'Background commands retained.'}
        finish = 'stop'
        last = body['messages'][-1].get('content', '')
        compacting = isinstance(last, str) and last.startswith('Produce one self-contained context checkpoint')
        if compacting:
            delta['content'] = checkpoint
        with condition:
            command_spec = commands.popleft() if commands and not compacting else None
        if command_spec:
            label, background, code = command_spec
            command = (f'echo $$ > {root}/work/{label}.pid; '
                       f'while test ! -f {root}/work/{label}.release; do sleep .05; done; '
                       f'echo finished-{label}; exit {code}')
            delta = {'role': 'assistant', 'tool_calls': [{'index': 0, 'id': label,
                     'type': 'function', 'function': {'name': 'exec', 'arguments':
                     json.dumps({'argv': ['/bin/sh', '-c', command], 'background': background})}}]}
            finish = 'tool_calls'
        with condition:
            used = usage_reports.popleft() if usage_reports and not compacting else 10
            usage_history.append({'input_tokens': used, 'checkpoint': compacting})
            (root / 'provider-replies.json').write_text(json.dumps(usage_history, indent=2))
        events = [{**base, 'choices': [{'index': 0, 'delta': delta, 'finish_reason': None}]},
                  {**base, 'choices': [{'index': 0, 'delta': {}, 'finish_reason': finish}]},
                  {**base, 'choices': [], 'usage': {'prompt_tokens': used, 'completion_tokens': 5,
                                                   'total_tokens': used + 5}}]
        payload = ''.join(f'data: {json.dumps(e)}\n\n' for e in events) + 'data: [DONE]\n\n'
        self.send_response(200)
        self.send_header('content-type', 'text/event-stream')
        self.send_header('content-length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload.encode())


server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Provider)
threading.Thread(target=server.serve_forever, daemon=True).start()
(root / 'home/config.toml').write_text(f'''
[connections.fixture]
name = "Loopback fixture"
vendor = "openai"
access = "key"
key_env = "OPENAI_API_KEY"
[providers.instances.live]
profile = "openai-compatible"
base_url = "http://127.0.0.1:{server.server_port}/v1/"
credential_ref = "fixture"
[providers.instances.live.models.proof]
upstream_id = "fixture-chat"
contract = "chat-standard"
[providers.instances.live.models.proof.metering]
kind = "currency"
[providers.instances.live.models.proof.metering.settlement]
kind = "quote"
[providers.instances.live.models.proof.facts]
schema_version = 6
max_context_tokens = 128000
max_output_tokens = 4096
supports_parallel_tool_calls = false
reasoning_carryover = "unsupported"
reasoning_efforts = {{ only = ["off"] }}
default_reasoning_effort = "off"
cancel = "cooperative"
cache = "none"
transport = "sse"
''')
env = {'PATH': '/usr/bin:/bin', 'HOME': str(root / 'home'),
       'EGO_HOME': str(root / 'home'), 'OPENAI_API_KEY': 'fixture-not-a-secret',
       'TMPDIR': str(root / 'tmp'), 'EGO_MODEL': 'live/proof'}
def launch():
    return subprocess.Popen([binary, 'acp', '--bare', '--no-hooks', '--sandbox', 'off',
                             '--allow', 'exec(**)'], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=(root / 'stderr').open('a'), env=env, cwd=root / 'work',
                            process_group=0, text=True)


process = launch()


def send(message):
    with write_lock:
        process.stdin.write(json.dumps(message) + '\n')
        process.stdin.flush()


def reader():
    with (root / 'wire.jsonl').open('a') as wire:
        for line in process.stdout:
            wire.write(line)
            wire.flush()
            message = json.loads(line)
            if message.get('method') == 'session/request_permission':
                option = next(o for o in message['params']['options'] if o['kind'] == 'allow_once')
                send({'jsonrpc': '2.0', 'id': message['id'], 'result':
                      {'outcome': {'outcome': 'selected', 'optionId': option['optionId']}}})
            with condition:
                if 'id' in message and 'method' not in message:
                    answers[message['id']] = message
                if message.get('method') == 'session/update':
                    updates.append(message['params']['update'])
                condition.notify_all()


reader_thread = threading.Thread(target=reader, daemon=True)
reader_thread.start()


def ask(i, method, params):
    send({'jsonrpc': '2.0', 'id': i, 'method': method, 'params': params})
    wait(lambda: i in answers, method)
    assert 'error' not in answers[i], answers[i]
    return answers[i]['result']


def states():
    return [u for u in updates if u.get('sessionUpdate') == 'state_update']


def lease_available(sid):
    with (root / 'home/sessions' / sid / 'lease').open('r+') as lease:
        try:
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        fcntl.flock(lease, fcntl.LOCK_UN)
        return True


def assert_second_client_refused(sid):
    other = launch()
    inbox = queue.Queue()

    def read_other():
        with (root / 'second-client.jsonl').open('w') as wire:
            for line in other.stdout:
                wire.write(line)
                wire.flush()
                inbox.put(json.loads(line))

    thread = threading.Thread(target=read_other, daemon=True)
    thread.start()

    def request(i, method, params):
        other.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': i,
                                      'method': method, 'params': params}) + '\n')
        other.stdin.flush()
        end = time.monotonic() + 20
        while time.monotonic() < end:
            reply = inbox.get(timeout=max(.01, end - time.monotonic()))
            if reply.get('id') == i:
                return reply
        raise AssertionError('second client received no admission result')

    try:
        initialized = request(1, 'initialize', {'protocolVersion': 2, 'capabilities': {},
                                               'info': {'name': 'contender', 'version': '1'}})
        assert 'error' not in initialized, initialized
        reply = request(2, 'session/resume', {'sessionId': sid, 'cwd': str(root / 'work'),
                                             'mcpServers': []})
        if 'error' not in reply:
            reply = request(3, 'session/prompt', {'sessionId': sid,
                                                'prompt': [{'type': 'text', 'text': 'contender'}]})
        assert 'error' in reply and 'writer lease' in json.dumps(reply), reply
    finally:
        other.stdin.close()
        try:
            other.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(other.pid, signal.SIGKILL)
            other.wait()
        thread.join(timeout=10)


try:
    ask(1, 'initialize', {'protocolVersion': 2, 'capabilities': {},
                         'info': {'name': 'background-probe', 'version': '1'}})
    sid = ask(2, 'session/new', {'cwd': str(root / 'work'), 'mcpServers': []})['sessionId']
    ask(3, 'session/prompt', {'sessionId': sid, 'prompt': [{'type': 'text', 'text': 'start'}]})
    wait(lambda: states() and states()[-1]['state'] == 'idle', 'initial idle')
    pids = sorted((root / 'work').glob('*.pid'))
    assert len(pids) == 2, pids
    children.update(int(p.read_text()) for p in pids)
    assert all(alive(pid) for pid in children), 'RED: background command died at end of turn'
    assert len(states()[-1]['background']) == 2, states()[-1]
    terminals = [u for u in updates if u.get('sessionUpdate') == 'terminal_update']
    assert not any('exitStatus' in u for u in terminals), terminals
    assert 'A background exec stops when the turn ends' not in json.dumps(requests)
    print('PASS: both commands survive first idle, both listed, no early exitStatus', flush=True)
    assert not lease_available(sid), 'session owner released its writer lease too early'
    if mode == 'manual-red':
        ask(90, '_it.straus.ego/compact', {'v': 1, 'sessionId': sid, 'requestId': str(uuid.uuid4())})
        raise AssertionError('manual compaction unexpectedly passed RED probe')
    if mode == 'replay-red':
        send({'jsonrpc': '2.0', 'id': 90, 'method': 'session/resume', 'params':
              {'sessionId': sid, 'cwd': str(root / 'work'), 'mcpServers': [],
               'replayFrom': {'type': 'start'},
               '_meta': {'it.straus.ego/mcpRetry': 'not-a-boolean'}}})
        wait(lambda: 90 in answers, 'failed replay resume')
        assert 'mcpRetry' in json.dumps(answers[90]), answers[90]
        ask(91, 'session/close', {'sessionId': sid})
        assert all(not group_alive(pid) for pid in children), 'RED: close left retained process groups alive'
        assert lease_available(sid), 'RED: close left writer lease held'
        raise SystemExit(0)
    # This extension is validated in MCP admission, after lifecycle attachment.
    # A failed reattachment must leave the existing registration and owner live.
    send({'jsonrpc': '2.0', 'id': 28, 'method': 'session/resume', 'params':
          {'sessionId': sid, 'cwd': str(root / 'work'), 'mcpServers': [],
           '_meta': {'it.straus.ego/mcpRetry': 'not-a-boolean'}}})
    wait(lambda: 28 in answers, 'failed midway resume')
    assert 'error' in answers[28] and 'mcpRetry' in json.dumps(answers[28]), answers[28]
    idle_count = sum(state['state'] == 'idle' for state in states())
    ask(29, 'session/prompt', {'sessionId': sid,
                             'prompt': [{'type': 'text', 'text': 'after failed resume'}]})
    wait(lambda: sum(state['state'] == 'idle' for state in states()) > idle_count,
         'prompt after failed resume')
    assert all(alive(pid) for pid in children)
    assert len(states()[-1]['background']) == 2, states()[-1]
    assert not lease_available(sid)
    print('PASS: failed midway resume preserves registration, commands and writer owner', flush=True)
    ask(30, 'session/resume', {'sessionId': sid, 'cwd': str(root / 'work'), 'mcpServers': []})
    assert_second_client_refused(sid)
    print('PASS: same-server resume works; another client/process gets lease refusal', flush=True)
    idle_count = sum(state['state'] == 'idle' for state in states())
    provider_count = len(requests)
    for i in (31, 32):
        send({'jsonrpc': '2.0', 'id': i, 'method': 'session/prompt', 'params':
              {'sessionId': sid, 'prompt': [{'type': 'text', 'text': 'inspect live work'}]}})
    wait(lambda: 31 in answers and 32 in answers, 'two queued human prompts admitted')
    assert 'error' not in answers[31] and 'error' not in answers[32], (answers[31], answers[32])
    wait(lambda: sum(state['state'] == 'idle' for state in states()) == idle_count + 2,
         'both queued human prompts idle')
    assert len(requests) == provider_count + 2, 'queued human prompt duplicated or lost'
    assert all(alive(pid) for pid in children)
    assert len(states()[-1]['background']) == 2, states()[-1]
    print('PASS: two queued human prompts finish while both background commands run', flush=True)

    def compactions():
        return [u for u in updates if u.get('sessionUpdate') == 'compaction_update'
                and u.get('status') == 'completed']

    before = len(compactions())
    summary_requests = sum('Produce one self-contained context checkpoint' in
                           json.dumps(r['messages'][-1]) for r in requests)
    receipt = ask(40, '_it.straus.ego/compact',
                  {'v': 1, 'sessionId': sid, 'requestId': str(uuid.uuid4())})
    assert receipt['sessionId'] == sid, receipt
    wait(lambda: len(compactions()) == before + 1, 'manual compaction completed')
    assert sum('Produce one self-contained context checkpoint' in
               json.dumps(r['messages'][-1]) for r in requests) == summary_requests + 1
    assert all(alive(pid) for pid in children) and not lease_available(sid)
    print('PASS: manual compaction summarizes with the retained writer and keeps both commands', flush=True)

    idle_count = sum(state['state'] == 'idle' for state in states())
    usage_reports.append(120000)
    ask(41, 'session/prompt', {'sessionId': sid,
                             'prompt': [{'type': 'text', 'text': 'measure pressure'}]})
    wait(lambda: sum(state['state'] == 'idle' for state in states()) > idle_count,
         'measured pressure idle')
    assert usage_history[-1] == {'input_tokens': 120000, 'checkpoint': False}, usage_history[-1]
    before = len(compactions())
    idle_count = sum(state['state'] == 'idle' for state in states())
    ask(42, 'session/prompt', {'sessionId': sid,
                             'prompt': [{'type': 'text', 'text': 'after pressure'}]})
    wait(lambda: len(compactions()) > before and
         sum(state['state'] == 'idle' for state in states()) > idle_count,
         'automatic pressure compaction and continuation')
    assert all(alive(pid) for pid in children) and not lease_available(sid)
    assert len(states()[-1]['background']) == 2, states()[-1]
    print('PASS: measured 120000/128000 pressure automatically compacts and continues with both commands', flush=True)


    for index, file in enumerate(pids):
        idle_count = sum(s['state'] == 'idle' for s in states())
        count = len(requests)
        file.with_suffix('.release').touch()
        wait(lambda: len(requests) > count and
             sum(s['state'] == 'idle' for s in states()) > idle_count, 'completion continuation')
        wait(lambda: len(states()[-1]['background']) == 1 - index, 'background removed')
        exits = [u['exitStatus'] for u in updates if u.get('sessionUpdate') == 'terminal_update'
                 and 'exitStatus' in u]
        assert exits[-1] == {'exitCode': 7 + index}, exits
        assert len(requests) == count + 1, 'duplicate completion continuation'
        print(f'PASS: command {index} wakes once, real exit code {7 + index}, '
              f'{1-index} commands remain', flush=True)
        # The same manual command must work with exactly one retained process,
        # and after all processes have settled but the registration owns its writer.
        before = len(compactions())
        receipt = ask(50 + index, '_it.straus.ego/compact',
                      {'v': 1, 'sessionId': sid, 'requestId': str(uuid.uuid4())})
        assert receipt['sessionId'] == sid, receipt
        wait(lambda: len(compactions()) == before + 1, 'manual compaction after completion')
        assert len(states()[-1]['background']) == 1 - index, states()[-1]
        if index == 0:
            assert alive(int(pids[1].read_text()))
        assert not lease_available(sid)
        print(f'PASS: manual compaction with {1-index} retained commands, same writer held', flush=True)
    # Cancellation owns the current foreground call, not already detached work.
    commands.extend([('cancel-bg', True, 0), ('cancel-fg', False, 0)])
    count_idle = sum(s['state'] == 'idle' for s in states())
    ask(4, 'session/prompt', {'sessionId': sid, 'prompt': [{'type': 'text', 'text': 'cancel'}]})
    wait(lambda: (root / 'work/cancel-fg.pid').exists(), 'foreground running')
    bg = int((root / 'work/cancel-bg.pid').read_text())
    fg = int((root / 'work/cancel-fg.pid').read_text())
    children.update([bg, fg])
    send({'jsonrpc': '2.0', 'method': 'session/cancel', 'params': {'sessionId': sid}})
    wait(lambda: sum(s['state'] == 'idle' for s in states()) > count_idle, 'cancelled idle')
    wait(lambda: not group_alive(fg), 'foreground group reaped')
    assert alive(bg), 'turn cancellation killed previously detached work'
    assert len(states()[-1]['background']) == 1, states()[-1]
    print('PASS: turn cancel reaps foreground, retains session background', flush=True)
    send({'jsonrpc': '2.0', 'id': 43, 'method': 'session/resume', 'params':
          {'sessionId': sid, 'cwd': str(root / 'work'), 'mcpServers': [],
           'replayFrom': {'type': 'start'},
           '_meta': {'it.straus.ego/mcpRetry': 'not-a-boolean'}}})
    wait(lambda: 43 in answers, 'failed replaying resume before close')
    assert 'error' in answers[43] and 'mcpRetry' in json.dumps(answers[43]), answers[43]
    ask(5, 'session/close', {'sessionId': sid})
    wait(lambda: not group_alive(bg), 'close reaps background group')
    assert lease_available(sid), 'session close retained the writer lease'
    print('PASS: close after failed replaying resume reaps retained background and releases writer lease', flush=True)

    empty_sid = ask(60, 'session/new', {'cwd': str(root / 'work'), 'mcpServers': []})['sessionId']
    idle_count = sum(state['state'] == 'idle' for state in states())
    ask(61, 'session/prompt', {'sessionId': empty_sid,
                             'prompt': [{'type': 'text', 'text': 'one turn without commands'}]})
    wait(lambda: sum(state['state'] == 'idle' for state in states()) > idle_count,
         'empty registration first idle')
    assert not states()[-1]['background'] and not lease_available(empty_sid)
    before = len(compactions())
    receipt = ask(62, '_it.straus.ego/compact',
                  {'v': 1, 'sessionId': empty_sid, 'requestId': str(uuid.uuid4())})
    assert receipt['sessionId'] == empty_sid, receipt
    wait(lambda: len(compactions()) == before + 1, 'manual compaction after one empty turn')
    ask(63, 'session/close', {'sessionId': empty_sid})
    assert lease_available(empty_sid)
    print('PASS: manual compaction after one turn with no command, then close releases writer', flush=True)

    eof_sid = ask(6, 'session/new', {'cwd': str(root / 'work'), 'mcpServers': []})['sessionId']
    commands.append(('eof-bg', True, 0))
    count_idle = sum(s['state'] == 'idle' for s in states())
    ask(7, 'session/prompt', {'sessionId': eof_sid,
                            'prompt': [{'type': 'text', 'text': 'shutdown'}]})
    wait(lambda: sum(s['state'] == 'idle' for s in states()) > count_idle, 'EOF test idle')
    eof_bg = int((root / 'work/eof-bg.pid').read_text())
    children.add(eof_bg)
    assert alive(eof_bg)
    process.stdin.close()
    process.wait(timeout=10)
    reader_thread.join(timeout=10)
    wait(lambda: not group_alive(eof_bg), 'EOF reaps background group')
    assert lease_available(eof_sid), 'ego EOF shutdown retained the writer lease'
    print('PASS: ego EOF shutdown reaps retained background and releases writer lease', flush=True)

    # Same isolated durable home, a new process and a resumed registration.
    updates.clear()
    process = launch()
    reader_thread = threading.Thread(target=reader, daemon=True)
    reader_thread.start()
    ask(10, 'initialize', {'protocolVersion': 2, 'capabilities': {},
                          'info': {'name': 'background-probe', 'version': '1'}})
    ask(11, 'session/resume', {'sessionId': eof_sid, 'cwd': str(root / 'work'), 'mcpServers': []})
    count_idle = sum(s['state'] == 'idle' for s in states())
    ask(12, 'session/prompt', {'sessionId': eof_sid,
                             'prompt': [{'type': 'text', 'text': 'inspect resumed work'}]})
    wait(lambda: sum(s['state'] == 'idle' for s in states()) > count_idle, 'resumed prompt idle')
    assert all(not state['background'] for state in states()), states()
    assert not any(u.get('sessionUpdate') == 'terminal_update' for u in updates)
    print('PASS: restart/resume lists no vanished command and starts no replacement', flush=True)
    ask(13, 'session/close', {'sessionId': eof_sid})
    process.stdin.close()
    process.wait(timeout=10)
    (root / 'result.json').write_text(json.dumps({'result': 'PASS', 'criteria': [1, 2, 3, 4, 5, 6],
                                                 'provider_requests': len(requests)}, indent=2))

finally:
    if process.poll() is None:
        if not process.stdin.closed:
            process.stdin.close()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
    for file in (root / 'work').glob('*.pid'):
        children.add(int(file.read_text()))
    for pid in children:
        if group_alive(pid):
            os.killpg(pid, signal.SIGKILL)
    server.shutdown()

#!/usr/bin/env python3
"""Drive a native protocol turn through an isolated macOS daemon exec.

Usage: python3 tests/e2e/rollout_native_reasoning.py FAMILY BINARY EVIDENCE EXPECTED_SHA
FAMILY is anthropic or responses. The daemon can only connect to loopback.
"""
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from turn_activity_daemon import Connection, eventually

family, binary, evidence, sha = sys.argv[1:]
assert family in {'anthropic', 'responses'}, family
E = Path(evidence)
E.mkdir(mode=0o700)
ANTHROPIC = family == 'anthropic'
MODEL = 'claude-opus-4-6' if ANTHROPIC else 'gpt-6.1-sol'
PROBE = 'private-native-boundary-probe'
FINAL = 'private-native-finished'
SIG, CIPHER, REDACTED = 'fake-signed', 'fake-encrypted', 'fake-redacted'
CALL = 'call_native_boundary'
HELD, RELEASE = threading.Event(), threading.Event()
REQUESTS = []
REASONING = dict(type='reasoning', id='rs_boundary', status='completed', encrypted_content=CIPHER,
                 summary=[dict(type='summary_text', text='private-analysis')])

class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        body = json.dumps({'data': [dict(id=MODEL, object='model', type='model', display_name=MODEL)]}).encode()
        self.send_response(200)
        self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path.split('?')[0] != ('/v1/messages' if ANTHROPIC else '/v1/responses'):
            self.send_error(404)
            return
        request = json.loads(self.rfile.read(int(self.headers['content-length'])))
        REQUESTS.append(request)
        (E / 'wire.json').write_text(json.dumps(REQUESTS, indent=2))
        data = request['messages' if ANTHROPIC else 'input']
        first = PROBE in json.dumps(data) and 'native-tool-result' not in json.dumps(data)
        if first and HELD.is_set():
            self.send_error(409, 'original response must not be restarted')
            return
        self.send_response(200)
        self.send_header('content-type', 'text/event-stream')
        self.end_headers()

        def event(kind, **fields):
            self.wfile.write(f'event: {kind}\ndata: {json.dumps(dict(type=kind, **fields))}\n\n'.encode())
            self.wfile.flush()

        def start(index, **block):
            event('content_block_start', index=index, content_block=block)

        def delta(index, **chunk):
            event('content_block_delta', index=index, delta=chunk)

        def stop(index):
            event('content_block_stop', index=index)

        tool_args = dict(command=f"echo once >> {shlex.quote(str(self.server.ledger))}; echo native-tool-result", intent='Test one private tool execution')
        tool = dict(type='function_call', id='fc_boundary', call_id=CALL, name='bash', arguments=json.dumps(tool_args), status='completed')
        if ANTHROPIC:
            event('message_start', message=dict(id='msg_boundary', type='message', role='assistant', model=MODEL,
                                                content=[], usage=dict(input_tokens=40, output_tokens=1)))
        if first:
            if ANTHROPIC:
                start(0, type='thinking', thinking='')
                delta(0, type='thinking_delta', thinking='private-analysis')
            else:
                event('response.created', response=dict(id='resp_initial', model=MODEL))
                event('response.reasoning_summary_text.delta', delta='private-analysis')
            HELD.set()
            assert RELEASE.wait(25), 'provider gate never released'
            if ANTHROPIC:
                delta(0, type='signature_delta', signature=SIG)
                stop(0)
                start(1, type='redacted_thinking', data=REDACTED)
                stop(1)
                start(2, type='tool_use', id=CALL, name='bash', input={})
                delta(2, type='input_json_delta', partial_json=json.dumps(tool_args))
                stop(2)
            else:
                event('response.output_item.done', item=REASONING)
                event('response.output_item.done', item=tool)
        elif ANTHROPIC:
            start(0, type='text', text='')
            delta(0, type='text_delta', text=FINAL)
            stop(0)
        else:
            event('response.output_text.delta', delta=FINAL)
        if ANTHROPIC:
            event('message_delta', delta=dict(stop_reason='tool_use' if first else 'end_turn'), usage=dict(output_tokens=5))
            event('message_stop')
        else:
            event('response.completed', response=dict(id='resp_initial' if first else 'resp_finished', model=MODEL,
                  status='completed', output=[REASONING, tool] if first else [], usage=dict(input_tokens=40, output_tokens=5)))


def debug(root, command):
    conn = Connection(root / 'app-debug.sock')
    try:
        conn.send(dict(type='debug_command', id=3, command=command))
        event = conn.event(command, lambda event: event['type'] == 'debug_response', 3)
        assert event['ok'], event
        return json.loads(event['output'])
    finally:
        conn.close()


def run(root, server, daemon):
    trace = None
    conn = None
    try:
        eventually('private daemon', (root / 'app-debug.sock').exists, 12)
        server_id = debug(root, 'server:info')['id']
        conn = Connection(root / 'app.sock')
        conn.send(dict(id=1, type='subscribe', working_dir=str(root / 'work'), continue_on_disconnect=True))
        session = conn.event('session ID', lambda e: e.get('session_id') and e['type'] in ('history', 'session_id', 'session'))['session_id']
        conn.send(dict(id=2, type='message', content=PROBE))
        assert HELD.wait(10), 'native fixture was not reached'
        rid = debug(root, 'reload:verify-boundary')['request_id']
        trace = root / 'data/reload-traces' / (rid + '.jsonl')
        eventually('boundary drain', lambda: trace.exists() and 'boundary_drain_requested' in trace.read_text(), 10)
        assert debug(root, 'server:info')['id'] == server_id and not server.ledger.exists()
        RELEASE.set()

        def replacement():
            try:
                return debug(root, 'server:info')['id'] != server_id
            except OSError:
                return False

        eventually('new daemon identity', replacement, 12)
        saved = root / 'data/sessions' / f'{session}.json'
        journal = saved.with_suffix('.journal.jsonl')

        def contains_reply():
            for path in (saved, journal):
                try:
                    if FINAL in path.read_text():
                        return True
                except FileNotFoundError:
                    pass
            return False

        eventually('completed transcript', contains_reply, 12)
        assert server.ledger.read_text().splitlines() == ['once']
        assert len(REQUESTS) == 2, len(REQUESTS)
        replay = REQUESTS[1]['messages' if ANTHROPIC else 'input']
        initial = REQUESTS[0]['messages' if ANTHROPIC else 'input']
        assert json.dumps(replay).count(PROBE) == 1 and 'native-tool-result' in json.dumps(replay)
        assert replay[:len(initial)] == initial, 'provider request prefix changed'
        assert '[generation interrupted' not in json.dumps(replay)
        if ANTHROPIC:
            blocks = [block for msg in replay if msg.get('role') == 'assistant' for block in msg['content']]
            assert [block['type'] for block in blocks] == ['thinking', 'redacted_thinking', 'tool_use'], blocks
            assert blocks[0] == dict(type='thinking', thinking='private-analysis', signature=SIG), blocks
            assert blocks[1] == dict(type='redacted_thinking', data=REDACTED), blocks
            assert blocks[2]['id'] == CALL, blocks
        else:
            assert 'previous_response_id' not in REQUESTS[1]
            reason, = (item for item in replay if item.get('type') == 'reasoning')
            assert reason['encrypted_content'] == CIPHER and reason['summary'] == REASONING['summary'], reason
            assert any(item.get('type') == 'function_call_output' and item['call_id'] == CALL for item in replay)
        (E / 'result.json').write_text(json.dumps(dict(status='passed', family=family, session=session, reload_id=rid, sha=sha)))
        print(f'PASS: {family} reasoning replay and exactly one Bash execution after exec')
    finally:
        RELEASE.set()
        if conn:
            conn.close()
        if trace and trace.is_file():
            shutil.copyfile(trace, E / 'exec.jsonl')
        if daemon.poll() is None:
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
        for pattern in ('logs/*.log', 'sessions/session_*.json', 'sessions/session_*.journal.jsonl'):
            for path in (root / 'data').glob(pattern):
                shutil.copyfile(path, E / path.name)


with tempfile.TemporaryDirectory(prefix='jv-native-boundary-', dir='/tmp') as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
    root = Path(tmp).resolve()
    for name in ('home', 'data', 'work'):
        (root / name).mkdir()
    (root / 'owner').touch()
    server.ledger = root / 'ledger'
    exe = root / 'jcode'
    shutil.copyfile(binary, exe)
    exe.chmod(0o700)
    version = subprocess.check_output([exe, '--version'], text=True).strip()
    assert sha in version, version
    (E / 'binary.txt').write_text(version)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f'http://127.0.0.1:{server.server_port}/v1'
    env = dict(PATH=os.environ.get('PATH', os.defpath), HOME=str(root / 'home'), TMPDIR=str(root),
               JCODE_HOME=str(root / 'data'), JCODE_RUNTIME_DIR=str(root), JCODE_DEBUG_CONTROL='1', JCODE_TEST_SESSION='1',
               JCODE_VERIFY_EXEC_RELOAD='1', JCODE_NO_MENUBAR='1', JCODE_NO_TELEMETRY='1', JCODE_TELEMETRY='off',
               JCODE_NO_AUTO_UPDATE='1', JCODE_MAX_RETRIES='1', GIT_CONFIG_GLOBAL='/dev/null', GIT_CONFIG_NOSYSTEM='1',
               GIT_TERMINAL_PROMPT='0', OPENAI_API_KEY='sk-isolated-only', ANTHROPIC_API_KEY='sk-ant-isolated-only',
               JCODE_OPENAI_API_BASE=base, ANTHROPIC_BASE_URL=base, RUST_MIN_STACK='16777216',
               XDG_CONFIG_HOME=str(root / 'home/.config'), XDG_CACHE_HOME=str(root / 'home/.cache'))
    (root / 'data/config.toml').write_text('[provider]\nopenai_transport = "https"\npreserve_reasoning_context = true\nrequest_compression = "off"\n')
    sandbox = '(version 1)(allow default)(deny network-outbound)(allow network-outbound (remote unix-socket))(allow network-outbound (remote ip \"localhost:*\"))'
    with (E / 'stderr.log').open('w') as log:
        daemon = subprocess.Popen(['/usr/bin/sandbox-exec', '-p', sandbox, exe, '--no-update', '--no-selfdev', '--provider', 'claude-api' if ANTHROPIC else 'openai-api',
                                   '--model', MODEL, '--debug-socket', '--socket', root / 'app.sock', 'serve'],
                                  env=env, cwd=root / 'work', stdout=log, stderr=subprocess.STDOUT)
        try:
            run(root, server, daemon)
        finally:
            server.shutdown()

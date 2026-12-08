#!/usr/bin/env python3
"""Drive completed and stopped swarm workers through a private daemon and loopback provider."""

import argparse
from collections import Counter
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import threading
import time


ROOT = 'OUTCOME_COORDINATOR_PROBE'
COMPLETE = 'OUTCOME_COMPLETED_PROBE'
STOP = 'OUTCOME_STOPPED_PROBE'


def eventually(predicate, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := predicate():
            return result
        time.sleep(0.05)
    raise TimeoutError(f'condition not reached in {timeout}s: {predicate.__name__}')


def sse(kind, **fields):
    return 'data: ' + json.dumps({'type': kind, **fields}) + '\n\n'


def function_call(name, arguments, serial):
    item = {'type': 'function_call', 'id': f'item_{serial}', 'call_id': f'call_{serial}',
            'name': name, 'arguments': json.dumps(arguments)}
    return sse('response.output_item.added', output_index=0, item={**item, 'arguments': ''}) + sse(
        'response.output_item.done', output_index=0, item=item)


def answer(text):
    return sse('response.output_text.delta', delta=text)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    checkout = Path(__file__).resolve().parents[4]
    scratch = Path(tempfile.mkdtemp(prefix='ledger-', dir=binary.parent.parent))
    (scratch / 'home').mkdir(mode=0o700)
    (scratch / 'tmp').mkdir(mode=0o700)
    (scratch / 'work').mkdir(mode=0o700)
    socket = scratch / 'test.sock'
    db_path = scratch / 'home' / 'request-usage-v1.sqlite3'
    seen = Counter()
    mutex = threading.Lock()
    stopped_worker_dispatched = threading.Event()
    issue_stop = threading.Event()

    def select(query):
        if not db_path.exists():
            return []
        with closing(sqlite3.connect(db_path.as_uri() + '?mode=ro', uri=True)) as db:
            db.row_factory = sqlite3.Row
            try:
                return [dict(row) for row in db.execute(query)]
            except sqlite3.OperationalError as error:
                if 'no such table' in str(error):
                    return []
                raise

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            self.wfile.write(b'{"data":[]}')

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            messages = json.dumps(body.get('input', []))
            role = next((marker for marker in (ROOT, COMPLETE, STOP) if marker in messages), 'other')
            with mutex:
                seen[role] += 1
                step = seen[role]
                serial = sum(seen.values())
            if role == ROOT and step in (1, 2):
                marker = COMPLETE if step == 1 else STOP
                output = function_call('swarm', {'action': 'spawn', 'label': marker.lower(),
                                       'prompt': marker, 'isolation': 'read-only',
                                       'profile': 'task', 'spawn_mode': 'headless'}, serial)
            elif role == ROOT and step == 3:
                assert stopped_worker_dispatched.wait(20), 'worker never reached the loopback provider'
                completed = eventually(lambda: select("SELECT session_id FROM worker_outcomes WHERE terminal_state='completed'"))
                target = eventually(lambda: select('SELECT session_id FROM worker_runs WHERE ended_at IS NULL'))
                assert len(completed) == len(target) == 1
                output = function_call('swarm', {'action': 'stop', 'to_session': target[0]['session_id']}, serial)
                issue_stop.set()
            elif role == COMPLETE and step == 1:
                output = function_call('read', {'file_path': str(scratch / 'work' / 'missing.txt')}, serial)
            else:
                output = answer('PASS completed' if role == COMPLETE else 'OK')
            payload = (output + sse('response.completed', response={
                'id': f'resp_{serial}', 'status': 'completed', 'model': 'gpt-6.1-sol',
                'usage': {'input_tokens': 17, 'output_tokens': 5,
                          'input_tokens_details': {'cached_tokens': 7}},
            })).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            if role == STOP and step == 1:
                stopped_worker_dispatched.set()
                assert issue_stop.wait(20), 'coordinator never issued stop'
                time.sleep(1)
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                pass

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as endpoint:
        threading.Thread(target=endpoint.serve_forever, daemon=True).start()
        env = {'HOME': str(scratch), 'JCODE_HOME': str(scratch / 'home'), 'TMPDIR': str(scratch / 'tmp'),
               'JCODE_TEST_SESSION': '1', 'PATH': os.environ['PATH'], 'NO_PROXY': '*',
               'RUST_MIN_STACK': str(16 * 1024 * 1024),
               'OPENAI_API_KEY': 'sk-loopback', 'JCODE_OPENAI_MODEL': 'gpt-6.1-sol',
               'JCODE_OPENAI_API_BASE': f'http://127.0.0.1:{endpoint.server_port}/v1',
               'JCODE_OPENAI_TRANSPORT': 'https'}
        common = ['--no-update', '--socket', str(socket), '-p', 'openai-api']
        print(f'Isolated runtime files: {scratch}', flush=True)
        with (scratch / 'daemon.log').open('w') as log:
            daemon = subprocess.Popen([binary, 'serve', '--persistent-server', *common],
                                      cwd=scratch / 'work', env=env, stdout=log, stderr=log)
            try:
                eventually(socket.exists)
                client = subprocess.run([binary, 'run', '--no-serverless', '--json', *common, ROOT],
                                        cwd=scratch / 'work', env=env, capture_output=True,
                                        timeout=100, text=True)
                (scratch / 'client.json').write_text(client.stdout)
                (scratch / 'client.err').write_text(client.stderr)
                assert client.returncode == 0, client.stderr
                outcomes = eventually(lambda: rows if len(rows := select(
                    'SELECT * FROM worker_outcomes ORDER BY terminal_state')) == 2 else None)
                completed, stopped = outcomes
                assert completed['terminal_state'] == 'completed' and completed['verdict'] == 'PASS', completed
                assert completed['provider_requests'] == 2 and completed['requests_with_usage'] == 2, completed
                assert (completed['input_tokens'], completed['cached_input_tokens'], completed['output_tokens']) == (34, 14, 10), completed
                assert (completed['tool_calls'], completed['tool_errors']) == (1, 1), completed
                assert stopped['terminal_state'] == 'stopped' and stopped['provider_requests'] >= 1, stopped
                assert completed['coordinator_session_id'] == stopped['coordinator_session_id'], outcomes
                assert daemon.poll() is None and select('SELECT DISTINCT daemon_pid FROM worker_runs') == [
                    {'daemon_pid': daemon.pid}], 'worker rows came from a different daemon'
                prefixes = select('SELECT role,profile,system_bytes,tool_definition_bytes,eager_tool_count,deferred_tool_count '
                                  'FROM session_first_prefix JOIN request_context USING (request_id) ORDER BY role')
                assert [row['role'] for row in prefixes] == ['root', 'worker', 'worker'], prefixes
                assert all(row['system_bytes'] and row['tool_definition_bytes'] and row['eager_tool_count']
                           for row in prefixes), prefixes
                report = subprocess.check_output(['/usr/bin/env', 'python3',
                    checkout / 'docs/research/harness-efficiency/scripts/measure_sessions.py',
                    '--home', db_path.parent], text=True, env=env)
                efficiency, = json.loads(report)['worker_efficiency']
                assert efficiency['completion_rate'] == 0.5, efficiency
                assert efficiency['tokens_per_completed_worker'] == 44, efficiency
                assert efficiency['round_trips_per_completed_worker'] == 2, efficiency
                print(json.dumps({'worker_outcomes': outcomes, 'session_first_prefix': prefixes,
                                  'worker_efficiency': efficiency}, indent=2))
            finally:
                daemon.terminate()
                try:
                    daemon.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()
                endpoint.shutdown()


if __name__ == '__main__':
    main()

#!/usr/bin/env python3
"""Runtime reproducer: terminal -> swarm tool -> busy worker -> HTTP round boundaries."""
from contextlib import ExitStack
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import socket
import sqlite3
import sys
from types import SimpleNamespace

REPO = Path(__file__).resolve().parents[4]
OLD = 'claude-opus-5-5'
NEW = 'gpt-6.2-sol'
FINAL = 'provider boundary journey finished'
SUMMARY = 'worker context summarized at the request boundary'

def load(name, path):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def provider():
    fixture = load('fixture', REPO / 'scripts/fake_openai_server.py')

    class BoundaryProvider(fixture.H):
        def do_GET(self):
            models = {'data': [{'id': model, 'object': 'model'} for model in ['fake-model', OLD, NEW]]}
            self.reply(models)

        def reply(self, body, stream=False):
            if stream:
                body = ''.join(f'event: {kind}\ndata: {json.dumps(dict(event, type=kind))}\n\n'
                               for kind, event in body).encode()
            else:
                body = json.dumps(body).encode()
            self.send_response(200)
            self.send_header('content-type', 'text/event-stream' if stream else 'application/json')
            self.send_header('content-length', str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except BrokenPipeError:
                pass

        def do_POST(self):
            raw = self.rfile.read(int(self.headers.get('content-length', 0)))
            req = json.loads(raw)
            msgs = req.get('messages', req.get('input', []))
            if self.path.endswith('/messages'):
                return self.worker(req, msgs, True)
            if self.path.endswith('/responses'):
                return self.worker(req, msgs, False)
            prompt = next((fixture.text_of(m) for m in reversed(msgs) if m.get('role') == 'user'), '')
            marker = next((key for key in ('start', 'switch', 'switch-back', 'compact', 'no-op', 'list-before', 'list-after')
                           if f'[boundary:{key}]' in prompt), None)
            if not marker or not req.get('tools') or any(m.get('tool_call_id') == 'call_control_' + marker for m in msgs):
                self.rfile = io.BytesIO(raw)
                return super().do_POST()
            if marker == 'start':
                brief = '[boundary:worker]'
                if (fixture.CONTROL / 'compact').exists():
                    brief += '\n' + 'Earlier project evidence to summarize, without repeating it. ' * 1600
                args = dict(action='spawn', isolation='shared', label='boundary-probe', prompt=brief, spawn_mode='headless',
                            model='anthropic-api:' + OLD)
            elif marker.startswith('switch') or marker == 'no-op':
                target = re.search(rf'\[boundary:{marker}\] (session_[\w-]+)', prompt).group(1)
                route = 'anthropic-api:' + OLD if marker == 'switch-back' else 'openai-api:' + NEW
                if marker == 'switch' and (fixture.CONTROL / 'reject-switch').exists():
                    route = 'openai-api:fixture-missing-model'
                args = dict(action='set_model', to_session=target, model=route)
            elif marker == 'compact':
                target = re.search(r'\[boundary:compact\] (session_[\w-]+)', prompt).group(1)
                args = dict(action='compact', to_session=target)
            else:
                args = dict(action='list')
            tool = dict(id='call_control_' + marker, type='function', function=dict(
                name='swarm', arguments=json.dumps(dict(args, intent='Exercise model selection at a tool boundary'))))
            message = dict(role='assistant', content=None, tool_calls=[tool])
            if not req.get('stream'):
                return self.reply(dict(id='coord', choices=[dict(index=0, message=message, finish_reason='tool_calls')]))
            return self.reply([('chunk', dict(id='coord', choices=[dict(index=0, delta=dict(
                tool_calls=[dict(tool, index=0)]), finish_reason='tool_calls')]))], True)

        def worker(self, req, msgs, claude):
            summary = claude and 'assistant that summarizes conversations' in json.dumps(req.get('system', []))
            if summary:
                with fixture.LOCK, open(Path(fixture.LOG).with_name('rounds.jsonl'), 'a') as out:
                    out.write(json.dumps({'route': self.path, 'round': 'summary', 'body': req}) + '\n')
            if not req.get('tools') or '[boundary:worker]' not in json.dumps(msgs):
                round_id = 0
            else:
                blocks = [item for msg in msgs for item in (msg.get('content') or []) if isinstance(item, dict)] if claude else msgs
                results = [item.get('tool_use_id', item.get('call_id', '')) for item in blocks
                           if item.get('type') in ('tool_result', 'function_call_output')]
                round_id = 1 + max((int(x.rsplit('_', 1)[-1]) for x in results if x.startswith(('toolu_boundary_', 'call_boundary_'))), default=0)
                with fixture.LOCK, open(Path(fixture.LOG).with_name('rounds.jsonl'), 'a') as out:
                    out.write(json.dumps({'route': self.path, 'round': round_id, 'body': req}) + '\n')
            call = 1 <= round_id <= 5 and 'Finish the current turn now' not in json.dumps(msgs)
            shell = f"echo 'round-{round_id} [boundary:worker]'"
            if round_id == 3 or (round_id == 4 and (fixture.CONTROL / 'reverse').exists()):
                held, release = [shlex.quote(str(fixture.CONTROL / f'round{round_id}.{suffix}'))
                                 for suffix in ('held', 'release')]
                shell = f'touch {held}; while [ ! -f {release} ]; do sleep 0.05; done; {shell}'
            args = dict(command=shell, intent=f'Complete round {round_id} of the isolated fixture')
            model = req['model']
            if claude:
                input_tokens = 24000 if (fixture.CONTROL / 'compact').exists() else 29
                msg = dict(id=f'msg_{round_id}', type='message', role='assistant', model=model, content=[],
                           stop_reason=None, stop_sequence=None, usage=dict(input_tokens=input_tokens, output_tokens=0))
                if call:
                    block = dict(type='tool_use', id=f'toolu_boundary_{round_id}', name='bash', input={})
                    delta = dict(type='input_json_delta', partial_json=json.dumps(args))
                else:
                    block = dict(type='text', text='')
                    delta = dict(type='text_delta', text=SUMMARY if summary else FINAL)
                events = [('message_start', dict(message=msg)),
                          ('content_block_start', dict(index=0, content_block=block)),
                          ('content_block_delta', dict(index=0, delta=delta)),
                          ('content_block_stop', dict(index=0)),
                          ('message_delta', dict(delta=dict(stop_reason='tool_use' if call else 'end_turn', stop_sequence=None),
                                                 usage=dict(output_tokens=11))), ('message_stop', {})]
                if call:
                    events[1:1] = [('content_block_start', dict(index=0, content_block=dict(type='thinking', thinking='', signature=''))),
                                   ('content_block_delta', dict(index=0, delta=dict(type='thinking_delta', thinking='local Claude reasoning'))),
                                   ('content_block_delta', dict(index=0, delta=dict(type='signature_delta', signature='fixture-not-an-openai-signature'))),
                                   ('content_block_stop', dict(index=0))]
                    for _, ev in events[5:8]:
                        ev['index'] = 1
                return self.reply(events, True)
            response = dict(id=f'resp_{round_id}', model=model, status='completed',
                            usage=dict(input_tokens=43, output_tokens=13, total_tokens=56))
            if call:
                item = dict(type='function_call', id=f'fc_{round_id}', call_id=f'call_boundary_{round_id}',
                            name='bash', arguments=json.dumps(args))
                reasoning = dict(type='reasoning', id=f'rs_{round_id}', status='completed',
                                 summary=[], encrypted_content='fixture-openai-opaque-reasoning')
                events = [('response.output_item.done', dict(item=reasoning)),
                          ('response.output_item.added', dict(item=dict(item, arguments=''))),
                          ('response.function_call_arguments.done', dict(item_id=item['id'], arguments=item['arguments'])),
                          ('response.output_item.done', dict(item=item))]
            else:
                events = [('response.output_text.delta', dict(delta=FINAL))]
            return self.reply(events + [('response.completed', dict(response=response))], True)

    server = fixture.ThreadingHTTPServer(('127.0.0.1', 0), BoundaryProvider)
    Path(os.environ['FAKE_PORT_FILE']).write_text(str(server.server_port))
    server.serve_forever()


def journey(binary, evidence, *flags):
    verify = load('verify', REPO / '.jcode/skills/verify-jcode/scripts/verify-jcode')
    spawn = verify.Harness.spawn
    compact = '--compact' in flags
    rejected = '--reject-switch' in flags

    def spawn_with_routes(harness, name, argv, env=None):
        if name == 'provider':
            argv = [sys.executable, Path(__file__).resolve(), 'provider']
        if name == 'server':
            base = harness.env['JCODE_OPENAI_COMPAT_API_BASE']
            harness.env.update(ANTHROPIC_BASE_URL=base, JCODE_OPENAI_API_BASE=base,
                               ANTHROPIC_API_KEY='sk-ant-isolated', OPENAI_API_KEY='sk-isolated-responses',
                               HTTPS_PROXY='http://127.0.0.1:1', HTTP_PROXY='http://127.0.0.1:1',
                               ALL_PROXY='http://127.0.0.1:1', NO_PROXY='127.0.0.1,localhost')
            if 'serve' in argv:
                argv = list(argv)
                argv[argv.index('--provider') + 1] = 'anthropic-api'
                argv[argv.index('--model') + 1] = OLD
        return spawn(harness, name, argv, env)

    def prepare(root):
        (root / 'data/config.toml').write_text(f'''[provider]
openai_transport = 'https'
[agents]
swarm_model_selection = true
swarm_model = "anthropic-api:{OLD}"
swarm_model_allowlist = ["anthropic-api:{OLD}", "openai-api:{NEW}", "openai-api:fixture-missing-model"]
spawn_allowed_models = []
''')
        if compact:
            with (root / 'data/config.toml').open('a') as config:
                config.write('\n[compaction]\nmax_context_tokens = 120000\nsnapcompact = false\n')

    verify.Harness.spawn = spawn_with_routes
    observers = ExitStack()
    try:
        print(verify.launch(SimpleNamespace(binary=binary, evidence=evidence, rows=48, cols=160,
                                            loopback_exec_worker=False), prepare_workspace=prepare))
        harness = verify.Harness(Path(evidence))
        control = harness.root / 'control'
        reverse = '--switch-back' in flags
        interrupt = '--interrupt' in flags
        assert sum(('--reload' in flags, reverse, interrupt, compact, rejected)) <= 1, flags
        if reverse:
            (control / 'reverse').touch()
        if compact:
            (control / 'compact').touch()
        if rejected:
            (control / 'reject-switch').touch()
        harness.send('[boundary:start]')
        held = control / 'round3.held'
        verify.wait_for(held.exists, 'worker reached held tool in round 3', timeout=40)
        worker = next(m['session_id'] for m in harness.debug('swarm:members') if m['is_headless'])
        observe_wire = not flags or rejected
        if observe_wire:
            coordinator = harness.observe('state')['remote_session_id']
            peer = observers.enter_context(socket.socket(socket.AF_UNIX))
            peer.settimeout(10)
            peer.connect(str(harness.root / 'app.sock'))
            peer.sendall((json.dumps(dict(type='subscribe', id=1, target_session_id=coordinator,
                                          working_dir=str(harness.root / 'workspace'),
                                          client_instance_id='boundary-observer')) + '\n').encode())
            events = observers.enter_context(peer.makefile('rb'))

            def wire_state(model, pending):
                for line in events:
                    event = json.loads(line)
                    assert event['type'] != 'error', event
                    if event['type'] != 'swarm_status':
                        continue
                    for member in event['members']:
                        runtime = member.get('runtime', {})
                        if (member['session_id'] == worker and runtime.get('model') == model
                                and runtime.get('pending_model') == pending):
                            return member
                raise AssertionError(f'No swarm_status for {model} pending {pending}')

        def call(marker, target=''):
            if not observe_wire:
                harness.idle()
            harness.send(f'[boundary:{marker}] {target}'.strip())
            return verify.wait_for(lambda: next((msg['content'] for row in harness.records()
                                  for msg in row['messages'] if msg.get('tool_call_id') == 'call_control_' + marker), None),
                                  f'coordinator {marker} tool result', timeout=25)

        reply = call('compact' if compact else 'switch', worker)
        print('Tool reply:', reply, flush=True)
        assert 'scheduled' in reply and '[Error]' not in reply, reply
        verify.dump(harness.evidence / 'scheduled.json', harness.debug('swarm:members'))
        roster = call('list-before')
        verify.dump(harness.evidence / 'roster-before.json', roster)
        if observe_wire and 'at the next provider request' in reply:
            pending = 'openai-api:fixture-missing-model' if rejected else 'openai-api:' + NEW
            verify.dump(harness.evidence / 'wire-pending.json', wire_state(OLD, pending))
        if interrupt:
            with socket.socket(socket.AF_UNIX) as peer:
                peer.settimeout(10)
                peer.connect(str(harness.root / 'app.sock'))
                with peer.makefile('rb') as events:
                    def send(kind, id, **fields):
                        request = dict(type=kind, id=id, **fields)
                        harness.event(action='daemon-request', request=request)
                        peer.sendall((json.dumps(request) + '\n').encode())

                    send('subscribe', 1, working_dir=str(harness.root / 'workspace'),
                         target_session_id=worker, client_has_local_history=True)
                    send('finish_now', 2)
                    send('soft_interrupt', 3, content='BOUNDARY_STEER', client_id='boundary-steer')
                    for line in events:
                        event = json.loads(line)
                        assert event['type'] != 'error', event
                        if event.get('id') == 3 and event['type'] == 'ack':
                            break
                    else:
                        raise AssertionError('FinishNow/steer were not accepted')
        reload_id = None
        if '--reload' in flags:
            previous = harness.debug('server:info')['id']
            reload_id = harness.debug('reload:verify-boundary', private_exec=True)['request_id']
            trace = harness.root / 'data/reload-traces' / (reload_id + '.jsonl')
            verify.wait_for(lambda: trace.exists() and '"boundary_drain_requested"' in trace.read_text(),
                            'daemon paused before next provider request')
        (control / 'round3.release').touch()
        if reload_id:
            def successor():
                try:
                    current = harness.debug('server:info')['id']
                    return current if current != previous else None
                except (OSError, ValueError):
                    return None
            resumed = verify.wait_for(successor, 'daemon exec', timeout=40)
            verify.dump(harness.evidence / 'exec-identity.json', {'before': previous, 'after': resumed})
            shutil.copy2(trace, harness.evidence / 'exec-trace.jsonl')
        if reverse:
            verify.wait_for((control / 'round4.held').exists, 'OpenAI worker held in round 4')
            reply_back = call('switch-back', worker)
            assert 'scheduled at the next provider request' in reply_back, reply_back
            (control / 'round4.release').touch()
        saved = harness.persisted(worker, '[boundary:worker]', FINAL)
        rounds = [json.loads(line) for line in (harness.evidence / 'rounds.jsonl').read_text().splitlines()]
        summary = [(r['round'], r['route'], r['body']['model']) for r in rounds]
        print('HTTP rounds:', summary, flush=True)
        verify.dump(harness.evidence / 'round-summary.json', summary)
        verify.dump(harness.evidence / 'after.json', harness.debug('swarm:members'))
        after = next(r for r in rounds if r['round'] == 4)
        if rejected:
            assert after['route'] == '/v1/messages' and after['body']['model'] == OLD, summary
            try:
                for line in events:
                    event = json.loads(line)
                    if event['type'] == 'notification' and 'worker control failed:' in event['message']:
                        assert 'boundary-probe' in event['message'], event
                        assert 'fixture-missing-model' in event['message'], event
                        verify.dump(harness.evidence / 'coordinator-control-failure.json', event)
                        return
            except TimeoutError as error:
                raise AssertionError('Coordinator did not receive the rejected worker control') from error
            raise AssertionError('Coordinator did not receive the rejected worker control')
        if compact:
            assert 'compaction scheduled at the next provider request' in reply, reply
            assert [r['round'] for r in rounds[:5]] == [1, 2, 3, 'summary', 4], summary
            assert SUMMARY in json.dumps(after['body']), 'Foreground request did not reuse the summary'
            checkpoint = saved.get('compaction')
            journal = harness.root / 'data/sessions' / f'{worker}.journal.jsonl'
            if journal.exists():
                for line in journal.read_bytes().splitlines(keepends=True):
                    if line.endswith(b'\n'):
                        meta = json.loads(line).get('meta', {})
                        if not meta.get('compaction_unchanged'):
                            checkpoint = meta.get('compaction', checkpoint)
            assert checkpoint and SUMMARY in checkpoint['summary_text'], 'Missing persisted compaction checkpoint'
            verify.dump(harness.evidence / 'worker-compaction.json', checkpoint)
            return
        assert after['route'] == '/v1/responses' and after['body']['model'] == NEW, summary
        assert OLD in roster and '→ openai-api:' + NEW + ' pending' in roster, roster
        assert not after['body'].get('previous_response_id'), after
        items = after['body']['input']
        calls = {item['call_id'] for item in items if item.get('type') == 'function_call'}
        results = {item['call_id'] for item in items if item.get('type') == 'function_call_output'}
        assert calls == results and len(results) == 3, (calls, results)
        assert 'fixture-not-an-openai-signature' not in json.dumps(after), after
        if interrupt:
            body = json.dumps(items)
            assert body.index('round-3') < body.index('BOUNDARY_STEER') < body.index('Finish the current turn now'), body
        if reverse:
            returned = next(row for row in rounds if row['round'] == 5)
            assert returned['route'] == '/v1/messages' and returned['body']['model'] == OLD, summary
            blocks = [item for message in returned['body']['messages'] for item in message['content']]
            calls = {item['id'] for item in blocks if item.get('type') == 'tool_use'}
            results = {item['tool_use_id'] for item in blocks if item.get('type') == 'tool_result'}
            assert calls == results and len(results) == 4, (calls, results)
            assert 'fixture-openai-opaque-reasoning' not in json.dumps(returned), returned
        def request_usage():
            with sqlite3.connect(harness.root / 'data/request-usage-v1.sqlite3') as db:
                rows = db.execute('select provider, model, api_method, uncached_input, output from requests '
                                  'where session_id = ? order by at', (worker,)).fetchall()
            return rows if len(rows) >= (4 if interrupt else 6) else None
        usage = verify.wait_for(request_usage, 'per-request ledger for worker', timeout=20)
        verify.dump(harness.evidence / 'worker-request-usage.json', usage)
        models = [OLD] * 3 + ([NEW, OLD, OLD] if reverse else [NEW] * (1 if interrupt else 3))
        assert [row[1] for row in usage[:len(models)]] == models, usage
        if observe_wire:
            verify.dump(harness.evidence / 'wire-applied.json', wire_state(NEW, None))
            observers.close()
            observe_wire = False
        if not reload_id:
            after_roster = call('list-after')
            verify.dump(harness.evidence / 'roster-after.json', after_roster)
            assert (OLD if reverse else NEW) in after_roster and ' pending' not in after_roster, after_roster
        if not (reload_id or reverse or interrupt):
            unchanged = call('no-op', worker)
            assert f'already using openai-api:{NEW}; no model change' in unchanged, unchanged
    finally:
        observers.close()
        run = Path(evidence) / 'run.json'
        if run.exists():
            verify.Harness(Path(evidence)).cleanup()

if __name__ == '__main__':
    if sys.argv[1] == 'provider':
        provider()
    else:
        journey(*sys.argv[1:])

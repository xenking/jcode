#!/usr/bin/env python3
"""Exercise semantic context search against a synthetic, isolated CLI session."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
import subprocess

import stage_fixture
import trials
from runner import require, settings

SOURCES = [
    'A fencing token prevents duplicate ownership after lease expiration.',
    'A blue bicycle has a punctured tire beside the station.',
    'The old route src/old.rs was renamed to src/new.rs. The earlier retain decision was reversed; defer is current.',
    'The orchard produces pears and plums during autumn.',
]
QUESTION = (
    '\u041a\u0430\u043a\u043e\u0439 '
    '\u043c\u0435\u0445\u0430\u043d\u0438\u0437\u043c '
    '\u043f\u0440\u0435\u0434\u043e\u0442\u0432\u0440\u0430\u0449\u0430\u0435\u0442 '
    '\u0434\u0432\u043e\u0439\u043d\u043e\u0435 '
    '\u043d\u0430\u0437\u043d\u0430\u0447\u0435\u043d\u0438\u0435 '
    '\u043f\u043e\u0441\u043b\u0435 '
    '\u043f\u043e\u0442\u0435\u0440\u0438 '
    '\u0430\u0440\u0435\u043d\u0434\u044b?'
)


def call(binary, root, env, sid, prompt, callback, tools):
    with stage_fixture.provider(env, callback) as (local, requests):
        proc = subprocess.run(trials.argv(binary, local, tools, sid), input=prompt, cwd=root / 'work',
                              env=local, timeout=90, capture_output=True, text=True)
        events = [json.loads(line) for line in proc.stdout.splitlines() if line.startswith('{')]
        require(proc.returncode == 0 and events and events[-1]['type'] == 'done', 'CLI failed')
    return events[-1]['session_id'], requests


def tool_output(request, call_id):
    values = [m['content'] for m in request['messages'] if m.get('tool_call_id') == call_id]
    require(len(values) == 1, 'missing tool response: ' + call_id)
    return values[0]


def run(binary, output, scorer):
    with tempfile.TemporaryDirectory(prefix='semantic-', dir=output) as directory:
        root = Path(directory)
        work, env = trials.isolation(root, 'C')
        env.update(JCODE_CONTEXT_SELECTION_TRACE='1', JCODE_CONTEXT_SCORER_DIR=str(scorer),
                   JCODE_CONTEXT_SCORER_DEVICE='metal', JCODE_CONTEXT_SCORER_TIMEOUT_MS='60000')
        (root / 'data/config.toml').write_text(settings({'native_ranking':'off', 'native_semantic_search':True}, 'digest')
                                               + trials.SETTINGS + trials.SCORER_FOREGROUND)
        for i, text in enumerate(SOURCES):
            (work / f'fact{i}.txt').write_text(text)
        tools = ['bash', 'read_result', 'conversation_search', 'context']
        def seed(_, n):
            if n < len(SOURCES):
                return f'seed_{n}', 'bash', {'command':f'cat fact{n}.txt', 'description':'Read fixture', 'intent':'Inspect fixture'}
            return 'READY'
        sid, requests = call(binary, root, env, None, 'Read the four fixture files in order.', seed, tools)
        require(len(requests) == len(SOURCES) + 1, 'seed incomplete')
        for i, source in enumerate(SOURCES):
            require(source in tool_output(requests[-1], f'seed_{i}'), 'seed source missing')
            (work / f'fact{i}.txt').unlink()
        results = {}
        def search(name, query, mode, limit=5, cursor=None):
            arguments = {'action':'search', 'query':query, 'limit':limit}
            if mode is not None:
                arguments['mode'] = mode
            if cursor:
                arguments['cursor'] = cursor
            def answer(_, n):
                return (name, 'context', arguments) if n == 0 else 'DONE'
            _, seen = call(binary, root, env, sid, 'Search the earlier synthetic history.', answer, tools)
            raw = tool_output(seen[-1], name)
            parsed = stage_fixture.as_object(raw)
            results[name] = {'arguments':arguments, 'response':parsed or raw}
            return parsed
        semantic = search('semantic', QUESTION, 'semantic', 1)
        (output / 'semantic-preflight.json').write_text(json.dumps(results, ensure_ascii=False, indent=2))
        require(semantic.get('mode') == 'semantic', 'semantic scorer did not run')
        require(semantic.get('matches'), 'semantic search returned no candidates')
        cursor = semantic.get('next')
        require(cursor, 'semantic search did not provide cursor')
        second = search('cursor', QUESTION, 'semantic', 1, cursor)
        require(second.get('matches') and second['matches'][0]['source'] != semantic['matches'][0]['source'], 'cursor did not advance')
        exact_ru = search('exact_ru', QUESTION, None)
        exact_en = search('exact_en', SOURCES[0], None)
        absent = search('absent', 'quartz_unauthorized_9876', None)
        rename = search('rename', 'src/new.rs', None)
        require(not exact_ru.get('matches') and not absent.get('matches'), 'unexpected exact match')
        require(exact_en.get('matches') and rename.get('matches'), 'exact search lost synthetic facts')
        target = next((hit for hit in semantic['matches'] + second['matches']
                       if SOURCES[0] in hit['excerpt']), None)
        require(target, 'translated target absent from first two semantic results')
        source = target['source']
        def restore(_, n):
            return ('restore', 'context', {'action':'restore', 'source':source, 'offset':0, 'limit':4096}) if n == 0 else 'DONE'
        _, restored = call(binary, root, env, sid, 'Restore the historical source.', restore, tools)
        restored_page = stage_fixture.as_object(tool_output(restored[-1], 'restore'))
        require(restored_page.get('text') == SOURCES[0], 'restore differs from original')
        def foreign(_, n):
            return ('foreign', 'context', {'action':'restore', 'source':source, 'offset':0, 'limit':4096}) if n == 0 else 'DONE'
        _, denied = call(binary, root, env, None, 'Try to restore this historical source.', foreign, tools)
        denial = tool_output(denied[-1], 'foreign')
        require(SOURCES[0] not in denial and ('inaccessible' in denial or 'stale' in denial), 'cross-session restore allowed')
        results.update(restore=restored_page, foreign=denial,
                       trace=stage_fixture.read_json_lines(root / 'data/context_selection_v1.jsonl'),
                       binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
        require(any(x.get('requested') == 'semantic' and x.get('effective') == 'semantic' for x in results['trace']),
                'semantic trace missing')
        (output / 'semantic.json').write_text(json.dumps(results, ensure_ascii=False, indent=2))
        return {'semantic_mode':semantic['mode'], 'target_in_first_two':True, 'cursor':True, 'restored':True, 'foreign_denied':True}


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--scorer', type=Path, required=True)
    args = p.parse_args()
    args.out.mkdir(mode=0o700, parents=True, exist_ok=True)
    require(args.out.stat().st_mode & 0o077 == 0, 'output must be private')
    print(json.dumps(run(args.binary.resolve(), args.out.resolve(), args.scorer.resolve())))


if __name__ == '__main__':
    main()

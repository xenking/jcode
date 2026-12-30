#!/usr/bin/env python3
"""Exercise real agentgrep through the CLI and record its provider-visible result."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile

import stage_fixture
import trials
from runner import require, settings


def fixture_lines():
    return [f'lease event {i:03d} ' + ('lost ownership for shard' if i == 97 else 'renewal completed normally for shard') +
            f' marker_{i:03d} ' + ('paddingword ' * 2) for i in range(1, 101)]


def target_for(goal):
    return ('Find the lease event where ownership was lost, marker_097' if goal == 97
            else f'Find lease event marker_{goal:03d}')


def run(binary, ranking, goal, output, scorer=None, misleading_intent=False, require_trace=False):
    with tempfile.TemporaryDirectory(prefix='grep-', dir=output) as directory:
        root = Path(directory)
        work, env = trials.isolation(root, 'C')
        env['JCODE_CONTEXT_SELECTION_TRACE'] = '1'
        if scorer:
            env.update(JCODE_CONTEXT_SCORER_DIR=str(scorer), JCODE_CONTEXT_SCORER_DEVICE='metal',
                       JCODE_CONTEXT_SCORER_TIMEOUT_MS='60000')
        (root / 'data/config.toml').write_text(settings({'native_ranking': ranking}, 'digest')
                                               + trials.SETTINGS + trials.SCORER_FOREGROUND)
        lines = fixture_lines()
        original = '\n'.join(lines) + '\n'
        (work / 'lease.rs').write_text(original)
        target = target_for(goal)
        intent = target_for(1) if misleading_intent else target
        def answer(_, n):
            if n == 0:
                return ('witness_grep', 'agentgrep', {'mode':'grep', 'query':'lease', 'path':'.', 'max_regions':100,
                                                       'intent':intent})
            return 'DONE'
        with stage_fixture.provider(env, answer) as (local, seen):
            rows = trials.fake(binary, root, local, target + ' in lease.rs.', None,
                               ['agentgrep', 'read_result', 'conversation_search', 'context'])
            require(len(seen) == 2, 'expected search and response')
            result, = [m['content'] for m in seen[1]['messages'] if m.get('tool_call_id') == 'witness_grep']
            sid = rows[-1]['session_id']
            match = re.search(r'result:([a-f0-9]{64})', result)
            stored = (root / 'data/session-tool-results' / sid / match[1]).read_text() if match else None
            trace = stage_fixture.read_json_lines(root / 'data/context_selection_v1.jsonl')
            require(stored is not None and all(line in stored for line in lines), 'stored original incomplete')
            require(hashlib.sha256(stored.encode()).hexdigest() == match[1], 'stored digest mismatch')
            restorations = []
            for restart in range(2):
                assembled = bytearray()
                def read_page(request, n):
                    if n:
                        content, = [m['content'] for m in request['messages']
                                    if m.get('tool_call_id') == f'witness_read_{restart}_{n-1}']
                        page = stage_fixture.as_object(content)
                        require('data' in page, 'read_result page missing: ' + content[:300])
                        assembled.extend(base64.b64decode(page['data'], validate=True))
                        if page['next_offset'] is None:
                            return 'RESTORED'
                    return (f'witness_read_{restart}_{n}', 'read_result',
                            {'handle': 'result:' + match[1],
                             'select': {'kind': 'bytes', 'offset': len(assembled), 'limit': 4001}})
                with stage_fixture.provider(env, read_page) as (resumed, requests):
                    returned = trials.fake(binary, root, resumed, 'Recover the saved search result.', sid,
                                           ['read_result', 'conversation_search', 'context'])
                    require(returned[-1]['session_id'] == sid and bytes(assembled) == stored.encode(),
                            'restart read_result mismatch')
                    restorations.append(len(assembled))
            if require_trace:
                require(any(t.get('schema') == 'context_selection_v1' and t.get('requested') == ranking
                            for t in trace), 'missing selection trace for requested ranking')
            record = dict(ranking=ranking, goal=goal, misleading_intent=misleading_intent, visible_goal=f'marker_{goal:03d}' in result,
                          visible_path='lease.rs' in result, visible_count='100' in result,
                          result=result, stored=stored, trace=trace, session=sid, restart_restored_bytes=restorations,
                          binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
            (output / f'{ranking}-{goal}{"-misleading" if misleading_intent else ""}.json').write_text(json.dumps(record, ensure_ascii=False, indent=2))
            return {k:v for k,v in record.items() if k not in ('result','stored','trace','session')}


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--ranking', choices=['off','lexical','neural','hybrid'], default='off')
    p.add_argument('--goal', type=int, default=97)
    p.add_argument('--scorer', type=Path)
    p.add_argument('--misleading-intent', action='store_true')
    p.add_argument('--require-trace', action='store_true')
    args = p.parse_args()
    args.out.mkdir(mode=0o700, parents=True, exist_ok=True)
    require(args.out.stat().st_mode & 0o077 == 0, 'output must be private')
    print(json.dumps(run(args.binary.resolve(), args.ranking, args.goal, args.out.resolve(), args.scorer, args.misleading_intent, args.require_trace)))


if __name__ == '__main__':
    main()

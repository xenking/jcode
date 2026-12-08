#!/usr/bin/env python3
"""Emit aggregate-only Jcode usage JSON; no transcript data in the output."""

import argparse
from array import array
from bisect import bisect_left, bisect_right
from collections import Counter, defaultdict, deque
from datetime import datetime, timedelta, timezone
import hashlib
from itertools import chain
import json
from math import ceil
import os
from pathlib import Path
import re
import sqlite3


# Public names only. Unknown, SDK and project MCP tools may contain private names.
BUILTINS = frozenset('''read write agentgrep side_panel panel applet user_response edit
apply_patch bash browser load_tools macos_computer_use webfetch websearch
maintainer_feedback jcode_docs todo ask bg rollout_wait session_search memory gmail
calendar schedule desktop selfdev desktop_selfdev skill_manage swarm read_result batch
conversation_search mcp mcp_search mcp_call exec codemode advisor apply_hint
'''.split())
ALIASES = {'multiedit': 'edit', 'patch': 'apply_patch', 'codemode': 'exec'}
DEFERRED = frozenset('''browser calendar conversation_search gmail jcode_docs
maintainer_feedback memory panel schedule session_search webfetch'''.split())
CORE = BUILTINS - {'desktop_selfdev', 'exec', 'codemode', 'advisor', 'apply_hint', 'load_tools'}
EDIT_MISS = re.compile(r'old_string (?:not found|does not exist)', re.I)
EDIT_AMBIGUOUS = re.compile(r'old_string found [0-9]+ times|ambiguous match|multiple matches', re.I)
PATCH_REJECT = re.compile(r'failed to find (?:context|expected lines)|context mismatch at old line|'
                          r'hunk at old line .{1,20} is out of bounds or overlaps|'
                          r'patch does not apply|patch failed:|old EOF (?:marker|newline) does not match', re.I)
INVALID = re.compile(r'invalid arguments:|invalid tool call(?: for [^:]+)?:|invalid json (?:in )?(?:tool )?arguments|missing field [\'`"]|invalid type: .{1,100}, expected ', re.I)
MODEL_NAME = re.compile(r'(?:claude|gpt|deepseek|o[1-9]|gemini|glm|qwen|kimi|minimax|mistral|grok|llama)[a-z0-9._-]*$', re.I)
TERMINAL = {'completed', 'failed', 'stopped'}
SNAPSHOT_META = {'id', 'model', 'is_swarm_worker', 'is_debug', 'status', 'created_at', 'system_prompt'}
JSON_STRUCTURE = re.compile(r'["{}\[\]]')
JSON_STRING = re.compile(r'["\\]')
HEREDOC = re.compile(r'''<<(-?)[ \t]*(?:'([^'\n]+)'|"([^"\n]+)"|\\?([A-Za-z0-9_.-]+))''')
BASH_EXIT = re.compile(r'\n\nExit code: (-?[0-9]+)\s*$')


def timestamp(value):
    if isinstance(value, str):
        try:
            dt = datetime.fromisoformat(value.replace('Z', '+00:00'))
            return dt.timestamp() if dt.tzinfo else None
        except ValueError:
            pass
    return None


def iso(t):
    return datetime.fromtimestamp(t, timezone.utc).isoformat() if t is not None else None


def model_name(value):
    short = str(value or '').rsplit(':', 1)[-1].rsplit('/', 1)[-1]
    return short if MODEL_NAME.fullmatch(short) else 'unknown/other'


def tool_name(value):
    return ALIASES.get(value, value) if value in BUILTINS or value in ALIASES else 'external/unknown'


def json_size(value):
    return len(json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode('utf-8'))


def ranges(values):
    if not values:
        return {'n': 0}
    values = sorted(values)
    n = len(values)
    return {'n': n, 'median': (values[(n - 1) // 2] + values[n // 2]) / 2,
            'p90': values[ceil(0.9 * n) - 1], 'total': sum(values)}


def bash_segments(command):
    """Count nonempty chunks split on unquoted newlines and ; && || | &."""
    quote = None
    escaped = comment = occupied = False
    count = 0
    boundary = True
    docs = deque()
    body = False
    skip_to = 0
    for i, c in enumerate(command):
        if body:
            if i < skip_to:
                continue
            marker, strip_tabs = docs[0]
            line_end = command.find('\n', i)
            if line_end < 0:
                line_end = len(command)
            line = command[i:line_end].rstrip('\r')
            if (line.lstrip('\t') if strip_tabs else line) == marker:
                docs.popleft()
                body = bool(docs)
            skip_to = line_end + 1
            continue
        if i < skip_to:
            continue
        if comment and c != '\n':
            continue
        comment = False
        if escaped:
            occupied |= c != '\n'
            escaped = False
        elif c == '\\' and quote != "'":
            escaped = True
        elif quote:
            if c == quote:
                quote = None
        elif c in "'\"`":
            quote, occupied, boundary = c, True, False
        elif c == '#' and boundary:
            comment = True
        elif c == '<' and command[i-1:i] != '<' and command[i:i+3] != '<<<' and (match := HEREDOC.match(command, i)):
            tabs, *markers = match.groups()
            docs.append((next(m for m in markers if m is not None), bool(tabs)))
            skip_to = match.end()
            occupied, boundary = True, False
        elif (c in ';|&\n' and not
              (c == '&' and (command[i-1:i] in ('>', '<') or command[i+1:i+2] == '>')) and not
              (c == '|' and command[i-1:i] == '>')):
            count += occupied
            occupied, boundary = False, True
            if c == '\n' and docs:
                body = True
        elif c.isspace():
            boundary = True
        else:
            occupied, boundary = True, False
    return count + occupied


def read_object(path, audit, counter):
    try:
        with path.open('rb') as src:
            data = json.load(src)
        if isinstance(data, dict):
            return data
    except FileNotFoundError:
        return {}
    except (OSError, ValueError):
        pass
    audit[counter] += 1
    return {}


def session_files(directory, audit):
    ids = set()
    try:
        source = os.scandir(directory)
    except FileNotFoundError:
        return ids
    with source as files:
        for f in files:
            for suffix, label in (('.journal.jsonl', 'journals'), ('.json', 'snapshots')):
                if f.name.startswith('session_') and f.name.endswith(suffix) and f.is_file():
                    ids.add(f.name[:-len(suffix)])
                    audit[label] += 1
                    break
    return ids


class JsonReader:
    """Small cursor for the top-level snapshot object and its messages array."""

    def __init__(self, source):
        self.source = source
        self.buffer = ''
        self.pos = 0
        self.decoder = json.JSONDecoder()

    def more(self, size=131072):
        part = self.source.read(size)
        self.buffer = self.buffer[self.pos:] + part
        self.pos = 0
        return bool(part)

    def peek(self):
        while True:
            while self.pos < len(self.buffer):
                c = self.buffer[self.pos]
                if c not in ' \r\t\n':
                    return c
                self.pos += 1
            if not self.more():
                return ''

    def expect(self, expected):
        if self.peek() != expected:
            raise ValueError('unexpected snapshot structure')
        self.pos += 1

    def value(self):
        self.peek()
        size = 131072
        while True:
            try:
                value, stop = self.decoder.raw_decode(self.buffer, self.pos)
                # A scalar could finish at a chunk boundary, for example '12' + '3'.
                if stop < len(self.buffer):
                    self.pos = stop
                    return value
            except ValueError:
                pass
            if not self.more(size):
                value, self.pos = self.decoder.raw_decode(self.buffer, self.pos)
                return value
            size *= 2

    def skip(self):
        if self.peek() not in ('[', '{', '"'):
            self.value()
            return
        depth, string = 0, False
        while True:
            match = (JSON_STRING if string else JSON_STRUCTURE).search(self.buffer, self.pos)
            if match is None:
                self.pos = len(self.buffer)
                if not self.more():
                    raise ValueError('incomplete snapshot')
                continue
            c = match[0]
            self.pos = match.end()
            if string and c == '\\':
                if self.pos == len(self.buffer) and not self.more():
                    raise ValueError('incomplete escape')
                self.pos += 1
                continue
            if c == '"':
                string = not string
            elif c in '[{':
                depth += 1
            else:
                depth -= 1
            if depth == 0 and not string:
                return


def snapshot(source, want_messages):
    cursor = JsonReader(source)
    cursor.expect('{')
    while cursor.peek() != '}':
        key = cursor.value()
        cursor.expect(':')
        if want_messages and key == 'messages':
            cursor.expect('[')
            while cursor.peek() != ']':
                yield cursor.value()
                if cursor.peek() == ']':
                    break
                cursor.expect(',')
            cursor.expect(']')
            return
        if not want_messages and key in SNAPSHOT_META:
            yield key, cursor.value()
        else:
            cursor.skip()
        if cursor.peek() == '}':
            break
        cursor.expect(',')


def snapshot_messages(source, audit):
    if source is not None:
        try:
            source.seek(0)
            yield from snapshot(source, want_messages=True)
        except (OSError, ValueError):
            audit['unreadable_snapshot_messages'] += 1


def journal(source, cutoff, size, audit=None):
    if source is None:
        return
    try:
        source.seek(0)
        remaining = size
        while remaining:
            line = source.readline(remaining)
            if not line:
                break
            remaining -= len(line)
            try:
                row = json.loads(line)
            except ValueError:
                if audit is not None:
                    audit['invalid_journal_lines'] += 1
                continue
            meta = row.get('meta', {})
            at = timestamp(meta.get('updated_at'))
            if at is None or at <= cutoff:
                yield meta, row.get('append_messages', [])
    except OSError:
        if audit is not None:
            audit['unreadable_journals'] += 1


def ledger(db, sid, window, has_stats):
    clause = 'WHERE r.session_id = ?' if sid is not None else ''
    params = (sid,) if sid is not None else ()
    query = 'SELECT r.session_id,r.at,r.model,r.cached_input,r.uncached_input,r.output, '
    if has_stats:
        query += '''s.cache_write,s.cost_micros,s.estimated_cost
                    FROM requests r LEFT JOIN request_stats s ON r.request_id=s.request_id '''
    else:
        query += 'NULL,NULL,NULL FROM requests r '
    for sid, at, model, cached, uncached, output, write, cost, estimated in db.execute(query + clause, params):
        ts = timestamp(at)
        if ts is not None and window[0] <= ts < window[1]:
            yield ts, sid, model_name(model), cached, uncached, output, write, cost, estimated


def worker_statuses(home, window, audit):
    outcomes = {}
    for path in (home / 'state' / 'swarm').glob('*.json'):
        doc = read_object(path, audit, 'unreadable_swarm')
        saved = (doc.get('updated_at_unix_ms') or 0) / 1000
        for member in doc.get('members', []):
            sid = member.get('session_id')
            status = str(member.get('status')).lower()
            end = (member.get('terminal_since_unix_ms') or 0) / 1000
            if not sid or member.get('role', '').lower() not in ('agent', 'worker') or status not in TERMINAL:
                continue
            if window[0] <= end < window[1] and (sid not in outcomes or saved > outcomes[sid][0]):
                outcomes[sid] = (saved, status, end)
            elif not end:
                audit['terminal_registry_without_timestamp'] += 1
    return outcomes


def ledger_window(window):
    return tuple(datetime.fromtimestamp(t, timezone.utc).strftime('%Y-%m-%dT%H:%M:%S.%f000Z')
                 for t in window)


def worker_efficiency(db, window):
    grouped = defaultdict(Counter)
    for model, profile, state, verdict, requests, reported, tokens in db.execute('''
        SELECT model,profile,terminal_state,verdict,provider_requests,requests_with_usage,
               input_tokens+output_tokens FROM worker_outcomes WHERE ended_at>=? AND ended_at<?
    ''', ledger_window(window)):
        counts = grouped[model, profile]
        counts.update(terminal=1, requests=requests, reported=reported, tokens=tokens)
        counts[state] += 1
        if verdict:
            counts[verdict] += 1
        if state == 'completed':
            counts.update(completed_requests=requests, completed_tokens=tokens)
    result = []
    for (model, profile), counts in sorted(grouped.items(), key=lambda row: (row[0][0], row[0][1] or '')):
        completed = counts['completed']
        result.append({
            'model': model, 'profile': profile,
            'terminal_workers': counts['terminal'], 'completed_workers': completed,
            'terminal_states': {state: counts[state] for state in
                                ('completed', 'failed', 'stopped', 'timed_out', 'budget_exhausted')},
            'verdicts': {verdict: counts[verdict] for verdict in ('PASS', 'ISSUES', 'BLOCKED')},
            'completion_rate': completed / counts['terminal'],
            'tokens_per_completed_worker': counts['completed_tokens'] / completed if completed else None,
            'round_trips_per_completed_worker': counts['completed_requests'] / completed if completed else None,
            'all_worker_tokens_per_completion': counts['tokens'] / completed if completed else None,
            'all_worker_round_trips_per_completion': counts['requests'] / completed if completed else None,
            'provider_requests': counts['requests'], 'requests_with_usage': counts['reported'],
        })
    return result


def first_request_prefixes(db, window):
    grouped = defaultdict(list)
    for role, profile, *prefix in db.execute('''
        SELECT role,profile,system_bytes,tool_definition_bytes,eager_tool_count,deferred_tool_count
        FROM session_first_prefix p JOIN request_context c ON c.request_id=p.request_id
        WHERE c.at>=? AND c.at<?
    ''', ledger_window(window)):
        grouped[role, profile].append(prefix)
    fields = ('system_bytes', 'tool_definition_bytes', 'eager_tool_count', 'deferred_tool_count')
    return [{'role': role, 'profile': profile, **dict(zip(fields, map(ranges, zip(*prefixes))))}
            for (role, profile), prefixes in sorted(grouped.items(), key=lambda row: (row[0][0], row[0][1] or ''))]


class Group:
    def __init__(self):
        self.counts = Counter()
        self.samples = defaultdict(lambda: array('d'))
        self.tools = defaultdict(Counter)
        self.result_sizes = defaultdict(lambda: array('Q'))
        self.surface = Counter()
        self.surface_eager = Counter()

    def report(self):
        total = sum(t['calls'] for t in self.tools.values())
        return {'counts': self.counts, 'distributions': {key: ranges(v) for key, v in self.samples.items()},
                'tools': {name: dict(counts, call_share=counts['calls'] / total,
                                     error_rate=counts['errors'] / counts['results'] if counts['results'] else None,
                                     result_bytes=ranges(self.result_sizes.get(name, ())))
                          for name, counts in self.tools.items()},
                'surface_presence': self.surface, 'surface_eager_presence': self.surface_eager}


def slices(model, role):
    return (model, role), ('all', role), ('all', 'all')


def add_ledger(rows, groups, role, cohort):
    per_model = Counter()
    for _, _, model, cached, uncached, output, write, cost, estimated in rows:
        for key in slices(model, role):
            group = groups[key]
            group.counts.update(requests=1, cached=cached, input=cached + uncached, output=output,
                                requests_with_cache_read=int(cached > 0))
            if write is not None:
                group.counts.update(cache_write_rows=1, cache_write=write)
            if cost is not None:
                kind = 'api_equivalent' if estimated else 'metered'
                group.counts.update({f'{kind}_rows': 1, f'{kind}_cost_micros': cost})
        per_model[model] += cached + uncached + output
    if per_model:
        totals = {(model, role): total for model, total in per_model.items()}
        totals['all', role] = totals['all', 'all'] = sum(per_model.values())
        for key, total in totals.items():
            group = groups[key]
            group.counts.update(ledger_sessions=1)
            group.samples['ledger_tokens_per_session'].append(total)
        if len(per_model) > 1:
            cohort['multi_model_ledger_sessions'] += 1
    return per_model


def open_optional(path, audit, counter, encoding=None):
    try:
        return path.open('r', encoding=encoding) if encoding else path.open('rb')
    except FileNotFoundError:
        return None
    except OSError:
        audit[counter] += 1
        return None


def process_session(home, sid, db, window, groups, outcomes, audit, has_stats):
    directory = home / 'sessions'
    snap = open_optional(directory / (sid + '.json'), audit, 'unreadable_snapshots', encoding='utf-8')
    log = open_optional(directory / (sid + '.journal.jsonl'), audit, 'unreadable_journals')
    try:
        process_messages(home, sid, db, window, groups, outcomes, audit, snap, log, has_stats)
    finally:
        for src in (snap, log):
            if src is not None:
                src.close()


def process_messages(home, sid, db, window, groups, outcomes, audit, snap, log, has_stats):
    start, end = window
    directory = home / 'sessions'
    had_transcript = snap is not None or log is not None
    session_meta = {}
    if snap is not None:
        try:
            session_meta.update(snapshot(snap, want_messages=False))
        except (OSError, ValueError):
            audit['unreadable_snapshot_metadata'] += 1
    seen = set()
    log_size = os.fstat(log.fileno()).st_size if log is not None else 0
    # Metadata in the final journal row supersedes the snapshot. Entries contain
    # append-only message arrays, but may overlap a just-replaced snapshot.
    for metadata, _ in journal(log, end, log_size):
        session_meta.update({key: metadata[key] for key in SNAPSHOT_META if key in metadata})
    created = timestamp(session_meta.get('created_at'))
    if created is None and (match := re.search(r'_(\d{13})(?:_|$)', sid)):
        created = int(match[1]) / 1000
    tails = (m for _, tail in journal(log, end, log_size, audit) for m in tail)
    messages = chain(snapshot_messages(snap, audit), tails)
    rows = sorted(ledger(db, sid, window, has_stats)) if db is not None else []
    row_times = [row[0] for row in rows]
    role = 'worker' if session_meta.get('is_swarm_worker') or sid in outcomes else 'main' if had_transcript else 'unknown'
    per_model = add_ledger(rows, groups, role, audit)
    model = model_name(session_meta.get('model'))
    fallback_model = next(iter(per_model)) if len(per_model) == 1 else 'unknown/other' if per_model else model
    fallback_source = 'sole_ledger_model' if len(per_model) == 1 else 'mixed_unmatched' if per_model else 'saved_model'
    pending = {}
    prev = {}
    current = {}
    active = set()
    transcript_tokens = Counter()
    first_assistant = True
    last_model = model
    tools_in_session = 0
    elapsed_sum = 0
    timed_messages = 0
    has_inherited_history = created is None
    for message in messages:
        msg_id = message.get('id')
        if msg_id and msg_id in seen:
            audit['duplicate_message_ids'] += 1
            continue
        if msg_id:
            seen.add(msg_id)
        at = timestamp(message.get('timestamp'))
        if at is None or at >= end:
            continue
        if created is not None and at < created:
            has_inherited_history = True
            if message.get('role') == 'assistant':
                audit['excluded_inherited_assistant_messages'] += 1
            continue
        blocks = message.get('content', [])
        if message.get('role') == 'assistant':
            prev, current = current, {}
            if at < start:
                first_assistant = False
                continue
            usage = message.get('token_usage') or {}
            attempts = usage.get('attempt_timings', [])
            final = attempts[-1] if attempts else {}
            elapsed = final.get('total_ms', usage.get('request_elapsed_ms'))
            sent = timestamp(final.get('sent_at'))
            anchor = sent + elapsed / 1000 if sent is not None and elapsed is not None else at
            prompt, output = usage.get('prompt_tokens'), usage.get('output_tokens')
            chosen, source = fallback_model, fallback_source
            if prompt is not None and output is not None:
                left, right = bisect_left(row_times, anchor - 5), bisect_right(row_times, anchor + 5)
                matches = {row[2] for row in rows[left:right] if (row[3]+row[4], row[5]) == (prompt, output)}
                if len(matches) == 1:
                    chosen, source = next(iter(matches)), 'time_and_token_signature'
            last_model = chosen
            group_keys = slices(chosen, role)
            active.add(chosen)
            if prompt is not None:
                transcript_tokens[chosen] += prompt + (output or 0)
            if elapsed is not None:
                elapsed_sum += elapsed
                timed_messages += 1
            calls = [b for b in blocks if b.get('type') == 'tool_use']
            for key in group_keys:
                g = groups[key]
                g.counts['attribution_' + source] += 1
                g.counts['assistant_messages'] += 1
                if usage:
                    g.counts['assistant_with_usage'] += 1
                    g.samples['calls_per_usage_assistant'].append(len(calls))
                    if prompt is not None:
                        g.counts.update(transcript_prompt_rows=1, transcript_prompt=prompt,
                                        transcript_output=output or 0,
                                        transcript_cache_read=usage.get('cache_read_input_tokens') or 0,
                                        transcript_cache_read_rows=int(usage.get('cache_read_input_tokens') is not None))
                    if elapsed is not None:
                        g.samples['request_ms'].append(elapsed)
                    for attempt in attempts:
                        attempt_at = timestamp(attempt.get('sent_at'))
                        if attempt_at is not None and start <= attempt_at < end and attempt.get('total_ms') is not None:
                            g.samples['all_recorded_attempt_ms'].append(attempt['total_ms'])
                    if final.get('first_event_ms') is not None:
                        g.samples['first_event_ms'].append(final['first_event_ms'])
                    if output and final.get('active_stream_ms'):
                        g.samples['output_tps'].append(output * 1000 / final['active_stream_ms'])
                if first_assistant and created is not None and start <= created and not has_inherited_history and prompt is not None:
                    g.samples['first_saved_assistant_prompt_tokens'].append(prompt)
                    if isinstance(session_meta.get('system_prompt'), str):
                        g.samples['saved_system_override_utf8_bytes'].append(len(session_meta['system_prompt'].encode('utf-8')))
            first_assistant = False
            for call in calls:
                name, value, cid = call.get('name'), call.get('input'), call.get('id')
                label = tool_name(name)
                tools_in_session += 1
                encoded = json.dumps([name, value], ensure_ascii=True, sort_keys=True).encode()
                digest = hashlib.sha256(encoded).digest()
                malformed = not isinstance(value, dict) or not isinstance(name, str) or not name.strip()
                argv = value.get('command') if isinstance(value, dict) and label == 'bash' else None
                cmd_count = bash_segments(argv) if isinstance(argv, str) else None
                retry = prev.get(digest) is True
                current[digest] = None
                pending[cid] = group_keys, label, digest, current, malformed
                for key in group_keys:
                    g = groups[key]
                    g.tools[label].update(calls=1, malformed_shape=int(malformed), same_call_retry=int(retry))
                    if cmd_count is not None:
                        g.samples['bash_segments'].append(cmd_count)
        else:
            if not any(b.get('type') == 'tool_result' for b in blocks):
                # A fresh user prompt is not an immediate retry of the prior batch.
                if message.get('display_role') == 'user' or (not message.get('display_role') and message.get('role') == 'user'):
                    prev, current = {}, {}
                continue
            for b in blocks:
                if b.get('type') != 'tool_result' or (call := pending.pop(b.get('tool_use_id'), None)) is None:
                    continue
                group_keys, label, digest, batch, malformed = call
                text = b.get('content', '')
                size = len(text.encode('utf-8')) if isinstance(text, str) else json_size(text)
                err = b.get('is_error') is True
                head = text[:512] if err and isinstance(text, str) else ''
                invalid = err and not malformed and bool(INVALID.search(head))
                exit_match = BASH_EXIT.search(text[-128:]) if label == 'bash' and isinstance(text, str) else None
                nonzero = bool(exit_match and int(exit_match[1]))
                batch[digest] = err or nonzero
                for key in group_keys:
                    g = groups[key]
                    g.result_sizes[label].append(size)
                    g.tools[label].update(results=1, errors=int(err), schema_error=int(invalid),
                                          bash_exit_nonzero=int(nonzero),
                                          edit_not_found=int(label == 'edit' and bool(EDIT_MISS.search(head))),
                                          edit_ambiguous=int(label == 'edit' and bool(EDIT_AMBIGUOUS.search(head))),
                                          patch_error=int(label == 'apply_patch' and err),
                                          patch_reject=int(label == 'apply_patch' and bool(PATCH_REJECT.search(head))))
    if active:
        audit['sessions_with_saved_assistant'] += 1
        for key in [(name, role) for name in active] + [('all', role), ('all', 'all')]:
            groups[key].counts['transcript_sessions'] += 1
            if session_meta.get('is_debug'):
                groups[key].counts['transcript_sessions_debug_flag'] += 1
        if transcript_tokens:
            for key in (('all', role), ('all', 'all')):
                groups[key].samples['transcript_tokens_per_session'].append(sum(transcript_tokens.values()))
            for name, tokens in transcript_tokens.items():
                groups[name, role].samples['transcript_tokens_per_session'].append(tokens)
        surface = read_object(directory / (sid + '.tool-surface'), audit, 'unreadable_tool_surfaces')
        definitions = surface.get('tools', [])
        if definitions:
            size = json_size(definitions)
            for key in slices(last_model, role):
                g = groups[key]
                g.samples['saved_surface_tools'].append(len(definitions))
                g.samples['saved_surface_json_bytes'].append(size)
                g.surface.update({tool_name(t.get('name')) for t in definitions})
                g.surface_eager.update({tool_name(t.get('name')) for t in definitions if not t.get('defer_loading')})
    if role == 'worker' and (active or rows or sid in outcomes):
        attribution = model if model != 'unknown/other' else fallback_model
        for key in slices(attribution, role):
            g = groups[key]
            g.counts['workers_seen'] += 1
            if outcome := outcomes.get(sid):
                _, status, terminal_at = outcome
                g.counts['worker_' + status] += 1
                if active:
                    g.samples['terminal_worker_tool_calls'].append(tools_in_session)
                if rows:
                    g.samples['terminal_worker_ledger_tokens'].append(sum(per_model.values()))
                if created is not None and start <= created <= terminal_at:
                    g.samples['terminal_worker_lifetime_sec'].append(terminal_at - created)
            else:
                g.counts['worker_no_terminal_in_window'] += 1
            if timed_messages:
                g.samples['worker_sum_saved_final_request_sec'].append(elapsed_sum / 1000)
            if active:
                g.samples['worker_tool_calls'].append(tools_in_session)
            if rows:
                g.samples['worker_ledger_tokens'].append(sum(per_model.values()))


def tool_mix_distance(groups):
    scores = {}
    for (model, role), group in groups.items():
        if model == 'all' or role not in ('main', 'worker'):
            continue
        role_tools = groups['all', role].tools
        calls = sum(t['calls'] for t in group.tools.values())
        others = sum(t['calls'] for t in role_tools.values()) - calls
        if calls >= 2000 and others:
            def difference(name, role_calls):
                model_calls = group.tools.get(name, {}).get('calls', 0)
                return abs(model_calls / calls - (role_calls - model_calls) / others)
            scores[f'{model} | {role}'] = sum(difference(n, t['calls']) for n, t in role_tools.items()) / 2
    return dict(sorted(scores.items(), key=lambda pair: -pair[1]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--home', type=Path, default=Path(os.environ.get('JCODE_HOME', Path.home() / '.jcode')))
    parser.add_argument('--end', help='ISO 8601 with offset, exclusive; defaults to now')
    parser.add_argument('--days', type=int, default=30)
    args = parser.parse_args()
    end = timestamp(args.end) if args.end else datetime.now(timezone.utc).timestamp()
    if end is None or args.days < 1:
        parser.error('use a timezone-aware --end and positive --days')
    window = (end - timedelta(days=args.days).total_seconds(), end)
    home = args.home.resolve()
    audit = Counter()
    groups = defaultdict(Group)
    ids = session_files(home / 'sessions', audit)
    outcomes = worker_statuses(home, window, audit)
    ids.update(outcomes)
    db = None
    schema = set()
    efficiency, prefixes = [], []
    path = home / 'request-usage-v1.sqlite3'
    if path.exists():
        db = sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)
        db.execute('BEGIN')
        # The first read pins a consistent WAL snapshot for every subsequent query.
        schema = {name for (name,) in db.execute("SELECT name FROM sqlite_master WHERE type IN ('table','view')")}
        oldest, newest = db.execute('SELECT min(at),max(at) FROM requests').fetchone()
        audit['ledger_source_first'] = oldest
        audit['ledger_source_last'] = newest
        if 'unknown_attempts' in schema:
            for (at,) in db.execute('SELECT at FROM unknown_attempts'):
                when = timestamp(at)
                if when is not None and window[0] <= when < window[1]:
                    audit['ledger_attempts_without_usage'] += 1
        if 'worker_outcomes' in schema:
            efficiency = worker_efficiency(db, window)
        if {'session_first_prefix', 'request_context'} <= schema:
            prefixes = first_request_prefixes(db, window)
    has_stats = 'request_stats' in schema
    for sid in sorted(ids):
        process_session(home, sid, db, window, groups, outcomes, audit, has_stats)
    if db is not None:
        orphans = defaultdict(list)
        for row in ledger(db, None, window, has_stats):
            if row[1] not in ids:
                orphans[row[1]].append(row)
        audit['ledger_sessions_without_transcript'] = len(orphans)
        for rows in orphans.values():
            add_ledger(rows, groups, 'unknown', audit)
        db.close()
    totals = groups['all', 'all']
    total_calls = sum(t['calls'] for t in totals.tools.values())
    rare_registry = {name: totals.tools.get(name, {}).get('calls', 0) for name in sorted(CORE | DEFERRED)
                     if total_calls and totals.tools.get(name, {}).get('calls', 0) / total_calls < 0.005}
    rare_eager = {name: n for name, n in rare_registry.items() if totals.surface_eager[name]}
    print(json.dumps({'window_utc': [iso(t) for t in window], 'audit': audit,
                      'worker_efficiency': efficiency, 'first_request_prefixes': prefixes,
                      'rare_registry': rare_registry, 'rare_observed_eager': rare_eager,
                      'native_deferred_builtins': sorted(DEFERRED),
                      'tool_mix_distance_from_other_models_in_role': tool_mix_distance(groups),
                      'groups': {f'{model} | {role}': group.report() for (model, role), group in sorted(groups.items())}},
                     indent=2, ensure_ascii=True))


if __name__ == '__main__':
    main()

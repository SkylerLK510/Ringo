"""Offline ledger: what Ringo's usage record says each agent, surface and model used, with the weights that make
tokens comparable (W) and the fixed/carry/growth split of the context each model call read. Reads files, calls no
model, changes nothing. See docs/reference/TOKEN-USAGE.md "Cost-weighted usage (W) and the ledger".

    python3 ledger.py report    [--state DIR | --usage FILE] [--window W]... [--now EPOCH] [--no-traces] [--trace DIR]... [--json]
    python3 ledger.py attribute [--shell DIR] [--agent codex|claude] [--base N] [--json]
    python3 ledger.py base      [--state DIR | --usage FILE] [--max-rise PCT] [--json]
    python3 src/ledger.py task-usage --records FILE
"""
import argparse
import glob
import json
import os
import re
import sys
import statistics
import time
from pathlib import Path

import harness

COUNTS = ('input', 'cache_read', 'cache_write', 'output')
CTX_KEYS = ('fixed', 'carry', 'growth')
OLD_SURFACES = {'codex': 'cli:codex', 'claude': 'cli:claude', 'agy': 'cli:agy', 'ringo': 'pipeline'}
DEFAULT_WINDOWS = ('24h', '7d', 'all')
REDACTED_ID = re.compile(r'[A-Za-z0-9][A-Za-z0-9_.:@+\[\]-]{0,127}')
RECORD_STATUSES = ('completed', 'failed', 'interrupted', 'unknown')
MAX_RECORD_INTEGER = (1 << 64) - 1


class Usage(Exception):
    """A bad argument or an unreadable file: exit 2."""


def state_root():
    override = os.environ.get('RINGO_RELEASE_HOME')
    if override:
        return Path(override)
    if os.name == 'nt':
        local = os.environ.get('LOCALAPPDATA')
        if local:
            return Path(local) / 'ringo'
    else:
        xdg = os.environ.get('XDG_DATA_HOME')
        if xdg:
            return Path(xdg) / 'ringo'
    return Path.home() / '.local' / 'share' / 'ringo'


def whole(x):
    return type(x) is int and x >= 0


def window_seconds(text):
    """'24h' -> 86400, '7d' -> 604800, 'all' -> None."""
    if text == 'all':
        return None
    unit = {'h': 3600, 'd': 86400}.get(text[-1:])
    if unit is None or not text[:-1].isdigit() or int(text[:-1]) == 0:
        raise Usage(f'a window is Nh, Nd or all, not {text!r}')
    return int(text[:-1]) * unit


def counts_of(source):
    if isinstance(source, dict) and all(whole(source.get(k)) for k in COUNTS):
        return {k: source[k] for k in COUNTS}
    return None


def entry(at, agent, surface, model, calls, counts, job, unknown=False, ctx=None, inferred=False):
    return {'at': at, 'agent': agent, 'surface': surface, 'model': model, 'calls': calls, 'counts': counts,
            'unknown': unknown, 'ctx': ctx, 'job': job, 'surface_inferred': inferred}


def from_row(row):
    """One usage.jsonl row as an entry. Rows written before the ledger have no surface (taken from the agent's name)
    and no calls (unknown, never zero)."""
    agent = row.get('agent') if isinstance(row.get('agent'), str) else '?'
    surface = row.get('surface')
    inferred = not isinstance(surface, str)
    if inferred:
        surface = OLD_SURFACES.get(agent, 'unknown')
    unknown = row.get('unknown') is True
    ctx = None
    if all(whole(row.get(k)) for k in ('ctx_base', 'ctx_fixed', 'ctx_carry', 'ctx_growth')):
        ctx = {'base': row['ctx_base'], 'fixed': row['ctx_fixed'], 'carry': row['ctx_carry'], 'growth': row['ctx_growth']}
    return entry(row['at'] if whole(row.get('at')) else None, agent, surface,
                 row.get('model') if isinstance(row.get('model'), str) else None,
                 row['calls'] if whole(row.get('calls')) else None,
                 None if unknown else counts_of(row), row.get('job') if isinstance(row.get('job'), str) else None,
                 unknown, ctx, inferred)


def trace_entries(path, at=None, job=None):
    """One entry per paid attempt of a pipeline's trace.jsonl; None when it cannot be read."""
    try:
        lines = Path(path).read_text(encoding='utf-8', errors='replace').splitlines()
    except OSError:
        return None
    found = []
    for line in lines:
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        if not isinstance(rec, dict) or rec.get('status') not in harness.PAID_STATUSES:
            continue
        usage = rec.get('usage') if isinstance(rec.get('usage'), dict) else None
        surface = (usage or {}).get('surface')
        if not isinstance(surface, str):
            surface = harness.surface(rec['backend']) if isinstance(rec.get('backend'), str) else 'unknown'
        when = at if at is not None else (rec.get('started') if isinstance(rec.get('started'), (int, float)) else None)
        model = rec.get('model') if isinstance(rec.get('model'), str) else None
        if surface == 'cli:claude':  # the model Claude reports running, not the alias asked for (harness.claude_priced)
            priced = harness.claude_priced(model, usage)
            model = None if priced == '(not named)' else priced
        found.append(entry(int(when) if when is not None else None, 'ringo', surface, model, 1, counts_of(usage),
                           job or str(path)))
    return found


def read_entries(usage_file, expand=True, extra_traces=()):
    """(entries, source facts). A line that is not a JSON object is skipped and counted."""
    try:
        text = Path(usage_file).read_text(encoding='utf-8', errors='replace')
    except OSError as e:
        raise Usage(f'cannot read {usage_file}: {e.strerror or e}')
    entries, skipped, rows, expanded = [], 0, 0, 0
    for line in text.splitlines():
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except ValueError:
            row = None
        if not isinstance(row, dict):
            skipped += 1
            continue
        rows += 1
        got = None
        if expand and row.get('agent') == 'ringo' and isinstance(row.get('job'), str):
            got = trace_entries(Path(row['job']) / 'trace' / 'trace.jsonl', row['at'] if whole(row.get('at')) else None, row['job'])
            expanded += got is not None
        entries.extend(got if got is not None else [from_row(row)])
    for given in extra_traces:
        folder = Path(given)
        files = [folder / 'trace.jsonl'] if (folder / 'trace.jsonl').is_file() else sorted(folder.glob('*/trace.jsonl'))
        for f in files:
            entries.extend(trace_entries(f) or [])
            expanded += 1
    return entries, {'path': str(usage_file), 'rows': rows, 'skipped_lines': skipped, 'traces_expanded': expanded}


def shares(parts):
    total = sum(parts.values())
    return {k: (round(v / total, 4) if total else None) for k, v in parts.items()}


def group_of(items):
    agent, surface, model = items[0]['agent'], items[0]['surface'], items[0]['model']
    known = [e for e in items if e['calls'] is not None]
    sums = {k: sum(e['counts'][k] for e in items if e['counts']) for k in COUNTS}
    units, unit, unknown_models, complete = 0, None, set(), True
    for e in items:
        u, n, unknown = harness.weigh(surface, model, e['counts'])
        unit = u
        if unknown:
            unknown_models.add(unknown)
        if u is not None:
            complete = complete and n is not None
            units += n or 0
    if unit is None:
        w = {'unit': None, 'value': None, 'unknown_models': []}
    else:
        value = None
        if complete and units < harness.WEIGHT_LIMIT:
            value = round(float(units) / harness.WEIGHT_UNITS[unit], 6)
        w = {'unit': unit, 'value': value, 'unknown_models': sorted(unknown_models)}
    withctx = [e['ctx'] for e in items if e['ctx']]
    parts = {k: sum(c[k] for c in withctx) for k in CTX_KEYS}
    return {'agent': agent, 'surface': surface, 'model': model,
            'jobs': len({e['job'] if e['job'] is not None else id(e) for e in items}),
            'calls': sum(e['calls'] for e in known), 'calls_unknown_jobs': len(items) - len(known),
            'unknown_jobs': sum(1 for e in items if e['unknown']), **sums, 'T': sum(sums.values()), 'W': w,
            'ctx': {'jobs_with_ctx': len(withctx), **parts, 'shares': shares(parts),
                    'bases': sorted({c['base'] for c in withctx})}}


def windows_of(entries, windows, now):
    out = []
    for text in windows:
        seconds = window_seconds(text)
        kept = [e for e in entries if seconds is None or (e['at'] is not None and now - e['at'] <= seconds)]
        by = {}
        for e in kept:
            by.setdefault((e['agent'], e['surface'], e['model'] or ''), []).append(e)
        out.append({'window': text, 'since': None if seconds is None else now - seconds,
                    'groups': [group_of(by[k]) for k in sorted(by)]})
    return out


def pct(x):
    return '-' if x is None else f'{x * 100:.1f}'


def table(rows):
    widths = [max(len(str(r[i])) for r in rows) for i in range(len(rows[0]))]
    return '\n'.join('  '.join(str(c).ljust(w) if i < 3 else str(c).rjust(w) for i, (c, w) in enumerate(zip(r, widths))).rstrip()
                     for r in rows)


def report_text(doc):
    src = doc['source']
    lines = [f"ledger: {src['path']}: {src['rows']} rows, {src['skipped_lines']} lines skipped, "
             f"{src['traces_expanded']} traces expanded; 0 model calls"]
    if src['skipped_lines']:
        lines.append(f"  {src['skipped_lines']} unreadable rows (not JSON objects; left out of every total)")
    head = ['agent', 'surface', 'model', 'jobs', 'calls', 'input', 'cache_read', 'cache_write', 'output', 'T', 'W',
            'fixed%', 'carry%', 'growth%', 'ctx jobs']
    for w in doc['windows']:
        lines += ['', f"window {w['window']}"]
        if not w['groups']:
            lines.append('  (no rows)')
            continue
        rows = [head]
        for g in w['groups']:
            W = g['W']
            shown = 'n/a' if W['unit'] is None else ('?' if W['value'] is None else f"{W['value']:,} {W['unit']}")
            sh = g['ctx']['shares']
            calls = f"{g['calls']:,}" + (f"+{g['calls_unknown_jobs']}?" if g['calls_unknown_jobs'] else '')
            rows.append([g['agent'], g['surface'], g['model'] or '-', g['jobs'], calls] +
                        [f"{g[k]:,}" for k in COUNTS] + [f"{g['T']:,}", shown, pct(sh['fixed']), pct(sh['carry']),
                                                          pct(sh['growth']), g['ctx']['jobs_with_ctx']])
        lines.append(table(rows))
        notes = sorted({m for g in w['groups'] for m in g['W']['unknown_models']})
        if notes:
            lines.append(f"  W unknown for: {', '.join(notes)}")
    return '\n'.join(lines)


def report(args):
    usage = Path(args.usage) if args.usage else Path(args.state or state_root()) / 'usage.jsonl'
    windows = args.window or list(DEFAULT_WINDOWS)
    for w in windows:
        window_seconds(w)
    entries, source = read_entries(usage, not args.no_traces, args.trace or ())
    now = args.now if args.now is not None else time.time()
    doc = {'source': source, 'windows': windows_of(entries, windows, now)}
    print(json.dumps(doc, indent=2) if args.json else report_text(doc))


# ---- attribute: the shell's own call rule over events.jsonl --------------------------------------------------------

def u64(obj, key):
    value = obj.get(key) if isinstance(obj, dict) else None
    return value if whole(value) else 0


def codex_calls(lines):
    """(per-call input sides, decompose-style call count, skipped reasons) of one app-server events.jsonl, by
    parse.rs's rules for thread/tokenUsage/updated. The decompose-style count is every report whose total differs
    from the previous report's; the ones the shell does not count as a call each land in one skipped reason."""
    contexts, decompose, skipped = [], 0, {}
    usage, previous, turn, asked, completed = None, None, '', False, False
    for line in lines:
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        if not isinstance(msg, dict):
            continue
        if 'method' not in msg:
            answer = msg.get('id')
            result = msg.get('result') if isinstance(msg.get('result'), dict) else {}
            if answer == 2:
                asked = True
            elif answer == 3:
                got = (result.get('turn') or {}).get('id') if isinstance(result.get('turn'), dict) else None
                if isinstance(got, str) and got and not turn:
                    turn = got
            continue
        params = msg.get('params') if isinstance(msg.get('params'), dict) else {}
        if msg['method'] == 'turn/completed':
            other = (params.get('turn') or {}).get('id') if isinstance(params.get('turn'), dict) else ''
            other = other if isinstance(other, str) else ''
            if not asked or (turn and other and other != turn) or completed:
                continue
            completed = True
            if not turn and other:
                turn = other
            continue
        if msg['method'] != 'thread/tokenUsage/updated':
            continue
        info = params.get('tokenUsage') if isinstance(params.get('tokenUsage'), dict) else {}
        total = info.get('total')
        differs = total != previous
        previous = total
        decompose += differs
        tagged = params.get('turnId')
        whole_counts = isinstance(total, dict) and whole(total.get('inputTokens')) and whole(total.get('outputTokens'))
        if not whole_counts or any(u64(total, k) < u64(usage, k) for k in ('inputTokens', 'outputTokens')):
            reason = 'behind_or_malformed'  # the counter rule: the last good total stays
        else:
            reason = (None if 'last' in info else 'no_last')
            reason = reason or (None if turn else 'before_turn')
            reason = reason or ('other_turn' if isinstance(tagged, str) and tagged != turn else None)
            reason = reason or ('repeat' if total == usage else None)
            usage = total
        if reason is None:
            contexts.append(u64(info['last'], 'inputTokens'))
        elif differs:
            skipped[reason] = skipped.get(reason, 0) + 1
    return contexts, decompose, skipped


def claude_calls(lines):
    """(per-call input sides, call count, no skips) of one Claude stream-json events.jsonl: the first event of each
    message id of the turn itself (not a subagent's)."""
    seen, contexts = set(), []
    for line in lines:
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if not isinstance(event, dict) or event.get('type') != 'assistant' or isinstance(event.get('parent_tool_use_id'), str):
            continue
        message = event.get('message')
        if not isinstance(message, dict) or not isinstance(message.get('id'), str) or not isinstance(message.get('usage'), dict):
            continue
        if message.get('model') == '<synthetic>':
            continue  # a notice Claude Code wrote itself, not an API call (the Rust parser skips it the same way)
        if message['id'] in seen:
            continue
        seen.add(message['id'])
        use = message['usage']
        contexts.append(u64(use, 'input_tokens') + u64(use, 'cache_read_input_tokens') + u64(use, 'cache_creation_input_tokens'))
    return contexts, len(contexts), {}


def split(contexts, base):
    """lib.rs attribute(): fixed = min(c, B), carry = max(0, min(c, first) - B), growth = max(0, c - first)."""
    first = contexts[0]
    return (sum(min(c, base) for c in contexts), sum(max(0, min(c, first) - base) for c in contexts),
            sum(max(0, c - first) for c in contexts))


def positive_int(text):
    """argparse type for a base: a positive token count."""
    n = int(text)
    if n < 1:
        raise argparse.ArgumentTypeError('a base is a positive token count')
    return n


def classify(path):
    """'codex', 'claude' or None, by the first line."""
    try:
        with open(path, encoding='utf-8', errors='replace') as f:
            first = f.readline()
    except OSError:
        return None
    if first.startswith('{"id":1'):
        return 'codex'
    try:
        head = json.loads(first)
    except ValueError:
        return None
    if isinstance(head, dict) and head.get('id') == 1 and 'method' not in head:
        return 'codex'  # the same answer to initialize, written with spaces
    return 'claude' if isinstance(head, dict) and head.get('type') == 'system' and head.get('subtype') == 'init' else None


def measured_base(usage_file, agent):
    """The median ctx_base of an agent's usage rows, or None."""
    bases = []
    try:
        for line in Path(usage_file).read_text(encoding='utf-8', errors='replace').splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if isinstance(row, dict) and row.get('agent') == agent and whole(row.get('ctx_base')):
                bases.append(row['ctx_base'])
    except OSError:
        return None
    bases.sort()
    return bases[len(bases) // 2] if bases else None


def job_agents(usage_file):
    """{job folder: the agent that ran it} from usage.jsonl rows that name both."""
    agents = {}
    try:
        for line in Path(usage_file).read_text(encoding='utf-8', errors='replace').splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if isinstance(row, dict) and isinstance(row.get('job'), str) and isinstance(row.get('agent'), str):
                agents[os.path.normpath(row['job'])] = row['agent']
    except OSError:
        pass
    return agents


def attribute(args):
    if args.base is not None and not args.agent:
        raise Usage('--base is one agent\'s base: name the agent with --agent')
    state = Path(args.state or state_root())
    shell = Path(args.shell) if args.shell else state / 'shell'
    agents = [args.agent] if args.agent else ['codex', 'claude']
    files = {a: [] for a in agents}
    # A job counts for the agent its usage row names: an owner's own agent on the codex or claude protocol (a
    # specialist) has its own base and is left out. A job without a row falls back to its protocol.
    owners = job_agents(state / 'usage.jsonl')
    others, unrowed = {a: 0 for a in agents}, {a: 0 for a in agents}
    for path in sorted(glob.glob(str(shell / '*' / 'jobs' / '*' / 'events.jsonl'))):
        kind = classify(path)
        if kind not in files:
            continue
        owner = owners.get(os.path.normpath(os.path.dirname(path)))
        if owner is None:
            unrowed[kind] += 1
        elif owner != kind:
            others[kind] += 1
            continue
        files[kind].append(path)
    out = {'shell': str(shell), 'agents': {}}
    for agent in agents:
        base = args.base if args.base is not None else measured_base(state / 'usage.jsonl', agent)
        if base is None:
            raise Usage(f'no base for {agent}: pass --base N (no usage row records a ctx_base for it)')
        extract = codex_calls if agent == 'codex' else claude_calls
        jobs, calls, decompose, total = 0, 0, 0, 0
        parts, skipped = dict.fromkeys(CTX_KEYS, 0), {}
        for path in files[agent]:
            with open(path, encoding='utf-8', errors='replace') as f:
                contexts, count, why = extract(f.read().splitlines())
            decompose += count
            for k, n in why.items():
                skipped[k] = skipped.get(k, 0) + n
            if not contexts:
                continue
            jobs += 1
            calls += len(contexts)
            total += sum(contexts)
            for k, n in zip(CTX_KEYS, split(contexts, base)):
                parts[k] += n
        out['agents'][agent] = {'base': base, 'event_files': len(files[agent]), 'other_agents_left_out': others[agent],
                                'without_usage_row': unrowed[agent], 'jobs': jobs, 'calls': calls, 'total': total,
                                **parts, 'shares': {k: round(v / total, 4) if total else None for k, v in parts.items()},
                                'surplus': sum(parts.values()) - total, 'skipped': skipped,
                                'decompose_calls': decompose,
                                'identity': f"{calls} + {sum(skipped.values())} = {calls + sum(skipped.values())}"
                                            f" (decompose-style count {decompose})"}
    print(json.dumps(out, indent=2) if args.json else attribute_text(out))


def attribute_text(doc):
    lines = [f"ledger attribute: {doc['shell']}; 0 model calls"]
    for agent, a in doc['agents'].items():
        lines += ['', f"{agent}: base {a['base']:,}; {a['event_files']} event files, {a['jobs']} jobs with calls, {a['calls']:,} calls, "
                      f"context total {a['total']:,}"]
        for k in CTX_KEYS:
            lines.append(f"  {k:7s} {a[k]:>14,d}  {pct(a['shares'][k]):>5}%")
        lines.append(f"  surplus (parts minus total) {a['surplus']:,}")
        if a['skipped']:
            lines.append('  not counted as calls: ' + ', '.join(f'{k} {v}' for k, v in sorted(a['skipped'].items())))
        lines.append(f"  identity: {a['identity']}")
        if a['other_agents_left_out'] or a['without_usage_row']:
            lines.append(f"  jobs left out as another agent's (same protocol): {a['other_agents_left_out']}; "
                         f"counted by protocol for want of a usage row: {a['without_usage_row']}")
    return '\n'.join(lines)


# ---- base: the fixed base per agent CLI version ---------------------------------------------------------------------
#
# What an agent reads on the first call of a new conversation, beyond what Ringo sent it, is its fixed base: its own
# system prompt, tools and instructions. A CLI upgrade that adds a tool or an instruction makes every later turn
# dearer without any change of Ringo's, and nothing says so. Each usage row names the CLI version (`cli_version`, read
# from what the CLI already sends) and, for a turn that began a new conversation, the base its first call measured
# (`ctx_first_base`, the call's input side less the bytes Ringo sent). Rows from before that field carry only
# `ctx_base`, the session's median of its last three measurements: used when the row has no first-call figure of its
# own. Rows without a version group as "unknown", listed but never compared.

def version_key(text):
    """(1, (0, 170, 0)) for '0.170.0'; None for a version with no leading numbers ('unknown')."""
    parts = []
    for piece in text.split('.'):
        digits = ''.join(ch for ch in piece if ch.isdigit())
        if not piece[:1].isdigit():
            break
        parts.append(int(digits))
        if not piece.isdigit():
            break
    return tuple(parts) if parts else None


def base_of(row):
    """The row's fixed-base measure and where it came from, or (None, None)."""
    for key, source in (('ctx_first_base', 'first call'), ('ctx_base', 'session median')):
        if whole(row.get(key)) and row[key] > 0:
            return row[key], source
    return None, None


def base_groups(usage_file):
    """[{agent, model, versions: [{cli_version, rows, base, change_pct}]}], rows without any base counted apart."""
    try:
        text = Path(usage_file).read_text(encoding='utf-8', errors='replace')
    except OSError as e:
        raise Usage(f'cannot read {usage_file}: {e.strerror or e}')
    found, without, skipped = {}, 0, 0
    for line in text.splitlines():
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except ValueError:
            row = None
        if not isinstance(row, dict):
            skipped += 1
            continue
        agent = row.get('agent') if isinstance(row.get('agent'), str) else '?'
        if agent == 'ringo' or row.get('surface') in ('pipeline', 'plain'):
            continue
        value, source = base_of(row)
        if value is None:
            without += 1
            continue
        version = row.get('cli_version') if isinstance(row.get('cli_version'), str) and row['cli_version'] else 'unknown'
        model = row.get('model') if isinstance(row.get('model'), str) else '-'
        found.setdefault((agent, model), {}).setdefault(version, []).append((value, source))
    groups = []
    for (agent, model), by_version in sorted(found.items()):
        known = sorted((v for v in by_version if version_key(v) is not None), key=version_key)
        order = [v for v in by_version if version_key(v) is None] + known
        versions, previous = [], None
        for v in order:
            base = round(statistics.median(b for b, _ in by_version[v]))
            change = None
            if version_key(v) is not None and previous:
                change = round((base - previous) * 100 / previous, 1)
            versions.append({'cli_version': v, 'rows': len(by_version[v]), 'base': base, 'change_pct': change,
                             'first_call_rows': sum(1 for _, s in by_version[v] if s == 'first call')})
            if version_key(v) is not None:
                previous = base
        groups.append({'agent': agent, 'model': model, 'versions': versions})
    return groups, {'path': str(usage_file), 'rows_without_base': without, 'skipped_lines': skipped}


def base_alerts(groups, max_rise):
    """The (agent, model) groups whose newest known version's base rose more than `max_rise` percent."""
    alerts = []
    for g in groups:
        known = [v for v in g['versions'] if version_key(v['cli_version']) is not None]
        if len(known) >= 2 and known[-1]['change_pct'] is not None and known[-1]['change_pct'] > max_rise:
            alerts.append({'agent': g['agent'], 'model': g['model'], 'cli_version': known[-1]['cli_version'],
                           'previous': known[-2]['cli_version'], 'change_pct': known[-1]['change_pct']})
    return alerts


def base_text(doc):
    src = doc['source']
    lines = [f"ledger base: {src['path']}: first-call input tokens (the fixed base) per agent, model and CLI version; 0 model calls"]
    if src['skipped_lines']:
        lines.append(f"  {src['skipped_lines']} unreadable rows (not JSON objects; left out)")
    if src['rows_without_base']:
        lines.append(f"  {src['rows_without_base']} rows carry no base measure (resumed turns); left out")
    if not doc['groups']:
        lines.append('  (no rows with a base)')
    for g in doc['groups']:
        rows = [['agent', 'model', 'cli_version', 'rows', 'base', 'change%']]
        for v in g['versions']:
            rows.append([g['agent'], g['model'], v['cli_version'], v['rows'], f"{v['base']:,}",
                         '-' if v['change_pct'] is None else f"{v['change_pct']:+.1f}"])
        lines += ['', table(rows)]
    for a in doc['alerts']:
        lines.append(f"ALERT: {a['agent']} {a['model']}: base rose {a['change_pct']:+.1f}% from {a['previous']} to {a['cli_version']}"
                     f" (limit {doc['max_rise']}%)")
    return '\n'.join(lines)


def base(args):
    """Print the table; return 1 when --max-rise is set and the newest version's base rose more than that."""
    usage = Path(args.usage) if args.usage else Path(args.state or state_root()) / 'usage.jsonl'
    groups, source = base_groups(usage)
    alerts = base_alerts(groups, args.max_rise) if args.max_rise is not None else []
    doc = {'source': source, 'groups': groups, 'max_rise': args.max_rise, 'alerts': alerts}
    print(json.dumps(doc, indent=2) if args.json else base_text(doc))
    return 1 if alerts else 0


def require(condition, message):
    if not condition:
        raise Usage(message)


def fields(obj, where, required, optional=()):
    require(isinstance(obj, dict) and set(required) <= obj.keys() <= set(required) | set(optional),
            f'{where}: expected fields {", ".join(required)}'
            + (f' (optional: {", ".join(optional)})' if optional else ''))


def records(obj, where):
    require(isinstance(obj, list), f'{where}: expected an array')
    return enumerate(obj, 1)


def label(value, where):
    require(isinstance(value, str) and REDACTED_ID.fullmatch(value), f'{where}: expected a redacted ID or label')
    return value


def nonnegative(value, where):
    require(whole(value) and value <= MAX_RECORD_INTEGER, f'{where}: expected an unsigned 64-bit integer')
    return value


def interval(value, where):
    require(isinstance(value, list) and len(value) == 2 and all(whole(v) and v <= MAX_RECORD_INTEGER for v in value)
            and value[0] <= value[1],
            f'{where}: expected [start, end] in nonnegative seconds')
    return value


def unique(mapping, key, value, where):
    require(key not in mapping or mapping[key] == value, f'{where}: conflicting records for the same identity')
    mapping[key] = value


def task_cases(rows):
    cases = {}
    optional = ('interval', 'owner_interventions', 'owner_attention')
    for i, case in records(rows, 'cases'):
        where = f'cases[{i}]'
        fields(case, where, ('task', 'workload', 'accepted', 'verified', 'coverage'), optional)
        case = {**dict.fromkeys(optional), **case}
        task = label(case['task'], where)
        label(case['workload'], where)
        coverage = case['coverage']
        fields(coverage, where + '.coverage', ('calls', 'outer'))
        require(all(type(v) is bool for v in coverage.values()), f'{where}: coverage requires booleans')
        for key in ('accepted', 'verified'):
            require(case[key] is None or type(case[key]) is bool, f'{where}.{key}: expected a boolean or null')
        if case['interval'] is not None:
            interval(case['interval'], where + '.interval')
        if case['owner_interventions'] is not None:
            nonnegative(case['owner_interventions'], where + '.owner_interventions')
        if case['owner_attention'] is not None:
            for j, span in records(case['owner_attention'], where + '.owner_attention'):
                interval(span, f'{where}.owner_attention[{j}]')
        unique(cases, task, case, where)
    return cases


def sample_counts(raw, surface, where):
    if isinstance(raw, dict) and 'raw_input' in raw:
        require(surface == 'cli:codex', f'{where}: raw_input is for cli:codex')
        fields(raw, where, ('raw_input', 'cached_input', 'cache_write', 'output'), ('reasoning_output',))
        total = nonnegative(raw['raw_input'], where + '.raw_input')
        cached = nonnegative(raw['cached_input'], where + '.cached_input')
        require(cached <= total, f'{where}: cached_input exceeds raw_input')
        counts = counts_of(dict(input=total - cached, cache_read=cached, cache_write=raw['cache_write'], output=raw['output']))
    else:
        fields(raw, where, COUNTS, ('reasoning_output',))
        counts = counts_of(raw)
    require(counts is not None and max(counts.values()) <= MAX_RECORD_INTEGER,
            f'{where}: token counters must be unsigned 64-bit integers')
    if 'reasoning_output' in raw:
        require(nonnegative(raw['reasoning_output'], where + '.reasoning_output') <= counts['output'],
                f'{where}: reasoning_output exceeds output')
    return counts


def task_calls(rows, cases):
    calls, samples = {}, {}
    for i, row in records(rows, 'calls'):
        where = f'calls[{i}]'
        identity = ('task', 'attempt', 'provider', 'call')
        fields(row, where, (*identity, 'surface', 'phase', 'status', 'usage_complete', 'samples'),
               ('kind', 'model', 'interval', 'included_in'))
        key = tuple(label(row[k], where + '.' + k) for k in identity)
        task, *_ = key
        require(task in cases, f'{where}: task is missing from cases')
        meta = {k: v for k, v in row.items() if k != 'samples'}
        meta.setdefault('kind', 'call')
        for k in ('model', 'interval', 'included_in'):
            meta.setdefault(k, None)
        require(meta['kind'] in ('call', 'aggregate'), f'{where}: invalid kind')
        require(meta['status'] in RECORD_STATUSES, f'{where}: invalid status')
        require(type(meta['usage_complete']) is bool, f'{where}: usage_complete requires a boolean')
        for k in ('surface', 'phase', 'model'):
            if k != 'model' or meta[k] is not None:
                label(meta[k], where + '.' + k)
        if meta['interval'] is not None:
            interval(meta['interval'], where + '.interval')
        parent = meta['included_in']
        if parent is not None:
            require(isinstance(parent, list) and len(parent) == 3, f'{where}: included_in needs [attempt, provider, call]')
            for part in parent:
                label(part, where + '.included_in')
        unique(calls, key, meta, where)
        for j, sample in records(row['samples'], where + '.samples'):
            sample_where = f'{where}.samples[{j}]'
            fields(sample, sample_where, ('sequence', 'mode', 'counts'))
            seq = nonnegative(sample['sequence'], sample_where + '.sequence')
            mode = sample['mode']
            require(mode in ('incremental', 'cumulative'), f'{sample_where}: invalid counter mode')
            counts = sample_counts(sample['counts'], row['surface'], sample_where + '.counts')
            unique(samples.setdefault(key, {}), seq, (mode, counts), sample_where)
    for key, call in calls.items():
        call['counts'], complete = call_counts(samples.get(key, {}))
        require(call['counts'] is not None or not call['usage_complete'], 'usage_complete requires a counter sample')
        call['usage_complete'] = call['usage_complete'] and complete
    account_calls(calls)
    return list(calls.values())


def call_counts(samples):
    counts, last, gap = None, -1, False
    for sequence, (mode, sample) in sorted(samples.items()):
        previous = counts or dict.fromkeys(COUNTS, 0)
        if mode == 'cumulative':
            require(all(sample[k] >= previous[k] for k in COUNTS), 'cumulative counter reset within a call')
            counts, gap = sample, False
        else:
            counts = {k: previous[k] + sample[k] for k in COUNTS}
            gap = gap or sequence != last + 1
        last = sequence
    return counts, not gap


def account_calls(calls):
    """Mark the disjoint scopes used in totals and check the declared hierarchy."""
    children, roots = {}, []
    for key, call in calls.items():
        if call['included_in'] is None:
            roots.append(key)
        else:
            parent = (key[0], *call['included_in'])
            require(parent in calls and calls[parent]['kind'] == 'aggregate', 'included_in must name an aggregate in the task')
            children.setdefault(parent, []).append(key)
    order, stack = [], [(key, True) for key in roots]
    while stack:
        key, countable = stack.pop()
        call = calls[key]
        call['uncovered'] = countable and not call['usage_complete']
        order.append((key, countable))
        stack.extend((child, countable and not call['usage_complete']) for child in children.get(key, ()))
    require(len(order) == len(calls), 'included_in contains a cycle')
    subtotals = {}
    for key, countable in reversed(order):
        call = calls[key]
        counts = added = call['counts']
        if key in children:
            known = sum_counts(subtotals[child] for child in children[key])
            if call['usage_complete']:
                require(all(known[k] <= counts[k] for k in COUNTS), 'aggregate has fewer tokens than its breakdown')
            else:
                # The partial aggregate and the later child samples can cover different amounts of the same work.
                observed = counts or known
                counts = {k: max(observed[k], known[k]) for k in COUNTS}
                residual = {k: counts[k] - known[k] for k in COUNTS}
                added = residual if any(residual.values()) else None
        subtotals[key] = counts or dict.fromkeys(COUNTS, 0)
        call['accounted_counts'] = added if countable else None
        call['accounted'] = call['accounted_counts'] is not None


def task_tools(rows, cases):
    tools, sizes = {}, {}
    for i, tool in records(rows, 'tools'):
        where = f'tools[{i}]'
        identity = ('task', 'attempt', 'invocation')
        fields(tool, where, (*identity, 'phase', 'status', 'request_bytes', 'result'))
        key = tuple(label(tool[k], where + '.' + k) for k in identity)
        require(key[0] in cases, f'{where}: task is missing from cases')
        label(tool['phase'], where + '.phase')
        require(tool['status'] in RECORD_STATUSES, f'{where}: invalid status')
        if tool['request_bytes'] is not None:
            nonnegative(tool['request_bytes'], where + '.request_bytes')
        result = tool['result']
        if result is not None:
            fields(result, where + '.result', ('sha256', 'bytes'))
            digest = result['sha256']
            require(isinstance(digest, str) and re.fullmatch(r'[0-9a-f]{64}', digest), f'{where}: invalid SHA-256 digest')
            unique(sizes, digest, nonnegative(result['bytes'], where + '.result.bytes'), where + '.result')
        unique(tools, key, tool, where)
    return list(tools.values())


def union_seconds(spans):
    total = end = 0
    for start, stop in sorted(spans):
        total += max(0, stop - max(start, end))
        end = max(end, stop)
    return total


def sum_counts(parts):
    total = dict.fromkeys(COUNTS, 0)
    for counts in parts:
        for key in COUNTS:
            total[key] += counts[key]
    return total


def usage_by_model(scopes):
    groups = {}
    for call in scopes:
        key = (call['provider'], call['surface'], call['model'])
        groups.setdefault(key, []).append(call['accounted_counts'])
    output = []
    for (provider, surface, model), parts in groups.items():
        known = sum_counts(parts)
        output.append({'provider': provider, 'surface': surface, 'model': model, 'known_counts': known,
                       'known_tokens': harness.total_tokens(known)})
    return output


def task_weights(scopes, verified, complete, unknown_outcomes):
    groups, unweighted = {}, 0
    for call in scopes:
        if call['kind'] == 'aggregate':
            unweighted += 1
            continue
        model = call['model']
        unit, numerator, _ = harness.weigh(call['surface'], model, call['accounted_counts'])
        if unit is None:
            unweighted += 1
            continue
        # Claude weights are relative to each model's own uncached input price.
        reference = harness.claude_priced(model, None) if unit == 'claude_weighted_tokens' else None
        group = groups.setdefault((unit, reference), {'numerator': 0, 'unknown_scopes': 0})
        if numerator is None:
            group['unknown_scopes'] += 1
        else:
            group['numerator'] += numerator
    output = []
    full = complete and not unweighted and not any(group['unknown_scopes'] for group in groups.values())
    for (unit, reference), group in groups.items():
        known = group['numerator'] / harness.WEIGHT_UNITS[unit]
        value = known if full else None
        output.append({'unit': unit, 'reference_model': reference, 'known_value': known, 'value': value,
                       'known_per_verified_result': known / verified if verified else None,
                       'full_per_verified_result': value / verified
                       if value is not None and verified and not unknown_outcomes else None,
                       'unknown_scopes': group['unknown_scopes']})
    return output, unweighted


def tool_usage(tools):
    digests, phases = {}, {}
    for tool in tools:
        phase = tool['phase']
        phases[phase] = phases.get(phase, 0) + 1
        if tool['result'] is not None:
            result = tool['result']
            item = digests.setdefault(result['sha256'], {**result, 'occurrences': 0})
            item['occurrences'] += 1
    duplicates = [{**item, 'repeated_bytes': item['bytes'] * (item['occurrences'] - 1)} for item in digests.values()
                  if item['occurrences'] > 1]
    duplicates.sort(key=lambda item: (-item['repeated_bytes'], item['sha256']))
    return {'observed_invocations': len(tools), 'invocations_by_phase': phases,
            'statuses': {status: sum(t['status'] == status for t in tools) for status in RECORD_STATUSES},
            'known_request_bytes': sum(tool['request_bytes'] or 0 for tool in tools),
            'requests_without_bytes': sum(tool['request_bytes'] is None for tool in tools),
            'known_result_bytes': sum(item['bytes'] * item['occurrences'] for item in digests.values()),
            'results_without_bytes': sum(tool['result'] is None for tool in tools),
            'repeated_result_bytes': sum(item['repeated_bytes'] for item in duplicates),
            'largest_duplicate_results': duplicates[:10]}


def tokens_per_result(tokens, verified):
    if not verified:
        return None
    whole_tokens, remainder = divmod(tokens, verified)
    return tokens / verified if remainder else whole_tokens


def summarize_tasks(cases, calls, tools):
    verified = sum(case['accepted'] is True and case['verified'] is True for case in cases)
    unknown_outcomes = sum(case['accepted'] is not False and case['verified'] is not False
                           and (case['accepted'] is None or case['verified'] is None) for case in cases)
    actual = [call for call in calls if call['kind'] == 'call']
    effective = [call for call in calls if call['accounted'] or call['uncovered']]
    measured = [call for call in effective if call['accounted']]
    known = sum_counts(call['accounted_counts'] for call in measured)
    total = harness.total_tokens(known)
    models = usage_by_model(measured)
    metered = {call['task'] for call in measured}
    call_gaps = sum(not case['coverage']['calls'] for case in cases)
    outer_gaps = sum(not case['coverage']['outer'] for case in cases)
    uncovered = sum(call['uncovered'] for call in effective)
    complete = not (call_gaps or outer_gaps or uncovered)
    weights, unweighted = task_weights(effective, verified, complete, unknown_outcomes)
    call_spans = [call['interval'] for call in actual if call['interval'] is not None]
    case_spans = [case['interval'] for case in cases if case['interval'] is not None]
    elapsed = None
    if cases and len(case_spans) == len(cases):
        spans = case_spans + [call['interval'] for call in calls if call['interval'] is not None]
        elapsed = max(stop for _, stop in spans) - min(start for start, _ in spans)
    attention = [case['owner_attention'] for case in cases]
    interventions = [case['owner_interventions'] for case in cases]
    return {'assigned_cases': len(cases), 'verified_outcomes': verified, 'unknown_outcomes': unknown_outcomes,
            'not_verified_outcomes': len(cases) - verified - unknown_outcomes,
            'unique_calls': len(actual), 'call_statuses': {s: sum(c['status'] == s for c in actual) for s in RECORD_STATUSES},
            'reported_calls': sum(call['usage_complete'] for call in actual), 'accounting_scopes_without_full_counts': uncovered,
            'cases_without_full_call_coverage': call_gaps, 'cases_without_outer_usage': outer_gaps,
            'cases_without_metered_usage': len(cases) - len(metered),
            'known_counts': known, 'known_tokens': total, 'total_tokens': total if complete else None,
            'known_tokens_excluding_cache_reads': total - known['cache_read'],
            'total_tokens_excluding_cache_reads': total - known['cache_read'] if complete else None,
            'known_tokens_per_verified_result': tokens_per_result(total, verified),
            'full_tokens_per_verified_result': tokens_per_result(total, verified) if complete and not unknown_outcomes else None,
            'known_tokens_by_model': models, 'weights_by_unit': weights,
            'unweighted_scopes': unweighted, 'whole_task_usage_complete': complete,
            'comparison_ready': bool(complete and verified and not unknown_outcomes and not unweighted
                                     and len(metered) == len(cases) and len(models) == len(weights) == 1
                                     and weights[0]['unknown_scopes'] == 0),
            'elapsed_seconds': elapsed,
            'calls_without_interval': len(actual) - len(call_spans), 'active_union_seconds': union_seconds(call_spans),
            'summed_call_seconds': sum(stop - start for start, stop in call_spans),
            'owner_attention_seconds': None if None in attention else union_seconds(s for spans in attention for s in spans),
            'owner_interventions': None if None in interventions else sum(interventions),
            'tools': tool_usage(tools)}


def task_usage_report(doc, summary_only=False):
    fields(doc, 'task usage', ('schema_version', 'cases', 'calls', 'tools'))
    require(whole(doc['schema_version']) and doc['schema_version'] == 1, 'task usage: unsupported schema version')
    cases = task_cases(doc['cases'])
    calls = task_calls(doc['calls'], cases)
    tools = task_tools(doc['tools'], cases)
    report = {'schema_version': 1, 'summary': summarize_tasks(list(cases.values()), calls, tools)}
    if summary_only:
        return report
    workloads, by_task, tools_by_task = {}, {}, {}
    for case in cases.values():
        workloads.setdefault(case['workload'], []).append(case)
    for call in calls:
        by_task.setdefault(call['task'], []).append(call)
    for tool in tools:
        tools_by_task.setdefault(tool['task'], []).append(tool)

    def summary(group):
        return summarize_tasks(group, [c for case in group for c in by_task.get(case['task'], ())],
                               [t for case in group for t in tools_by_task.get(case['task'], ())])

    report['workloads'] = {name: summary(group) for name, group in workloads.items()}
    report['cases'] = [{**case, 'summary': summary([case]), 'calls': by_task.get(task, [])} for task, case in cases.items()]
    return report


def task_usage(args):
    def object_from_pairs(pairs):
        obj = dict(pairs)
        require(len(obj) == len(pairs), 'duplicate JSON object key')
        return obj

    try:
        source = json.loads(Path(args.records).read_text(encoding='utf-8'), object_pairs_hook=object_from_pairs)
    except OSError as e:
        raise Usage(f'cannot read task usage records: {e.strerror or e}') from e
    except (ValueError, RecursionError) as e:
        raise Usage('task usage records must be valid UTF-8 JSON') from e
    doc = task_usage_report(source, args.summary_only)
    print(json.dumps(doc, separators=(',', ':')) if args.summary_only else json.dumps(doc, indent=2))


def main(argv=None):
    parser = argparse.ArgumentParser(prog='ledger.py', description='Offline usage ledger: tokens, weights (W) and context split. '
                                                                    'Reads files only; no model calls.')
    sub = parser.add_subparsers(dest='command', required=True)
    r = sub.add_parser('report', help='group usage.jsonl by agent, surface, model and time window')
    r.add_argument('--state', help='the Ringo state folder (default $RINGO_RELEASE_HOME or ~/.local/share/ringo)')
    r.add_argument('--usage', help='a usage.jsonl file (default <state>/usage.jsonl)')
    r.add_argument('--window', action='append', help='Nh, Nd or all; repeatable (default 24h 7d all)')
    r.add_argument('--now', type=float, help='the time to measure windows from, in epoch seconds (default: now)')
    r.add_argument('--no-traces', action='store_true', help='keep pipeline rows whole instead of expanding them from their traces')
    r.add_argument('--trace', action='append', help='a pipeline trace folder, or a folder of them; adds its attempts')
    r.add_argument('--json', action='store_true')
    a = sub.add_parser('attribute', help="split each model call's context into fixed, carry and growth from events.jsonl")
    a.add_argument('--state', help='the Ringo state folder (default $RINGO_RELEASE_HOME or ~/.local/share/ringo)')
    a.add_argument('--shell', help='the shell state folder (default <state>/shell)')
    a.add_argument('--agent', choices=['codex', 'claude'])
    a.add_argument('--base', type=positive_int, help="the agent's fixed base in tokens (default: the median ctx_base in usage.jsonl)")
    a.add_argument('--json', action='store_true')
    b = sub.add_parser('base', help="each CLI version's fixed base (first-call input tokens) and how it changed")
    b.add_argument('--state', help='the Ringo state folder (default $RINGO_RELEASE_HOME or ~/.local/share/ringo)')
    b.add_argument('--usage', help='a usage.jsonl file (default <state>/usage.jsonl)')
    b.add_argument('--max-rise', type=float, help='exit 1 when the newest version\'s base rose more than this many percent')
    b.add_argument('--json', action='store_true')
    t = sub.add_parser('task-usage', help='report per-outcome usage from explicitly supplied redacted records as JSON')
    t.add_argument('--records', required=True, help='a redacted task usage JSON file')
    t.add_argument('--summary-only', action='store_true', help='emit just the overall summary as compact JSON')
    try:
        args = parser.parse_args(argv)
        if args.command == 'base':
            return base(args)
        {'report': report, 'attribute': attribute, 'task-usage': task_usage}[args.command](args)
    except Usage as e:
        print(f'ledger.py: {e}', file=sys.stderr)
        return 2
    return 0


if __name__ == '__main__':
    sys.exit(main())

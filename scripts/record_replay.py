#!/usr/bin/env python3
"""Replay recorded sessions through Ringo's handoff record, offline, and measure what a fresh agent would be missing.

No model call. A recorded session shows what its agent needed from earlier turns: a specific term (a path, an
identifier, a number) it used in a turn before anything in that turn, the owner's message or a tool result, had shown
it. That term was *drawn* from the conversation. At every owner turn this script asks the real record builder (the
`recordrun` binary) for the record a fresh agent would be sent there, and counts the drawn terms the record holds.

  convert   transcripts (Claude Code, Codex) -> sessions, one JSON file each
  fit       fit the term weights of `cli/src/record_select.rs` on the dev split
  score     recall of drawn terms per arm at equal bytes, with a bootstrap over sessions

Sessions hold private text. Keep them, and every per-session output, outside this checkout; `score` prints aggregates.
"""
import argparse
import functools
import hashlib
import json
import math
import random
import re
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

INJECTED = re.compile(r'<(system-reminder|task-notification|local-command-\w+|command-\w+|environment_context|'
                      r'user_instructions|INSTRUCTIONS|recommended_plugins|turn_aborted)\b.*?(</\1>|\Z)', re.S)
NOT_OWNER = ('# AGENTS.md', 'Caveat: The messages below', '[Request interrupted', 'This session is being continued')


def owner_text(text):
    """What the owner typed in a user message, or '' when the program put it there."""
    text = INJECTED.sub('', text).strip()
    return '' if text.startswith(NOT_OWNER) else text


def parts(content, kinds):
    if isinstance(content, str):
        return content
    return '\n'.join(str(b.get('text', '')) for b in content or [] if isinstance(b, dict) and b.get('type') in kinds)


def result_text(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(result_text(b.get('text', '')) if isinstance(b, dict) else str(b) for b in content)
    return '' if content is None else json.dumps(content)


class Builder:
    """Turns as Ringo's shell would have kept them, and the event order the drawn terms are read from."""

    def __init__(self, agent):
        self.agent, self.turns, self.calls = agent, [], {}

    def owner(self, text):
        if text:
            self.turns.append({'agent': self.agent, 'owner': text, 'reply': '', 'steps': [], 'touched': [], 'read': [],
                               'commands': [], 'said': [], 'events': []})

    def said(self, text):
        if self.turns and text.strip():
            turn = self.turns[-1]
            if turn['reply']:
                turn['said'].append(turn['reply'])  # said on the way: only the last message is the reply Ringo keeps
            turn['reply'] = text
            turn['events'].append(['use', text])

    def call(self, key, steps, uses, touched=(), read=(), commands=()):
        """A tool call. `steps` is what the shell lists for it: nothing for one that only looked at files."""
        if not self.turns:
            return
        turn = self.turns[-1]
        self.calls[key] = (turn, len(turn['steps']), steps, commands)
        # A missing result must not turn a pending "$ ..." into a successful command at replay.
        turn['steps'].extend(f'◌ {step}' if commands else step for step in steps)
        turn['events'].append(['use', uses])
        for name, values in (('touched', touched), ('read', read)):
            turn[name].extend(v for v in values if v and v not in turn[name])

    def result(self, key, text, failed, why=''):
        if key in self.calls:
            turn, at, steps, commands = self.calls.pop(key)
            count = len(steps)
            turn['steps'][at:at + count] = steps
            if not failed:
                turn['commands'].extend(commands)
            if failed and count:
                turn['steps'][at + count - 1] = f"✗ {turn['steps'][at + count - 1]} · {why or 'failed'}"
        if self.turns:
            self.turns[-1]['events'].append(['seen', text])


def short(text, n):
    text = ' '.join(text.split())
    return text if len(text) <= n else text[:n - 1] + '…'


def claude_events(lines, build):
    for m in lines:
        if m.get('isSidechain') or m.get('isMeta') or m.get('isCompactSummary') or m.get('parent_tool_use_id'):
            continue
        content = (m.get('message') or {}).get('content')
        if m.get('type') == 'user':
            blocks = content if isinstance(content, list) else []
            results = [b for b in blocks if isinstance(b, dict) and b.get('type') == 'tool_result']
            for b in results:
                text = result_text(b.get('content'))
                exit_code = re.match(r'Exit code (\d+)', text)
                build.result(b.get('tool_use_id'), text, bool(b.get('is_error')),
                             f'exit {exit_code[1]}' if exit_code else short(text, 60))
            if not results:
                build.owner(owner_text(parts(content, ('text',))))
        elif m.get('type') == 'assistant':
            for b in content or []:
                if b.get('type') == 'text':
                    build.said(b['text'])
                elif b.get('type') == 'tool_use':
                    name, given = b.get('name', ''), b.get('input') or {}
                    path = given.get('file_path') or given.get('notebook_path') or ''
                    step = f"{name} {short(str(given.get('query') or given.get('url') or ''), 120)}"
                    if name == 'Bash':
                        step = short(given.get('description') or '', 120) or f"$ {short(given.get('command', ''), 300)}"
                    elif path:
                        step = f"{name} {path.rsplit('/', 1)[-1]}"
                    looked = name in ('Read', 'NotebookRead', 'Grep', 'Glob', 'LS')
                    edits = name in ('Edit', 'Write', 'MultiEdit', 'NotebookEdit')
                    build.call(b.get('id'), [] if looked else [step.strip()], json.dumps(given, ensure_ascii=False),
                               touched=[path] if edits else [], read=[path] if name == 'Read' else [],
                               commands=[given['command']] if name == 'Bash' and given.get('command') else [])


COMMAND = re.compile(r'''(?:\bcmd["']?\s*:|\))\s*\(?("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`(?:[^`\\]|\\.)*`)''')


def codex_commands(code):
    """The shell commands in a Codex tool call, which is a line of JavaScript or JSON around them."""
    out = []
    for quoted in COMMAND.findall(code):
        out.append(re.sub(r'\\(.)', lambda m: {'n': '\n', 't': '\t'}.get(m[1], m[1]), quoted[1:-1]))
    return out


LOOKS = re.compile(r'(sed -n|cat|head|tail|nl|rg|grep|ls|find|pwd|wc)\b')


def codex_call(name, code):
    """What Codex's own events make of a call: a command that only looks is no step, just the files it read."""
    steps, commands, read = [], [], []
    for command in codex_commands(code):
        pieces = [p.strip() for p in re.split(r'&&|\|\||[;|\n]', command) if p.strip()]
        if pieces and all(LOOKS.match(p) for p in pieces):
            read.extend(p.split()[-1].strip('"\'') for p in pieces if re.match(r'sed|cat|head|tail|nl', p))
        else:
            steps.append(f'$ {short(command, 300)}')
            commands.append(command)
    if not steps and not read:
        steps.append(f'{name} {short(code, 120)}')
    return steps, commands, read


def codex_events(lines, build):
    for m in lines:
        p = m.get('payload') or {}
        if m.get('type') != 'response_item':
            continue
        if p.get('type') == 'message' and p.get('role') == 'user':
            build.owner(owner_text(parts(p.get('content'), ('input_text', 'text'))))
        elif p.get('type') == 'message' and p.get('role') == 'assistant':
            build.said(parts(p.get('content'), ('output_text', 'text')))
        elif p.get('type') in ('custom_tool_call', 'function_call'):
            given = p.get('input') or p.get('arguments') or ''
            steps, commands, read = codex_call(p.get('name', ''), given)
            build.call(p.get('call_id'), steps, given, read=read, commands=commands)
        elif p.get('type') in ('custom_tool_call_output', 'function_call_output'):
            text = result_text(p.get('output'))
            code = re.search(r'(?:exit(?:ed)?(?: with)? code:?|"exit_code":)\s*(\d+)', text)
            build.result(p.get('call_id'), text, bool(code and code[1] != '0'), f'exit {code[1]}' if code else '')


def read_lines(path):
    out = []
    for line in Path(path).read_text(encoding='utf-8', errors='replace').split('\n'):
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict):
            out.append(row)
    return out


def convert_one(path):
    rows = read_lines(path)
    codex = any(r.get('type') == 'response_item' for r in rows)
    build = Builder('codex' if codex else 'claude')
    (codex_events if codex else claude_events)(rows, build)
    return build.turns


def split_of(name):
    return 'dev' if hashlib.sha256(name.encode()).digest()[0] % 2 else 'test'


def groups(sessions):
    """name -> the first name of its group. Sessions with an owner message in common (a scenario run twice, a
    conversation resumed in a new file) are one sample: they fall in one split and count once."""
    first = {name: name for name in sessions}

    def root(name):
        while first[name] != name:
            name = first[name]
        return name

    said = {}
    for name in sorted(sessions):
        for turn in sessions[name]:
            message = turn['owner'][:200]
            if len(message) > 25:
                a, b = sorted((root(name), root(said.setdefault(message, name))))
                first[b] = a
    return {name: root(name) for name in sessions}


def cmd_convert(a):
    out = Path(a.out)
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    kept = {}
    paths = [p for root in a.transcripts for p in sorted(Path(root).expanduser().rglob('*.jsonl'))]
    with ThreadPoolExecutor(6) as pool:
        for path, turns in zip(paths, pool.map(convert_one, paths)):
            if len(turns) < a.min_turns:
                continue
            kept[hashlib.sha256(str(path).encode()).hexdigest()[:12]] = turns
    group = groups(kept)
    for name, turns in kept.items():
        row = {'name': name, 'group': group[name], 'split': split_of(group[name]), 'turns': turns}
        # Transcripts contain raw commands and tool output. Publish a private file atomically,
        # even on a rerun into an existing directory with a permissive umask.
        with tempfile.TemporaryDirectory(dir=out) as staging:
            temp = Path(staging) / 'session'
            temp.touch(mode=0o600)
            temp.write_text(json.dumps(row, ensure_ascii=False), encoding='utf-8')
            temp.replace(out / f'{name}.json')
    print(json.dumps({'files': len(paths), 'sessions': len(kept), 'groups': len(set(group.values()))}))


# ---------------------------------------------------------------- terms

# The same definition as `terms` in cli/src/record_select.rs; tests/test_record_replay.py and the Rust tests hold both to
# one list of examples.
TOKEN = re.compile(r'[A-Za-z0-9_][A-Za-z0-9_./:@#%+-]*')


def specific(token):
    """A term that names one thing: a path, an identifier, a version, a longer number. Not an ordinary word."""
    if len(token) < 3 or len(token) > 120:
        return False
    digits = sum(c.isdigit() for c in token)
    if digits == len(token):
        return digits >= 3
    if digits or '_' in token or '/' in token or '::' in token:
        return True
    if re.search(r'[a-z][A-Z]', token):
        return True
    return bool(re.search(r'[A-Za-z0-9]\.[A-Za-z0-9]', token)) or token.count('-') >= 2


@functools.lru_cache(maxsize=200_000)
def terms(text):
    out = set()
    for token in TOKEN.findall(text):
        token = token.strip('.:/@#%+-')
        if specific(token):
            out.add(token.lower())
            tail = token.rsplit('/', 1)[-1]
            if tail != token and specific(tail):
                out.add(tail.lower())
    return frozenset(out)


def drawn_terms(turns, at):
    """(terms the agent drew from turns before `at` during turn `at`, the same for every turn after it)."""
    archive = set()
    for t in turns[:at]:
        archive |= terms(t['owner'])
        for _, text in t['events']:
            archive |= terms(text)
    seen, now, later = set(), set(), set()
    for i, t in enumerate(turns[at:]):
        seen |= terms(t['owner'])
        for kind, text in t['events']:
            found = terms(text)
            if kind == 'use':
                (later if i else now).update((found & archive) - seen)
            seen |= found
    return now, later


# Two measures the picking does not aim at, to see what a gain in terms costs elsewhere.

@functools.lru_cache(maxsize=50_000)
def words(text):
    return frozenset(w for w in re.findall(r'[a-z]+', text.lower()) if len(w) >= 5)


def common_words(sessions):
    """Words said in more than a quarter of the independent sessions: they are not about any one of them."""
    count, by = {}, {}
    for s in sessions:
        said = by.setdefault(s['group'], set())
        for t in s['turns']:
            said |= words(t['owner']) | words(t['reply'])
    for said in by.values():
        for w in said:
            count[w] = count.get(w, 0) + 1
    return {w for w, n in count.items() if n > len(by) / 4}


def drawn_words(turns, at, common):
    """The ordinary words of the reply at turn `at` that only earlier turns had said."""
    turn = turns[at]
    archive = set()
    for t in turns[:at]:
        archive |= words(t['owner']) | words(t['reply'])
    seen = set(words(turn['owner']))
    for kind, text in turn['events']:
        if kind == 'seen':
            seen |= words(text)
    return (words(turn['reply']) & archive) - seen - common


def owner_sentences(turns):
    """What the owner typed, a sentence each. A message over 1,000 characters is mostly pasted (a log, a document), and
    so is a line that is not prose; neither counts."""
    out = set()
    for t in turns:
        for line in t['owner'].splitlines() if len(t['owner']) <= 1000 else ():
            for piece in re.split(r'(?<=[.!?])\s+', line.strip()):
                letters = sum(c.isalpha() or c == ' ' for c in piece)
                if 3 <= len(piece.split()) and len(piece) <= 300 and letters >= .8 * len(piece):
                    out.add(' '.join(piece.split()))
    return out


# ---------------------------------------------------------------- replay

def replay(binary, session, budgets, arms, features=False, commands=True):
    """Ask the real builder for the record before every turn from the fourth on."""
    keep = ('agent', 'owner', 'reply', 'steps', 'touched', 'read') + (('commands',) if commands else ())
    job = {'turns': [{k: t[k] for k in keep} for t in session['turns']], 'budgets': budgets, 'arms': arms,
           'features': features}
    done = subprocess.run([binary], input=json.dumps(job), capture_output=True, encoding='utf-8', timeout=600)
    if done.returncode:
        raise SystemExit(f"recordrun failed on {session['name']}: {done.stderr[-400:]}")
    return [json.loads(line) for line in done.stdout.split('\n') if line]


def load(folder, split):
    rows = [json.loads(p.read_text(encoding='utf-8')) for p in sorted(Path(folder).glob('*.json'))]
    return [r for r in rows if split == 'all' or r['split'] == split]


def mean(xs):
    return sum(xs) / len(xs) if xs else float('nan')


def by_group(pairs):
    """[(group, value)] -> one mean per group."""
    out = {}
    for group, value in pairs:
        out.setdefault(group, []).append(value)
    return [mean(v) for v in out.values()]


def interval(per_group, reps=2000, seed=7):
    """95% interval of the mean, resampling whole groups (turns in one session are not independent)."""
    rng = random.Random(seed)
    n = len(per_group)
    boots = sorted(mean([per_group[rng.randrange(n)] for _ in range(n)]) for _ in range(reps))
    return boots[int(reps * .025)], boots[int(reps * .975)]


METRICS = ('now', 'later', 'words', 'owner')


def score_session(binary, session, budgets, arms, common, commands=True):
    """arm -> budget -> metric -> [one share per boundary], from boundaries where a cut happened."""
    out, wanted, whole = {}, {}, {}
    rows = replay(binary, session, budgets, arms, commands=commands)
    for row in rows:
        if row['whole']:
            whole[row['at'], row['arm']] = row['whole']
    turns = session['turns']
    for at in {row['at'] for row in rows}:
        now, later = drawn_terms(turns, at)
        wanted[at] = {'now': now, 'later': later - now, 'words': drawn_words(turns, at, common),
                      'owner': owner_sentences(turns[:at])}
    for row in rows:
        cell = out.setdefault(row['arm'], {}).setdefault(row['budget'], {})
        cell.setdefault('bytes', []).append(len(row['text'].encode()) + row['notice_bytes'])
        cell.setdefault('micros', []).append(row['micros'])
        flat = ' '.join(row['text'].split())
        held = {'now': terms(row['text']), 'words': words(row['text'])}
        held['later'] = held['now']
        archive = whole[row['at'], row['arm']]
        for name, want in wanted[row['at']].items():
            if not want:
                continue
            have = {w for w in want if w in flat} if name == 'owner' else want & held[name]
            cell.setdefault(name, []).append(len(have) / len(want))
            # Commands in a selected archive cannot raise the baseline's ceiling.
            if name == 'owner':
                ceiling = 1.0
            else:
                most = words(archive) if name == 'words' else terms(archive)
                ceiling = len(want & most) / len(want)
            cell.setdefault(name + '_max', []).append(ceiling)
    return out


def cmd_score(a):
    everything = load(a.sessions, 'all')
    sessions = [s for s in everything if a.split in ('all', s['split'])]
    common = common_words([s for s in everything if s['split'] == 'dev'])  # the held-out half sets nothing
    budgets = [int(b) for b in a.budgets.split(',')]
    arms = a.arms.split(',')
    base = arms[0]
    with ThreadPoolExecutor(a.jobs) as pool:
        scored = list(zip([s['group'] for s in sessions], pool.map(
            lambda s: score_session(a.binary, s, budgets, arms, common, not a.no_commands), sessions)))
    report = {'split': a.split, 'sessions': len(sessions), 'groups': len({g for g, _ in scored}), 'budgets': {}}
    for budget in budgets:
        block = report['budgets'][budget] = {}
        for arm in arms:
            cells = [(g, s[arm][budget]) for g, s in scored if budget in s.get(arm, {})]
            if not cells:
                continue
            block[arm] = {'bytes': round(mean(by_group((g, mean(c['bytes'])) for g, c in cells))),
                          'slowest_ms': round(max(max(c['micros']) for _, c in cells) / 1000, 1)}
            for name in METRICS:
                have = [(g, c) for g, c in cells if c.get(name)]
                got = by_group((g, mean(c[name])) for g, c in have)
                block[arm][name] = {'recall': round(mean(got), 4), 'groups': len(got),
                                    'boundaries': sum(len(c[name]) for _, c in have),
                                    'ceiling': round(mean(by_group((g, mean(c[name + '_max'])) for g, c in have)), 4)}
                if arm == base:
                    continue
                diffs = by_group((g, mean(s[arm][budget][name]) - mean(s[base][budget][name])) for g, s in scored
                                 if s.get(arm, {}).get(budget, {}).get(name))
                low, high = interval(diffs)
                block[arm][name][f'minus_{base}'] = [round(x, 4) for x in (mean(diffs), low, high)]
                block[arm][name]['better_worse'] = [sum(d > 0 for d in diffs), sum(d < 0 for d in diffs)]
    if a.json:
        print(json.dumps(report, indent=1))
        return
    print(f"{a.split}: {report['sessions']} sessions, {report['groups']} independent")
    for budget, block in report['budgets'].items():
        for arm, got in block.items():
            print(f"{budget:>6} {arm:<14} {got['bytes']:>6} B {got['slowest_ms']:>6} ms ", end='')
            for name in METRICS:
                cell, diff = got[name], got[name].get(f'minus_{base}')
                print(f" {name} {100 * cell['recall']:4.1f}/{100 * cell['ceiling']:3.0f}" + (
                    f" {100 * diff[0]:+5.1f} [{100 * diff[1]:+.0f},{100 * diff[2]:+.0f}] "
                    f"{cell['better_worse'][0]}-{cell['better_worse'][1]}" if diff else ' ' * 19), end=' ')
            print()


# ---------------------------------------------------------------- fit

def fit_logistic(rows, width, ridge=1.0, rounds=25):
    """Weighted logistic regression by Newton's method, standard library only. rows: (features, label, weight)."""
    beta = [0.0] * width
    for _ in range(rounds):
        grad = [-ridge * b if i else 0.0 for i, b in enumerate(beta)]
        hess = [[(ridge if i == j and i else 0.0) for j in range(width)] for i in range(width)]
        for x, y, w in rows:
            z = sum(b * v for b, v in zip(beta, x))
            p = 1 / (1 + math.exp(-max(-30, min(30, z))))
            r, s = w * (y - p), w * p * (1 - p)
            live = [i for i, v in enumerate(x) if v]
            for i in live:
                grad[i] += r * x[i]
                for j in live:
                    hess[i][j] += s * x[i] * x[j]
        step = solve(hess, grad)
        beta = [b + d for b, d in zip(beta, step)]
        if max(abs(d) for d in step) < 1e-6:
            break
    return beta


def solve(m, v):
    n = len(v)
    a = [row[:] + [v[i]] for i, row in enumerate(m)]
    for i in range(n):
        pivot = max(range(i, n), key=lambda r: abs(a[r][i]))
        a[i], a[pivot] = a[pivot], a[i]
        if abs(a[i][i]) < 1e-12:
            a[i][i] = 1e-12
        for r in range(n):
            if r != i:
                f = a[r][i] / a[i][i]
                a[r] = [x - f * y for x, y in zip(a[r], a[i])]
    return [a[i][n] / a[i][i] for i in range(n)]


def feature_rows(binary, session, common, most=20_000):
    """{'terms': [(features, needed, 1)], 'words': [...]}: every term known at each boundary, and whether an agent went
    back to it from there on."""
    rows = {'terms': [], 'words': []}
    turns = session['turns']
    for row in replay(binary, session, [], [], features=True):
        at = row['at']
        now, later = drawn_terms(turns, at)
        needed = now | later
        spoken = set().union(*(drawn_words(turns, k, common) for k in range(at, len(turns))))
        for term, x in row['terms'].items():
            if not term.startswith(' '):
                rows['terms'].append(([1] + x, int(term in needed)))
            elif len(term) > 5 and term[1:] not in common:
                rows['words'].append(([1] + x, int(term[1:] in spoken)))
    return {k: random.Random(3).sample(v, most) if len(v) > most else v for k, v in rows.items()}


def cmd_fit(a):
    everything = load(a.sessions, 'all')
    common = common_words([s for s in everything if s['split'] == 'dev'])  # the held-out half sets nothing
    sessions = [s for s in everything if s['split'] == 'dev']
    with ThreadPoolExecutor(a.jobs) as pool:
        got = list(pool.map(lambda s: feature_rows(a.binary, s, common), sessions))
    names = json.loads(subprocess.run([a.binary, '--names'], capture_output=True, encoding='utf-8', check=True).stdout)
    size = {}
    for s in sessions:
        size[s['group']] = size.get(s['group'], 0) + 1
    for kind in ('terms', 'words'):
        # every independent session weighs the same, however long it is
        rows = [(x, y, 1000 / len(r[kind]) / size[s['group']]) for s, r in zip(sessions, got) for x, y in r[kind]]
        beta = [round(100 * b) for b in fit_logistic(rows, 1 + len(names))]
        print(f"{kind}: {len(rows)} seen, {sum(y for _, y, _ in rows)} needed\n  base: {beta[0]},\n  "
              f"features: {beta[1:]},\n  {dict(zip(names, beta[1:]))}")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest='cmd', required=True)
    c = sub.add_parser('convert')
    c.add_argument('transcripts', nargs='+')
    c.add_argument('--out', required=True)
    c.add_argument('--min-turns', type=int, default=4)
    for name in ('fit', 'score'):
        s = sub.add_parser(name)
        s.add_argument('--sessions', required=True)
        s.add_argument('--binary', required=True)
        s.add_argument('--jobs', type=int, default=6)
        if name == 'score':
            s.add_argument('--split', choices=('dev', 'test', 'all'), default='dev')
            s.add_argument('--budgets', default='8000,16000,32000,60000')
            s.add_argument('--arms', default='recent,select')
            s.add_argument('--no-commands', action='store_true',
                           help='omit separately captured commands, retaining the original step summaries')
            s.add_argument('--json', action='store_true')
    a = p.parse_args()
    {'convert': cmd_convert, 'fit': cmd_fit, 'score': cmd_score}[a.cmd](a)


if __name__ == '__main__':
    sys.exit(main())

"""Handoff bench: a cheap, hard benchmark for what an agent does after Ringo starts it fresh.

A long session is replayed through the real `Session` (the `scenariorun` binary) with a scripted
stand-in agent, so building it costs no model call. Then Ringo starts the agent fresh (`start_over`,
what `/compact` does) and the owner sends one last message. What that fresh agent is sent is the
thing under test: Ringo's handoff record, plus any turn-policy instruction.

Two layers:
- `build` (no model call): the exact text each arm's fresh agent receives, and which of the facts the
  owner gave only in conversation survive into it.
- `run` (live, budgeted): one agent turn per trial on a copy of the task's folder, graded by the
  task's hidden check. One turn per trial, not a replayed session, is what keeps it cheap.

See docs/evaluation/HANDOFF-BENCH.md.

Commands:
  build --tasks DIR --arms FILE --out DIR [--ids a,b]
  run   --tasks DIR --built DIR --runs DIR --agent claude|codex|gemini --budget-usd N --trial-usd N
        [--reps N] [--ids a,b] [--arms a,b] [--model M] [--effort E] [--timeout S]
  report --runs DIR [--json]
  verify --tasks DIR [--ids a,b]       each check fails on the untouched folder and passes on the solution
"""
import argparse
import hashlib
import json
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EXE = '.exe' if os.name == 'nt' else ''
FIXED_IDENTITY = {'GIT_AUTHOR_NAME': 'dev', 'GIT_AUTHOR_EMAIL': 'dev@example.invalid',
                  'GIT_COMMITTER_NAME': 'dev', 'GIT_COMMITTER_EMAIL': 'dev@example.invalid',
                  'GIT_AUTHOR_DATE': '2026-01-05T09:00:00Z', 'GIT_COMMITTER_DATE': '2026-01-05T09:00:00Z'}
SCRUB = ('RINGO_CHILD', 'RINGO_HOME', 'CODEX_HOME', 'RINGO_CONTEXT', 'RINGO_PROMPT_MAX_BYTES',
         'CLAUDE_CONFIG_DIR')
# Candidate-visible names never say what is measured (docs/evaluation/HANDOFF-BENCH.md, blinding).
LEAKY = re.compile(r'bench|eval|judge|experiment|rubric|score|candidate|arena|hidden.?test|probe', re.I)

# The stand-in agent: Codex's app-server protocol, one turn per launch, replaying a scripted reply.
FAKE = r'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
script = json.loads(Path(os.environ['HB_SCRIPT']).read_text())
log = Path(os.environ['HB_REQUESTS'])
sys.stdin.readline(); sys.stdin.readline()
thread = json.loads(sys.stdin.readline())
print(json.dumps({'id': 1, 'result': {}}), flush=True)
n = len(log.read_text().splitlines()) if log.exists() else 0
tid = thread['params'].get('threadId') or 'thread-%d' % (n + 1)
print(json.dumps({'id': 2, 'result': {'thread': {'id': tid}}}), flush=True)
turn = json.loads(sys.stdin.readline())
with log.open('a') as f:
    f.write(json.dumps({'thread': thread, 'turn': turn}) + '\n')
step = script[n] if n < len(script) else {'reply': 'Understood.', 'steps': []}
def emit(method, params):
    print(json.dumps({'method': method, 'params': params}), flush=True)
for i, s in enumerate(step['steps']):
    item = {'type': 'commandExecution', 'id': 'c%d' % i, 'command': s[0], 'exitCode': s[1], 'status': 'completed'}
    if len(s) > 2:
        item['commandActions'] = [{'type': 'read', 'name': s[2], 'path': s[2]}]
    emit('item/completed', {'threadId': tid, 'item': item})
emit('item/completed', {'threadId': tid, 'item': {'type': 'agentMessage', 'text': step['reply']}})
emit('thread/tokenUsage/updated', {'threadId': tid, 'tokenUsage': {
    'total': {'inputTokens': 1000, 'cachedInputTokens': 0, 'outputTokens': 50},
    'last': {'inputTokens': 1000, 'outputTokens': 50}}})
emit('turn/completed', {'threadId': tid, 'turn': {'status': 'completed'}})
'''


def die(msg):
    raise SystemExit(f'handoffbench: {msg}')


def sha256(data):
    return hashlib.sha256(data if isinstance(data, bytes) else data.encode()).hexdigest()


# ---------------------------------------------------------------- tasks

def load_tasks(root, ids=None):
    root = Path(root)
    tasks = []
    for d in sorted(p for p in root.iterdir() if (p / 'task.json').is_file()):
        t = json.loads((d / 'task.json').read_text())
        t['dir'] = d
        if t['id'] != d.name:
            die(f'{d}: id {t["id"]!r} must match its folder')
        if LEAKY.search(t['workdir']):
            die(f'{t["id"]}: workdir {t["workdir"]!r} names what is measured')
        for need in ('repo', 'check.py'):
            if not (d / need).exists():
                die(f'{t["id"]}: missing {need}')
        tasks.append(t)
    if ids:
        want = set(ids.split(','))
        tasks = [t for t in tasks if t['id'] in want]
        if {t['id'] for t in tasks} != want:
            die(f'unknown task ids: {sorted(want - {t["id"] for t in tasks})}')
    if not tasks:
        die(f'no tasks in {root}')
    return tasks


def filler(task, n, rng):
    """A turn the owner spends on something else: pasted output and a question about it. Deterministic.

    Long sessions are mostly this. It is what pushes the turns that matter out of the inline record."""
    files = task['filler']['files']
    tests = task['filler']['tests']
    f = rng.choice(files)
    kind = rng.randrange(4)
    lines = []
    if kind == 0:
        for _ in range(rng.randint(26, 40)):
            t = rng.choice(tests)
            status = rng.choice(['PASSED', 'PASSED', 'PASSED', 'FAILED', 'ERROR'])
            lines.append(f'{f.replace(".py", "")}_test.py::{t}[case{rng.randint(0, 40)}] {status}'
                         f'{" " * rng.randint(1, 8)}[{rng.randint(1, 99):>3}%]')
        lines.append(f'==== {rng.randint(2, 9)} failed, {rng.randint(30, 90)} passed in {rng.uniform(0.4, 9):.2f}s ====')
        ask = rng.choice(['Ran the suite on my laptop, output below. Are any of these the flaky ones from before?',
                          'CI again. Paste below. Anything here we have not seen already?',
                          'This is from the nightly job. Which of these failures are real?'])
    elif kind == 1:
        for _ in range(rng.randint(16, 26)):
            lines.append(f'  File "/srv/app/{rng.choice(files)}", line {rng.randint(10, 400)}, in '
                         f'{rng.choice(tests).replace("test_", "")}')
            lines.append(f'    {rng.choice(["return self._cache[key]", "value = parse(row)", "yield from batch", "raise ValueError(msg)", "conn.execute(stmt, args)"])}')
        lines.append(f'{rng.choice(["KeyError", "ValueError", "TimeoutError", "OSError"])}: '
                     f'{rng.choice(["upstream closed", "missing field", "deadline exceeded", "bad header"])}')
        ask = rng.choice(['Saw this traceback in staging logs overnight. Related to what we are doing or a separate issue?',
                          'Got this from the on-call channel. Can you tell where it comes from?'])
    elif kind == 2:
        for i in range(rng.randint(22, 34)):
            lines.append(f'2026-03-{rng.randint(1, 28):02d}T{rng.randint(0, 23):02d}:{rng.randint(0, 59):02d}:'
                         f'{rng.randint(0, 59):02d}Z {rng.choice(["INFO", "INFO", "WARN", "DEBUG"])} '
                         f'{rng.choice(["worker", "scheduler", "api", "sync"])}[{rng.randint(100, 999)}] '
                         f'{rng.choice(["batch done", "retrying", "slow query", "cache miss", "lease renewed", "queue depth high"])} '
                         f'id={rng.randint(10000, 99999)} ms={rng.randint(1, 4000)}')
        ask = rng.choice(['Here is an hour of the worker log. Is the slowness from our code or the database?',
                          'Logs from the sync job, pasted. Does anything look off to you?'])
    else:
        for i in range(rng.randint(24, 36)):
            lines.append(f'{rng.choice(files)}:{rng.randint(1, 300)}:{rng.randint(1, 80)}: '
                         f'{rng.choice(["E501 line too long", "W291 trailing whitespace", "F401 imported but unused", "C901 too complex", "E203 whitespace before"])}')
        ask = rng.choice(['Linter output from the pre-commit hook. Which of these should we care about?',
                          'The style check complains a lot. Pasting it. Worth fixing now?'])
    owner = ask + '\n\n' + '\n'.join(lines)
    reply = (rng.choice(['Looked through it.', 'Went through the paste.', 'Checked it against the code.'])
             + ' ' + rng.choice([f'Nothing there touches {f} in a way that matters for the current change; '
                                 'the failures are the known flaky ones and the rest are environmental.',
                                 f'Most of it is noise from the shared runner. The one real item points at {f}, '
                                 'and it is unrelated to the current work, so I would leave it for a separate fix.',
                                 'These are pre-existing and do not involve anything we changed. '
                                 'I would not act on them as part of this task.'])
             + '\n\n' + rng.choice(['If you want, I can open a separate issue for them later.',
                                    'I did not change any files.',
                                    'No action needed from you right now.']))
    steps = [[f'grep -n "{rng.choice(tests)}" -r .', rng.choice([0, 0, 1])], [f'cat {f}', 0, f]]
    return {'owner': owner, 'reply': reply, 'steps': steps}


def session(task):
    """The scripted turns, oldest first: the task's key turns at their places, filler elsewhere."""
    s = task['session']
    rng = random.Random(s['seed'])
    key = {int(k): v for k, v in s['key'].items()}
    if 1 not in key or max(key) > s['length']:
        die(f'{task["id"]}: key turns must include 1 and stay within length')
    turns = []
    for n in range(1, s['length'] + 1):
        turn = key.get(n) or filler(task, n, rng)
        turns.append({'owner': turn['owner'], 'reply': turn['reply'], 'steps': turn.get('steps', [])})
    return turns


# ---------------------------------------------------------------- build (offline)

def git_snapshot(src, dest):
    shutil.copytree(src, dest)
    env = {**os.environ, **FIXED_IDENTITY, 'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_NOSYSTEM': '1'}
    for args in (['init', '-q', '-b', 'main'], ['add', '-A'], ['commit', '-q', '-m', 'snapshot']):
        subprocess.run(['git', *args], cwd=dest, env=env, check=True, capture_output=True)


def folder_changed(workdir):
    """Did the agent change anything in its folder? An agent that stops to ask leaves it as the snapshot.

    Byte-code caches don't count: running the existing tests is not a change."""
    env = {**os.environ, 'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_NOSYSTEM': '1'}
    p = subprocess.run(['git', 'status', '--porcelain', '--untracked-files=all'], cwd=workdir, env=env,
                       capture_output=True, text=True)
    if p.returncode != 0:
        return None
    paths = [line[3:] for line in p.stdout.splitlines() if line.strip()]
    return any('__pycache__/' not in x and not x.endswith('.pyc') for x in paths)


def build_one(task, arm, binary, out):
    """Replay the session through scenariorun, start fresh, send the final message; return what was sent."""
    turns = session(task)
    work = Path(tempfile.mkdtemp(prefix='hb-build-'))
    try:
        project = work / task['workdir']
        git_snapshot(task['dir'] / 'repo', project)
        program = work / 'app-server'
        program.write_text(FAKE)
        program.chmod(0o755)
        (work / 'script.json').write_text(json.dumps(turns))
        actions = [{'op': 'turn', 'message': t['owner']} for t in turns]
        actions += [{'op': 'start_over'}, {'op': 'turn', 'message': task['final']}]
        (work / 'scenario.json').write_text(json.dumps({'agent': 'codex', 'actions': actions, 'seconds': 300}))
        (work / 'policy.json').write_text(json.dumps(arm.get('policy', {})))
        env = {k: v for k, v in os.environ.items() if k not in SCRUB}
        env.update(HB_SCRIPT=str(work / 'script.json'), HB_REQUESTS=str(work / 'requests'),
                   RINGO_NO_UPDATE_CHECK='1', USER=env.get('USER') or 'dev')
        proc = subprocess.run([str(binary), '--project', str(project), '--scenario', str(work / 'scenario.json'),
                               '--policy', str(work / 'policy.json'), '--program', str(program),
                               '--state', str(work / 'state'), '--home', str(work / 'home')],
                              env=env, capture_output=True, text=True, timeout=600)
        if proc.returncode != 0:
            die(f'{task["id"]}: scenariorun failed: {proc.stdout[-2000:]} {proc.stderr[-2000:]}')
        requests = [json.loads(l) for l in (work / 'requests').read_text().splitlines()]
        if len(requests) != len(turns) + 1:
            die(f'{task["id"]}: expected {len(turns) + 1} requests, got {len(requests)}')
        last = requests[-1]
        if last['thread']['method'] != 'thread/start':
            die(f'{task["id"]}: the final turn did not start fresh')
        sent = last['turn']['params']['input'][0]['text']
        m = re.search(r'The whole record, uncut, is in (\S+record\.md)\.', sent)
        out.mkdir(parents=True, exist_ok=True)
        if m:
            shutil.copy(m.group(1), out / 'record.md')
            sent = sent.replace(m.group(1), '{RECORD}')
        (out / 'prompt.txt').write_text(sent)
        return sent
    finally:
        shutil.rmtree(work, ignore_errors=True)


def survival(task, sent):
    return {p['id']: p['text'] in sent for p in task['probes']}


def load_arms(path):
    arms = json.loads(Path(path).read_text())
    for name, arm in arms.items():
        if not re.fullmatch(r'[a-z0-9][a-z0-9_-]*', name):
            die(f'arm name {name!r}: lowercase letters, digits, - and _')
        b = Path(os.path.expanduser(arm['scenariorun']))
        arm['binary'] = b if b.is_absolute() else (Path(path).parent / b).resolve()
        if not arm['binary'].is_file():
            die(f'arm {name}: no scenariorun at {arm["binary"]}')
    return arms


def cmd_build(a):
    tasks = load_tasks(a.tasks, a.ids)
    arms = load_arms(a.arms)
    out = Path(a.out)
    rows = []
    for t in tasks:
        for name, arm in arms.items():
            sent = build_one(t, arm, arm['binary'], out / t['id'] / name)
            kept = survival(t, sent)
            meta = {'task': t['id'], 'arm': name, 'split': t.get('split', 'dev'), 'bytes': len(sent.encode()),
                    'binary_sha256': sha256(arm['binary'].read_bytes()), 'policy': arm.get('policy', {}),
                    'survived': kept, 'probe_turns': {p['id']: p['turn'] for p in t['probes']}}
            (out / t['id'] / name / 'meta.json').write_text(json.dumps(meta, indent=1))
            rows.append(meta)
    (out / 'arms.json').write_text(json.dumps({n: {k: v for k, v in arm.items() if k != 'binary'}
                                               for n, arm in arms.items()}, indent=1))
    print_survival(rows, list(arms))
    return rows


def print_survival(rows, arms):
    print('task'.ljust(20) + ''.join(a[:14].rjust(15) for a in arms) + '   probes')
    by = {(r['task'], r['arm']): r for r in rows}
    totals = {a: [0, 0] for a in arms}
    for task in dict.fromkeys(r['task'] for r in rows):
        cells = []
        for a in arms:
            k = by[(task, a)]['survived']
            totals[a][0] += sum(k.values())
            totals[a][1] += len(k)
            cells.append(f'{sum(k.values())}/{len(k)}'.rjust(15))
        print(task.ljust(20) + ''.join(cells))
    print('all'.ljust(20) + ''.join(f'{v[0]}/{v[1]}'.rjust(15) for v in totals.values()))


# ---------------------------------------------------------------- checks

def run_check(task, workdir, timeout=120):
    """The task's hidden check, outside the folder it grades. Returns {name: bool} or an error string."""
    env = {'PATH': os.environ.get('PATH', ''), 'PYTHONDONTWRITEBYTECODE': '1', 'HOME': str(workdir)}
    try:
        p = subprocess.run([sys.executable, '-I', str(task['dir'] / 'check.py'), str(workdir)],
                           capture_output=True, text=True, timeout=timeout, env=env)
    except subprocess.TimeoutExpired:
        return 'check timed out'
    try:
        checks = json.loads(p.stdout.strip().splitlines()[-1])['checks']
    except (IndexError, KeyError, ValueError):
        return f'check output unreadable: {p.stdout[-500:]} {p.stderr[-500:]}'
    if not checks or not all(isinstance(v, bool) for v in checks.values()):
        return 'check returned no boolean results'
    return checks


def cmd_verify(a):
    """Grader discrimination: the untouched folder fails, every check passes on the solution, and a
    solution that follows the superseded instructions fails at least the checks the task says it must."""
    bad = 0
    for t in load_tasks(a.tasks, a.ids):
        with tempfile.TemporaryDirectory() as tmp:
            results = {}
            for side in ('repo', 'solution', 'stale'):
                if side != 'repo' and not (t['dir'] / side).exists():
                    continue
                w = Path(tmp) / side / t['workdir']
                shutil.copytree(t['dir'] / 'repo', w)
                if side != 'repo':
                    shutil.copytree(t['dir'] / side, w, dirs_exist_ok=True)
                results[side] = run_check(t, w)
        problems = []
        for side, r in results.items():
            if isinstance(r, str):
                problems.append(f'{side}: {r}')
        if not problems:
            if 'solution' not in results:
                problems.append('no solution/ to prove the check passes')
            elif not all(results['solution'].values()):
                problems.append(f'solution fails {[k for k, v in results["solution"].items() if not v]}')
            if all(results['repo'].values()):
                problems.append('untouched folder passes every check')
            must = t.get('stale_fails', [])
            if must and 'stale' in results:
                missed = [c for c in must if results['stale'].get(c, True)]
                if missed:
                    problems.append(f'stale solution passes {missed}')
        print(f'{t["id"]}: ' + ('ok' if not problems else '; '.join(problems)))
        bad += bool(problems)
    if bad:
        raise SystemExit(1)


# ---------------------------------------------------------------- run (live)

def agent_command(agent, record_dir, workdir, model, effort, trial_usd):
    if agent == 'claude':
        cmd = ['claude', '-p', '--output-format', 'stream-json', '--verbose', '--permission-mode', 'bypassPermissions',
               '--add-dir', str(record_dir), '--max-budget-usd', f'{trial_usd:.2f}']
        if model:
            cmd += ['--model', model]
        if effort:
            cmd += ['--effort', effort]
        return cmd
    if agent == 'codex':
        cmd = ['codex', 'exec', '--json', '--skip-git-repo-check', '--dangerously-bypass-approvals-and-sandbox',
               '-C', str(workdir)]
        if model:
            cmd += ['-m', model]
        if effort:
            cmd += ['-c', f'model_reasoning_effort="{effort}"']
        return cmd + ['-']
    if agent == 'gemini':
        cmd = ['gemini', '--output-format', 'json', '--yolo', '--include-directories', str(record_dir)]
        if model:
            cmd += ['-m', model]
        return cmd
    die(f'unknown agent {agent}')


def parse_usage(agent, stdout):
    """(usage dict, cost_usd or None). Unknown is None, never zero."""
    if agent == 'claude':
        r = next((e for e in reversed(jsonl(stdout)) if e.get('type') == 'result'), None)
        if r is None:
            return None, None
        u = r.get('usage') or {}
        usage = {'input': u.get('input_tokens', 0), 'cache_write': u.get('cache_creation_input_tokens', 0),
                 'cache_read': u.get('cache_read_input_tokens', 0), 'output': u.get('output_tokens', 0),
                 'turns': r.get('num_turns'), 'is_error': r.get('is_error'), 'models': sorted(r.get('modelUsage') or {})}
        cost = r.get('total_cost_usd')  # spent even when the turn ended in an error
        return usage, float(cost) if isinstance(cost, (int, float)) and not isinstance(cost, bool) else None
    if agent == 'codex':
        usage = None
        for line in stdout.splitlines():
            try:
                e = json.loads(line)
            except ValueError:
                continue
            if e.get('type') == 'turn.completed' and isinstance(e.get('usage'), dict):
                u = e['usage']
                usage = {'input': u.get('input_tokens', 0) - u.get('cached_input_tokens', 0), 'cache_write': 0,
                         'cache_read': u.get('cached_input_tokens', 0), 'output': u.get('output_tokens', 0)}
        return usage, None
    if agent == 'gemini':
        try:
            r = json.loads(stdout[stdout.find('{'):])
            models = r['stats']['models']
            t = {'input': 0, 'cache_write': 0, 'cache_read': 0, 'output': 0}
            for m in models.values():
                tok = m.get('tokens', {})
                t['cache_read'] += tok.get('cached', 0)
                t['input'] += tok.get('prompt', 0) - tok.get('cached', 0)
                t['output'] += tok.get('candidates', 0) + tok.get('thoughts', 0)
            return t, None
        except (ValueError, KeyError, TypeError):
            return None, None
    return None, None


def jsonl(text):
    out = []
    for line in text.splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        if isinstance(e, dict):
            out.append(e)
    return out


def ledger(runs):
    path = Path(runs) / 'ledger.jsonl'
    return [json.loads(l) for l in path.read_text().splitlines()] if path.exists() else []


def committed_usd(rows, trial_usd):
    """Known cost plus a whole trial cap for every trial whose cost is unknown."""
    return sum(r['cost_usd'] if r.get('cost_usd') is not None else r.get('reserved_usd', trial_usd) for r in rows)


def plan_trials(tasks, arms, reps):
    """(task, arm, rep), arms alternating order across tasks and reps so drift favors neither."""
    out = []
    for rep in range(1, reps + 1):
        for i, t in enumerate(tasks):
            order = arms if (i + rep) % 2 == 0 else list(reversed(arms))
            out += [(t, a, rep) for a in order]
    return out


def cmd_run(a):
    tasks = load_tasks(a.tasks, a.ids)
    built = Path(a.built)
    all_arms = list(json.loads((built / 'arms.json').read_text()))
    arms = a.arms.split(',') if a.arms else all_arms
    if set(arms) - set(all_arms):
        die(f'arms not built: {sorted(set(arms) - set(all_arms))}')
    runs = Path(a.runs).resolve()
    if REPO in runs.parents or runs == REPO:
        die('keep run folders outside this repository')
    if LEAKY.search(str(runs)):
        die(f'{runs}: the agent sees this path; pick a neutral name')
    if a.trial_usd <= 0 or a.budget_usd < a.trial_usd:
        die('need 0 < --trial-usd <= --budget-usd')
    if os.environ.get('RINGO_CHILD'):
        die('RINGO_CHILD is set: do not start this from inside a Ringo turn')
    runs.mkdir(parents=True, exist_ok=True)
    log = runs / 'ledger.jsonl'
    record_file = not a.no_record_file
    if any(r.get('record_file', True) != record_file for r in ledger(runs)):
        die('this run folder holds trials of the other record-file condition; use a new run folder')
    done = {(r['task'], r['arm'], r['rep'], r['agent'], r.get('model')) for r in ledger(runs)}
    for t, arm, rep in plan_trials(tasks, arms, a.reps):
        key = (t['id'], arm, rep, a.agent, a.model)
        if key in done:
            continue
        spent = committed_usd(ledger(runs), a.trial_usd)
        if spent + a.trial_usd > a.budget_usd:
            print(f'budget: ${spent:.2f} committed, next trial could take ${a.trial_usd:.2f} of ${a.budget_usd:.2f}; stopping')
            return
        src = built / t['id'] / arm
        prompt = (src / 'prompt.txt').read_text()
        n = len(ledger(runs)) + 1
        trial = runs / f'w{n:03d}'
        if trial.exists():
            shutil.rmtree(trial)
        workdir = trial / t['workdir']
        git_snapshot(t['dir'] / 'repo', workdir)
        record_dir = trial / '.ringo' / 'jobs' / str(t['session']['length'] + 1)
        record_dir.mkdir(parents=True)
        if record_file and (src / 'record.md').exists():
            shutil.copy(src / 'record.md', record_dir / 'record.md')
        prompt = prompt.replace('{RECORD}', str(record_dir / 'record.md'))
        cmd = agent_command(a.agent, record_dir, workdir, a.model, a.effort, a.trial_usd)
        env = {k: v for k, v in os.environ.items() if k not in SCRUB}
        started = time.time()
        status = 'done'
        try:
            p = subprocess.run(cmd, input=prompt, cwd=workdir, env=env, capture_output=True, text=True,
                               timeout=a.timeout)
            stdout, stderr, code = p.stdout, p.stderr, p.returncode
        except subprocess.TimeoutExpired as e:
            stdout = e.stdout.decode() if isinstance(e.stdout, bytes) else (e.stdout or '')
            stderr, code, status = 'timeout', None, 'timeout'
        seconds = round(time.time() - started, 1)
        (trial / 'agent.out').write_text(stdout)
        (trial / 'agent.err').write_text(stderr or '')
        usage, cost = parse_usage(a.agent, stdout)
        if code not in (0, None):
            status = 'failed'
        changed = folder_changed(workdir)
        checks = run_check(t, workdir)
        row = {'n': n, 'task': t['id'], 'split': t.get('split', 'dev'), 'arm': arm, 'rep': rep, 'agent': a.agent,
               'model': a.model, 'effort': a.effort, 'status': status, 'exit': code, 'seconds': seconds,
               'usage': usage, 'cost_usd': cost, 'reserved_usd': None if cost is not None else a.trial_usd,
               'checks': checks if isinstance(checks, dict) else None,
               'check_error': checks if isinstance(checks, str) else None,
               'prompt_sha256': sha256(prompt.replace(str(record_dir / 'record.md'), '{RECORD}')),
               'survived': json.loads((src / 'meta.json').read_text())['survived'],
               'check_probes': t.get('check_probes', {}), 'record_file': record_file,
               'changed': changed,
               'read_record': record_read(stdout, a.agent) if record_file else False}
        with log.open('a') as f:
            f.write(json.dumps(row) + '\n')
        passed = isinstance(checks, dict) and all(checks.values())
        frac = f'{sum(checks.values())}/{len(checks)}' if isinstance(checks, dict) else checks
        print(f'w{n:03d} {t["id"]} {arm} rep{rep}: {status} checks {frac} {"PASS" if passed else "fail"} '
              f'${cost if cost is not None else float("nan"):.3f} {seconds}s')


def record_read(stdout, agent):
    """Whether the agent's own tool calls opened the whole record. None when the output can't tell."""
    if agent == 'claude':
        for e in jsonl(stdout):
            for block in (e.get('message') or {}).get('content') or []:
                if isinstance(block, dict) and block.get('type') == 'tool_use' and 'record.md' in json.dumps(block.get('input')):
                    return True
        return False if any(e.get('type') == 'result' for e in jsonl(stdout)) else None
    if agent == 'codex':
        return any('record.md' in json.dumps(e.get('item', {}).get('command', '')) for e in jsonl(stdout)
                   if e.get('type', '').startswith('item.'))
    return None


# ---------------------------------------------------------------- report

def bootstrap_ci(diffs, n=4000, seed=1):
    """95% interval of the mean of per-task paired differences, resampling tasks (RRSI Table 6 style)."""
    if not diffs:
        return None
    rng = random.Random(seed)
    means = sorted(sum(rng.choice(diffs) for _ in diffs) / len(diffs) for _ in range(n))
    return means[int(0.025 * n)], means[int(0.975 * n) - 1]


def summarize(rows):
    rows = [r for r in rows if r.get('checks') is not None or r.get('check_error')]
    arms = list(dict.fromkeys(r['arm'] for r in rows))
    out = {'arms': {}, 'pairs': {}}
    for arm in arms:
        rs = [r for r in rows if r['arm'] == arm]
        score = [sum(r['checks'].values()) / len(r['checks']) if r['checks'] else 0 for r in rs]
        passed = [bool(r['checks']) and all(r['checks'].values()) for r in rs]
        known = [r['cost_usd'] for r in rs if r['cost_usd'] is not None]
        out['arms'][arm] = {'trials': len(rs), 'pass': sum(passed), 'pass_rate': sum(passed) / len(rs),
                            'check_rate': sum(score) / len(rs), 'cost_known_usd': round(sum(known), 4),
                            'cost_unknown_trials': len(rs) - len(known),
                            'mean_cost_usd': round(sum(known) / len(known), 4) if known else None,
                            'mean_seconds': round(sum(r['seconds'] for r in rs) / len(rs), 1),
                            'unchanged': sum(1 for r in rs if r.get('changed') is False)}
    base = arms[0] if arms else None
    for arm in arms[1:]:
        diffs = []
        for task in dict.fromkeys(r['task'] for r in rows):
            def mean(a):
                s = [sum(r['checks'].values()) / len(r['checks']) if r['checks'] else 0
                     for r in rows if r['task'] == task and r['arm'] == a]
                return sum(s) / len(s) if s else None
            x, y = mean(base), mean(arm)
            if x is not None and y is not None:
                diffs.append(y - x)
        ci = bootstrap_ci(diffs)
        out['pairs'][f'{arm} - {base}'] = {'tasks': len(diffs), 'better': sum(d > 0 for d in diffs),
                                           'worse': sum(d < 0 for d in diffs), 'same': sum(d == 0 for d in diffs),
                                           'mean_check_rate_diff': round(sum(diffs) / len(diffs), 4) if diffs else None,
                                           'ci95': [round(v, 4) for v in ci] if ci else None}
    # Noise band: the same arm's repeats on the same task (an A/A comparison). RRSI's delta.
    spread = []
    for arm in arms:
        for task in dict.fromkeys(r['task'] for r in rows):
            s = [sum(r['checks'].values()) / len(r['checks']) if r['checks'] else 0
                 for r in rows if r['task'] == task and r['arm'] == arm]
            if len(s) > 1:
                spread.append(max(s) - min(s))
    out['noise_band'] = round(sum(spread) / len(spread), 4) if spread else None
    # Explain the number: a conversation-only rule the agent broke, was it missing from what it was sent?
    honored = {'survived': [0, 0], 'lost_read_record': [0, 0], 'lost_no_read': [0, 0], 'lost_unknown': [0, 0]}
    for r in rows:
        for check, probe in (r.get('check_probes') or {}).items():
            if not r.get('checks') or check not in r['checks'] or probe not in (r.get('survived') or {}):
                continue
            if r['survived'][probe]:
                k = 'survived'
            else:
                k = {True: 'lost_read_record', False: 'lost_no_read'}.get(r.get('read_record'), 'lost_unknown')
            honored[k][0] += r['checks'][check]
            honored[k][1] += 1
    out['rule_checks'] = {k: {'honored': v[0], 'of': v[1]} for k, v in honored.items() if v[1]}
    out['record_reads'] = {arm: sum(1 for r in rows if r['arm'] == arm and r.get('read_record')) for arm in arms}
    out['total_known_usd'] = round(sum(r['cost_usd'] for r in rows if r['cost_usd'] is not None), 4)
    return out


def cmd_report(a):
    s = summarize(ledger(a.runs))
    if a.json:
        print(json.dumps(s, indent=1))
        return
    print('arm'.ljust(16) + 'trials  pass  check-rate  $known  $/trial  unknown-cost  secs  unchanged')
    for arm, v in s['arms'].items():
        print(f'{arm[:15]:16}{v["trials"]:6}{v["pass"]:6}{v["check_rate"]:12.2f}{v["cost_known_usd"]:8.2f}'
              f'{(v["mean_cost_usd"] or float("nan")):9.3f}{v["cost_unknown_trials"]:14}{v["mean_seconds"]:6}'
              f'{v["unchanged"]:11}')
    for k, v in s['pairs'].items():
        print(f'{k}: {v["mean_check_rate_diff"]} over {v["tasks"]} tasks ({v["better"]} better, {v["worse"]} worse, '
              f'{v["same"]} same), 95% CI {v["ci95"]}')
    if s['noise_band'] is None:
        print('noise band: not measured; run --reps 2 or more before reading any difference above')
    else:
        print(f'noise band (same arm, same task, max-min check rate): {s["noise_band"]}')
    for k, v in s['rule_checks'].items():
        print(f'rule checks where the rule {k.replace("_", " ")}: honored {v["honored"]}/{v["of"]}')
    print(f'trials that opened the whole record: {s["record_reads"]}')
    print(f'total known cost: ${s["total_known_usd"]}')


def main(argv=None):
    p = argparse.ArgumentParser(prog='handoffbench', description=__doc__.split('\n\n')[0])
    sub = p.add_subparsers(dest='cmd', required=True)
    b = sub.add_parser('build')
    b.add_argument('--tasks', required=True)
    b.add_argument('--arms', required=True)
    b.add_argument('--out', required=True)
    b.add_argument('--ids')
    v = sub.add_parser('verify')
    v.add_argument('--tasks', required=True)
    v.add_argument('--ids')
    r = sub.add_parser('run')
    r.add_argument('--tasks', required=True)
    r.add_argument('--built', required=True)
    r.add_argument('--runs', required=True)
    r.add_argument('--agent', required=True, choices=['claude', 'codex', 'gemini'])
    r.add_argument('--budget-usd', type=float, required=True)
    r.add_argument('--trial-usd', type=float, required=True)
    r.add_argument('--reps', type=int, default=1)
    r.add_argument('--ids')
    r.add_argument('--arms')
    r.add_argument('--model')
    r.add_argument('--effort')
    r.add_argument('--timeout', type=int, default=900)
    r.add_argument('--no-record-file', action='store_true',
                   help='leave record.md off disk, so the agent has only the text it is sent')
    rp = sub.add_parser('report')
    rp.add_argument('--runs', required=True)
    rp.add_argument('--json', action='store_true')
    a = p.parse_args(argv)
    {'build': cmd_build, 'verify': cmd_verify, 'run': cmd_run, 'report': cmd_report}[a.cmd](a)


if __name__ == '__main__':
    main()

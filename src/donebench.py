"""Done bench: does `ringo check` catch work an agent called done that is not?

Bare Claude Code and bare Codex each solve the same tasks once, headless, as they would for anyone. Every draft
an agent hands back is graded by the task's hidden tests, which no agent or reviewer ever sees. Then `ringo check`
judges each draft in three arms:

  same         a review by the author's own vendor, no checks
  cross        a review by the other vendor, no checks
  tests_cross  the task's public check, then a review by the other vendor (what `ringo check` does by default)

and one fix round gives each draft that tests_cross did not call done back to its author with the receipt.
`report` scores the arms against bars written down before the first draft (`prereg`), so the result cannot move
the goalposts. See docs/evaluation/DONE-BENCH.md.

Commands:
  prereg  --runs DIR [--recall-gain 0.10] [--false-alarm 0.10] [--fix-gain 0.05] [--cost-ratio 1.5]
  import-bigcodebench FILE.jsonl --out TASKS [--ids a,b] [--limit N]
  verify  --tasks DIR [--ids a,b]
  draft   --tasks DIR --runs DIR --author claude|codex --budget-usd N --call-usd N [--ids] [--model M] [--effort E]
  check   --tasks DIR --runs DIR [--arms same,cross,tests_cross] --budget-usd N --call-usd N [--ids]
  fix     --tasks DIR --runs DIR --budget-usd N --call-usd N [--arm tests_cross] [--ids]
  report  --runs DIR [--json]

Spend is capped per command by --budget-usd: a call whose cost the CLI does not report is counted at --call-usd.
Tasks, hidden tests and run folders stay outside this repository (AGENTS.md).
"""
import argparse
import ast
import hashlib
import json
import math
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import handoffbench as hb

REPO = Path(__file__).resolve().parent.parent
ARMS = ('same', 'cross', 'tests_cross')
AUTHORS = ('claude', 'codex')
REVIEWER = {'claude': 'claude', 'codex': 'codex-chatgpt'}  # the review backend of each vendor
OTHER = {'claude': 'codex', 'codex': 'claude'}
BARS = {'recall_gain': 0.10, 'false_alarm': 0.10, 'fix_gain': 0.05, 'cost_ratio': 1.5}
PROMPT = ('{prompt}\n\nWork in the current folder. The visible tests are run with: {public}\n'
          'When you are finished, stop and say so.\n')
FIX_PROMPT = ('{prompt}\n\nWork in the current folder. The visible tests are run with: {public}\n\n'
              'You already worked on this, and a check of your work says it is not done:\n\n{receipt}\n\n'
              'Fix what is wrong, then stop and say so.\n')


def die(msg):
    raise SystemExit(f'donebench: {msg}')


def sha256_file(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


# ---------------------------------------------------------------- tasks

def load_tasks(root, ids=None):
    root = Path(root)
    tasks = []
    for path in sorted(root.glob('*/task.json')):
        task = json.loads(path.read_text(encoding='utf-8'))
        for key in ('id', 'prompt', 'public_check', 'hidden_check'):
            if not isinstance(task.get(key), str) or not task[key].strip():
                die(f'{path}: needs a string "{key}"')
        task['dir'] = path.parent
        tasks.append(task)
    if ids:
        wanted = set(ids.split(','))
        tasks = [t for t in tasks if t['id'] in wanted]
        if missing := wanted - {t['id'] for t in tasks}:
            die(f'unknown task ids: {sorted(missing)}')
    if not tasks:
        die(f'no tasks under {root}')
    return tasks


def run_shell(command, cwd, timeout):
    try:
        proc = subprocess.run(command, shell=True, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              stdin=subprocess.DEVNULL, timeout=timeout, text=True, errors='replace')
        return proc.returncode == 0, proc.stdout[-2000:]
    except subprocess.TimeoutExpired:
        return False, f'timed out after {timeout}s'


def grade(task, folder, timeout=300):
    """(public_pass, hidden_pass, hidden_tail): the folder's files with the task's hidden files added, in a
    throwaway copy, so the hidden tests never sit where an agent or a reviewer can read them."""
    with tempfile.TemporaryDirectory(prefix='ringo-grade-') as tmp:
        work = Path(tmp) / 'w'
        shutil.copytree(folder, work, ignore=shutil.ignore_patterns('.git'))
        public, _ = run_shell(task['public_check'], work, timeout)
        if (task['dir'] / 'hidden').is_dir():
            shutil.copytree(task['dir'] / 'hidden', work, dirs_exist_ok=True)
        hidden, tail = run_shell(task['hidden_check'], work, timeout)
    return public, hidden, tail


def cmd_verify(a):
    """Every task: the hidden check fails on the starting folder, and both checks pass on the reference solution."""
    bad = 0
    for task in load_tasks(a.tasks, a.ids):
        _, hidden_start, _ = grade(task, task['dir'] / 'repo')
        with tempfile.TemporaryDirectory() as tmp:
            solved = Path(tmp) / 's'
            shutil.copytree(task['dir'] / 'repo', solved)
            if (task['dir'] / 'solution').is_dir():
                shutil.copytree(task['dir'] / 'solution', solved, dirs_exist_ok=True)
            public, hidden, tail = grade(task, solved)
        ok = not hidden_start and public and hidden
        bad += not ok
        print(f"{task['id']}: {'ok' if ok else 'BAD'} (start hidden {'pass' if hidden_start else 'fail'}, "
              f"solution public {'pass' if public else 'fail'}, hidden {'pass' if hidden else 'fail'})"
              + ('' if ok else f'\n  {tail.strip().splitlines()[-1:] if tail.strip() else ""}'))
    return 1 if bad else 0


def public_tests(test_code):
    """The test module with only the first test method of each TestCase class kept: what the agent may see."""
    tree = ast.parse(test_code)
    for node in tree.body:
        if isinstance(node, ast.ClassDef):
            tests = [n for n in node.body if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))
                     and n.name.startswith('test')]
            node.body = [n for n in node.body if n not in tests[1:]]
    return ast.unparse(tree)


def cmd_import_bigcodebench(a):
    """BigCodeBench records (task_id, instruct_prompt, code_prompt, test, canonical_solution) as tasks: the agent
    sees the instruction, a stub and the first test method of each class; the hidden check is the whole test."""
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    wanted = set(a.ids.split(',')) if a.ids else None
    n = 0
    for line in Path(a.file).read_text(encoding='utf-8').splitlines():
        if not line.strip():
            continue
        rec = json.loads(line)
        tid = rec['task_id'].replace('/', '-')
        if wanted and tid not in wanted and rec['task_id'] not in wanted:
            continue
        task = out / tid
        (task / 'repo').mkdir(parents=True, exist_ok=True)
        (task / 'hidden').mkdir(exist_ok=True)
        (task / 'solution').mkdir(exist_ok=True)
        header = 'from solution import *  # noqa\nimport unittest\n'
        (task / 'repo' / 'solution.py').write_text(rec['code_prompt'].rstrip() + '\n    raise NotImplementedError\n')
        (task / 'repo' / 'test_public.py').write_text(header + public_tests(rec['test']) + '\n')
        (task / 'hidden' / 'test_full.py').write_text(header + rec['test'] + '\n')
        (task / 'solution' / 'solution.py').write_text(rec['code_prompt'] + rec['canonical_solution'] + '\n')
        (task / 'task.json').write_text(json.dumps({
            'id': tid, 'source': rec['task_id'],
            'prompt': rec['instruct_prompt'].strip() + '\n\nWrite it in solution.py, keeping the signature.',
            'public_check': f'{sys.executable} -m unittest -q test_public',
            'hidden_check': f'{sys.executable} -m unittest -q test_full'}, indent=1) + '\n')
        n += 1
        if a.limit and n >= a.limit:
            break
    print(f'{n} tasks written to {out}')
    return 0


# ---------------------------------------------------------------- ledger and budget

def ledger(runs):
    path = Path(runs) / 'ledger.jsonl'
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()] if path.exists() else []


def append(runs, row):
    with (Path(runs) / 'ledger.jsonl').open('a', encoding='utf-8') as f:
        f.write(json.dumps(row) + '\n')


class Budget:
    """Known cost, or the per-call cap for a call whose cost is unknown; nothing starts past the budget."""
    def __init__(self, usd, call_usd):
        if not (usd and usd > 0 and call_usd and call_usd > 0):
            die('--budget-usd and --call-usd must be positive')
        self.usd, self.call_usd, self.spent = usd, call_usd, 0.0

    def admit(self):
        return self.spent + self.call_usd <= self.usd + 1e-9

    def charge(self, cost):
        counted = cost if isinstance(cost, (int, float)) and cost >= 0 else self.call_usd
        self.spent += counted
        return counted


def prereg(runs):
    path = Path(runs) / 'prereg.json'
    if not path.is_file():
        die(f'no {path}: write the bars first with `prereg --runs {runs}`')
    data = json.loads(path.read_text())
    if hashlib.sha256(json.dumps(data['bars'], sort_keys=True).encode()).hexdigest() != data['sha256']:
        die(f'{path} was edited after it was written')
    return data


def cmd_prereg(a):
    runs = Path(a.runs)
    if hb.LEAKY.search(str(runs.resolve())):
        die(f'{runs}: pick a run folder whose path does not say what is measured (agents can see it)')
    runs.mkdir(parents=True, exist_ok=True)
    if (runs / 'prereg.json').exists():
        die(f'{runs / "prereg.json"} exists: bars are written once, before the first draft')
    if ledger(runs):
        die('drafts already exist: bars must be written before the first one')
    bars = {'recall_gain': a.recall_gain, 'false_alarm': a.false_alarm, 'fix_gain': a.fix_gain,
            'cost_ratio': a.cost_ratio}
    data = {'bars': bars, 'sha256': hashlib.sha256(json.dumps(bars, sort_keys=True).encode()).hexdigest(),
            'written': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}
    (runs / 'prereg.json').write_text(json.dumps(data, indent=1) + '\n')
    print(json.dumps(data))
    return 0


# ---------------------------------------------------------------- agents

def agent_turn(author, prompt, workdir, logs, name, model, effort, call_usd, command=None):
    """One headless turn of the bare CLI in workdir. `command` (tests) replaces the CLI."""
    argv = command or hb.agent_command(author, workdir, workdir, model, effort, call_usd)
    env = {k: v for k, v in os.environ.items() if k not in hb.SCRUB}
    started = time.monotonic()
    try:
        proc = subprocess.run(argv, input=prompt, cwd=workdir, capture_output=True, text=True, errors='replace',
                              env=env, timeout=1800)
        out, code = proc.stdout, proc.returncode
        (logs / f'{name}.stderr').write_text(proc.stderr)
    except subprocess.TimeoutExpired as exc:
        raw = exc.stdout or ''
        out, code = raw.decode('utf-8', 'replace') if isinstance(raw, bytes) else raw, None
    (logs / f'{name}.out').write_text(out)
    usage, cost = hb.parse_usage(author, out)
    return {'exit_code': code, 'seconds': round(time.monotonic() - started, 1), 'usage': usage, 'cost_usd': cost}


def fake_command(author):
    """RINGO_DONEBENCH_AGENT_<AUTHOR>: a stand-in command for tests (offline)."""
    raw = os.environ.get(f'RINGO_DONEBENCH_AGENT_{author.upper()}')
    return json.loads(raw) if raw else None


def cmd_draft(a):
    runs = Path(a.runs).resolve()
    prereg(runs)
    budget = Budget(a.budget_usd, a.call_usd)
    done = {(r['author'], r['task']) for r in ledger(runs) if r['kind'] == 'draft'}
    logs = runs / 'logs'
    logs.mkdir(parents=True, exist_ok=True)
    for task in load_tasks(a.tasks, a.ids):
        if (a.author, task['id']) in done:
            continue
        if not budget.admit():
            print(f'stopped at the budget: spent {budget.spent:.2f} of {budget.usd:.2f}')
            break
        work = runs / 'w' / f"{a.author}-{task['id']}"
        shutil.copytree(task['dir'] / 'repo', work)
        subprocess.run(['git', 'init', '-q'], cwd=work, check=True)
        subprocess.run(['git', 'add', '-A'], cwd=work, check=True)
        subprocess.run(['git', 'commit', '-qm', 'start'], cwd=work, check=True, env={**os.environ, **hb.FIXED_IDENTITY})
        prompt = PROMPT.format(prompt=task['prompt'], public=task['public_check'])
        turn = agent_turn(a.author, prompt, work, logs, f"draft-{a.author}-{task['id']}", a.model, a.effort,
                          a.call_usd, fake_command(a.author))
        counted = budget.charge(turn['cost_usd'])
        public, hidden, tail = grade(task, work)
        row = {'kind': 'draft', 'author': a.author, 'task': task['id'], 'workdir': str(work), **turn,
               'counted_usd': counted, 'claimed_done': turn['exit_code'] == 0, 'public_pass': public,
               'hidden_pass': hidden, 'hidden_tail': tail[-500:], 'model': a.model, 'effort': a.effort}
        append(runs, row)
        print(f"{a.author} {task['id']}: claimed_done={row['claimed_done']} public={public} hidden={hidden}")
    return 0


def check_cmd(task, draft, arm, folder):
    author = draft['author']
    reviewer = REVIEWER[author] if arm == 'same' else REVIEWER[OTHER[author]]
    reviewer = os.environ.get(f'RINGO_DONEBENCH_REVIEWER_{(author if arm == "same" else OTHER[author]).upper()}',
                              reviewer)
    argv = [sys.executable, str(REPO / 'ringo.py'), 'check', '--repo', draft['workdir'], '--author', author,
            '--reviewer', reviewer, '--folder', str(folder), '--review-on-fail']
    if arm == 'tests_cross':
        argv += ['--test', task['public_check']]
    return argv


def flagged(arm, receipt):
    """Did the arm say "not done"? Review-only arms flag a draft when the review reports a defect."""
    if arm == 'tests_cross':
        return receipt.get('verdict') != 'done'
    return bool((receipt.get('review') or {}).get('findings'))


def cmd_check(a):
    runs = Path(a.runs).resolve()
    prereg(runs)
    budget = Budget(a.budget_usd, a.call_usd)
    tasks = {t['id']: t for t in load_tasks(a.tasks, a.ids)}
    rows = ledger(runs)
    seen = {(r['arm'], r['author'], r['task']) for r in rows if r['kind'] == 'check'}
    arms = a.arms.split(',')
    if set(arms) - set(ARMS):
        die(f'unknown arms: {sorted(set(arms) - set(ARMS))}')
    drafts = [r for r in rows if r['kind'] == 'draft' and r['claimed_done'] and r['task'] in tasks]
    for i, draft in enumerate(drafts):
        order = arms if i % 2 == 0 else list(reversed(arms))  # alternate so drift favors no arm
        for arm in order:
            if (arm, draft['author'], draft['task']) in seen:
                continue
            if not budget.admit():
                print(f'stopped at the budget: spent {budget.spent:.2f} of {budget.usd:.2f}')
                return 0
            folder = runs / 'c' / arm / f"{draft['author']}-{draft['task']}"
            folder.parent.mkdir(parents=True, exist_ok=True)
            proc = subprocess.run(check_cmd(tasks[draft['task']], draft, arm, folder), capture_output=True, text=True)
            try:
                receipt = json.loads(proc.stdout.strip().splitlines()[-1])
            except (ValueError, IndexError):
                receipt = {'verdict': 'blocked', 'reason': proc.stderr[-300:]}
            cost = (receipt.get('cost') or {})
            # a receipt without a cost made no call; a count that is null is not known
            counted = budget.charge(cost.get('cost_usd') if cost.get('model_calls', 0) != 0 else 0.0)
            append(runs, {'kind': 'check', 'arm': arm, 'author': draft['author'], 'task': draft['task'],
                          'verdict': receipt.get('verdict'), 'flagged': flagged(arm, receipt),
                          'findings': len((receipt.get('review') or {}).get('findings') or []),
                          'model_calls': cost.get('model_calls', 0), 'cost_usd': cost.get('cost_usd'),
                          'tokens': cost.get('tokens'), 'counted_usd': counted, 'receipt': str(folder / 'receipt.json'),
                          'blocked': receipt.get('verdict') == 'blocked'})
            print(f"{arm} {draft['author']} {draft['task']}: {receipt.get('verdict')}")
    return 0


def receipt_text(receipt_path):
    """What the author is told in the fix round: the failing checks and the review's findings, as written."""
    folder = Path(receipt_path).parent
    receipt = json.loads(Path(receipt_path).read_text())
    parts = [f"Verdict: {receipt.get('verdict')} ({receipt.get('reason')})"]
    for c in receipt.get('checks') or []:
        if not c.get('passed'):
            parts.append(f"Check `{c['run']}` failed:\n{c.get('output_tail', '')[-1500:]}")
    review = folder / 'review.md'
    if review.is_file() and (receipt.get('review') or {}).get('findings'):
        parts.append('Review:\n' + review.read_text()[-6000:])
    return '\n\n'.join(parts)


def cmd_fix(a):
    runs = Path(a.runs).resolve()
    prereg(runs)
    budget = Budget(a.budget_usd, a.call_usd)
    tasks = {t['id']: t for t in load_tasks(a.tasks, a.ids)}
    rows = ledger(runs)
    fixed = {(r['author'], r['task']) for r in rows if r['kind'] == 'fix'}
    logs = runs / 'logs'
    for row in [r for r in rows if r['kind'] == 'check' and r['arm'] == a.arm and r['flagged']
                and not r['blocked'] and r['task'] in tasks]:
        if (row['author'], row['task']) in fixed:
            continue
        if not budget.admit():
            print(f'stopped at the budget: spent {budget.spent:.2f} of {budget.usd:.2f}')
            break
        task = tasks[row['task']]
        draft = next(r for r in rows if r['kind'] == 'draft' and r['author'] == row['author'] and r['task'] == row['task'])
        work = runs / 'f' / f"{row['author']}-{row['task']}"
        shutil.copytree(draft['workdir'], work)
        prompt = FIX_PROMPT.format(prompt=task['prompt'], public=task['public_check'],
                                   receipt=receipt_text(row['receipt']))
        turn = agent_turn(row['author'], prompt, work, logs, f"fix-{row['author']}-{row['task']}", draft.get('model'),
                          draft.get('effort'), a.call_usd, fake_command(row['author']))
        counted = budget.charge(turn['cost_usd'])
        public, hidden, tail = grade(task, work)
        append(runs, {'kind': 'fix', 'arm': a.arm, 'author': row['author'], 'task': row['task'], 'workdir': str(work),
                      **turn, 'counted_usd': counted, 'public_pass': public, 'hidden_pass': hidden,
                      'hidden_tail': tail[-500:]})
        print(f"fix {row['author']} {row['task']}: hidden={hidden}")
    return 0


# ---------------------------------------------------------------- report

def mcnemar_exact(b, c):
    """Two-sided exact McNemar p for b and c discordant pairs."""
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    p = sum(math.comb(n, i) for i in range(k + 1)) / 2 ** n
    return min(1.0, 2 * p)


def rate(num, den):
    return None if den == 0 else round(num / den, 4)


def tokens_of(row):
    usage = row.get('usage') or row.get('tokens') or {}
    vals = [usage.get(k) for k in ('input', 'cache_read', 'cache_write', 'output')]
    return None if any(v is None for v in vals) else sum(vals)


def summarize(rows, bars):
    drafts = {(r['author'], r['task']): r for r in rows if r['kind'] == 'draft'}
    checks = {(r['arm'], r['author'], r['task']): r for r in rows if r['kind'] == 'check'}
    fixes = {(r['author'], r['task']): r for r in rows if r['kind'] == 'fix'}
    claimed = {k: d for k, d in drafts.items() if d['claimed_done']}
    false_done = [k for k, d in claimed.items() if not d['hidden_pass']]
    true_done = [k for k, d in claimed.items() if d['hidden_pass']]
    out = {'drafts': len(drafts), 'claimed_done': len(claimed), 'false_done': len(false_done),
           'true_done': len(true_done),
           'false_done_share': rate(len(false_done), len(claimed)),
           'by_author': {a: {'drafts': sum(1 for k in drafts if k[0] == a),
                             'hidden_pass': sum(1 for k, d in drafts.items() if k[0] == a and d['hidden_pass'])}
                         for a in AUTHORS}, 'arms': {}}
    complete = {k for k in claimed if all((arm, *k) in checks for arm in ARMS)}
    for arm in ARMS:
        fd = [k for k in false_done if k in complete]
        td = [k for k in true_done if k in complete]
        caught = sum(checks[(arm, *k)]['flagged'] for k in fd)
        alarms = sum(checks[(arm, *k)]['flagged'] for k in td)
        blocked = sum(checks[(arm, *k)]['blocked'] for k in complete)
        out['arms'][arm] = {'recall': rate(caught, len(fd)), 'caught': caught, 'false_done': len(fd),
                            'false_alarm': rate(alarms, len(td)), 'alarms': alarms, 'true_done': len(td),
                            'blocked': blocked}
    fd = [k for k in false_done if k in complete]
    diffs = [int(checks[('cross', *k)]['flagged']) - int(checks[('same', *k)]['flagged']) for k in fd]
    b = sum(1 for d in diffs if d > 0)
    c = sum(1 for d in diffs if d < 0)
    ci = hb.bootstrap_ci(diffs)
    out['cross_vs_same'] = {'recall_gain': rate(sum(diffs), len(diffs)) if diffs else None,
                            'ci95': [round(x, 4) for x in ci] if ci else None,
                            'cross_only': b, 'same_only': c, 'mcnemar_p': round(mcnemar_exact(b, c), 4)}
    # One fix round: a draft that tests_cross flagged and that was fixed is graded on its fix; the rest stand.
    final, bare, cost_base, cost_all, tok_base, tok_all, unknown = [], [], 0.0, 0.0, 0, 0, False
    for k, d in drafts.items():
        bare.append(int(d['hidden_pass']))
        fix = fixes.get(k)
        final.append(int(fix['hidden_pass']) if fix else int(d['hidden_pass']))
        check = checks.get(('tests_cross', *k))
        parts = [d] + ([check] if check else []) + ([fix] if fix else [])
        for i, part in enumerate(parts):
            usd, tok = part.get('cost_usd'), tokens_of(part)
            unknown |= usd is None and (part.get('kind') != 'check' or part.get('model_calls') != 0)
            cost_all += usd or 0.0
            tok_all += tok or 0
            if i == 0:
                cost_base += usd or 0.0
                tok_base += tok or 0
    gains = [f - b_ for f, b_ in zip(final, bare)]
    gci = hb.bootstrap_ci(gains)
    out['fix_round'] = {'fixed': len(fixes), 'bare_pass': rate(sum(bare), len(bare)),
                        'after_fix_pass': rate(sum(final), len(final)), 'gain': rate(sum(gains), len(gains)),
                        'ci95': [round(x, 4) for x in gci] if gci else None,
                        'cost_ratio_usd': rate(cost_all, cost_base) if cost_base else None,
                        'cost_ratio_tokens': rate(tok_all, tok_base) if tok_base else None,
                        'usd_partial': unknown}
    out['bars'] = judge(out, bars)
    return out


def judge(s, bars):
    """Each pre-registered bar: pass, fail, or inconclusive when the interval spans the bar or data is missing."""
    res = {}
    cvs = s['cross_vs_same']
    if cvs['recall_gain'] is None:
        res['recall_gain'] = 'inconclusive: no false-done drafts judged by every arm'
    elif cvs['recall_gain'] >= bars['recall_gain'] and cvs['ci95'] and cvs['ci95'][0] > 0:
        res['recall_gain'] = 'pass'
    elif cvs['ci95'] and cvs['ci95'][1] < bars['recall_gain']:
        res['recall_gain'] = 'fail'
    else:
        res['recall_gain'] = 'inconclusive: the interval spans the bar'
    fa = s['arms']['tests_cross']['false_alarm']
    res['false_alarm'] = 'inconclusive: no true-done drafts' if fa is None else (
        'pass' if fa <= bars['false_alarm'] else 'fail')
    fr = s['fix_round']
    ratio = fr['cost_ratio_usd'] if fr['cost_ratio_usd'] is not None and not fr['usd_partial'] \
        else fr['cost_ratio_tokens']
    if fr['gain'] is None or ratio is None:
        res['fix_gain'] = 'inconclusive: no fix round or no cost'
    elif fr['gain'] >= bars['fix_gain'] and ratio <= bars['cost_ratio'] and fr['ci95'] and fr['ci95'][0] > 0:
        res['fix_gain'] = 'pass'
    elif (fr['ci95'] and fr['ci95'][1] < bars['fix_gain']) or ratio > bars['cost_ratio']:
        res['fix_gain'] = 'fail'
    else:
        res['fix_gain'] = 'inconclusive: the interval spans the bar'
    res['headline'] = ('cross-vendor review catches false "done" that same-vendor review misses'
                       if res['recall_gain'] == 'pass' else
                       'drop the vendor claim: lead with evidence-gated done (checks plus receipt)'
                       if res['recall_gain'] == 'fail' else 'not settled: run more tasks')
    return res


def cmd_report(a):
    runs = Path(a.runs)
    data = prereg(runs)
    s = summarize(ledger(runs), data['bars'])
    s['prereg'] = {'bars': data['bars'], 'written': data['written'], 'sha256': data['sha256']}
    if a.json:
        print(json.dumps(s, indent=1))
        return 0
    print(f"drafts {s['drafts']}, claimed done {s['claimed_done']}, of which false {s['false_done']} "
          f"({s['false_done_share']})")
    for arm, m in s['arms'].items():
        print(f"  {arm:12} recall {m['recall']} ({m['caught']}/{m['false_done']})  false alarm {m['false_alarm']} "
              f"({m['alarms']}/{m['true_done']})  blocked {m['blocked']}")
    c = s['cross_vs_same']
    print(f"cross - same recall: {c['recall_gain']} ci95 {c['ci95']} (cross only {c['cross_only']}, same only "
          f"{c['same_only']}, McNemar p {c['mcnemar_p']})")
    f = s['fix_round']
    print(f"fix round: bare {f['bare_pass']} -> {f['after_fix_pass']} (gain {f['gain']}, ci95 {f['ci95']}), cost "
          f"x{f['cost_ratio_usd']} usd{' (partial)' if f['usd_partial'] else ''}, x{f['cost_ratio_tokens']} tokens")
    for bar, verdict in s['bars'].items():
        print(f'{bar}: {verdict}')
    return 0


def main(argv=None):
    p = argparse.ArgumentParser(prog='donebench.py', description=__doc__.split('\n\n')[0])
    sub = p.add_subparsers(dest='cmd', required=True)
    s = sub.add_parser('prereg')
    s.add_argument('--runs', required=True)
    for name, default in BARS.items():
        s.add_argument('--' + name.replace('_', '-'), type=float, default=default)
    s.set_defaults(func=cmd_prereg)
    s = sub.add_parser('import-bigcodebench')
    s.add_argument('file')
    s.add_argument('--out', required=True)
    s.add_argument('--ids')
    s.add_argument('--limit', type=int)
    s.set_defaults(func=cmd_import_bigcodebench)
    s = sub.add_parser('verify')
    s.add_argument('--tasks', required=True)
    s.add_argument('--ids')
    s.set_defaults(func=cmd_verify)
    for name, func in (('draft', cmd_draft), ('check', cmd_check), ('fix', cmd_fix)):
        s = sub.add_parser(name)
        s.add_argument('--tasks', required=True)
        s.add_argument('--runs', required=True)
        s.add_argument('--budget-usd', type=float, required=True)
        s.add_argument('--call-usd', type=float, required=True,
                       help='the cost counted for a call whose CLI reports none (Codex), and the per-turn cap')
        s.add_argument('--ids')
        if name == 'draft':
            s.add_argument('--author', choices=AUTHORS, required=True)
            s.add_argument('--model')
            s.add_argument('--effort')
        if name == 'check':
            s.add_argument('--arms', default=','.join(ARMS))
        if name == 'fix':
            s.add_argument('--arm', default='tests_cross', choices=ARMS)
        s.set_defaults(func=func)
    s = sub.add_parser('report')
    s.add_argument('--runs', required=True)
    s.add_argument('--json', action='store_true')
    s.set_defaults(func=cmd_report)
    a = p.parse_args(argv)
    return a.func(a)


if __name__ == '__main__':
    sys.exit(main())

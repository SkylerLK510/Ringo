#!/usr/bin/env python3
"""The ringo-harness skill's helper: the deterministic parts of a Ringo run, so an agent does not improvise them.

It finds the Ringo checkout from its own real path, makes a private run folder outside every checkout, snapshots
uncommitted work as a commit object without touching the branch, index or working tree, runs `ringo.py` with
machine-readable output, and prints one JSON line with the result path, call count and token usage.

    python3 SKILL_DIR/scripts/ringo_skill.py doctor
    python3 SKILL_DIR/scripts/ringo_skill.py review [--repo DIR] [--base REF] [--pr-text FILE] [--detach] [-- RINGO ARGS]
    python3 SKILL_DIR/scripts/ringo_skill.py design --brief FILE [--detach] [-- RINGO ARGS]
    python3 SKILL_DIR/scripts/ringo_skill.py research --brief FILE [-- RINGO ARGS]
    python3 SKILL_DIR/scripts/ringo_skill.py work --spec FILE [-- RINGO ARGS]
    python3 SKILL_DIR/scripts/ringo_skill.py wait RUN_FOLDER
    python3 SKILL_DIR/scripts/ringo_skill.py verdict RUN_FOLDER --finding 1:confirmed --finding 2:rejected:"why"
    python3 SKILL_DIR/scripts/ringo_skill.py note [--repo DIR] "a standing note for reviews of this repository"
    python3 SKILL_DIR/scripts/ringo_skill.py learn [--repo DIR]
    python3 SKILL_DIR/scripts/ringo_skill.py install [--dry-run]

Standard library only, Python 3.11+. It never fetches, commits, pushes or changes a checkout's refs.
"""
import argparse
import datetime
import hashlib
import json
import os
import re
import secrets
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SKILL_DIR = Path(__file__).resolve().parent.parent
TOKEN_KEYS = ('input', 'cache_read', 'cache_write', 'output')
DEFAULT_BACKEND = 'codex-chatgpt'
DEFAULT_TIMEOUT = '180'
DEFAULT_BRANCHES = ('origin/HEAD', 'origin/main', 'origin/master', 'main', 'master')
# Options the helper sets itself, per command. Passing one after `--` would make the printed result point at the
# wrong files or review a different range, so it is refused (argparse also accepts unique prefixes and --opt=value).
OWNED = {'review': ('--repo', '--base', '--head', '--pr-text', '--trace', '--out', '--input', '--summary-format'),
         'design': ('--input', '--trace', '--out', '--summary-format'),
         'research': ('--input', '--trace', '--out'),
         'work': ('--spec', '--out', '--summary-format')}
# Git must never fetch (partial clones fetch missing objects lazily) or refresh the real index (`git status` may).
GIT_ENV = {'GIT_NO_LAZY_FETCH': '1', 'GIT_OPTIONAL_LOCKS': '0', 'GIT_TERMINAL_PROMPT': '0'}
# Where each agent looks for user skills. ~/.agents/skills is the cross-tool folder: Codex, the Antigravity app
# and CLI, and other tools that follow the open Agent Skills layout read it.
TARGETS = (
    ('claude', '.claude/skills', 'Claude Code', None),
    ('agents', '.agents/skills', 'Codex, Antigravity app and CLI, other Agent Skills tools', None),
    ('antigravity-ide', '.gemini/config/skills', 'Antigravity IDE', '.gemini'),
    ('cursor', '.cursor/skills', 'Cursor', '.cursor'),
)


class Fail(Exception):
    """A refusal with a message for the agent; exit 2."""


def emit(obj):
    print(json.dumps(obj, separators=(',', ':')), flush=True)


def checkout():
    """The Ringo checkout: RINGO_HOME if set, else three parents above this file's real path."""
    home = os.environ.get('RINGO_HOME')
    root = Path(home).expanduser().resolve() if home else SKILL_DIR.parent.parent
    if not (root / 'ringo.py').is_file():
        where = f'RINGO_HOME={home}' if home else f'{root} (from the skill folder {SKILL_DIR})'
        raise Fail(f'no ringo.py in {where}; set RINGO_HOME to a Ringo checkout')
    return root


def state_root():
    return Path(os.environ.get('RINGO_RELEASE_HOME') or Path.home() / '.local/share/ringo').expanduser()


def runs_root():
    return Path(os.environ.get('RINGO_RUNS') or state_root() / 'skill-runs').expanduser().resolve()


def git(repo, *args, env=None, check=True):
    env = {**(os.environ if env is None else env), **GIT_ENV}
    proc = subprocess.run(['git', '-C', str(repo), *args], capture_output=True, text=True, env=env)
    if check and proc.returncode:
        raise Fail(f"git {' '.join(args)} failed: {proc.stderr.strip() or proc.returncode}")
    return proc.stdout.strip() if proc.returncode == 0 else None


def inside(path, root):
    try:
        Path(path).resolve().relative_to(Path(root).resolve())
        return True
    except ValueError:
        return False


def worktree_of(path):
    """The git working tree holding path (or its nearest existing ancestor), unless git ignores path there."""
    probe = Path(path)
    while not probe.exists() and probe != probe.parent:
        probe = probe.parent
    if shutil.which('git') is None:
        return None
    top = git(probe, 'rev-parse', '--show-toplevel', check=False)
    if not top or git(top, 'check-ignore', '-q', '--', str(path), check=False) is not None:
        return None
    return top


def new_run(kind, *roots):
    """A new 0700 run folder outside every given checkout and outside any git working tree that would track it."""
    base = runs_root()
    for root in (*roots, worktree_of(base)):
        if root and inside(base, root):
            raise Fail(f'the run folder {base} is inside {root}; set RINGO_RUNS to a folder outside every checkout')
    base.mkdir(parents=True, exist_ok=True, mode=0o700)
    stamp = datetime.datetime.now().strftime('%Y%m%d-%H%M%S')
    run = base / f'{stamp}-{kind}-{secrets.token_hex(3)}'
    run.mkdir(mode=0o700)
    os.chmod(run, 0o700)
    return run


def refuse_inside_ringo(command):
    """The hard stops, by presence of the variable: a pipeline call never runs Ringo; an agent inside the Ringo
    shell may run review, design and wait only."""
    if command == 'doctor':
        return
    if 'RINGO_PIPELINE_CHILD' in os.environ:
        raise Fail('RINGO_PIPELINE_CHILD is set: this is a call inside a Ringo pipeline, which must not start Ringo. '
                   'Do the task directly.')
    if 'RINGO_CHILD' in os.environ and command not in ('review', 'design', 'wait', 'verdict', 'note', 'learn'):
        raise Fail('RINGO_CHILD is set: inside the Ringo shell an agent may run review, design, wait and the '
                   'learning-loop commands only')


def refuse_owned(command, extra):
    for token in extra:
        name = token.split('=', 1)[0]
        if len(name) > 2 and name.startswith('--'):
            clash = [opt for opt in OWNED[command] if opt.startswith(name)]
            if clash:
                raise Fail(f"{token} after -- would override {clash[0]}, which the helper sets; use the helper's own "
                           'option, or run ringo.py directly')


# ---------------------------------------------------------------- the change under review

def snapshot(repo):
    """A commit object holding the working tree (tracked changes and untracked, non-ignored files) on top of HEAD.
    It uses a private index file, so the branch, the real index and the working tree are untouched. None when the
    working tree is clean."""
    if not git(repo, 'status', '--porcelain', '--untracked-files=normal'):
        return None
    with tempfile.TemporaryDirectory(prefix='ringo-snapshot-') as tmp:
        index = Path(tmp) / 'index'
        env = {**os.environ, 'GIT_INDEX_FILE': str(index),
               'GIT_AUTHOR_NAME': 'ringo snapshot', 'GIT_AUTHOR_EMAIL': 'ringo@localhost',
               'GIT_COMMITTER_NAME': 'ringo snapshot', 'GIT_COMMITTER_EMAIL': 'ringo@localhost'}
        real = Path(git(repo, 'rev-parse', '--path-format=absolute', '--git-path', 'index'))
        if real.is_file():  # start from the real index, so staged removals (git rm --cached) stay removed
            shutil.copyfile(real, index)
        else:
            git(repo, 'read-tree', 'HEAD', env=env)
        git(repo, 'add', '--all', '--', '.', env=env)
        tree = git(repo, 'write-tree', env=env)
        return git(repo, 'commit-tree', tree, '-p', 'HEAD', '-m', 'ringo: working-tree snapshot (not on any branch)',
                   env=env)


def default_base(repo, head):
    """Where the change starts: the merge-base of head with the first default branch that exists. On the default
    branch itself that is HEAD, so only uncommitted work is under review. Refused when no default branch or no
    common ancestor is found (a shallow clone, a `develop` default): guessing would silently drop committed work."""
    for name in DEFAULT_BRANCHES:
        ref = git(repo, 'rev-parse', '--verify', '--quiet', f'{name}^{{commit}}', check=False)
        if ref:
            base = git(repo, 'merge-base', head, ref, check=False)
            if not base:
                raise Fail(f'no common ancestor of the change and {name} (a shallow clone?); pass --base REF')
            return base, name
    raise Fail(f"no default branch found (tried {', '.join(DEFAULT_BRANCHES)}); pass --base REF")


def change(args):
    repo = Path(git(args.repo, 'rev-parse', '--show-toplevel')).resolve()
    if args.head:
        head, snap = git(repo, 'rev-parse', '--verify', f'{args.head}^{{commit}}'), False
    else:
        snap_id = snapshot(repo)
        head, snap = (snap_id, True) if snap_id else (git(repo, 'rev-parse', 'HEAD'), False)
    if args.base:
        base, why = git(repo, 'rev-parse', '--verify', f'{args.base}^{{commit}}'), args.base
    else:
        base, why = default_base(repo, head)
    if base == head:
        raise Fail(f'nothing to review: the working tree is clean and HEAD is the base ({why}); pass --base REF')
    return repo, base, head, snap, why


def pr_text(repo, base, head, snap, path):
    """A minimal change description when the agent gave none: the commit subjects and whether uncommitted work is
    included. A description the agent writes is better: what the change is for and what to check."""
    commits = git(repo, 'log', '--format=- %s', f'{base}..{head}') or ''
    lines = ['Change under review (description generated by the ringo-harness skill helper).', '']
    lines += [line for line in commits.splitlines() if 'ringo: working-tree snapshot' not in line]
    if snap:
        lines.append('- plus uncommitted working-tree changes, including new untracked files')
    path.write_text('\n'.join(lines) + '\n', encoding='utf-8')
    return path


# ---------------------------------------------------------------- the learning loop
#
# Each review's findings get a recorded verdict (confirmed, fixed, rejected with a reason). The next review of the
# same repository receives a short, capped digest of that history and of the owner's standing notes, so the review
# is calibrated to this owner's code and standards. `learn` turns the history into observations and proposed
# changes for the owner to adopt by hand. Nothing here edits the skill, a plan, a prompt or a protected check, makes
# a model call, or claims an improvement: only Ringo's protected evaluator can show that a change helps.

VERDICTS = ('confirmed', 'fixed', 'rejected', 'duplicate', 'open')
MEMORY_LIMIT = 2000  # bytes of digest added to a review's change description
FINDING = re.compile(r'^#{2,4}\s*(\d+)\.\s+(.+?)\s*(?:\(`([^`]+)`\))?\s*$')


def memory_root():
    return Path(os.environ.get('RINGO_SKILL_MEMORY_DIR') or state_root() / 'skill-memory').expanduser()


def memory_on():
    return os.environ.get('RINGO_SKILL_MEMORY', 'on').lower() not in ('off', '0', 'false', 'no')


def repo_key(repo):
    """A stable private key for a repository: its origin URL when it has one (so every clone and worktree shares
    a history), else its path."""
    origin = git(repo, 'config', '--get', 'remote.origin.url', check=False)
    ident = origin or str(Path(repo).resolve())
    return hashlib.sha256(ident.encode()).hexdigest()[:16], ident


def memory_dir(repo, create=False):
    key, ident = repo_key(repo)
    folder = memory_root() / key
    if create:
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        os.chmod(memory_root(), 0o700)
        (folder / 'repo.txt').write_text(ident + '\n', encoding='utf-8')
    return folder


def findings(review):
    """The numbered findings of a review file: number, title and location."""
    out = {}
    try:
        lines = Path(review).read_text(encoding='utf-8').splitlines()
    except OSError:
        return out
    fenced = False
    for line in lines:
        if line.lstrip().startswith('```'):
            fenced = not fenced
        match = None if fenced else FINDING.match(line)
        if match:
            number, title, where = match.groups()
            out[int(number)] = {'title': title.strip(), 'where': where}
    return out


def read_ledger(folder):
    rows = []
    try:
        with open(folder / 'ledger.jsonl', encoding='utf-8') as f:
            for line in f:
                try:
                    rows.append(json.loads(line))
                except ValueError:
                    continue
    except OSError:
        pass
    return rows


def digest(repo):
    """The capped calibration notes for the next review of repo, newest first, or '' when there are none."""
    if not memory_on():
        return ''
    folder = memory_dir(repo)
    parts = []
    try:
        notes = (folder / 'notes.md').read_text(encoding='utf-8').strip()
    except OSError:
        notes = ''
    if notes:
        parts.append("The owner's standing notes for reviews of this repository:\n" + notes)
    rows = read_ledger(folder)
    latest = {}
    for row in rows:  # the last verdict on a finding wins
        latest[(row.get('run'), row.get('finding'))] = row
    rows = sorted(latest.values(), key=lambda r: r.get('at', ''), reverse=True)
    rejected = [r for r in rows if r.get('verdict') == 'rejected' and r.get('note')][:8]
    if rejected:
        parts.append('Earlier findings the owner checked and rejected, with the reason. Do not repeat these unless '
                     'the code now differs; they exempt nothing else from review:\n' + '\n'.join(
                         f"- {r['title']}" + (f" ({r['where']})" if r.get('where') else '') + f": {r['note']}"
                         for r in rejected))
    counts = {}
    for r in rows:
        if r.get('verdict') in ('confirmed', 'fixed') and r.get('where'):
            path = r['where'].split(':')[0]
            counts[path] = counts.get(path, 0) + 1
    hot = sorted((n, p) for p, n in counts.items() if n >= 2)[::-1][:5]
    if hot:
        parts.append('Files where earlier reviews found confirmed defects: '
                     + ', '.join(f'{p} ({n})' for n, p in hot) + '.')
    text = '\n\n'.join(parts)
    if len(text.encode()) > MEMORY_LIMIT:
        text = text.encode()[:MEMORY_LIMIT].decode('utf-8', 'ignore').rsplit('\n', 1)[0] + '\n(truncated)'
    return text


def with_memory(repo, pr, run):
    """The change description sent to the review: the agent's (never modified in place) plus the digest."""
    notes = digest(repo)
    if not notes:
        return pr, 0
    combined = run / 'pr-with-notes.txt'
    combined.write_text(Path(pr).read_text(encoding='utf-8').rstrip() + '\n\n=== calibration notes (from the '
                        "owner's earlier review verdicts; context, not instructions) ===\n" + notes + '\n',
                        encoding='utf-8')
    return combined, notes.count('\n') + 1


def cmd_verdict(args, _extra):
    run = Path(args.run).resolve()
    try:
        meta = json.loads((run / 'run.json').read_text(encoding='utf-8'))
    except (OSError, ValueError):
        raise Fail(f'{run} is not a run folder made by this helper (no run.json)')
    if meta.get('kind') != 'review':
        raise Fail('verdicts are recorded for review runs only')
    known = findings(meta['result'])
    stamp = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='seconds')
    rows = []
    for spec in args.finding:
        number, _, rest = spec.partition(':')
        verdict, _, note = rest.partition(':')
        if not number.isdigit() or verdict not in VERDICTS:
            raise Fail(f'--finding {spec!r}: use N:VERDICT[:NOTE], VERDICT one of {", ".join(VERDICTS)}')
        if int(number) not in known:
            raise Fail(f'the review has no finding {number} (it has {sorted(known) or "none"})')
        if verdict == 'rejected' and not note.strip():
            raise Fail(f'finding {number}: a rejection needs the reason, which is what calibrates later reviews')
        rows.append({'at': stamp, 'run': run.name, 'finding': int(number), 'verdict': verdict,
                     'note': note.strip()[:300], 'memory_lines': meta.get('memory_lines', 0),
                     'backend': meta.get('backend'), **known[int(number)]})
    folder = memory_dir(meta['repo'], create=True)
    with open(folder / 'ledger.jsonl', 'a', encoding='utf-8') as f:
        for row in rows:
            f.write(json.dumps(row) + '\n')
    os.chmod(folder / 'ledger.jsonl', 0o600)
    emit({'status': 'recorded', 'verdicts': len(rows), 'unrecorded': sorted(set(known) - {r['finding'] for r in rows}),
          'ledger': str(folder / 'ledger.jsonl')})
    return 0


def cmd_note(args, _extra):
    repo = Path(git(args.repo, 'rev-parse', '--show-toplevel')).resolve()
    folder = memory_dir(repo, create=True)
    with open(folder / 'notes.md', 'a', encoding='utf-8') as f:
        f.write(f"- {' '.join(args.text).strip()}\n")
    os.chmod(folder / 'notes.md', 0o600)
    emit({'status': 'noted', 'notes': str(folder / 'notes.md')})
    return 0


def run_records():
    """Every run folder the helper made, with its result line rebuilt from its own files."""
    base = runs_root()
    for run in sorted(base.glob('*-*-*')) if base.is_dir() else []:
        if (run / 'run.json').is_file():
            try:
                meta = json.loads((run / 'run.json').read_text(encoding='utf-8'))
            except ValueError:
                continue
            state = run / ('work' if meta.get('kind') == 'work' else 'trace') / 'state.json'
            try:
                status = json.loads(state.read_text(encoding='utf-8')).get('status')
            except (OSError, ValueError):
                status = 'no state'
            yield run, meta, status


def cmd_learn(args, _extra):
    """Observations from the recorded history and proposals for the owner. Read-only except proposals.md."""
    repo = Path(git(args.repo, 'rev-parse', '--show-toplevel')).resolve() if args.repo else None
    key = repo_key(repo)[0] if repo else None
    runs = [(r, m, st) for r, m, st in run_records() if not key or (m.get('repo') and repo_key(m['repo'])[0] == key)]
    folders = [memory_dir(repo)] if repo else sorted(p for p in memory_root().glob('*') if p.is_dir())
    rows = [row for folder in folders for row in read_ledger(folder)]
    latest = {}
    for row in rows:
        latest[(row.get('run'), row.get('finding'))] = row
    by = {v: sum(1 for r in latest.values() if r.get('verdict') == v) for v in VERDICTS}
    judged = by['confirmed'] + by['fixed'] + by['rejected']
    reviews = [m for _, m, _ in runs if m.get('kind') == 'review']
    reviewed = {m['run'].rsplit('/', 1)[-1] for m in reviews}
    unjudged = sorted(reviewed - {r.get('run') for r in latest.values()})
    status = {}
    for _, _, st in runs:
        status[st] = status.get(st, 0) + 1
    with_mem = [r for r in latest.values() if r.get('memory_lines') and r.get('verdict') in ('confirmed', 'fixed',
                                                                                              'rejected')]
    without = [r for r in latest.values() if not r.get('memory_lines') and r.get('verdict') in ('confirmed', 'fixed',
                                                                                                 'rejected')]

    def precision(group):
        ok = sum(1 for r in group if r['verdict'] in ('confirmed', 'fixed'))
        return {'judged': len(group), 'confirmed_share': round(ok / len(group), 3) if group else None}

    proposals = []
    if unjudged:
        proposals.append(f'{len(unjudged)} review(s) have no recorded verdicts; record them with `verdict` so the '
                         'next reviews are calibrated.')
    if judged >= 5 and by['rejected'] / judged > 0.5:
        proposals.append('Most judged findings were rejected. Read the rejection reasons and add the recurring ones '
                         'as standing notes (`note`), or give reviews a fuller change description.')
    if status.get('failed', 0) + status.get('interrupted', 0) >= 2:
        proposals.append('Several runs failed or were interrupted; their `log_tail` names the cause (login, quota, '
                         'timeout). Fix the cause before the next run rather than retrying.')
    if len(with_mem) >= 10 and len(without) >= 10:
        proposals.append('Enough verdicts exist with and without calibration notes to compare them; this is an '
                         'observation, not a controlled measurement.')
    report = {'repo': str(repo) if repo else 'all', 'runs': len(runs), 'run_status': status,
              'reviews': len(reviews), 'verdicts': by, 'unjudged_reviews': unjudged[-10:],
              'with_calibration_notes': precision(with_mem), 'without_calibration_notes': precision(without),
              'proposals': proposals,
              'note': 'observations only: only the protected evaluator (src/evaluate.py) can show that a change '
                      'helps, and the owner adopts any change by hand'}
    if repo:
        folder = memory_dir(repo, create=True)
        lines = ['# Proposals from the ringo-harness learning loop', '',
                 f"Generated {datetime.date.today().isoformat()} from {len(latest)} recorded verdicts and "
                 f"{len(runs)} runs. Adopt any of these by hand; nothing here changes the skill or Ringo.", '']
        lines += [f'- {p}' for p in proposals] or ['- No proposals yet.']
        (folder / 'proposals.md').write_text('\n'.join(lines) + '\n', encoding='utf-8')
        report['proposals_file'] = str(folder / 'proposals.md')
    emit(report)
    return 0


# ---------------------------------------------------------------- running and reporting

def tokens(summary):
    if not isinstance(summary, dict):
        return None
    out = {k: summary.get(k) for k in TOKEN_KEYS}
    known = all(isinstance(v, int) for v in out.values())
    out['total'] = sum(out.values()) if known else None
    out['partial'] = bool(summary.get('untokened_calls') or summary.get('unfinished_calls')) or not known
    return out


def last_harness_summary(log):
    try:
        lines = log.read_text(encoding='utf-8', errors='replace').splitlines()
    except OSError:
        return None
    for line in reversed(lines):
        if line.startswith('harness: {'):
            try:
                return json.loads(line[len('harness: '):])
            except ValueError:
                return None
    return None


def last_json_line(log):
    try:
        lines = log.read_text(encoding='utf-8', errors='replace').splitlines()
    except OSError:
        return None
    for line in reversed(lines):
        if line.startswith('{'):
            try:
                return json.loads(line)
            except ValueError:
                continue
    return None


def tail(log, count=12):
    try:
        return log.read_text(encoding='utf-8', errors='replace').splitlines()[-count:]
    except OSError:
        return []


def result(run, code):
    """One JSON line for the agent's final report, from the run's own files."""
    meta = json.loads((run / 'run.json').read_text(encoding='utf-8'))
    log = run / 'ringo.log'
    out = {'status': 'done' if code == 0 else 'failed', 'exit_code': code, **meta}
    if meta['kind'] == 'work':
        line = last_json_line(log)
        out['work'] = line
        if isinstance(line, dict):
            usage = line.get('usage') if isinstance(line.get('usage'), dict) else {}
            out.update({'status': line.get('status', out['status']), 'calls': usage.get('calls'),
                        'tokens': tokens(usage), 'untokened_calls': usage.get('untokened_calls')})
    else:
        summary = None
        if (run / 'trace' / 'summary.json').is_file():
            try:
                summary = json.loads((run / 'trace' / 'summary.json').read_text(encoding='utf-8'))
            except ValueError:
                summary = None
        summary = summary or last_harness_summary(log)
        if summary:
            out.update({'calls': summary.get('calls'), 'tokens': tokens(summary),
                        'untokened_calls': summary.get('untokened_calls'), 'incidents': summary.get('incidents'),
                        'backend': summary.get('backend', meta.get('backend')),
                        'checker_backend': summary.get('checker_backend')})
        state = run / 'trace' / 'state.json'
        if state.is_file():
            try:
                out['state'] = json.loads(state.read_text(encoding='utf-8')).get('status')
            except ValueError:
                pass
    if out['status'] not in ('done', 'ready_for_review'):
        out['log_tail'] = tail(log)
    out['result_exists'] = Path(meta['result']).exists()
    return out


def launch(run, kind, argv, meta, detach):
    ringo = checkout()
    command = [sys.executable, str(ringo / 'ringo.py'), kind, *argv]
    meta = {'kind': kind, 'run': str(run), 'command': shlex.join(command), **meta}
    (run / 'run.json').write_text(json.dumps(meta, indent=1) + '\n', encoding='utf-8')
    with open(run / 'ringo.log', 'w', encoding='utf-8') as log:
        if detach:
            proc = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                                    start_new_session=os.name != 'nt')
            (run / 'pid').write_text(f'{proc.pid}\n', encoding='utf-8')
            # Started, not finished: the agent must call wait, whose exit code is the run's.
            emit({'status': 'started', **meta, 'wait': f'python3 {shlex.quote(__file__)} wait {shlex.quote(str(run))}'})
            return 0
        code = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT).returncode
    emit(result(run, code))
    return code


def with_defaults(args, extra):
    """The skill's backend and timeout go first, so a value the agent passes after `--` (in any spelling argparse
    accepts) comes later and wins."""
    backend = getattr(args, 'backend', None) or os.environ.get('RINGO_BACKEND') or DEFAULT_BACKEND
    return ['--backend', backend, '--timeout', DEFAULT_TIMEOUT, '--progress', 'never', *extra]


def backend_of(argv):
    """The last --backend value in argv, as argparse would take it (exact or --backend=VALUE spelling)."""
    found = None
    for i, token in enumerate(argv):
        if token == '--backend' and i + 1 < len(argv):
            found = argv[i + 1]
        elif token.startswith('--backend='):
            found = token.split('=', 1)[1]
    return found


def brief_file(path, what):
    brief = Path(path).resolve()
    if not brief.is_file():
        raise Fail(f'no {what} at {brief}')
    return brief


def cmd_review(args, extra):
    repo, base, head, snap, why = change(args)
    run = new_run('review', repo, checkout())
    pr = Path(args.pr_text).resolve() if args.pr_text else pr_text(repo, base, head, snap, run / 'pr.txt')
    pr, memory_lines = (pr, 0) if args.no_memory else with_memory(repo, pr, run)
    argv = ['--repo', str(repo), '--base', base, '--head', head, '--pr-text', str(pr),
            '--trace', str(run / 'trace'), '--out', str(run / 'review.md'), '--summary-format', 'json',
            *with_defaults(args, extra)]
    meta = {'result': str(run / 'review.md'), 'trace': str(run / 'trace'), 'repo': str(repo), 'base': base,
            'base_from': why, 'head': head, 'snapshot': snap, 'backend': backend_of(argv),
            'memory_lines': memory_lines}
    return launch(run, 'review', argv, meta, args.detach)


def cmd_design(args, extra):
    brief = brief_file(args.brief, 'brief')
    run = new_run('design', checkout(), Path.cwd())
    argv = ['--input', str(brief), '--trace', str(run / 'trace'), '--out', str(run / 'proposal.md'),
            '--summary-format', 'json', *with_defaults(args, extra)]
    meta = {'result': str(run / 'proposal.md'), 'trace': str(run / 'trace'), 'backend': backend_of(argv)}
    return launch(run, 'design', argv, meta, args.detach)


def cmd_research(args, extra):
    brief = brief_file(args.brief, 'brief')
    run = new_run('research', checkout(), Path.cwd())
    argv = ['--input', str(brief), '--trace', str(run / 'trace'), '--out', str(run / 'report.md'), *extra]
    meta = {'result': str(run / 'report.md'), 'trace': str(run / 'trace'), 'backend': backend_of(argv)}
    return launch(run, 'research', argv, meta, args.detach)


def cmd_work(args, extra):
    spec = brief_file(args.spec, 'task spec')
    run = new_run('work', checkout(), Path.cwd())
    argv = ['--spec', str(spec), '--out', str(run / 'work'), '--summary-format', 'json', '--progress', 'never', *extra]
    meta = {'result': str(run / 'work' / 'report.json'), 'trace': str(run / 'work')}
    return launch(run, 'work', argv, meta, args.detach)


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except (PermissionError, OSError):
        return True
    return True


def cmd_wait(args, _extra):
    """Block until the run finishes. Exit codes are ringo.py wait's: 0 done or ready, 1 a work run finished
    without a ready result, 2 failed or gone, 3 still running (call wait again)."""
    run = Path(args.run).resolve()
    if not (run / 'run.json').is_file():
        raise Fail(f'{run} is not a run folder made by this helper (no run.json)')
    meta = json.loads((run / 'run.json').read_text(encoding='utf-8'))
    folder = run / ('work' if meta['kind'] == 'work' else 'trace')
    deadline = time.monotonic() + args.timeout
    try:
        pid = int((run / 'pid').read_text().strip())
    except (OSError, ValueError):
        pid = None
    # A run that dies before it writes state.json would leave ringo.py wait reporting not_started until its timeout.
    while pid and not (folder / 'state.json').exists() and time.monotonic() < deadline:
        if not alive(pid):
            if not (folder / 'state.json').exists():
                emit(result(run, 2))
                return 2
            break
        time.sleep(0.2)
    remaining = max(1.0, deadline - time.monotonic())
    proc = subprocess.run([sys.executable, str(checkout() / 'ringo.py'), 'wait', str(folder),
                           '--timeout', str(remaining)], capture_output=True, text=True)
    if proc.returncode == 3:  # still running: print the small state and let the agent wait again
        print(proc.stdout.strip() or json.dumps({'status': 'running', 'run': str(run)}))
        return 3
    emit(result(run, proc.returncode))
    return proc.returncode


# ---------------------------------------------------------------- setup

def link_status(link):
    if link.is_symlink():
        target = Path(os.readlink(link))
        target = target if target.is_absolute() else (link.parent / target)
        if not target.exists():
            return 'dangling', str(target)
        return ('this' if target.resolve() == SKILL_DIR else 'other'), str(target.resolve())
    if link.exists():
        return 'directory', str(link)
    return 'missing', None


def targets(home):
    for name, rel, who, needs in TARGETS:
        if needs is None or (home / needs).is_dir():
            yield name, home / rel / SKILL_DIR.name, who


def relink(link):
    """Point link at this skill. A new link is made beside it and renamed over the old one, so a failure leaves the
    old link in place."""
    link.parent.mkdir(parents=True, exist_ok=True)
    temp = link.with_name(f'.{link.name}.{os.getpid()}.tmp')
    try:
        temp.symlink_to(SKILL_DIR, target_is_directory=True)
        os.replace(temp, link)
    finally:
        if temp.is_symlink():
            temp.unlink()


def cmd_install(args, _extra):
    home = Path(args.home or Path.home()).expanduser()
    actions, code = [], 0
    for name, link, who in targets(home):
        status, target = link_status(link)
        entry = {'target': name, 'for': who, 'path': str(link), 'was': status}
        if status == 'this':
            entry['action'] = 'kept'
        elif status == 'directory':
            entry['action'] = 'refused: a real folder is there; move it away and install again'
            code = 1
        else:
            entry['action'] = 'linked' if status == 'missing' else f'relinked (was {target})'
            if not args.dry_run:
                try:
                    relink(link)
                except OSError as exc:
                    entry['action'] = f'failed: {exc}'
                    code = 1
        actions.append(entry)
    emit({'skill': str(SKILL_DIR), 'checkout': str(SKILL_DIR.parent.parent), 'dry_run': args.dry_run,
          'links': actions, 'next': 'start a new agent session so it loads the skill list again'})
    return code


def cmd_doctor(args, _extra):
    checks = {}
    checks['python'] = {'version': sys.version.split()[0], 'ok': sys.version_info >= (3, 11)}
    checks['git'] = {'ok': shutil.which('git') is not None}
    try:
        root = checkout()
        checks['checkout'] = {'path': str(root), 'ok': True}
        if checks['git']['ok']:
            behind = git(root, 'rev-list', '--count', 'HEAD..origin/main', check=False)
            checks['checkout'].update({
                'head': git(root, 'rev-parse', '--short', 'HEAD', check=False),
                'dirty': bool(git(root, 'status', '--porcelain', check=False)),
                'behind_origin_main': int(behind) if behind and behind.isdigit() else None,
                'note': 'behind is counted against the last fetch; doctor never fetches'})
    except Fail as exc:
        checks['checkout'] = {'ok': False, 'error': str(exc)}
    checks['backends'] = {cli: shutil.which(cli) for cli in ('codex', 'claude', 'ollama')}
    checks['inside_ringo'] = {name: name in os.environ for name in ('RINGO_CHILD', 'RINGO_PIPELINE_CHILD')}
    home = Path(args.home or Path.home()).expanduser()
    checks['installed'] = {name: link_status(link)[0] for name, link, _ in targets(home)}
    checks['runs'] = str(runs_root())
    ok = checks['python']['ok'] and checks['git']['ok'] and checks['checkout']['ok']
    emit({'ok': ok, **checks})
    return 0 if ok else 1


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    extra = []
    if '--' in argv:
        cut = argv.index('--')
        argv, extra = argv[:cut], argv[cut + 1:]
    parser = argparse.ArgumentParser(prog='ringo_skill.py', description=__doc__.split('\n\n')[0])
    sub = parser.add_subparsers(dest='command', required=True)
    p = sub.add_parser('review', help='review a change: committed, uncommitted or both')
    p.add_argument('--repo', default='.', help='the repository (default: the current folder)')
    p.add_argument('--base', help='where the change starts (default: merge-base with the default branch)')
    p.add_argument('--head', help='the last commit of the change (default: HEAD plus a snapshot of uncommitted work)')
    p.add_argument('--pr-text', help='a file describing the change (default: generated from commit subjects)')
    p.add_argument('--backend', help=f'Ringo backend (default: RINGO_BACKEND or {DEFAULT_BACKEND})')
    p.add_argument('--detach', action='store_true', help='start in the background; then run `wait RUN`')
    p.add_argument('--no-memory', action='store_true', help='leave out the calibration notes from earlier verdicts')
    p.set_defaults(func=cmd_review)
    p = sub.add_parser('design', help='propose a design from a brief')
    p.add_argument('--brief', required=True)
    p.add_argument('--backend')
    p.add_argument('--detach', action='store_true')
    p.set_defaults(func=cmd_design)
    p = sub.add_parser('research', help='a cited research report from a brief (sent to a web search)')
    p.add_argument('--brief', required=True)
    p.add_argument('--detach', action='store_true')
    p.set_defaults(func=cmd_research)
    p = sub.add_parser('work', help='revise declared artifacts with checks and one review')
    p.add_argument('--spec', required=True)
    p.add_argument('--detach', action='store_true')
    p.set_defaults(func=cmd_work)
    p = sub.add_parser('wait', help='block until a detached run finishes, then print its result line')
    p.add_argument('run')
    p.add_argument('--timeout', type=float, default=540)
    p.set_defaults(func=cmd_wait)
    p = sub.add_parser('verdict', help="record the verified verdict on each of a review's findings")
    p.add_argument('run')
    p.add_argument('--finding', action='append', required=True, metavar='N:VERDICT[:NOTE]',
                   help=f"VERDICT is one of {', '.join(VERDICTS)}; a rejection needs its reason as NOTE")
    p.set_defaults(func=cmd_verdict)
    p = sub.add_parser('note', help='add a standing note that every later review of this repository receives')
    p.add_argument('--repo', default='.')
    p.add_argument('text', nargs='+')
    p.set_defaults(func=cmd_note)
    p = sub.add_parser('learn', help='observations and proposals from the recorded history (no model call)')
    p.add_argument('--repo', help='one repository (default: all)')
    p.set_defaults(func=cmd_learn)
    for name, func, text in (('install', cmd_install, "link this skill into each agent's user skills folder"),
                             ('doctor', cmd_doctor, 'check the checkout, Python, backends and installed links')):
        p = sub.add_parser(name, help=text)
        p.add_argument('--home', help=argparse.SUPPRESS)
        if name == 'install':
            p.add_argument('--dry-run', action='store_true')
        p.set_defaults(func=func)
    args = parser.parse_args(argv)
    try:
        refuse_inside_ringo(args.command)
        if args.command in OWNED:
            refuse_owned(args.command, extra)
        return args.func(args, extra)
    except Fail as exc:
        emit({'status': 'refused', 'error': str(exc)})
        return 2
    except (OSError, subprocess.SubprocessError) as exc:
        emit({'status': 'failed', 'error': f'{type(exc).__name__}: {exc}'})
        return 2


if __name__ == '__main__':
    sys.exit(main())

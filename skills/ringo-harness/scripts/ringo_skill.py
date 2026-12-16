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
    python3 SKILL_DIR/scripts/ringo_skill.py install [--dry-run]

Standard library only, Python 3.11+. It never fetches, commits, pushes or changes a checkout's refs.
"""
import argparse
import datetime
import json
import os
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
    if command in ('install', 'doctor'):
        return
    if 'RINGO_PIPELINE_CHILD' in os.environ:
        raise Fail('RINGO_PIPELINE_CHILD is set: this is a call inside a Ringo pipeline, which must not start Ringo. '
                   'Do the task directly.')
    if 'RINGO_CHILD' in os.environ and command not in ('review', 'design', 'wait'):
        raise Fail('RINGO_CHILD is set: inside the Ringo shell an agent may run review, design or wait only')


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
    argv = ['--repo', str(repo), '--base', base, '--head', head, '--pr-text', str(pr),
            '--trace', str(run / 'trace'), '--out', str(run / 'review.md'), '--summary-format', 'json',
            *with_defaults(args, extra)]
    meta = {'result': str(run / 'review.md'), 'trace': str(run / 'trace'), 'repo': str(repo), 'base': base,
            'base_from': why, 'head': head, 'snapshot': snap, 'backend': backend_of(argv)}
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

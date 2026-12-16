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
from pathlib import Path

SKILL_DIR = Path(__file__).resolve().parent.parent
TOKEN_KEYS = ('input', 'cache_read', 'cache_write', 'output')
DEFAULT_BACKEND = 'codex-chatgpt'
DEFAULT_TIMEOUT = '180'
DEFAULT_BRANCHES = ('origin/HEAD', 'origin/main', 'origin/master', 'main', 'master')
# Where each agent looks for user skills. ~/.agents/skills is the cross-tool folder: Codex, the Antigravity app
# and CLI, and other tools that follow the open Agent Skills layout read it.
TARGETS = (
    ('claude', '.claude/skills', 'Claude Code', '.claude'),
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


def new_run(kind, *roots):
    """A new 0700 run folder outside every given checkout."""
    base = runs_root()
    for root in roots:
        if root and inside(base, root):
            raise Fail(f'the run folder {base} is inside {root}; set RINGO_RUNS to a folder outside every checkout')
    base.mkdir(parents=True, exist_ok=True, mode=0o700)
    stamp = datetime.datetime.now().strftime('%Y%m%d-%H%M%S')
    run = base / f'{stamp}-{kind}-{secrets.token_hex(3)}'
    run.mkdir(mode=0o700)
    os.chmod(run, 0o700)
    return run


def refuse_inside_pipeline():
    if os.environ.get('RINGO_PIPELINE_CHILD'):
        raise Fail('RINGO_PIPELINE_CHILD is set: this is a call inside a Ringo pipeline, which must not start Ringo. '
                   'Do the task directly.')


# ---------------------------------------------------------------- the change under review

def snapshot(repo):
    """A commit object holding the working tree (tracked changes and untracked, non-ignored files) on top of HEAD.
    It uses a private index file, so the branch, the real index and the working tree are untouched. None when the
    working tree is clean."""
    if not git(repo, 'status', '--porcelain', '--untracked-files=normal'):
        return None
    with tempfile.TemporaryDirectory(prefix='ringo-snapshot-') as tmp:
        env = {**os.environ, 'GIT_INDEX_FILE': str(Path(tmp) / 'index'),
               'GIT_AUTHOR_NAME': 'ringo snapshot', 'GIT_AUTHOR_EMAIL': 'ringo@localhost',
               'GIT_COMMITTER_NAME': 'ringo snapshot', 'GIT_COMMITTER_EMAIL': 'ringo@localhost'}
        git(repo, 'read-tree', 'HEAD', env=env)
        git(repo, 'add', '--all', '--', '.', env=env)
        tree = git(repo, 'write-tree', env=env)
        return git(repo, 'commit-tree', tree, '-p', 'HEAD', '-m', 'ringo: working-tree snapshot (not on any branch)',
                   env=env)


def default_base(repo, head):
    """Where the change starts: the merge-base of HEAD with the default branch, or HEAD itself when HEAD is on it
    (then only uncommitted work is under review)."""
    for name in DEFAULT_BRANCHES:
        ref = git(repo, 'rev-parse', '--verify', '--quiet', f'{name}^{{commit}}', check=False)
        if ref:
            base = git(repo, 'merge-base', 'HEAD', ref, check=False)
            if base:
                return base, name
    return git(repo, 'rev-parse', 'HEAD'), 'HEAD'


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
            out['status'] = line.get('status', out['status'])
            out['tokens'] = tokens(line.get('usage'))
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
    log = open(run / 'ringo.log', 'w', encoding='utf-8')
    with log:
        if detach:
            proc = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                                    start_new_session=os.name != 'nt')
            (run / 'pid').write_text(f'{proc.pid}\n', encoding='utf-8')
            emit({'status': 'started', **meta, 'wait': f'python3 {shlex.quote(__file__)} wait {shlex.quote(str(run))}'})
            return 0
        code = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT).returncode
    emit(result(run, code))
    return code


def common(args, extra):
    """Ringo flags every review/design run gets unless the agent passed its own after `--`."""
    out = list(extra)
    if '--backend' not in extra:
        out += ['--backend', args.backend or os.environ.get('RINGO_BACKEND') or DEFAULT_BACKEND]
    if '--timeout' not in extra:
        out += ['--timeout', DEFAULT_TIMEOUT]
    return out + ['--progress', 'never', '--summary-format', 'json']


def backend_of(argv):
    return argv[argv.index('--backend') + 1] if '--backend' in argv else None


def cmd_review(args, extra):
    refuse_inside_pipeline()
    repo, base, head, snap, why = change(args)
    run = new_run('review', repo, checkout())
    pr = Path(args.pr_text).resolve() if args.pr_text else pr_text(repo, base, head, snap, run / 'pr.txt')
    argv = ['--repo', str(repo), '--base', base, '--head', head, '--pr-text', str(pr),
            '--trace', str(run / 'trace'), '--out', str(run / 'review.md'), *common(args, extra)]
    meta = {'result': str(run / 'review.md'), 'trace': str(run / 'trace'), 'repo': str(repo), 'base': base,
            'base_from': why, 'head': head, 'snapshot': snap, 'backend': backend_of(argv)}
    return launch(run, 'review', argv, meta, args.detach)


def cmd_design(args, extra):
    refuse_inside_pipeline()
    brief = Path(args.brief).resolve()
    if not brief.is_file():
        raise Fail(f'no brief at {brief}')
    run = new_run('design', checkout())
    argv = ['--input', str(brief), '--trace', str(run / 'trace'), '--out', str(run / 'proposal.md'),
            *common(args, extra)]
    meta = {'result': str(run / 'proposal.md'), 'trace': str(run / 'trace'), 'backend': backend_of(argv)}
    return launch(run, 'design', argv, meta, args.detach)


def cmd_research(args, extra):
    refuse_inside_pipeline()
    if os.environ.get('RINGO_CHILD'):
        raise Fail('RINGO_CHILD is set: inside the Ringo shell an agent may run review, design or wait only')
    brief = Path(args.brief).resolve()
    if not brief.is_file():
        raise Fail(f'no brief at {brief}')
    run = new_run('research', checkout())
    argv = ['--input', str(brief), '--trace', str(run / 'trace'), '--out', str(run / 'report.md'), *extra]
    meta = {'result': str(run / 'report.md'), 'trace': str(run / 'trace'), 'backend': backend_of(argv)}
    return launch(run, 'research', argv, meta, args.detach)


def cmd_work(args, extra):
    refuse_inside_pipeline()
    if os.environ.get('RINGO_CHILD'):
        raise Fail('RINGO_CHILD is set: inside the Ringo shell an agent may run review, design or wait only')
    spec = Path(args.spec).resolve()
    if not spec.is_file():
        raise Fail(f'no task spec at {spec}')
    run = new_run('work', checkout())
    argv = ['--spec', str(spec), '--out', str(run / 'work'), '--progress', 'never', '--summary-format', 'json', *extra]
    meta = {'result': str(run / 'work' / 'report.json'), 'trace': str(run / 'work')}
    return launch(run, 'work', argv, meta, args.detach)


def cmd_wait(args, _extra):
    run = Path(args.run).resolve()
    if not (run / 'run.json').is_file():
        raise Fail(f'{run} is not a run folder made by this helper (no run.json)')
    meta = json.loads((run / 'run.json').read_text(encoding='utf-8'))
    folder = run / ('work' if meta['kind'] == 'work' else 'trace')
    proc = subprocess.run([sys.executable, str(checkout() / 'ringo.py'), 'wait', str(folder),
                           '--timeout', str(args.timeout)], capture_output=True, text=True)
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
                link.parent.mkdir(parents=True, exist_ok=True)
                if link.is_symlink():
                    link.unlink()
                link.symlink_to(SKILL_DIR, target_is_directory=True)
        actions.append(entry)
    emit({'skill': str(SKILL_DIR), 'checkout': str(SKILL_DIR.parent.parent), 'dry_run': args.dry_run,
          'links': actions, 'next': 'start a new agent session so it loads the skill list again'})
    return code


def cmd_doctor(args, _extra):
    checks, ok = {}, True
    checks['python'] = {'version': sys.version.split()[0], 'ok': sys.version_info >= (3, 11)}
    checks['git'] = {'ok': shutil.which('git') is not None}
    try:
        root = checkout()
        head = git(root, 'rev-parse', '--short', 'HEAD', check=False)
        dirty = bool(git(root, 'status', '--porcelain', check=False))
        behind = git(root, 'rev-list', '--count', 'HEAD..origin/main', check=False)
        checks['checkout'] = {'path': str(root), 'head': head, 'dirty': dirty,
                              'behind_origin_main': int(behind) if behind and behind.isdigit() else None,
                              'note': 'counted against the last fetch; doctor never fetches', 'ok': True}
    except Fail as exc:
        checks['checkout'] = {'ok': False, 'error': str(exc)}
    checks['backends'] = {cli: shutil.which(cli) for cli in ('codex', 'claude', 'ollama')}
    checks['inside_ringo'] = {'RINGO_CHILD': bool(os.environ.get('RINGO_CHILD')),
                              'RINGO_PIPELINE_CHILD': bool(os.environ.get('RINGO_PIPELINE_CHILD'))}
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
    for name, func, text in (('install', cmd_install, 'link this skill into each agent\'s user skills folder'),
                             ('doctor', cmd_doctor, 'check the checkout, Python, backends and installed links')):
        p = sub.add_parser(name, help=text)
        p.add_argument('--home', help=argparse.SUPPRESS)
        if name == 'install':
            p.add_argument('--dry-run', action='store_true')
        p.set_defaults(func=func)
    args = parser.parse_args(argv)
    try:
        return args.func(args, extra)
    except Fail as exc:
        emit({'status': 'refused', 'error': str(exc)})
        return 2


if __name__ == '__main__':
    sys.exit(main())

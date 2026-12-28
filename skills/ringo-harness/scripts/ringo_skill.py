#!/usr/bin/env python3
"""The ringo-harness skill's helper: the deterministic parts of a Ringo run, so an agent does not improvise them.

It finds the Ringo checkout from its own real path, prefers the native `ringo` binary when installed (falling back
to `ringo.py`), makes a private run folder outside every checkout, snapshots uncommitted work as a commit object
without touching the branch, index or working tree, auto-windows large diffs to keep review input tokens bounded,
and prints one JSON line with the result path, call count and token usage.

    python3 SKILL_DIR/scripts/ringo_skill.py doctor
    python3 SKILL_DIR/scripts/ringo_skill.py check [--repo DIR] [--test CMD] [-- RINGO CHECK ARGS]
    python3 SKILL_DIR/scripts/ringo_skill.py last [--kind KIND]
    python3 SKILL_DIR/scripts/ringo_skill.py review [--repo DIR] [--base REF] [--description TEXT | --pr-text FILE] [--detach] [-- RINGO ARGS]
    python3 SKILL_DIR/scripts/ringo_skill.py design (--description TEXT | --brief FILE) [--detach] [-- RINGO ARGS]
    python3 SKILL_DIR/scripts/ringo_skill.py research (--description TEXT | --brief FILE) [-- RINGO ARGS]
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
# The review backend for each author: a model from another company than the agent that wrote the change, first
# installed wins. RINGO_BACKEND, or --backend, overrides it.
OTHER_VENDOR = {'claude': ('codex-chatgpt',), 'codex': ('claude',), 'unknown': ('codex-chatgpt', 'claude')}
PROGRAMS = {'claude': 'claude', 'codex': 'codex', 'codex-chatgpt': 'codex', 'codex-search': 'codex'}
DEFAULT_TIMEOUT = '180'
DEFAULT_BRANCHES = ('origin/HEAD', 'origin/main', 'origin/master', 'main', 'master')
# When changed files at head exceed this byte total and the caller did not choose a context mode, use `windowed`
# so routine reviews do not ship 100k+ input tokens of unchanged surrounding lines.
WINDOWED_THRESHOLD = 48_000
CONTEXT_MODES = ('auto', 'full', 'windowed', 'structured', 'compact')
# Options the helper sets itself, per command. Passing one after `--` would make the printed result point at the
# wrong files or review a different range, so it is refused (argparse also accepts unique prefixes and --opt=value).
OWNED = {'review': ('--repo', '--base', '--head', '--pr-text', '--trace', '--out', '--input', '--summary-format'),
         'design': ('--input', '--trace', '--out', '--summary-format'),
         'research': ('--input', '--trace', '--out'),
         'work': ('--spec', '--out', '--summary-format'),
         'check': ('--repo', '--folder', '--receipt', '--last', '--reviewer')}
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
    """The Ringo checkout: RINGO_HOME if set, else four parents above this file's real path (two above SKILL_DIR)."""
    home = os.environ.get('RINGO_HOME')
    root = Path(home).expanduser().resolve() if home else SKILL_DIR.parent.parent
    if not (root / 'ringo.py').is_file():
        where = f'RINGO_HOME={home}' if home else f'{root} (from the skill folder {SKILL_DIR})'
        raise Fail(f'no ringo.py in {where}; set RINGO_HOME to a Ringo checkout')
    return root


def native_ringo():
    """Path to the native `ringo` binary when installed and not disabled by RINGO_SKILL_RUNTIME=python."""
    if os.environ.get('RINGO_SKILL_RUNTIME', '').lower() == 'python':
        return None
    found = shutil.which('ringo')
    if found:
        return found
    cargo_bin = Path.home() / '.cargo' / 'bin' / ('ringo.exe' if os.name == 'nt' else 'ringo')
    if cargo_bin.is_file() and os.access(cargo_bin, os.X_OK):
        return str(cargo_bin)
    return None


def ringo_invocation(ringo_root, kind, argv):
    """Build the command and env to invoke Ringo, preferring the native binary with RINGO_HOME pinned."""
    binary = native_ringo()
    env = {**os.environ, 'RINGO_HOME': str(ringo_root)}
    if binary:
        return [binary, kind, *argv], env, 'native'
    return [sys.executable, str(ringo_root / 'ringo.py'), kind, *argv], env, 'python'


def state_root():
    return Path(os.environ.get('RINGO_RELEASE_HOME') or Path.home() / '.local/share/ringo').expanduser()


def runs_root():
    return Path(os.environ.get('RINGO_RUNS') or state_root() / 'skill-runs').expanduser().resolve()


def git(repo, *args, env=None, check=True, stdin_text=None):
    env = {**(os.environ if env is None else env), **GIT_ENV}
    proc = subprocess.run(['git', '-C', str(repo), *args], input=stdin_text, capture_output=True, text=True, env=env)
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


def author():
    """The agent running this helper, from the variables each CLI sets for the commands it runs."""
    if os.environ.get('CLAUDECODE'):
        return 'claude'
    if any(os.environ.get(k) for k in ('CODEX_SANDBOX', 'CODEX_SANDBOX_NETWORK_DISABLED', 'CODEX_THREAD_ID')):
        return 'codex'
    return 'unknown'


def vendor_of(backend):
    name = (backend or '').split('@', 1)[0]
    if name == 'claude' or name.startswith('claude:'):
        return 'claude'
    if name in PROGRAMS or name.startswith('codex:'):
        return 'codex'
    return 'unknown'


def program_of(backend):
    """The program a backend runs: a preset's CLI, ollama, or the first word of a command."""
    name = backend.split('@', 1)[0]
    if name in PROGRAMS:
        return PROGRAMS[name]
    if name.startswith('ollama:'):
        return 'ollama'
    command = backend.split(':', 1)[1] if name.startswith(('claude:', 'codex:')) else backend
    try:
        words = shlex.split(command)
    except ValueError:
        return None
    return words[0] if words else None


def default_backend():
    """(backend, why): RINGO_BACKEND, else the first installed backend from another vendor than the author, else
    the first choice (which preflight then refuses with the fix)."""
    if os.environ.get('RINGO_BACKEND'):
        return os.environ['RINGO_BACKEND'], 'RINGO_BACKEND'
    who = author()
    choices = OTHER_VENDOR[who]
    for backend in choices:
        if shutil.which(PROGRAMS[backend]):
            return backend, f'another vendor than the author ({who})'
    return choices[0], f'no backend from another vendor than {who} is installed'


def preflight(backend):
    """Refuse before any work when the backend's program is not installed, naming what is."""
    program = program_of(backend) if backend else None
    if program and shutil.which(program):
        return
    installed = [b for b in ('codex-chatgpt', 'claude') if shutil.which(PROGRAMS[b])]
    raise Fail(f'the backend {backend!r} needs {program!r}, which is not installed. Install and sign in to it '
               f'(`ringo setup`), or pass --backend ' + (' or '.join(installed) if installed else
                                                         '(no claude or codex is installed)'))


def refuse_inside_ringo(command):
    """The hard stops, by presence of the variable: a pipeline call never runs Ringo; an agent inside the Ringo
    shell may run review, design, check, wait, last and the learning-loop commands only."""
    if command == 'doctor':
        return
    if 'RINGO_PIPELINE_CHILD' in os.environ:
        raise Fail('RINGO_PIPELINE_CHILD is set: this is a call inside a Ringo pipeline, which must not start Ringo. '
                   'Do the task directly.')
    if 'RINGO_CHILD' in os.environ and command not in ('review', 'design', 'check', 'wait', 'last', 'verdict',
                                                         'note', 'learn'):
        raise Fail('RINGO_CHILD is set: inside the Ringo shell an agent may run review, design, check, wait, last '
                   'and the learning-loop commands only')


def refuse_owned(command, extra):
    for token in extra:
        name = token.split('=', 1)[0]
        if command == 'check' and len(name) > 3 and '--trust-checks'.startswith(name):
            raise Fail('--trust-checks is the owner\'s call: report the receipt\'s checks_to_trust and let them run '
                       '`ringo check --trust-checks` themselves')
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


def changed_files_bytes(repo, base, head):
    """Total byte size of changed files at head (ignoring deletions), offline via git object metadata."""
    names = git(repo, 'diff', '--name-only', '--diff-filter=ACMRT', f'{base}..{head}', check=False)
    if not names:
        return 0
    specs = '\n'.join(f'{head}:{name}' for name in names.splitlines() if name) + '\n'
    out = git(repo, 'cat-file', '--batch-check=%(objectsize)', check=False, stdin_text=specs)
    if not out:
        return 0
    total = 0
    for line in out.splitlines():
        if line.isdigit():
            total += int(line)
    return total


def choose_context_mode(repo, base, head, explicit_mode):
    """The --context-mode flag, else RINGO_REVIEW_CONTEXT_MODE when it names a mode (both opt-in), else `windowed`
    when changed files exceed WINDOWED_THRESHOLD bytes, else `auto`."""
    if explicit_mode:
        return explicit_mode
    env_mode = (os.environ.get('RINGO_REVIEW_CONTEXT_MODE') or '').strip()
    if env_mode in CONTEXT_MODES:
        return env_mode
    return 'windowed' if changed_files_bytes(repo, base, head) > WINDOWED_THRESHOLD else 'auto'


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


def inline_text(text, path):
    path.write_text(text.strip() + '\n', encoding='utf-8')
    return path


# ---------------------------------------------------------------- the learning loop (opt-in)
#
# Each review's findings can get a recorded verdict (confirmed, fixed, rejected with a reason). When enabled
# (`--with-memory` or `RINGO_SKILL_MEMORY=on`), a later review of the same repository receives a short, capped
# digest of that history and of the owner's standing notes. `learn` turns the history into observations and
# proposed changes for the owner to adopt by hand. Nothing here edits the skill, a plan, a prompt or a protected
# check, makes a model call, or claims an improvement: only Ringo's protected evaluator can show that a change helps.

VERDICTS = ('confirmed', 'fixed', 'rejected', 'duplicate', 'open')
MEMORY_LIMIT = 2000  # bytes of digest added to a review's change description
NOTES_BUDGET = 900
REJECTED_BUDGET = 800
HOT_BUDGET = 300
FINDING_HEADING = re.compile(r'^#{2,4}\s*(\d+)\.\s+(.+?)\s*(?:\(`([^`]+)`\))?\s*$')
FINDING_BOLD = re.compile(r'^(\d+)\.\s+\*\*(.+?)\*\*\s*(?:\(`([^`]+)`\))?\s*:?\s*$')


def memory_root():
    return Path(os.environ.get('RINGO_SKILL_MEMORY_DIR') or state_root() / 'skill-memory').expanduser()


def memory_on(with_memory_flag=False, no_memory_flag=False):
    """Calibration notes are opt-in by default so routine reviews do not add unmeasured prompt tokens."""
    if no_memory_flag:
        return False
    if with_memory_flag:
        return True
    return os.environ.get('RINGO_SKILL_MEMORY', 'off').lower() in ('on', '1', 'true', 'yes')


def repo_key(repo):
    """A stable private key for a repository: its origin URL when it has one (so every clone and worktree shares
    a history), else its path."""
    origin = git(repo, 'config', '--get', 'remote.origin.url', check=False) if Path(repo).exists() else None
    ident = origin or str(Path(repo).resolve())
    return hashlib.sha256(ident.encode()).hexdigest()[:16], ident


def stored_repo_key(meta):
    """Read the persisted repo key from run.json (survives deleted worktrees), falling back for older runs."""
    if meta.get('repo_key'):
        return meta['repo_key'], meta.get('repo_ident') or meta.get('repo', '')
    if meta.get('repo'):
        return repo_key(meta['repo'])
    return None, ''


def memory_dir_for_key(key, ident=None, create=False):
    folder = memory_root() / key
    if create:
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        os.chmod(memory_root(), 0o700)
        if ident:
            (folder / 'repo.txt').write_text(ident + '\n', encoding='utf-8')
    return folder


def memory_dir(repo, create=False):
    key, ident = repo_key(repo)
    return memory_dir_for_key(key, ident=ident, create=create)


def sanitize_context(text):
    """Neutralize `=== ... ===` lines so injected notes/verdicts cannot spoof Ringo's material delimiters."""
    out = []
    for line in text.splitlines():
        if line.lstrip().startswith('==='):
            out.append('--- ' + line.lstrip('=').strip())
        else:
            out.append(line)
    return '\n'.join(out)


def cap_bytes(text, limit):
    if len(text.encode('utf-8')) <= limit:
        return text
    cut = text.encode('utf-8')[:limit].decode('utf-8', 'ignore')
    if '\n' in cut:
        cut = cut.rsplit('\n', 1)[0]
    return cut.rstrip() + '\n(truncated)'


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
        if fenced:
            continue
        match = FINDING_HEADING.match(line) or FINDING_BOLD.match(line)
        if match:
            number, title, where = match.groups()
            out.setdefault(int(number), {'title': title.strip(), 'where': where})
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
    """The capped, section-budgeted calibration notes for the next review of repo, or '' when there are none."""
    folder = memory_dir(repo)
    parts = []
    try:
        notes = (folder / 'notes.md').read_text(encoding='utf-8').strip()
    except OSError:
        notes = ''
    if notes:
        parts.append(cap_bytes("The owner's standing notes for reviews of this repository:\n"
                               + sanitize_context(notes), NOTES_BUDGET))
    rows = read_ledger(folder)
    latest = {}
    for row in rows:  # the last verdict on a finding wins
        latest[(row.get('run'), row.get('finding'))] = row
    rows = sorted(latest.values(), key=lambda r: r.get('at', ''), reverse=True)
    rejected = [r for r in rows if r.get('verdict') == 'rejected' and r.get('note')][:8]
    if rejected:
        body = '\n'.join(
            f"- {sanitize_context(r['title'])}" + (f" ({r['where']})" if r.get('where') else '')
            + f": {sanitize_context(r['note'])}"
            for r in rejected)
        parts.append(cap_bytes('Earlier findings the owner checked and rejected, with the reason. Do not repeat '
                               'these unless the code now differs; they exempt nothing else from review:\n' + body,
                               REJECTED_BUDGET))
    counts = {}
    for r in rows:
        if r.get('verdict') in ('confirmed', 'fixed') and r.get('where'):
            path = r['where'].split(':')[0]
            counts[path] = counts.get(path, 0) + 1
    hot = sorted((n, p) for p, n in counts.items() if n >= 2)[::-1][:5]
    if hot:
        parts.append(cap_bytes('Files where earlier reviews found confirmed defects: '
                               + ', '.join(f'{p} ({n})' for n, p in hot) + '.', HOT_BUDGET))
    text = '\n\n'.join(parts)
    return cap_bytes(text, MEMORY_LIMIT) if text else ''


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
    key, ident = stored_repo_key(meta)
    if not key:
        raise Fail('cannot determine repository identity for this run')
    folder = memory_dir_for_key(key, ident=ident, create=True)
    prior = {r.get('finding') for r in read_ledger(folder) if r.get('run') == run.name}
    with open(folder / 'ledger.jsonl', 'a', encoding='utf-8') as f:
        for row in rows:
            f.write(json.dumps(row) + '\n')
    os.chmod(folder / 'ledger.jsonl', 0o600)
    recorded_all = prior | {r['finding'] for r in rows}
    emit({'status': 'recorded', 'verdicts': len(rows), 'unrecorded': sorted(set(known) - recorded_all),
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
            if meta.get('kind') == 'check':
                try:
                    receipt = json.loads((run / 'receipt.json').read_text(encoding='utf-8'))
                    status = 'failed' if receipt.get('verdict') == 'blocked' else 'done'
                except (OSError, ValueError):
                    status = 'no state'
                yield run, meta, status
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
    runs = [(r, m, st) for r, m, st in run_records() if not key or stored_repo_key(m)[0] == key]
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
        proposals.append(f'{len(unjudged)} review(s) have no recorded verdicts; record them with `verdict` if you '
                         'want to calibrate opt-in memory.')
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
    command, env, runtime = ringo_invocation(ringo, kind, argv)
    meta = {'kind': kind, 'run': str(run), 'runtime': runtime, 'command': shlex.join(command), **meta}
    (run / 'run.json').write_text(json.dumps(meta, indent=1) + '\n', encoding='utf-8')
    with open(run / 'ringo.log', 'w', encoding='utf-8') as log:
        if detach:
            proc = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                                    env=env, start_new_session=os.name != 'nt')
            (run / 'pid').write_text(f'{proc.pid}\n', encoding='utf-8')
            # Started, not finished: the agent must call wait, whose exit code is the run's.
            emit({'status': 'started', **meta, 'wait': f'python3 {shlex.quote(__file__)} wait {shlex.quote(str(run))}'})
            return 0
        code = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                              env=env).returncode
    emit(result(run, code))
    return code


def with_defaults(args, extra, *, context_mode=None):
    """The skill's defaults go first, so a value the agent passes after `--` (in any spelling argparse accepts)
    comes later and wins. The backend defaults to RINGO_BACKEND, else an installed one from another vendor than
    the agent running this."""
    backend = getattr(args, 'backend', None) or default_backend()[0]
    defaults = ['--backend', backend, '--timeout', DEFAULT_TIMEOUT, '--progress', 'never']
    if context_mode:
        defaults += ['--context-mode', context_mode]
    return [*defaults, *extra]


def flag_value(argv, name):
    """The last value of --name in argv, as argparse would take it (exact or --name=VALUE spelling)."""
    found = None
    for i, token in enumerate(argv):
        if token == name and i + 1 < len(argv):
            found = argv[i + 1]
        elif token.startswith(f'{name}='):
            found = token.split('=', 1)[1]
    return found


def brief_file(path, what):
    brief = Path(path).resolve()
    if not brief.is_file():
        raise Fail(f'no {what} at {brief}')
    return brief


def resolve_input_text(args, run, filename, what):
    if args.brief and args.description:
        raise Fail(f'pass either --brief or --description for {what}, not both')
    if args.brief:
        return brief_file(args.brief, what)
    if args.description:
        return inline_text(args.description, run / filename)
    raise Fail(f'pass --description "..." or --brief FILE for {what}')


def cmd_review(args, extra):
    if args.pr_text and args.description:
        raise Fail('pass either --description or --pr-text, not both')
    repo, base, head, snap, why = change(args)
    rkey, rident = repo_key(repo)
    preflight(flag_value(with_defaults(args, extra), '--backend'))
    run = new_run('review', repo, checkout())
    if args.pr_text:
        pr = brief_file(args.pr_text, 'change description')
    elif args.description:
        pr = inline_text(args.description, run / 'pr.txt')
    else:
        pr = pr_text(repo, base, head, snap, run / 'pr.txt')
    use_mem = memory_on(with_memory_flag=args.with_memory, no_memory_flag=args.no_memory)
    pr, memory_lines = with_memory(repo, pr, run) if use_mem else (pr, 0)
    mode = choose_context_mode(repo, base, head, args.context_mode)
    argv = ['--repo', str(repo), '--base', base, '--head', head, '--pr-text', str(pr),
            '--trace', str(run / 'trace'), '--out', str(run / 'review.md'), '--summary-format', 'json',
            *with_defaults(args, extra, context_mode=mode)]
    meta = {'result': str(run / 'review.md'), 'trace': str(run / 'trace'), 'repo': str(repo),
            'repo_key': rkey, 'repo_ident': rident, 'base': base, 'base_from': why, 'head': head,
            'snapshot': snap, 'backend': flag_value(argv, '--backend'),
            'context_mode': flag_value(argv, '--context-mode'), 'author': author(),
            'reviewer_vendor': vendor_of(flag_value(argv, '--backend')), 'memory_lines': memory_lines}
    return launch(run, 'review', argv, meta, args.detach)


def cmd_design(args, extra):
    preflight(flag_value(with_defaults(args, extra), '--backend'))
    run = new_run('design', checkout(), Path.cwd())
    brief = resolve_input_text(args, run, 'brief.md', 'design brief')
    argv = ['--input', str(brief), '--trace', str(run / 'trace'), '--out', str(run / 'proposal.md'),
            '--summary-format', 'json', *with_defaults(args, extra)]
    meta = {'result': str(run / 'proposal.md'), 'trace': str(run / 'trace'),
            'backend': flag_value(argv, '--backend')}
    return launch(run, 'design', argv, meta, args.detach)


def cmd_research(args, extra):
    run = new_run('research', checkout(), Path.cwd())
    brief = resolve_input_text(args, run, 'brief.md', 'research brief')
    backend = args.backend or default_backend()[0]  # research's write call
    argv = ['--input', str(brief), '--trace', str(run / 'trace'), '--out', str(run / 'report.md'),
            '--backend', backend, *extra]
    meta = {'result': str(run / 'report.md'), 'trace': str(run / 'trace'),
            'backend': flag_value(argv, '--backend')}
    return launch(run, 'research', argv, meta, args.detach)


def cmd_work(args, extra):
    spec = brief_file(args.spec, 'task spec')
    run = new_run('work', checkout(), Path.cwd())
    argv = ['--spec', str(spec), '--out', str(run / 'work'), '--summary-format', 'json', '--progress', 'never', *extra]
    meta = {'result': str(run / 'work' / 'report.json'), 'trace': str(run / 'work')}
    return launch(run, 'work', argv, meta, args.detach)


def alive(pid):
    """True if pid is still running. Avoids os.kill(pid, 0) on Windows where it terminates the process."""
    if os.name == 'nt':
        import ctypes
        from ctypes import wintypes
        k32 = ctypes.WinDLL('kernel32', use_last_error=True)
        k32.OpenProcess.restype, k32.OpenProcess.argtypes = wintypes.HANDLE, (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        k32.WaitForSingleObject.restype = wintypes.DWORD
        k32.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
        k32.CloseHandle.argtypes = (wintypes.HANDLE,)
        handle = k32.OpenProcess(0x00100000 | 0x1000, False, pid)
        if not handle:
            return ctypes.get_last_error() != 87
        try:
            return k32.WaitForSingleObject(handle, 0) != 0
        finally:
            k32.CloseHandle(handle)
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
    # A run that dies before it writes state.json would leave ringo wait reporting not_started until its timeout.
    while pid and not (folder / 'state.json').exists() and time.monotonic() < deadline:
        if not alive(pid):
            if not (folder / 'state.json').exists():
                emit(result(run, 2))
                return 2
            break
        time.sleep(0.2)
    remaining = max(1.0, deadline - time.monotonic())
    command, env, _ = ringo_invocation(checkout(), 'wait', [str(folder), '--timeout', str(remaining)])
    proc = subprocess.run(command, capture_output=True, text=True, env=env)
    if proc.returncode == 3:  # still running: print the small state and let the agent wait again
        print(proc.stdout.strip() or json.dumps({'status': 'running', 'run': str(run)}))
        return 3
    emit(result(run, proc.returncode))
    return proc.returncode


def cmd_check(args, extra):
    """`ringo check` from the skill: the project's checks, then a review by another vendor than the author, then
    one receipt. The receipt is the result line; its verdict is decided in code."""
    ringo = checkout()
    if not (ringo / 'src' / 'check.py').is_file():
        raise Fail(f'the Ringo checkout at {ringo} has no `ringo check` yet: update it (git pull) first')
    repo = Path(git(Path(args.repo).resolve(), 'rev-parse', '--show-toplevel')).resolve()
    run = new_run('check', repo, ringo)
    argv = ['--repo', str(repo), '--folder', str(run / 'check'), '--receipt', str(run / 'receipt.json')]
    for command in args.test:
        argv += ['--test', command]
    if args.backend:
        argv += ['--reviewer', args.backend]
    command = [sys.executable, str(ringo / 'ringo.py'), 'check', *argv, *extra]
    meta = {'kind': 'check', 'run': str(run), 'command': shlex.join(command), 'result': str(run / 'receipt.json'),
            'trace': str(run / 'check'), 'repo': str(repo)}
    (run / 'run.json').write_text(json.dumps(meta, indent=1) + '\n', encoding='utf-8')
    with open(run / 'ringo.log', 'w', encoding='utf-8') as log:
        code = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=log,
                              text=True).returncode
    return emit_receipt(run, code)


CHECK_EXIT = {'done': 0, 'not_done': 1, 'needs_attention': 1, 'unverified': 1, 'blocked': 2}


def emit_receipt(run, code=None):
    try:
        receipt = json.loads((run / 'receipt.json').read_text(encoding='utf-8'))
    except (OSError, ValueError):
        emit({'status': 'failed', 'kind': 'check', 'run': str(run), 'exit_code': code,
              'log_tail': tail(run / 'ringo.log')})
        return 2
    emit({'kind': 'check', 'run': str(run), **receipt})
    return CHECK_EXIT.get(receipt.get('verdict'), 2)


def cmd_last(args, _extra):
    """The newest run's result line, without starting anything: a check's receipt, or a run's result (waiting at
    most --timeout seconds if it is still running; exit 3 means it still is)."""
    runs = [run for run in sorted(runs_root().glob('*-*-*')) if (run / 'run.json').is_file()] \
        if runs_root().is_dir() else []
    if args.kind:
        runs = [run for run in runs
                if json.loads((run / 'run.json').read_text(encoding='utf-8')).get('kind') == args.kind]
    if not runs:
        raise Fail(f'no runs under {runs_root()}' + (f' of kind {args.kind}' if args.kind else ''))
    run = runs[-1]
    if json.loads((run / 'run.json').read_text(encoding='utf-8')).get('kind') == 'check':
        return emit_receipt(run)
    return cmd_wait(argparse.Namespace(run=str(run), timeout=args.timeout), _extra)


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
    binary = native_ringo()
    checks['runtime'] = {'mode': 'native' if binary else 'python', 'binary': binary}
    try:
        root = checkout()
        checks['checkout'] = {'path': str(root), 'ok': True}
        if checks['git']['ok']:
            try:
                _, base_ref = default_base(root, 'HEAD')
                behind = git(root, 'rev-list', '--count', f'HEAD..{base_ref}', check=False)
            except Fail:
                base_ref, behind = None, None
            behind_count = int(behind) if behind and behind.isdigit() else None
            checks['checkout'].update({
                'head': git(root, 'rev-parse', '--short', 'HEAD', check=False),
                'dirty': bool(git(root, 'status', '--porcelain', check=False)),
                'base_ref': base_ref,
                'behind_base': behind_count,
                'behind_origin_main': behind_count if base_ref == 'origin/main' else None,
                'note': 'behind is counted against the last fetch; doctor never fetches'})
    except Fail as exc:
        checks['checkout'] = {'ok': False, 'error': str(exc)}
    checks['backends'] = {cli: shutil.which(cli) for cli in ('codex', 'claude', 'ollama')}
    backend, why = default_backend()
    checks['default_backend'] = {'backend': backend, 'why': why, 'author': author(),
                                 'ok': bool(program_of(backend) and shutil.which(program_of(backend)))}
    checks['inside_ringo'] = {name: name in os.environ for name in ('RINGO_CHILD', 'RINGO_PIPELINE_CHILD')}
    home = Path(args.home or Path.home()).expanduser()
    checks['installed'] = {name: link_status(link)[0] for name, link, _ in targets(home)}
    checks['runs'] = str(runs_root())
    ok = checks['python']['ok'] and checks['git']['ok'] and checks['checkout']['ok'] and checks['default_backend']['ok']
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
    p.add_argument('--description', help='short inline change description (avoids a separate file-write turn)')
    p.add_argument('--pr-text', help='a file describing the change (default: generated from commit subjects)')
    p.add_argument('--backend', help='Ringo backend (default: RINGO_BACKEND, else an installed one from another vendor '
                                     'than the agent running this: codex-chatgpt for Claude, claude for Codex)')
    p.add_argument('--context-mode', choices=CONTEXT_MODES,
                   help='override review context mode (default: RINGO_REVIEW_CONTEXT_MODE, else windowed over 48 KB '
                        'of changed files, else auto)')
    p.add_argument('--detach', action='store_true', help='start in the background; then run `wait RUN`')
    p.add_argument('--with-memory', action='store_true',
                   help='append opt-in calibration notes from earlier verdicts to the change description')
    p.add_argument('--no-memory', action='store_true', help='leave out calibration notes even if RINGO_SKILL_MEMORY=on')
    p.set_defaults(func=cmd_review)
    p = sub.add_parser('design', help='propose a design from a brief')
    p.add_argument('--brief', help='path to a decision brief file')
    p.add_argument('--description', help='inline decision brief (avoids a separate file-write turn)')
    p.add_argument('--backend')
    p.add_argument('--detach', action='store_true')
    p.set_defaults(func=cmd_design)
    p = sub.add_parser('research', help='a cited research report from a brief (sent to a web search)')
    p.add_argument('--brief', help='path to a research brief file')
    p.add_argument('--description', help='inline research brief (avoids a separate file-write turn)')
    p.add_argument('--backend')
    p.add_argument('--detach', action='store_true')
    p.set_defaults(func=cmd_research)
    p = sub.add_parser('work', help='revise declared artifacts with checks and one review')
    p.add_argument('--spec', required=True)
    p.add_argument('--detach', action='store_true')
    p.set_defaults(func=cmd_work)
    p = sub.add_parser('check', help="is the change done? the project's checks, another vendor's review, one receipt")
    p.add_argument('--repo', default='.', help='the repository (default: the current folder)')
    p.add_argument('--test', action='append', default=[], metavar='COMMAND',
                   help='a check command (repeatable), added to the repository\'s .ringo/checks.json')
    p.add_argument('--backend', help='the reviewer (default: an installed one from another vendor than the author)')
    p.set_defaults(func=cmd_check)
    p = sub.add_parser('last', help='print the newest run\'s result line or receipt; starts nothing')
    p.add_argument('--kind', choices=('check', 'review', 'design', 'research', 'work'))
    p.add_argument('--timeout', type=float, default=1)
    p.set_defaults(func=cmd_last)
    p = sub.add_parser('wait', help='block until a detached run finishes, then print its result line')
    p.add_argument('run')
    p.add_argument('--timeout', type=float, default=540)
    p.set_defaults(func=cmd_wait)
    p = sub.add_parser('verdict', help="record the verified verdict on each of a review's findings")
    p.add_argument('run')
    p.add_argument('--finding', action='append', required=True, metavar='N:VERDICT[:NOTE]',
                   help=f"VERDICT is one of {', '.join(VERDICTS)}; a rejection needs its reason as NOTE")
    p.set_defaults(func=cmd_verdict)
    p = sub.add_parser('note', help='add a standing note for opt-in review calibration on this repository')
    p.add_argument('--repo', default='.')
    p.add_argument('text', nargs='+')
    p.set_defaults(func=cmd_note)
    p = sub.add_parser('learn', help='observations and proposals from the recorded history (no model call)')
    p.add_argument('--repo', help='one repository (default: all)')
    p.set_defaults(func=cmd_learn)
    for name, func, text in (('install', cmd_install, "link this skill into each agent's user skills folder"),
                             ('doctor', cmd_doctor, 'check the checkout, runtime, Python, backends and installed links')):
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

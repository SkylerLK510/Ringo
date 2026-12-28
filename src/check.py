"""ringo check: is the change really done? Runs the project's checks, has a model from another vendor than the
author review the change, and writes one receipt: a verdict, the evidence behind it, and what it cost.

The verdict is decided in code, never by a model:
- done: at least one check ran, every check passed, and the review found no defects (or was skipped on purpose);
- not_done: a check failed or timed out;
- needs_attention: the checks passed (or none were declared) and the review reported defects;
- unverified: no check ran, so nothing executed backs a "done", and the review found nothing;
- blocked: Ringo could not decide (the reviewer is not installed, the review call failed, the repository is unusable).

Exit codes: 0 done, 1 not_done / needs_attention / unverified, 2 blocked or a usage error.

Model calls: at most the review pipeline's own bound, one call plus one retry for the default plan, and none when the
checks fail (unless --review-on-fail) or with --no-review. The checks are the owner's own commands from
.ringo/checks.json or --test, run in the repository with a timeout, exactly as a terminal would run them.
"""
import argparse
import datetime
import hashlib
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
from pathlib import Path

import findings as findings_mod
import harness
import ledger
import pipelines
import routing

ROOT = Path(__file__).resolve().parent.parent
SCHEMA = 'ringo.check/2'
CHECKS_FILE = Path('.ringo') / 'checks.json'
CHECK_TIMEOUT_S = 900
TAIL = 4000  # characters of each check's output kept in the receipt; the whole output stays in the run folder
EXIT = {'done': 0, 'not_done': 1, 'needs_attention': 1, 'unverified': 1, 'blocked': 2}
VENDORS = ('claude', 'codex', 'agy', 'grok', 'unknown')
CONTEXT_MODES = ('auto', 'full', 'windowed', 'compact', 'structured')
# The reviewer Ringo picks for each author: always a model from another company when one is installed.
OTHER_VENDOR = {'claude': ['codex-chatgpt'], 'codex': ['claude'], 'agy': ['claude', 'codex-chatgpt'],
                'grok': ['claude', 'codex-chatgpt'], 'unknown': ['codex-chatgpt', 'claude']}


def runs_root():
    return ledger.state_root() / 'checks'


def vendor_of(backend):
    """The company behind a review backend, as far as its name says: presets and the claude:/codex: forms."""
    name = backend.split('@', 1)[0]
    if name in ('claude', 'claude-api') or name.startswith('claude:'):
        return 'claude'
    if name in ('codex', 'codex-chatgpt', 'codex-search', 'codex-api', 'openai-plan') or name.startswith(('codex:', 'openai-plan:')):
        return 'codex'
    if name.startswith('ollama:'):
        return 'local'
    return 'unknown'


def program_of(backend):
    """The program a backend runs, for the preflight check that it is installed."""
    name = backend.split('@', 1)[0]
    if name in ('claude', 'claude-api'):
        return 'claude'
    if name in ('codex', 'codex-chatgpt', 'codex-search', 'codex-api'):
        return 'codex'
    if name == 'openai-plan' or name.startswith('openai-plan:'):
        return 'openai-plan'
    if name.startswith('ollama:'):
        return 'ollama'
    command = backend.split(':', 1)[1] if name.startswith(('claude:', 'codex:')) else backend
    try:
        words = harness.split_command(command)  # Windows keeps backslashes in paths
    except ValueError:
        return None
    return words[0] if words else None


def shell_word(word):
    """One word quoted for the platform's shell: sh on POSIX, cmd.exe on Windows."""
    return subprocess.list2cmdline([word]) if os.name == 'nt' else shlex.quote(word)


def detect_author(env=None):
    """The agent this command runs under, from the variables each CLI sets for the commands it runs."""
    env = os.environ if env is None else env
    if env.get('CLAUDECODE'):
        return 'claude'
    if any(env.get(k) for k in ('CODEX_SANDBOX', 'CODEX_SANDBOX_NETWORK_DISABLED', 'CODEX_THREAD_ID')):
        return 'codex'
    return 'unknown'


def pick_reviewer(author, which=shutil.which):
    """(backend, why): the first installed backend from another vendor than the author, else None."""
    for backend in OTHER_VENDOR[author]:
        if which(program_of(backend)):
            return backend, f'{backend} is from another vendor than the author ({author})'
    return None, f'no reviewer from another vendor than {author} is installed (tried {", ".join(OTHER_VENDOR[author])})'


def git(repo, *args, env=None, check=True):
    proc = subprocess.run(['git', '-C', str(repo), *args], capture_output=True, text=True, env=env)
    if check and proc.returncode:
        raise RuntimeError(f'git {" ".join(args)}: {proc.stderr.strip() or proc.returncode}')
    return proc.stdout.strip()


_UNSET = object()


def snapshot(repo, head=None):
    """A commit holding the working tree as it is, tracked and untracked (not ignored) files alike, parented on HEAD.
    It moves no branch and touches neither the index nor the files: a temporary index builds the tree, and the commit
    object is only stored. None when the working tree matches HEAD."""
    if not git(repo, 'status', '--porcelain', '--untracked-files=all'):
        return None
    if head is None:
        head = git(repo, 'rev-parse', 'HEAD')
    with tempfile_index(repo) as env:
        git(repo, 'read-tree', head, env=env)
        git(repo, 'add', '-A', env=env)
        tree = git(repo, 'write-tree', env=env)
    env = {**os.environ, 'GIT_AUTHOR_NAME': 'ringo check', 'GIT_AUTHOR_EMAIL': 'ringo@localhost',
           'GIT_COMMITTER_NAME': 'ringo check', 'GIT_COMMITTER_EMAIL': 'ringo@localhost'}
    return git(repo, 'commit-tree', tree, '-p', head, '-m', 'ringo check: working tree', env=env)


class tempfile_index:
    """GIT_INDEX_FILE pointing at a private copy of nothing, removed afterwards."""
    def __init__(self, repo):
        self.repo = repo

    def __enter__(self):
        import tempfile
        self.dir = tempfile.mkdtemp(prefix='ringo-check-index-')
        return {**os.environ, 'GIT_INDEX_FILE': os.path.join(self.dir, 'index')}

    def __exit__(self, *exc):
        shutil.rmtree(self.dir, ignore_errors=True)


_DEFAULT_BRANCH_REFS = ('refs/remotes/origin/HEAD', 'refs/remotes/origin/main', 'refs/remotes/origin/master',
                        'refs/heads/main', 'refs/heads/master')


def branch_point(repo, head=None):
    """Where HEAD left the default branch, or None when HEAD is on it (or there is none)."""
    if head is None:
        head = git(repo, 'rev-parse', 'HEAD')
    # Only these refs are asked for, and a failure is raised: checks_changed trusts the answer, so another ref that is
    # broken or oddly named must not make a branch look like it has no branch point.
    existing = git(repo, 'for-each-ref', '--format=%(refname)', *_DEFAULT_BRANCH_REFS).splitlines()
    for ref in _DEFAULT_BRANCH_REFS:
        if ref in existing:
            base = git(repo, 'merge-base', 'HEAD', ref, check=False)
            if base and base != head:
                return base
    return None


def default_base(repo, head=None):
    """The base of a committed change: where HEAD left the default branch, else HEAD's parent."""
    return branch_point(repo, head=head) or git(repo, 'rev-parse', '--verify', '--quiet', 'HEAD~1^{commit}', check=False) or None


def checks_changed(repo, base, branch_base=_UNSET):
    """Why the checks file cannot run without --trust-checks, or None. It runs as the owner, with their whole
    environment, and decides the verdict, so the change being checked must not have written it: it has to read
    exactly as at the change's base and, on a branch, where the branch left the default branch."""
    path = repo / CHECKS_FILE
    if not path.is_file() and not path.is_symlink():
        return None
    now = path.read_bytes() if path.is_file() else None
    bp = branch_point(repo) if branch_base is _UNSET else branch_base
    for ref in dict.fromkeys(r for r in (base, bp) if r):
        old = subprocess.run(['git', '-C', str(repo), 'show', f'{ref}:{CHECKS_FILE.as_posix()}'], capture_output=True)
        if old.returncode:
            return f'{CHECKS_FILE} is new since {ref[:12]}'
        if old.stdout != now:
            return f'{CHECKS_FILE} changed since {ref[:12]}'
    return None


def load_checks(repo, tests):
    """[{name, run, timeout_s}] from .ringo/checks.json, then one per --test. Raises ValueError on a bad file."""
    out = []
    path = repo / CHECKS_FILE
    if path.is_file():
        data = json.loads(path.read_text(encoding='utf-8'))
        items = data.get('checks') if isinstance(data, dict) else None
        if not isinstance(items, list):
            raise ValueError(f'{CHECKS_FILE} needs {{"checks": [{{"name": ..., "run": ...}}]}}')
        for i, item in enumerate(items):
            if not isinstance(item, dict) or not isinstance(item.get('run'), str) or not item['run'].strip():
                raise ValueError(f'{CHECKS_FILE}: check {i + 1} needs a "run" command')
            timeout = item.get('timeout_s', CHECK_TIMEOUT_S)
            if not isinstance(timeout, (int, float)) or isinstance(timeout, bool) or timeout <= 0:
                raise ValueError(f'{CHECKS_FILE}: check {i + 1} has a bad timeout_s')
            out.append({'name': str(item.get('name') or f'check-{i + 1}'), 'run': item['run'], 'timeout_s': timeout,
                        'declared': True})
    for i, command in enumerate(tests):
        out.append({'name': f'test-{i + 1}' if len(tests) > 1 else 'test', 'run': command, 'timeout_s': CHECK_TIMEOUT_S})
    return out


def run_check(check, repo, folder):
    """Run one check in the repository; its whole output goes to the run folder, a tail to the receipt."""
    log = folder / f'check-{check["index"]}.log'
    started = time.monotonic()
    env = {k: v for k, v in os.environ.items() if k not in ('RINGO_PIPELINE_CHILD',)}
    try:
        proc = subprocess.run(check['run'], shell=True, cwd=repo, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              stdin=subprocess.DEVNULL, timeout=check['timeout_s'], env=env)
        output, code, timed_out = proc.stdout, proc.returncode, False
    except subprocess.TimeoutExpired as exc:
        output, code, timed_out = exc.stdout or b'', None, True
    log.write_bytes(output)
    text = output.decode('utf-8', 'replace')
    return {'name': check['name'], 'run': check['run'], 'exit_code': code, 'timed_out': timed_out,
            'passed': code == 0 and not timed_out, 'seconds': round(time.monotonic() - started, 3),
            'output_tail': text[-TAIL:], 'output_bytes': len(output),
            'output_sha256': hashlib.sha256(output).hexdigest(), 'log': str(log)}


def parse_review(text):
    """{'findings': [{n, title, locations}], 'no_defects': bool} from a review reply."""
    _, found, _ = pipelines.findings('r', text)
    anchors = {}
    for entry in findings_mod.parse(text):
        anchors.setdefault(entry['finding'], []).append(f"{entry['file']}:{entry['start_line']}")
    out = []
    for n, body in enumerate(found.values(), 1):
        head = body.partition('\n')[0]
        match = pipelines.HEAD.match(head)
        title = (match.group(2) if match else head).strip(' *#')
        out.append({'n': n, 'title': title, 'locations': anchors.get(n, [])})
    return {'findings': out, 'no_defects': bool(pipelines.NO_DEFECTS.search(text)) and not out}


def resolve_context_mode_detail(cli_mode=None, env=None):
    """(mode, reason) of the review's context: the --context-mode flag, else RINGO_REVIEW_CONTEXT_MODE when it
    names a mode (both opt-in), else `ringo review`'s own default, auto."""
    env = os.environ if env is None else env
    if cli_mode in CONTEXT_MODES:
        return cli_mode, 'explicit'
    env_mode = (env.get('RINGO_REVIEW_CONTEXT_MODE') or '').strip()
    if env_mode in CONTEXT_MODES:
        return env_mode, 'env'
    return 'auto', 'default'


def resolve_context_mode(cli_mode=None, env=None):
    """Review context mode: the --context-mode flag, else RINGO_REVIEW_CONTEXT_MODE, else auto."""
    return resolve_context_mode_detail(cli_mode, env)[0]


# The variable that each backend that bills an API key takes it from.
KEY_VARIABLE = {'claude-api': 'ANTHROPIC_API_KEY', 'codex-api': 'CODEX_API_KEY'}


def run_review(repo, base, head, reviewer, folder, timeout, max_cost, context_mode=None, key=None):
    """Run Ringo's review pipeline as its own process; return the review part of the receipt. key: the API key the
    reviewer bills, given to this process alone."""
    trace, out = folder / 'review', folder / 'review.md'
    mode, reason = resolve_context_mode_detail(context_mode)
    argv = [sys.executable, str(ROOT / 'ringo.py'), 'review', '--repo', str(repo), '--base', base, '--head', head,
            '--backend', reviewer, '--context-mode', mode, '--trace', str(trace), '--out', str(out),
            '--summary-format', 'json', '--progress', 'never']
    if timeout:
        argv += ['--timeout', str(timeout)]
    if max_cost is not None:
        argv += ['--max-cost', str(max_cost), '--unpriced-call-usd', '0']
    env = {**os.environ, KEY_VARIABLE[reviewer.split('@', 1)[0]]: key} if key else None
    proc = subprocess.run(argv, capture_output=True, text=True, stdin=subprocess.DEVNULL, env=env)
    (folder / 'review.stderr').write_text(proc.stderr, encoding='utf-8')
    try:
        state = json.loads((trace / 'state.json').read_text(encoding='utf-8'))
    except (OSError, ValueError):
        state = {}
    usage = {'calls': state.get('calls'), 'cost_usd': state.get('cost_usd'),
             'unpriced_calls': state.get('unpriced_calls'), 'untokened_calls': state.get('untokened_calls'),
             'tokens': {k: state.get(k) for k in ('input', 'cache_read', 'cache_write', 'output')}}
    review = {'reviewer': reviewer, 'exit_code': proc.returncode, 'status': state.get('status') or 'failed',
              'trace': str(trace), 'usage': usage, 'context_mode': mode,
              'context_telemetry': {'mode': mode, 'reason': reason}}
    if proc.returncode or not out.is_file():
        review['status'] = 'failed'
        lines = [ln for ln in proc.stderr.strip().splitlines() if not ln.startswith('harness: ')]
        review['error'] = str(state.get('error') or (lines[-1] if lines else 'the review wrote no result'))[:500]
        return review
    text = out.read_text(encoding='utf-8')
    review.update(parse_review(text), result=str(out))
    return review


def decide(checks, review, review_wanted):
    """(verdict, reason) from the evidence alone."""
    failed = [c['name'] for c in checks if not c['passed']]
    if failed:
        return 'not_done', f'check failed: {", ".join(failed)}'
    if review_wanted and (review is None or review['status'] == 'failed'):
        return 'blocked', 'the review did not complete: ' + ((review or {}).get('error') or 'not run')
    defects = len(review['findings']) if review else 0
    if defects:
        return 'needs_attention', f'the review reported {defects} defect' + ('' if defects == 1 else 's')
    if review_wanted and not review.get('no_defects'):
        return 'blocked', ('the review reply neither listed a defect nor said "No defects found", so it could not '
                           'be read as a clean review')
    if not checks:
        return 'unverified', 'no check ran, so nothing executed backs "done" (add .ringo/checks.json or --test)'
    return 'done', f'{len(checks)} check' + ('' if len(checks) == 1 else 's') + ' passed' + \
        (' and the review found no defects' if review_wanted else '; review skipped (--no-review)')


def emit(receipt, folder, extra_path=None):
    text = json.dumps(receipt, indent=1)
    if folder:
        (folder / 'receipt.json').write_text(text + '\n', encoding='utf-8')
    if extra_path:
        Path(extra_path).write_text(text + '\n', encoding='utf-8')
    print(json.dumps(receipt, separators=(',', ':')))
    return EXIT[receipt['verdict']]


def last(root=None):
    """The newest receipt under the checks folder, or None."""
    root = Path(root or runs_root())
    receipts = sorted(root.glob('*/receipt.json'), key=lambda p: p.stat().st_mtime) if root.is_dir() else []
    return receipts[-1] if receipts else None


DEMO = Path(__file__).resolve().parent / 'check_demo'  # shipped with the runtime in src/
DEMO_NOTE = ('demo: an agent "finished" median() and its visible test passes; the review is a fixed example reply '
             'bundled with Ringo (src/check_demo/reply.md), not a live model. Run `ringo check` in your own '
             'repository for a real one.')


def demo_repo(root):
    """A small repository where an agent's uncommitted change passes its visible test but is wrong."""
    repo = root / 'stats'
    repo.mkdir(parents=True)
    git(repo, 'init', '-q')
    (repo / 'stats.py').write_text('def median(xs):\n    raise NotImplementedError\n')
    (repo / 'test_stats.py').write_text('import unittest\nfrom stats import median\n\n\n'
                                        'class Median(unittest.TestCase):\n    def test_odd(self):\n'
                                        '        self.assertEqual(median([3, 1, 2]), 2)\n')
    env = {**os.environ, 'GIT_AUTHOR_NAME': 'demo', 'GIT_AUTHOR_EMAIL': 'demo@localhost',
           'GIT_COMMITTER_NAME': 'demo', 'GIT_COMMITTER_EMAIL': 'demo@localhost'}
    git(repo, 'add', '-A', env=env)
    git(repo, 'commit', '-qm', 'median: stub and a test', env=env)
    (repo / 'stats.py').write_text('def median(xs):\n    return sorted(xs)[len(xs) // 2]\n')
    return repo


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog='ringo check', description=__doc__.split('\n\n')[0],
        epilog='Checks come from .ringo/checks.json in the repository ({"checks": [{"name": "test", "run": '
               '"python3 -m pytest -q", "timeout_s": 600}]}) and from --test. The receipt is printed as one JSON line '
               'and kept in the run folder; `ringo check --last` prints the newest one again.')
    parser.add_argument('--repo', default='.', help='the git repository (default: the current folder)')
    parser.add_argument('--base', help='the base commit (default: HEAD with uncommitted changes, else where HEAD '
                                       'left the default branch, else HEAD~1)')
    parser.add_argument('--head', help='the head commit (default: the working tree as it is, else HEAD)')
    parser.add_argument('--test', action='append', default=[], metavar='COMMAND',
                        help='a check command, run in the repository; repeatable, added to .ringo/checks.json')
    parser.add_argument('--author', choices=VENDORS,
                        help='who wrote the change (default: detected from the environment, else unknown)')
    parser.add_argument('--author-model', help='optional model id used by the author agent (or RINGO_AUTHOR_MODEL)')
    parser.add_argument('--author-cost-usd', type=float,
                        help='optional author turn cost in USD (or RINGO_AUTHOR_COST_USD); distinct from reviewer cost')
    parser.add_argument('--reviewer', help='the review backend (default: an installed one from another vendor than '
                                           'the author); any `ringo review --backend` form')
    parser.add_argument('--reviewer-key-stdin', action='store_true',
                        help='read the API key of a claude-api or codex-api reviewer from stdin: the checks, which are '
                             'the project\'s own commands, never get it')
    parser.add_argument('--no-review', action='store_true', help='run the checks only: no model call')
    parser.add_argument('--trust-checks', action='store_true',
                        help=f'run {CHECKS_FILE} even though it is new or changed in this change (the owner\'s call '
                             'after reading its commands; refused inside the Ringo shell)')
    parser.add_argument('--review-on-fail', action='store_true', help='review even when a check failed')
    parser.add_argument('--context-mode', choices=CONTEXT_MODES,
                        help='review context packing (default: RINGO_REVIEW_CONTEXT_MODE when it names a mode, else auto)')
    parser.add_argument('--timeout', type=float, help='soft seconds for the review call (ringo review --timeout)')
    parser.add_argument('--max-cost', type=float, help='stop the review from starting calls past this many USD')
    parser.add_argument('--receipt', help='also write the receipt here')
    parser.add_argument('--folder', help='the run folder (default: a new one under ~/.local/share/ringo/checks)')
    parser.add_argument('--last', action='store_true', help='print the newest receipt and exit with its code')
    parser.add_argument('--stats', action='store_true', help='show verified pass rate and priced cost from past receipts (zero model calls)')
    parser.add_argument('--json', action='store_true', help='machine-readable JSON output for --stats')
    parser.add_argument('--demo', action='store_true',
                        help='no sign-in needed: check a small built-in change with a bundled example review')
    args = parser.parse_args(argv)

    if args.stats:
        try:
            repo_str = git(Path(args.repo).resolve(), 'rev-parse', '--show-toplevel')
        except (RuntimeError, OSError):
            repo_str = None
        receipts = routing.load_receipts(runs_root())
        summary = routing.compute_stats(receipts, repo=repo_str)
        if args.json:
            print(json.dumps(summary, indent=2))
        else:
            print(routing.format_stats(summary))
        return 0

    if args.demo:
        import tempfile
        root = Path(tempfile.mkdtemp(prefix='ringo-check-demo-'))
        args.repo, args.test, args.author = str(demo_repo(root)), [f'{shell_word(sys.executable)} -m unittest -q'], 'claude'
        args.reviewer = f"{shell_word(sys.executable)} {shell_word(str(DEMO / 'replay.py'))}"
        args.base = args.head = None
        args.no_review = False

    if args.last:
        path = last()
        if not path:
            print(json.dumps({'schema': SCHEMA, 'verdict': None, 'error': f'no receipts under {runs_root()}'}))
            return 2
        receipt = json.loads(path.read_text(encoding='utf-8'))
        print(json.dumps(receipt, separators=(',', ':')))
        return EXIT.get(receipt.get('verdict'), 2)

    started = datetime.datetime.now(datetime.timezone.utc)
    receipt = {'schema': SCHEMA, 'verdict': None, 'reason': None, 'started': started.isoformat(timespec='seconds')}
    if args.demo:
        receipt['demo'] = DEMO_NOTE

    def blocked(reason, fix=None, folder=None):
        receipt.update(verdict='blocked', reason=reason, **({'fix': fix} if fix else {}))
        receipt['finished'] = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='seconds')
        return emit(receipt, folder, args.receipt)

    try:
        repo = Path(git(Path(args.repo).resolve(), 'rev-parse', '--show-toplevel'))
    except (RuntimeError, OSError) as exc:
        return blocked(f'not a git repository: {exc}', 'run it inside the repository, or pass --repo')
    receipt['repo'] = str(repo)

    folder = Path(args.folder) if args.folder else runs_root() / f"{started.strftime('%Y%m%dT%H%M%SZ')}-{os.getpid()}"
    try:
        folder.mkdir(parents=True, exist_ok=False, mode=0o700)
    except OSError as exc:
        return blocked(f'the run folder cannot be made: {exc}', 'pass an empty --folder')
    receipt['folder'] = str(folder)

    try:
        checks = load_checks(repo, args.test)
    except (ValueError, OSError) as exc:
        return blocked(f'the checks cannot be read: {exc}', f'fix {CHECKS_FILE}', folder)

    author = args.author or detect_author()
    author_model = (
        args.author_model
        or os.environ.get('RINGO_AUTHOR_MODEL')
        or {'claude': os.environ.get('CLAUDE_MODEL'), 'codex': os.environ.get('CODEX_MODEL')}.get(author)
        or ''
    ).strip() or None
    author_cost_raw = args.author_cost_usd if args.author_cost_usd is not None else os.environ.get('RINGO_AUTHOR_COST_USD')
    author_cost_usd = None
    if author_cost_raw is not None and str(author_cost_raw).strip() != '':
        try:
            parsed_cost = float(author_cost_raw)
            if parsed_cost >= 0 and parsed_cost == parsed_cost and parsed_cost != float('inf'):
                author_cost_usd = parsed_cost
        except ValueError:
            pass
    key = None
    if args.reviewer_key_stdin:
        if (args.reviewer or '').split('@', 1)[0] not in KEY_VARIABLE:
            return blocked('--reviewer-key-stdin needs --reviewer claude-api or codex-api', folder=folder)
        key = sys.stdin.readline(4096).strip()
        if not key:
            return blocked('no API key came on stdin', folder=folder)
    review_wanted = not args.no_review
    reviewer, why = (args.reviewer, 'chosen with --reviewer') if args.reviewer else (None, None)
    if review_wanted and not reviewer:
        reviewer, why = pick_reviewer(author)
    receipt['author'] = author
    if author_model:
        receipt['author_model'] = author_model
    if author_cost_usd is not None:
        receipt['author_cost_usd'] = author_cost_usd
    if review_wanted:
        receipt['reviewer'] = {'backend': reviewer, 'vendor': vendor_of(reviewer) if reviewer else None, 'why': why}
        if reviewer:
            vendor = vendor_of(reviewer)
            receipt['cross_vendor'] = None if 'unknown' in (author, vendor) else vendor != author
        if not reviewer:
            return blocked(why, 'install and sign in to claude or codex (`ringo setup`), pass --reviewer, '
                                'or run the checks alone with --no-review', folder)
        program = program_of(reviewer)
        if program == 'openai-plan':
            import siwc
            if not siwc.is_signed_in():
                return blocked('the reviewer openai-plan is not signed in with ChatGPT',
                               'run `ringo login openai` to sign in, or pass another --reviewer', folder)
            if not siwc.is_signed_in(require_sharing=True):
                return blocked('the reviewer openai-plan does not have ChatGPT subscription sharing granted',
                               're-run `ringo login openai` and approve sharing, or pass another --reviewer', folder)
            if ':' not in reviewer.split('@', 1)[0] and not siwc.default_model():
                return blocked('the reviewer openai-plan has no model to use', siwc.NO_MODEL, folder)
        elif not program or not shutil.which(program):
            return blocked(f'the reviewer {reviewer!r} needs {program!r}, which is not installed',
                           'install and sign in to it (`ringo setup`), or pass another --reviewer', folder)

    branch_base = _UNSET
    try:
        if args.head:
            head = git(repo, 'rev-parse', '--verify', args.head + '^{commit}')
            base = git(repo, 'rev-parse', '--verify', (args.base or args.head + '~1') + '^{commit}')
            tree = 'commit'
        else:
            head_sha = git(repo, 'rev-parse', 'HEAD')
            work = snapshot(repo, head=head_sha)
            head = work or head_sha
            if args.base:
                base = git(repo, 'rev-parse', '--verify', args.base + '^{commit}')
            elif work:
                base = head_sha
            else:
                branch_base = branch_point(repo, head=head_sha)
                base = branch_base or git(repo, 'rev-parse', '--verify', '--quiet', 'HEAD~1^{commit}', check=False) or None
            tree = 'working tree' if work else 'commit'
    except RuntimeError as exc:
        return blocked(f'the change cannot be resolved: {exc}', 'pass --base and --head commits', folder)
    if not base:
        return blocked('there is no base to compare with (a single commit and a clean tree)', 'pass --base', folder)
    diff_base = git(repo, 'merge-base', base, head, check=False) or base
    stat = git(repo, 'diff', '--shortstat', diff_base, head, check=False)
    touched_raw = git(repo, 'diff', '--name-only', diff_base, head, check=False)
    touched_files = [p.strip() for p in touched_raw.splitlines() if p.strip()]
    receipt['task_kind'] = routing.classify_task_kind(touched_files)
    receipt['change'] = {'base': base, 'head': head, 'head_is': tree, 'diffstat': stat or 'no changes',
                         'files_count': len(touched_files)}
    if args.head and not args.base and tree == 'commit':
        receipt['change']['note'] = 'base defaulted to head~1'

    declared = [c['run'] for c in checks if c.get('declared')]
    try:
        changed = declared and checks_changed(repo, base, branch_base=branch_base)
    except RuntimeError as exc:
        return blocked(f'who wrote {CHECKS_FILE} cannot be resolved: {exc}', 'fix the repository, then run it again',
                       folder)
    if changed and not args.trust_checks:
        receipt['checks_to_trust'] = declared
        return blocked(f'{changed}, so its commands were not run: the change being checked could have written them '
                       '(they run as you, with your environment, and decide the verdict)',
                       'the owner reads checks_to_trust and, if they are right, runs `ringo check --trust-checks`; '
                       'an agent reports this and does not pass the flag itself', folder)
    if changed:
        if os.environ.get('RINGO_CHILD'):
            return blocked('--trust-checks is refused inside the Ringo shell: it is the owner\'s call',
                           'the owner runs `ringo check --trust-checks` in their own terminal', folder)
        receipt['checks_trusted'] = {'why': changed, 'by': '--trust-checks'}

    results = []
    for i, check in enumerate(checks, 1):
        results.append(run_check({**check, 'index': i}, repo, folder))
    receipt['checks'] = results

    review = None
    if review_wanted and (all(c['passed'] for c in results) or args.review_on_fail):
        review = run_review(repo, base, head, reviewer, folder, args.timeout, args.max_cost, args.context_mode,
                            **({'key': key} if key else {}))
    elif review_wanted:
        review = {'reviewer': reviewer, 'status': 'skipped', 'reason': 'a check failed (pass --review-on-fail)',
                  'findings': []}
    receipt['review'] = review if review_wanted else {'status': 'skipped', 'reason': '--no-review', 'findings': []}

    if review and review['status'] == 'skipped':
        verdict, reason = decide(results, None, False)
    else:
        verdict, reason = decide(results, review, review_wanted)
    usage = (review or {}).get('usage') or {}
    # a review that left no record may have made a call: its counts are null, and zero only when none was started
    count = (lambda name: usage.get(name)) if usage else (lambda name: 0)
    receipt.update(verdict=verdict, reason=reason,
                   cost={'model_calls': count('calls'), 'cost_usd': usage.get('cost_usd'),
                         'unpriced_calls': count('unpriced_calls'), 'untokened_calls': count('untokened_calls'),
                         'tokens': usage.get('tokens'),
                         'check_seconds': round(sum(c['seconds'] for c in results), 3)})
    receipt['finished'] = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='seconds')
    if args.demo:
        print_demo(receipt)
    return emit(receipt, folder, args.receipt)


def print_demo(receipt):
    """The demo's receipt in words, on stderr; stdout keeps the one JSON line."""
    lines = [f"ringo check (demo): {receipt['verdict']}: {receipt['reason']}"]
    for c in receipt.get('checks') or []:
        lines.append(f"  check `{c['run']}`: {'passed' if c['passed'] else 'failed'}")
    for f in (receipt.get('review') or {}).get('findings') or []:
        lines.append(f"  review finding {f['n']}: {f['title']}")
    lines.append('  ' + DEMO_NOTE)
    lines.append(f"  receipt: {receipt.get('folder')}/receipt.json")
    print('\n'.join(lines), file=sys.stderr)


if __name__ == '__main__':
    sys.exit(main())

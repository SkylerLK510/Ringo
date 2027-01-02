"""Local, human-approved Ringo releases. Management never runs the active release."""
import contextlib
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import sys
import time

from latency import canonical, read_json, sha

HERE = Path(__file__).resolve().parent.parent
RUNTIME = ('ringo.py', 'src/harness.py', 'src/taskreport.py', 'src/backends.py', 'src/pipelines.py',
           'src/context.py', 'src/findings.py', 'src/workflow.py', 'src/spec_runner.py', 'src/evaluate.py',
           'src/improve.py', 'src/releases.py', 'src/latency.py', 'src/research.py',
           'src/siwc.py', 'src/check.py', 'src/ledger.py', 'src/routing.py', 'src/report.py')
# Files that joined the runtime after releases already existed. New bundles always include them; a bundle staged
# before one joined still verifies without it, since that bundle has no feature that runs it.
LATER_RUNTIME = {'src/spec_runner.py', 'src/research.py', 'src/taskreport.py',
                 'src/siwc.py', 'src/check.py', 'src/ledger.py', 'src/routing.py', 'src/report.py'}
REQUIRED_RUNTIME = set(RUNTIME) - LATER_RUNTIME
LEGACY_REQUIRED_RUNTIME = {Path(name).name for name in REQUIRED_RUNTIME}
IDENT = re.compile(r'[0-9a-f]{64}')
# A release may also carry the Rust runtime (the `ringo` binary built from cli/), with the differential gate report
# that proved it sends the same requests as this Python runtime. Then review, design and work run the bundled binary.
NATIVE = {'binary': 'bin/ringo', 'gate': 'native-gate.json'}
GATE_KEYS = {'version', 'binary_sha256', 'reference_sha256', 'tasks', 'mismatches'}
LATENCY_WORKLOADS = {'startup', 'review', 'review-trace', 'review-large', 'design', 'work'}


def file_hash(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def metadata_json(path):
    """Reject static symlinks and special files before a potentially blocking read.

    Bundles/state are owner-managed, not an isolation boundary against concurrent
    mutation by another process with the same account.
    """
    if not stat.S_ISREG(Path(path).lstat().st_mode):
        raise ValueError('release metadata must be a regular file')
    return read_json(path)


def inventory(source):
    source = Path(source).resolve()
    if any((source / d).is_symlink() for d in ('plans', 'prompts')):
        raise ValueError('source directories cannot be symlinks')
    paths = [source / p for p in RUNTIME]
    paths += sorted((source / 'prompts').glob('*.md')) + sorted((source / 'plans').glob('*.json'))
    if not all(p.is_file() and not p.is_symlink() for p in paths):
        raise ValueError('source needs every runtime file, with no symlinks')
    return {p.relative_to(source).as_posix(): file_hash(p) for p in paths}


def config_hash(plan):
    return sha({k: v for k, v in plan.items() if k != 'prompts_dir'})


def default_plan(bundle):
    import pipelines
    path = Path(bundle) / 'plans/review.json'
    raw = read_json(path)
    if not isinstance(raw, dict) or raw.get('kind') != 'review':
        raise ValueError('bundle needs a default review plan')
    base = (path.parent / raw['prompts_dir']).resolve() if isinstance(raw.get('prompts_dir'), str) \
        else (Path(bundle) / 'prompts').resolve()
    if not base.is_relative_to(Path(bundle).resolve()):
        raise ValueError('bundled prompts must stay inside their bundle')
    return pipelines.validate(raw, base)


def identity(runtime_root=None):
    """Truthful CLI provenance; checkout content hash includes uncommitted runtime edits."""
    pinned = getattr(sys, '_ringo_release', None)
    runtime_root = Path(runtime_root).resolve() if runtime_root else HERE
    if pinned and pinned['root'] == str(runtime_root):
        return dict(pinned)
    return {'mode': 'checkout', 'id': 'checkout:' + sha(inventory(runtime_root)), 'root': str(runtime_root),
            'quality_claim': None}


def state_root(path=None):
    root = Path(path or os.environ.get('RINGO_RELEASE_HOME', Path.home() / '.local/share/ringo'))
    if root.is_symlink():
        raise ValueError('release state cannot be a symlink')
    root = root.resolve()
    if root == HERE or HERE in root.parents:
        raise ValueError('release state must be outside the source repository')
    return root


def private_root(path=None):
    import backends
    root = state_root(path)
    backends.private_directory(root, create=True, mode=0o700, parents=True, exist_ok=True)
    root.chmod(0o700)
    for name in ('bundles', 'approvals'):
        target = root / name
        if target.is_symlink():
            raise ValueError('release state directories cannot be symlinks')
        # not mkdir(mode=0o700): on Windows, Python 3.13+ gives that its own DACL (SYSTEM, administrators, owner)
        backends.private_directory(target, create=True, mode=0o700, exist_ok=True)
    return root


@contextlib.contextmanager
def locked(root):
    import backends
    import errno
    lock = root / '.lock'
    if lock.is_symlink():
        raise ValueError('release lock cannot be a symlink')
    try:
        fd = os.open(lock, os.O_RDWR | os.O_CREAT | getattr(os, 'O_NOFOLLOW', 0), 0o600)
    except OSError as exc:
        if exc.errno == errno.ELOOP:
            raise ValueError('release lock cannot be a symlink') from None
        raise
    with os.fdopen(fd, 'a') as f, backends.file_lock(f):
        yield


def fsync_dir(path):
    """Make a rename inside the folder path durable. Windows cannot open a folder for os.fsync; NTFS records the
    rename in its metadata journal instead."""
    if os.name == 'nt':
        return
    directory = os.open(path, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def atomic_json(path, value):
    import tempfile
    fd, name = tempfile.mkstemp(prefix='.pending-', dir=path.parent)
    try:
        with os.fdopen(fd, 'wb') as f:
            f.write(canonical(value) + b'\n')
            f.flush()
            os.fsync(f.fileno())
        os.replace(name, path)
        fsync_dir(path.parent)
    finally:
        if os.path.exists(name):
            os.unlink(name)


def pointer(root):
    path = root / 'active.json'
    if path.is_symlink():
        raise ValueError('active pointer cannot be a symlink')
    if not path.exists():
        return {'version': 1, 'active': None, 'previous': None}
    value = metadata_json(path)
    if not isinstance(value, dict) or set(value) != {'version', 'active', 'previous'} \
            or type(value['version']) is not int or value['version'] != 1:
        raise ValueError('invalid active pointer')
    for key in ('active', 'previous'):
        entry = value[key]
        if entry is not None and (not isinstance(entry, dict) or set(entry) != {'release', 'approval'}
                or any(not isinstance(v, str) or not IDENT.fullmatch(v) for v in entry.values())):
            raise ValueError('invalid release/approval pointer identity')
    return value


def quality(store, digest, plan, runtime_root=None, *, verify_bytecode=False):
    """Read existing protected-evaluator evidence. Never score, decide or adopt here."""
    import evaluate
    import pipelines
    spec = evaluate.checked(store, digest)
    decisions = [r for r in evaluate.ledger(store) if r['kind'] == 'decision' and r['digest'] == digest]
    if spec['split'] != 'test' or len(decisions) != 1 or decisions[0].get('result') != 'pass' \
            or decisions[0].get('void'):
        raise ValueError('RRSI candidate requires an existing non-void sealed-test pass')
    if not spec.get('comparators'):
        raise ValueError('RRSI candidate requires comparative sealed-test evidence')
    candidate = pipelines.load_plan(spec['arms'][spec['candidate']]['plan'], 'review')
    if config_hash(candidate) != config_hash(plan):
        raise ValueError('evaluated candidate is not the bundled effective review plan')
    # checked() binds these current evaluator sources to the frozen digest. A
    # passing plan cannot transfer its claim to different staged review code.
    evaluated = {name: file_hash(evaluate.HERE / name) for name in evaluate.CODE}
    runtime_root = Path(runtime_root) if runtime_root is not None else HERE
    if any(file_hash(runtime_root / name) != expected for name, expected in evaluated.items()):
        raise ValueError('staged review implementation differs from the sealed-test evidence')
    if verify_bytecode:
        # Full bundle hashes detect changes after staging. At activation also
        # reject a self-consistent manifest whose executable pyc was substituted
        # while retaining evaluated sources and their source-hash header.
        import importlib.util
        import py_compile
        import backends
        with backends.private_tempdir(prefix='ringo-proof-') as folder:
            for name in evaluate.CODE:
                if not name.endswith('.py'):
                    continue
                expected = Path(folder) / (Path(name).name + 'c')
                py_compile.compile(str(runtime_root / name), cfile=str(expected),
                    dfile='ringo-release/' + name, doraise=True,
                    invalidation_mode=py_compile.PycInvalidationMode.CHECKED_HASH)
                cached = Path(importlib.util.cache_from_source(str(runtime_root / name)))
                if not cached.is_relative_to(runtime_root) or file_hash(cached) != file_hash(expected):
                    raise ValueError('staged review bytecode differs from the evaluated sources')
    arm = spec['arms'][spec['candidate']]
    return {'kind': 'rrsi', 'store': str(Path(store).resolve()), 'digest': digest,
            'backend': arm['backend'], 'checker_backend': arm.get('checker_backend'),
            'plan_sha256': config_hash(plan), 'decision_sha256': sha(decisions[0]),
            'implementation_sha256': sha(evaluated), 'objective': spec['objective'],
            'comparators': list(spec['comparators'])}


def native_gate(report, binary_sha256, reference):
    """The gate report must name this binary and this Python runtime, and show tasks compared and no mismatch."""
    if not isinstance(report, dict) or set(report) != GATE_KEYS or report['version'] != 1 \
            or report['binary_sha256'] != binary_sha256:
        raise ValueError('the native gate report does not describe this binary')
    if report['reference_sha256'] != sha(reference):
        raise ValueError('the native gate report compared another Python runtime')
    if not isinstance(report['tasks'], list) or not report['tasks'] or report['mismatches'] != []:
        raise ValueError('the native gate report needs compared tasks and no mismatch')


def stage(source, root, candidate_plan=None, evaluation_store=None, digest=None, native=None, gate=None):
    import backends
    import pipelines
    import py_compile
    source, root = Path(source).resolve(), private_root(root)
    if candidate_plan and (not evaluation_store or not digest):
        raise ValueError('candidate staging needs --evaluation-store and --digest')
    if not candidate_plan and (evaluation_store or digest):
        raise ValueError('quality evidence requires a candidate plan')
    if (native is None) != (gate is None):
        raise ValueError('a native binary needs its gate report, and a gate report its binary (--native, --native-gate)')
    if native is not None and os.name == 'nt':
        raise ValueError('the native runtime runs on macOS and Linux')
    files = inventory(source)
    if native is not None:
        binary = Path(native).read_bytes()
        report = read_json(gate)
        native_gate(report, hashlib.sha256(binary).hexdigest(), files)
    plan = pipelines.load_plan(candidate_plan, 'review') if candidate_plan else default_plan(source)
    evidence = quality(evaluation_store, digest, plan, source) if candidate_plan else {'kind': 'deployment', 'claim': None}
    with locked(root), backends.private_tempdir(prefix='.stage-', dir=root) as folder:
        tmp = Path(folder)
        for name, expected in files.items():
            data = (source / name).read_bytes()
            if hashlib.sha256(data).hexdigest() != expected:
                raise ValueError('source changed while staging')
            target = tmp / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        if candidate_plan:
            for p in plan['passes']:
                target = tmp / 'candidate-prompts' / p['prompt']
                target.parent.mkdir(exist_ok=True)
                target.write_text(p['text'] + '\n', encoding='utf-8')
                files[target.relative_to(tmp).as_posix()] = file_hash(target)
            raw = {k: v for k, v in plan.items() if k != 'prompts_dir'}
            raw['passes'] = [{k: v for k, v in p.items() if k != 'text'} for p in raw['passes']]
            raw['prompts_dir'] = '../candidate-prompts'
            (tmp / 'plans/review.json').write_bytes(canonical(raw) + b'\n')
            files['plans/review.json'] = file_hash(tmp / 'plans/review.json')
        for path in (tmp / 'plans').glob('*.json'):
            raw = read_json(path)
            if not isinstance(raw, dict):
                raise ValueError('bundled plans must be JSON objects')
            base = (path.parent / raw['prompts_dir']).resolve() if isinstance(raw.get('prompts_dir'), str) \
                else tmp / 'prompts'
            if not base.is_relative_to(tmp.resolve()):
                raise ValueError('bundled plans cannot load external prompt directories')
            pipelines.validate(raw, base)
        if native is not None:
            (tmp / 'bin').mkdir()
            (tmp / NATIVE['binary']).write_bytes(binary)
            (tmp / NATIVE['gate']).write_bytes(canonical(report) + b'\n')
            for name in NATIVE.values():
                files[name] = file_hash(tmp / name)
        # Precompile at staging time. Readonly releases must not reparse every module
        # on every invocation. Hash-checked bytecode is also covered by the inventory.
        for name in RUNTIME:
            cached = Path(py_compile.compile(str(tmp / name), dfile='ringo-release/' + name,
                doraise=True, invalidation_mode=py_compile.PycInvalidationMode.CHECKED_HASH))
            files[cached.relative_to(tmp).as_posix()] = file_hash(cached)
        manifest = {'version': 1, 'files': files, 'quality': evidence,
                    'python_cache_tag': sys.implementation.cache_tag,
                    'default_review_sha256': config_hash(default_plan(tmp))}
        if native is not None:
            manifest['native'] = dict(NATIVE)
        rid = sha(manifest)
        target = root / 'bundles' / rid
        if target.exists():
            verify(root, rid)
            return rid
        (tmp / 'release.json').write_bytes(canonical(manifest) + b'\n')
        # The bundle is owner-readonly against accidents, not a same-user security boundary.
        entries = list(tmp.rglob('*'))
        dirs = sorted((p for p in entries if p.is_dir()), key=lambda p: len(p.parts), reverse=True)
        try:
            for path in entries:
                if path.is_file():
                    with path.open('r+b' if os.name == 'nt' else 'rb') as f:  # Windows flushes only a writable handle
                        os.fsync(f.fileno())
                    path.chmod(0o555 if path == tmp / NATIVE['binary'] else 0o444)
            for path in dirs:
                path.chmod(0o555)
            os.rename(tmp, target)
        except BaseException:
            for path in reversed(dirs):
                with contextlib.suppress(OSError):
                    path.chmod(0o700)
            with contextlib.suppress(OSError):
                tmp.chmod(0o700)
            raise
        target.chmod(0o555)
        fsync_dir(target.parent)
        # private_tempdir's cleanup tolerates the moved-away path.
        return rid


def verify(root, rid):
    if not isinstance(rid, str) or not IDENT.fullmatch(rid):
        raise ValueError('invalid release id')
    bundle = root / 'bundles' / rid
    if (root / 'bundles').is_symlink() or bundle.is_symlink() or not bundle.is_dir() or (bundle / 'release.json').is_symlink():
        raise ValueError('missing bundle or symlink')
    manifest = metadata_json(bundle / 'release.json')
    if not isinstance(manifest, dict) \
            or set(manifest) - {'native'} != {'version', 'files', 'quality', 'default_review_sha256', 'python_cache_tag'} \
            or type(manifest['version']) is not int or manifest['version'] != 1 or sha(manifest) != rid \
            or not isinstance(manifest['files'], dict) or not isinstance(manifest['quality'], dict) \
            or not isinstance(manifest['default_review_sha256'], str) \
            or not IDENT.fullmatch(manifest['default_review_sha256']):
        raise ValueError('release manifest integrity failure')
    # Already staged releases keep their original file paths and content hashes.
    required = REQUIRED_RUNTIME if (bundle / 'src').is_dir() else LEGACY_REQUIRED_RUNTIME
    if not required.issubset(manifest['files']):
        raise ValueError('release manifest integrity failure')
    if 'native' in manifest and (manifest['native'] != NATIVE or not set(NATIVE.values()).issubset(manifest['files'])):
        raise ValueError('release manifest integrity failure')
    # Validate every manifest path before opening inventory members. Keep paths
    # canonical so one physical file cannot satisfy two differently spelled keys.
    for name, expected in manifest['files'].items():
        if not isinstance(name, str):
            raise ValueError('invalid bundle manifest path')
        parts = PurePosixPath(name)
        if parts.is_absolute() or '..' in parts.parts or parts.as_posix() != name \
                or name in ('', '.', 'release.json') or not isinstance(expected, str) \
                or not IDENT.fullmatch(expected):
            raise ValueError('invalid bundle manifest path or hash')
    # DirEntry reuses directory-entry type information instead of asking pathlib
    # for fresh symlink/file metadata for every path. Hash contents in the same
    # walk: there is still one full SHA-256 read per expected file, every call.
    remaining = set(manifest['files'])
    pending, saw_manifest = [(os.fspath(bundle), '')], False
    while pending:
        directory, prefix = pending.pop()
        with os.scandir(directory) as entries:
            for entry in entries:
                if entry.is_symlink():
                    raise ValueError('bundle contains a symlink')
                name = prefix + entry.name
                if entry.is_dir(follow_symlinks=False):
                    pending.append((entry.path, name + '/'))
                elif entry.is_file(follow_symlinks=False):
                    if name == 'release.json':
                        saw_manifest = True
                        continue
                    if name not in remaining:
                        raise ValueError('bundle file inventory changed')
                    if file_hash(entry.path) != manifest['files'][name]:
                        raise ValueError('bundle content integrity failure')
                    remaining.remove(name)
                else:
                    raise ValueError('bundle contains an unsupported file type')
    if remaining or not saw_manifest:
        raise ValueError('bundle file inventory changed')
    return bundle, manifest


def approved(root, entry):
    path = root / 'approvals' / (entry['approval'] + '.json')
    if path.is_symlink():
        raise ValueError('approval cannot be a symlink')
    record = metadata_json(path)
    if not isinstance(record, dict) or sha(record) != entry['approval'] or record.get('release') != entry['release']:
        raise ValueError('approval integrity failure')
    return record


def activate(root, rid, report, approved_by, expected_current, uncertain_reason=None):
    import latency
    import pipelines
    if not isinstance(approved_by, str) or not approved_by.strip():
        raise ValueError('human approval identity is required')
    root = private_root(root)
    with locked(root):
        state = pointer(root)
        current = state['active']['release'] if state['active'] else 'none'
        if current != expected_current:
            raise ValueError('active release changed; reassess instead of replacing an unexpected version')
        bundle, manifest = verify(root, rid)
        if not isinstance(report, dict) or set(report) != {'version', 'reports'} or report['version'] != 1 \
                or not isinstance(report['reports'], list) or not report['reports']:
            raise ValueError('activation needs a version 1 suite of latency reports')
        workloads, baselines, ambiguous = set(), set(), False
        for item in report['reports']:
            latency.verify_report(item)
            if item['measurement']['candidate'] != rid:
                raise ValueError('latency evidence targets another candidate')
            baselines.add(item['measurement']['baseline'])
            workload = item['measurement']['protocol']['workload']
            if workload in workloads:
                raise ValueError('duplicate latency workload')
            workloads.add(workload)
            if item['measurement']['protocol']['candidate_config'] != manifest['default_review_sha256']:
                raise ValueError('latency candidate configuration does not match the bundled default review')
            if item['status'] == 'slower':
                raise ValueError('demonstrated slowdown blocks activation; change the approach')
            ambiguous |= item['status'] == 'uncertain'
        if len(baselines) != 1 or (state['active'] and baselines != {current}):
            raise ValueError('latency baseline is not the currently active release (or differs across workloads)')
        if state['active']:
            _, base_manifest = verify(root, current)
            if any(item['measurement']['protocol']['baseline_config'] != base_manifest['default_review_sha256']
                   for item in report['reports']):
                raise ValueError('latency baseline configuration is not the active default review')
        if not LATENCY_WORKLOADS.issubset(workloads):
            raise ValueError('latency suite lacks required startup/review/tracing/large/design/work coverage')
        if ambiguous and (not isinstance(uncertain_reason, str) or not uncertain_reason.strip()):
            raise ValueError('uncertain latency needs a human decision and explicit rationale')
        if manifest['python_cache_tag'] != sys.implementation.cache_tag:
            raise ValueError(f"release was staged for Python {manifest['python_cache_tag']}, not "
                             f"{sys.implementation.cache_tag}; restage under this interpreter")
        evidence = manifest['quality']
        if evidence.get('kind') == 'rrsi':
            refreshed = quality(evidence['store'], evidence['digest'],
                                pipelines.load_plan(bundle / 'plans/review.json', 'review'), bundle,
                                verify_bytecode=True)
            if refreshed != evidence:
                raise ValueError('quality evidence changed')
        elif evidence != {'kind': 'deployment', 'claim': None}:
            raise ValueError('unknown quality evidence; no automatic adoption')
        record = {'version': 1, 'release': rid, 'approved_by': approved_by,
                  'latency': report, 'uncertain_reason': uncertain_reason,
                  'previous': state['active'], 'quality': evidence}
        approval_id = sha(record)
        atomic_json(root / 'approvals' / (approval_id + '.json'), record)
        atomic_json(root / 'active.json', {'version': 1, 'active': {'release': rid, 'approval': approval_id},
                                          'previous': state['active']})
        return pointer(root)


def rollback(root, expected_current):
    root = private_root(root)
    with locked(root):
        state = pointer(root)
        if not state['active'] or state['active']['release'] != expected_current or not state['previous']:
            raise ValueError('no matching active/previous release to roll back')
        verify(root, state['previous']['release'])
        approved(root, state['previous'])
        value = {'version': 1, 'active': state['previous'], 'previous': state['active']}
        atomic_json(root / 'active.json', value)
        return value


def bench(out, active, root):
    """bench_latency's offline suite for this checkout against the active release. In active-fixture mode both arms
    go through this launcher, which is what either release runs through once it is selected."""
    import bench_latency
    with contextlib.redirect_stdout(sys.stderr):  # its progress lines; the result is the caller's stdout
        bench_latency.run(None, out, baseline_release=active, baseline_state=root, execution='active-fixture')


def update(root, source=HERE, check=False, measure=bench):
    """The shell's `/update`. Says whether the active release was staged from other sources than `source`. If it
    was, `source` is staged and measured against it offline with simulated backends, so no provider is called.
    Nothing is activated: the owner decides that (`activate`, the shell's `/update approve`). The suite is kept
    under checks/, so asking again, or after a restart, does not measure again."""
    state = pointer(root)
    if not state['active']:
        return {'active': None, 'behind': False}  # no release: the pipelines run this checkout itself
    active = state['active']['release']
    _, manifest = verify(root, active)
    # the bundle's own copies of the sources (a candidate-plan release, with its rewritten plan, always differs)
    staged = {k: v for k, v in manifest['files'].items() if '__pycache__/' not in k and k not in NATIVE.values()}
    result = {'active': active, 'behind': inventory(source) != staged}
    if check or not result['behind']:
        return result

    def measured(suite):
        reports = suite['reports']
        if {r['measurement']['candidate'] for r in reports} != {rid} \
                or {r['measurement']['baseline'] for r in reports} != {active}:
            raise ValueError('the speed check measured other releases')
        return reports
    import shutil
    import backends
    rid = stage(source, root)
    kept = root / 'checks' / f'{rid}-{active}'
    if not (kept / 'suite.json').is_file():
        backends.private_directory(root / 'checks', create=True, mode=0o700, exist_ok=True)
        for stale in (root / 'checks').glob('.check-*'):  # a check killed midway (the shell quit); one takes minutes
            if time.time() - stale.lstat().st_mtime > 3600 and not stale.is_symlink():
                for path in [stale, *stale.rglob('*')]:
                    if not path.is_symlink():
                        path.chmod(0o700)  # its staged bundles are read-only
                shutil.rmtree(stale, ignore_errors=True)
        with backends.private_tempdir(prefix='.check-', dir=root / 'checks') as folder:
            run, keep = Path(folder) / 'run', Path(folder) / 'keep'
            measure(run, active, root)
            measured(read_json(run / 'suite.json'))  # the checkout changed while it ran: nothing is kept
            keep.mkdir(mode=0o700)
            for name in ('suite.json', 'execution.jsonl'):  # the rest is ~28 MB of per-run output
                os.replace(run / name, keep / name)
            with contextlib.suppress(OSError):  # another shell kept the same check first
                os.rename(keep, kept)
    reports = measured(read_json(kept / 'suite.json'))
    counts = {s: sum(r['status'] == s for r in reports) for s in ('slower', 'negligible', 'uncertain')}
    means = [r['metrics']['mean_relative']['estimate'] for r in reports]
    reason = (f"offline speed check of {len(reports)} workloads, no model calls: {counts['slower']} slower, "
              f"{counts['negligible']} negligible, {counts['uncertain']} uncertain; averages moved "
              f'{min(means):+.1%} to {max(means):+.1%}')
    return {**result, 'release': rid, 'suite': str(kept / 'suite.json'), **counts, 'reason': reason}


def dispatch(argv):
    """Called before application imports. Select once, then execute that bundle in-process."""
    if getattr(sys, '_ringo_release', None):
        if sys._ringo_release['root'] != str(HERE):
            raise ValueError('a different runtime is already pinned in this process')
        return None
    root = state_root()
    state = pointer(root)
    if not state['active']:
        return None
    entry = state['active']
    bundle, manifest = verify(root, entry['release'])
    approved(root, entry)
    return execute(bundle, {'mode': 'release', 'id': entry['release'], 'root': str(bundle),
                           'approval': entry['approval'], 'quality_claim':
                               manifest['quality'] if manifest['quality']['kind'] == 'rrsi' else None,
                           **({'runtime': 'native'} if 'native' in manifest else {})}, argv)


def _is_openai_plan_spec(spec):
    return spec == 'openai-plan' or spec.startswith('openai-plan:')


def _uses_python_only_backend(argv):
    """True when a pipeline invocation selects a Python-only backend (openai-plan).

    A repeated flag counts only by its last value (argparse semantics), and `work` also checks
    the writer, judge and planner its --spec file names.
    """
    flags = {'--backend', '--checker-backend', '--builder', '--reviewer', '--planner'}
    last, spec = {}, None
    i = 1
    while i < len(argv):
        arg = argv[i]
        if arg == '--':
            break
        if arg in flags or arg == '--spec':
            if i + 1 < len(argv):
                if arg == '--spec':
                    spec = argv[i + 1]
                else:
                    last[arg] = argv[i + 1]
            i += 2
            continue
        if '=' in arg:
            flag, val = arg.split('=', 1)
            if flag in flags:
                last[flag] = val
            elif flag == '--spec':
                spec = val
        i += 1
    if any(_is_openai_plan_spec(v) for v in last.values()):
        return True
    if argv[:1] == ['work'] and spec is not None:
        try:
            data = json.loads(Path(spec).read_text(encoding='utf-8'))
        except (OSError, ValueError):
            return False  # the workflow reports an unreadable spec itself
        if isinstance(data, dict):
            return any(isinstance(data.get(k), str) and _is_openai_plan_spec(data[k])
                       for k in ('writer', 'judge', 'planner'))
    return False


def execute(bundle, metadata, argv):
    """Stable bootstrap imports the selected runtime directly, avoiding a second CLI load.

    releases/latency are stable management/bootstrap helpers, not application modules.
    Record their identity separately rather than claiming they came from the bundle.
    """
    modules = {Path(p).stem for p in RUNTIME} - {'ringo', 'releases', 'latency'}
    if any(name in sys.modules for name in modules):
        raise ValueError('runtime modules were imported before release selection; start a fresh CLI process')
    sys._ringo_release = {**metadata, 'checkout_root': str(HERE), 'bootstrap_sha256': sha({name: file_hash(HERE / name)
        for name in ('ringo.py', 'src/releases.py', 'src/latency.py')})}
    if metadata.get('runtime') == 'native' and argv[:1] in (['review'], ['design'], ['work']) \
            and not _uses_python_only_backend(argv):
        # The bundled binary runs the pipeline. It refuses RINGO_PINNED unless it is that bundle's own binary.
        binary = bundle / NATIVE['binary']
        sys.stdout.flush()
        sys.stderr.flush()
        os.execve(binary, [str(binary), *argv], {**os.environ, 'RINGO_PINNED': json.dumps(sys._ringo_release)})
    checkout_paths = {HERE, (HERE / 'src').resolve(), (HERE / 'scripts').resolve()}
    bundle_paths = [str(bundle / 'src'), str(bundle)] if (bundle / 'src').is_dir() else [str(bundle)]
    sys.path[:] = [*bundle_paths, *[p for p in sys.path if Path(p or os.getcwd()).resolve() not in checkout_paths]]
    sys.dont_write_bytecode = True
    sys.argv = [str(bundle / 'ringo.py'), *argv]
    if argv in ([], ['--help'], ['-h']):
        import argparse
        parser = argparse.ArgumentParser(prog='ringo.py', description='Pinned Ringo runtime: review, design, work, research.')
        for name in ('review', 'design', 'work', 'research'):
            parser.add_argument_group(name)
        parser.print_help()
        return 0 if argv else 2
    if argv[:1] == ['work']:
        import workflow
        return workflow.main(argv[1:])
    if argv[:1] == ['research']:  # Python only, also under a native bundle; a bundle staged before it has no research
        if not ((bundle / 'src/research.py').is_file() or (bundle / 'research.py').is_file()):
            print('ringo: the active release predates research; /update in the shell moves the pipelines to this '
                  'Ringo (or stage a new release, or roll back)', file=sys.stderr)
            return 2
        import research
        if '--attach' in argv and not hasattr(research, 'read_attachments'):
            print('ringo: research in the active release takes text only; /update in the shell moves the pipelines to '
                  'this Ringo, which takes files', file=sys.stderr)
            return 2
        return research.main(argv[1:])
    import harness
    return harness.main(argv, prog='ringo.py')


def main(argv=None):
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--state', type=Path)
    commands = parser.add_subparsers(dest='command', required=True)
    staging = commands.add_parser('stage')
    staging.add_argument('--source', type=Path, default=HERE)
    staging.add_argument('--candidate-plan', type=Path)
    staging.add_argument('--evaluation-store', type=Path)
    staging.add_argument('--digest')
    staging.add_argument('--native', type=Path, help='also bundle this Rust `ringo` binary to run review/design/work')
    staging.add_argument('--native-gate', type=Path, help="with --native: the differential gate's report for it "
                                                          '(tests/native_gate.py)')
    activation = commands.add_parser('activate')
    activation.add_argument('--release', required=True)
    activation.add_argument('--latency-report', type=Path, required=True)
    activation.add_argument('--approved-by', required=True)
    activation.add_argument('--expected-current', required=True)
    activation.add_argument('--accept-uncertain', metavar='HUMAN_RATIONALE')
    back = commands.add_parser('rollback')
    back.add_argument('--expected-current', required=True)
    commands.add_parser('status')
    updating = commands.add_parser('update', help='stage this checkout and measure it offline against the active '
                                                  'release; activating it stays a human decision')
    updating.add_argument('--check', action='store_true', help='only say whether the active release is behind it')
    preview = commands.add_parser('preview', help='explicitly test an unapproved bundle; never activates it')
    preview.add_argument('--release', required=True)
    preview.add_argument('args', nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    try:
        root = state_root(args.state)
        if args.command == 'stage':
            result = {'release': stage(args.source, root, args.candidate_plan, args.evaluation_store, args.digest,
                                       args.native, args.native_gate)}
        elif args.command == 'activate':
            result = activate(root, args.release, read_json(args.latency_report), args.approved_by,
                              args.expected_current, args.accept_uncertain)
        elif args.command == 'rollback':
            result = rollback(root, args.expected_current)
        elif args.command == 'update':
            result = update(root, check=args.check)
        elif args.command == 'preview':
            bundle, manifest = verify(root, args.release)
            rest = args.args[1:] if args.args[:1] == ['--'] else args.args
            return execute(bundle, {'mode': 'preview', 'id': args.release, 'root': str(bundle),
                                    'approval': None, 'quality_claim': None,
                                    **({'runtime': 'native'} if 'native' in manifest else {})}, rest)
        else:
            result = pointer(root)
            for entry in (result['active'], result['previous']):
                if entry:
                    verify(root, entry['release'])
                    approved(root, entry)
        print(json.dumps(result, indent=2))
        return 0
    except (ValueError, OSError, TypeError, KeyError) as exc:
        print(f'release: {exc}', file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main())

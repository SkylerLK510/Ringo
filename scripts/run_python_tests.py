#!/usr/bin/env python3
"""Parallel Python unittest runner using only the standard library.

Discovers test modules in `tests/` matching `unittest discover`, runs each module in its own
isolated subprocess with a dedicated `RINGO_RELEASE_HOME`, schedules heavier modules first (LPT),
and optionally writes a Markdown timing summary to `$GITHUB_STEP_SUMMARY` or `--summary-file`.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import fnmatch
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Known heavy modules (seconds on macOS/Ubuntu baselines) to start first and reduce tail latency.
# Unknown modules fall back to file size so newly added large suites are also prioritized.
KNOWN_WEIGHTS = {
    'tests.test_context': 20.0,
    'tests.test_ringo_skill': 15.0,
    'tests.test_turnrun': 13.0,
    'tests.test_releases': 12.0,
    'tests.test_check': 11.0,
    'tests.test_improve': 8.0,
    'tests.test_evaluate': 7.0,
    'tests.test_research': 7.0,
    'tests.test_soft_limit': 6.0,
    'tests.test_install': 5.5,
    'tests.test_workflow_v2': 5.5,
    'tests.test_bench_idle': 5.5,
    'tests.test_handoff2': 5.5,
    'tests.test_backends': 5.0,
    'tests.test_workflow': 5.0,
    'tests.test_improvement_log': 5.0,
    'tests.test_optimization_cases': 4.5,
    'tests.test_donebench': 4.0,
    'tests.test_harness': 3.5,
}


def discover_modules(tests_dir: Path, pattern: str = 'test*.py') -> list[tuple[str, Path]]:
    """Return `(module_name, path)` pairs matching `python -m unittest discover -s tests -t .`."""
    modules: list[tuple[str, Path]] = []
    if not tests_dir.is_dir():
        return modules
    for dirpath, dirnames, filenames in os.walk(tests_dir):
        dirnames[:] = sorted(
            d for d in dirnames
            if d != '__pycache__' and (Path(dirpath) / d / '__init__.py').is_file()
        )
        for name in sorted(filenames):
            if not fnmatch.fnmatch(name, pattern) or not name.endswith('.py'):
                continue
            stem = name[:-3]
            if not stem.isidentifier():
                continue
            path = Path(dirpath) / name
            rel = path.relative_to(ROOT).with_suffix('')
            modules.append(('.'.join(rel.parts), path))
    modules.sort(key=lambda item: item[0])
    return modules


def priority_key(item: tuple[str, Path]) -> tuple[float, str]:
    mod, path = item
    if mod in KNOWN_WEIGHTS:
        weight = KNOWN_WEIGHTS[mod]
    else:
        try:
            weight = path.stat().st_size / 10_000.0
        except OSError:
            weight = 0.0
    return (-weight, mod)


def default_jobs() -> int:
    cpus = os.cpu_count() or 2
    return max(1, min(8, cpus))


def run_module(mod: str, python_exe: str, verbose: bool) -> dict:
    args = [python_exe, '-m', 'unittest', mod, '-v' if verbose else '-q']
    # Windows may still hold a file open when the module ends; that is no reason to lose the whole run's report.
    with tempfile.TemporaryDirectory(prefix='ringo-py-test-', ignore_cleanup_errors=True) as td:
        env = dict(os.environ, RINGO_RELEASE_HOME=td)
        start = time.monotonic()
        proc = subprocess.run(args, cwd=ROOT, env=env, capture_output=True,
                              encoding='utf-8', errors='replace')
        elapsed = time.monotonic() - start
    combined = (proc.stdout or '') + (proc.stderr or '')
    last_line = ''
    for line in reversed(combined.splitlines()):
        stripped = line.strip()
        if stripped:
            last_line = stripped
            break
    return {
        'module': mod,
        'returncode': proc.returncode,
        'elapsed': elapsed,
        'output': combined,
        'summary': last_line,
    }


def write_summary(path: Path, results: list[dict], wall: float, jobs: int, slowest: int) -> None:
    serial_est = sum(r['elapsed'] for r in results)
    failed = [r for r in results if r['returncode'] != 0]
    speedup = (serial_est / wall) if wall > 0 else 1.0
    lines = [
        '### Python unit tests',
        '',
        f'- **Modules:** {len(results)} ({len(failed)} failed)',
        f'- **Wall time:** {wall:.1f}s across {jobs} worker(s) (serial sum: {serial_est:.1f}s, {speedup:.2f}x)',
    ]
    if failed:
        lines.append('- **Failed:** ' + ', '.join(f'`{r["module"]}`' for r in failed))
    if slowest > 0 and results:
        lines.extend(['', '| Module | Time | Status |', '| --- | ---: | --- |'])
        for r in sorted(results, key=lambda x: x['elapsed'], reverse=True)[:slowest]:
            status = 'pass' if r['returncode'] == 0 else f'fail ({r["returncode"]})'
            lines.append(f'| `{r["module"]}` | {r["elapsed"]:.2f}s | {status} |')
    lines.append('')
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open('a', encoding='utf-8') as fh:
        fh.write('\n'.join(lines))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='Run Ringo Python unit tests in parallel.')
    parser.add_argument('--tests-dir', default='tests', help='Directory to discover tests in (default: tests)')
    parser.add_argument('--pattern', default='test*.py', help='Filename glob pattern (default: test*.py)')
    parser.add_argument('--jobs', type=int, default=default_jobs(), help='Worker process count (default: min(8, cpus))')
    parser.add_argument('--slowest', type=int, default=10, help='Show N slowest modules at end (default: 10)')
    parser.add_argument('--fail-fast', action='store_true', help='Stop scheduling remaining modules after first failure')
    parser.add_argument('--verbose', action='store_true', help='Run each module with unittest -v')
    parser.add_argument('--list', action='store_true', help='List discovered modules and exit')
    parser.add_argument('--summary-file', help='Append Markdown summary here (defaults to $GITHUB_STEP_SUMMARY)')
    args = parser.parse_args(argv)

    if args.jobs < 1:
        parser.error('--jobs must be >= 1')

    tests_dir = (ROOT / args.tests_dir).resolve()
    modules = discover_modules(tests_dir, args.pattern)
    if args.list:
        for mod, _ in modules:
            print(mod)
        return 0
    if not modules:
        print(f'ERROR: no test modules matched {args.pattern!r} under {tests_dir}', file=sys.stderr)
        return 1

    for stream in (sys.stdout, sys.stderr):  # a Windows console may not have every character a test prints
        if hasattr(stream, 'reconfigure'):
            stream.reconfigure(errors='replace')
    ordered = sorted(modules, key=priority_key)
    jobs = min(args.jobs, len(ordered))
    t0 = time.monotonic()
    results: list[dict] = []
    failed: list[dict] = []
    stop_early = False

    with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
        pending = {}
        iterator = iter(ordered)

        def submit_next() -> bool:
            try:
                mod, _ = next(iterator)
            except StopIteration:
                return False
            fut = pool.submit(run_module, mod, sys.executable, args.verbose)
            pending[fut] = mod
            return True

        for _ in range(jobs):
            submit_next()

        while pending:
            done, _ = concurrent.futures.wait(pending, return_when=concurrent.futures.FIRST_COMPLETED)
            for fut in done:
                pending.pop(fut)
                res = fut.result()
                results.append(res)
                tag = 'PASS' if res['returncode'] == 0 else 'FAIL'
                print(f'[{tag}] {res["elapsed"]:6.2f}s  {res["module"]}  {res["summary"]}', flush=True)
                if res['returncode'] != 0:
                    failed.append(res)
                    if args.fail_fast:
                        stop_early = True
                if not stop_early:
                    submit_next()

    wall = time.monotonic() - t0
    serial_est = sum(r['elapsed'] for r in results)
    speedup = (serial_est / wall) if wall > 0 else 1.0

    if failed:
        print('\n' + '=' * 72, file=sys.stderr)
        for res in sorted(failed, key=lambda r: r['module']):
            print(f'FAILED MODULE: {res["module"]} (exit {res["returncode"]}, {res["elapsed"]:.2f}s)', file=sys.stderr)
            print(res['output'].rstrip(), file=sys.stderr)
            print('-' * 72, file=sys.stderr)

    print(
        f'\nRan {len(results)} module(s) in {wall:.2f}s across {jobs} worker(s) '
        f'(serial sum {serial_est:.2f}s, {speedup:.2f}x): {len(failed)} failed.'
    )
    if args.slowest > 0 and results:
        print(f'Slowest {min(args.slowest, len(results))} module(s):')
        for res in sorted(results, key=lambda r: r['elapsed'], reverse=True)[:args.slowest]:
            print(f'  {res["elapsed"]:6.2f}s  {res["module"]}')

    summary_target = args.summary_file or os.environ.get('GITHUB_STEP_SUMMARY')
    if summary_target:
        write_summary(Path(summary_target), results, wall, jobs, args.slowest)

    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())

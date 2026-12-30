#!/usr/bin/env python3
"""Unified offline test runner for Ringo (stdlib-only).

Profiles:
  quick       Fast style/lint checks (when installed), targeted Python regressions, and Rust unit tests
  unit        Full parallel Python suite + Rust lib/bin unit tests
  regression  Python and Rust sabotage/runtime/CI regression suites + parity checks
  fuzz        Extended deterministic seeded fuzz/property tests across Rust and Python
  ci          Local mirror of the offline CI suite (uses cargo-nextest when installed)
"""
from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run(cmd: list[str], *, cwd: Path = ROOT, env: dict[str, str] | None = None) -> int:
    print(f'+ {" ".join(cmd)}', flush=True)
    proc = subprocess.run(cmd, cwd=cwd, env=env)
    return proc.returncode


def rust_runner() -> list[str]:
    if shutil.which('cargo-nextest'):
        return ['cargo', 'nextest', 'run', '--locked', '--profile', 'ci', '--all-features']
    return ['cargo', 'test', '--locked', '--no-fail-fast', '--all-features']


def rust_env(base: dict[str, str], release_home: str, *, opt1: bool = False) -> dict[str, str]:
    env = dict(base, RINGO_RELEASE_HOME=release_home)
    if opt1:
        env['CARGO_PROFILE_TEST_OPT_LEVEL'] = '1'
    return env


def rust_rest_target_args(cli_dir: Path) -> list[str]:
    proc = subprocess.run(
        ['cargo', 'metadata', '--no-deps', '--format-version', '1'],
        cwd=cli_dir,
        capture_output=True,
        text=True,
        check=True,
    )
    import json
    targets = json.loads(proc.stdout)['packages'][0]['targets']
    args: list[str] = []
    for t in targets:
        if t['kind'] == ['test'] and t['name'] != 'gate_context':
            args.extend(['--test', t['name']])
    return args


def run_ruff() -> int:
    if not shutil.which('ruff'):
        print('note: ruff not installed; skipping Python lint check', flush=True)
        return 0
    return run(['ruff', 'check', '.'])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='Run Ringo offline test suites.')
    parser.add_argument(
        'profile',
        choices=['quick', 'unit', 'regression', 'fuzz', 'ci'],
        help='Test profile to run',
    )
    parser.add_argument('--jobs', type=int, help='Worker count forwarded to run_python_tests.py')
    parser.add_argument('--seed', help='Seed for RINGO_FUZZ_SEED (fuzz profile)')
    parser.add_argument('--iters', type=int, default=25000, help='Iterations per target for fuzz profile')
    args = parser.parse_args(argv)

    py = sys.executable
    py_runner = [py, 'scripts/run_python_tests.py']
    if args.jobs is not None:
        py_runner.extend(['--jobs', str(args.jobs)])

    status = 0
    with tempfile.TemporaryDirectory(prefix='ringo-tests-') as td:
        env = dict(os.environ)
        cli_dir = ROOT / 'cli'
        rtest = rust_runner()

        if args.profile == 'quick':
            status |= run_ruff()
            status |= run([
                py, '-m', 'unittest',
                'tests.test_ci_config',
                'tests.test_docs',
                'tests.test_sabotage_regressions',
                'tests.test_runtime_regressions',
                'tests.test_fuzz_properties',
                '-q',
            ], env=dict(env, RINGO_RELEASE_HOME=td))
            status |= run(['cargo', 'fmt', '--all', '--check'], cwd=cli_dir)
            status |= run(
                [*rtest, '--lib', '--bins', '--test', 'sabotage_regressions', '--test', 'fuzz_properties'],
                cwd=cli_dir,
                env=rust_env(env, td),
            )

        elif args.profile == 'unit':
            status |= run(py_runner)
            status |= run([*rtest, '--lib', '--bins'], cwd=cli_dir, env=rust_env(env, td))

        elif args.profile == 'regression':
            status |= run([
                py, '-m', 'unittest',
                'tests.test_sabotage_regressions',
                'tests.test_runtime_regressions',
                'tests.test_local_worker_review_regressions',
                'tests.test_ci_config',
                'tests.test_docs',
                '-v',
            ], env=dict(env, RINGO_RELEASE_HOME=td))
            status |= run(
                [*rtest, '--test', 'sabotage_regressions', '--test', 'frontier_parity', '--test', 'gate_tool_lookup'],
                cwd=cli_dir,
                env=rust_env(env, td),
            )

        elif args.profile == 'fuzz':
            fuzz_env = dict(env, RINGO_FUZZ_ITERS=str(args.iters), RINGO_RELEASE_HOME=td)
            if args.seed is not None:
                fuzz_env['RINGO_FUZZ_SEED'] = args.seed
            status |= run([py, '-m', 'unittest', 'tests.test_fuzz_properties', '-v'], env=fuzz_env)
            status |= run(
                ['cargo', 'test', '--locked', '--all-features', '--test', 'fuzz_properties', '--', '--nocapture'],
                cwd=cli_dir,
                env=rust_env(fuzz_env, td, opt1=True),
            )
            status |= run(
                ['cargo', 'test', '--locked', '--all-features', '--test', 'fuzz_tui', '--', '--nocapture'],
                cwd=cli_dir,
                env=rust_env(fuzz_env, td, opt1=True),
            )

        elif args.profile == 'ci':
            status |= run_ruff()
            status |= run(['cargo', 'fmt', '--all', '--check'], cwd=cli_dir)
            status |= run(
                ['cargo', 'clippy', '--locked', '--all-targets', '--all-features', '--', '-D', 'warnings'],
                cwd=cli_dir,
            )
            status |= run(py_runner)
            status |= run([*rtest, '--test', 'gate_context'], cwd=cli_dir, env=rust_env(env, td, opt1=True))
            status |= run(
                [*rtest, '--lib', '--bins', *rust_rest_target_args(cli_dir)],
                cwd=cli_dir,
                env=rust_env(env, td),
            )
            status |= run(['cargo', 'build', '--locked', '--all-features', '--examples'], cwd=cli_dir)

    return 1 if status else 0


if __name__ == '__main__':
    sys.exit(main())

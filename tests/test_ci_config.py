"""Regression tests pinning CI workflow safety, nextest settings, fuzz inventory, and parallel test discovery."""
from __future__ import annotations

import contextlib
import io
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'scripts'))
import run_python_tests  # noqa: E402

USES_RE = re.compile(r'^\s*-?\s*uses:\s*([^\s#]+)', re.M)
SHA_PIN_RE = re.compile(r'^[^@]+@[0-9a-f]{40}$')


class CiConfigRegressionTest(unittest.TestCase):
    def test_parallel_runner_discovers_same_modules_as_unittest(self):
        ours = [mod for mod, _ in run_python_tests.discover_modules(ROOT / 'tests')]
        probe = subprocess.run(
            [
                sys.executable,
                '-c',
                (
                    'import unittest\n'
                    'def names(suite):\n'
                    '    out = set()\n'
                    '    for item in suite:\n'
                    '        if isinstance(item, unittest.TestSuite):\n'
                    '            out |= names(item)\n'
                    '        else:\n'
                    '            out.add(item.__class__.__module__)\n'
                    '    return out\n'
                    'suite = unittest.defaultTestLoader.discover("tests", top_level_dir=".")\n'
                    'print("\\n".join(sorted(names(suite))))\n'
                ),
            ],
            cwd=ROOT,
            capture_output=True,
            text=True,
            check=True,
        )
        stdlib_mods = [line.strip() for line in probe.stdout.splitlines() if line.strip()]
        # Every module discovered by unittest must be present in run_python_tests.
        missing = sorted(set(stdlib_mods) - set(ours))
        self.assertEqual(missing, [], f'modules missed by scripts/run_python_tests.py: {missing}')
        # Every module we run must exist as a Python file under tests/.
        for mod in ours:
            self.assertTrue((ROOT / Path(*mod.split('.')).with_suffix('.py')).is_file(), mod)

    def test_parallel_runner_isolates_release_home_and_reports_failures(self):
        with tempfile.TemporaryDirectory(prefix='ringo-runner-check-') as td:
            tdir = Path(td) / 'tests'
            tdir.mkdir()
            (tdir / '__init__.py').write_text('', encoding='utf-8')
            (tdir / 'test_ok.py').write_text(
                'import os, unittest\n'
                'class Ok(unittest.TestCase):\n'
                '    def test_env(self):\n'
                '        self.assertTrue(os.environ.get("RINGO_RELEASE_HOME"))\n',
                encoding='utf-8',
            )
            (tdir / 'test_bad.py').write_text(
                'import unittest\n'
                'class Bad(unittest.TestCase):\n'
                '    def test_boom(self):\n'
                '        raise AssertionError("sentinel-failure")\n',
                encoding='utf-8',
            )
            summary = Path(td) / 'summary.md'
            err = io.StringIO()
            with mock.patch.object(run_python_tests, 'ROOT', Path(td).resolve()), \
                    contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(err):
                code = run_python_tests.main(['--summary-file', str(summary)])
            self.assertEqual(code, 1)
            self.assertIn('sentinel-failure', err.getvalue())
            self.assertRegex(out.getvalue(), r'\[PASS\].*tests\.test_ok')
            self.assertIn('**Failed:** `tests.test_bad`', summary.read_text(encoding='utf-8'))

            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / 'scripts' / 'run_python_tests.py'),
                    '--pattern',
                    'test_no_such_file_*.py',
                    '--summary-file',
                    str(summary),
                ],
                cwd=ROOT,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn('no test modules matched', proc.stderr)

            # Verify a passing single-module invocation writes a Markdown summary.
            proc_ok = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / 'scripts' / 'run_python_tests.py'),
                    '--pattern',
                    'test_docs.py',
                    '--jobs',
                    '1',
                    '--slowest',
                    '1',
                    '--summary-file',
                    str(summary),
                ],
                cwd=ROOT,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc_ok.returncode, 0, proc_ok.stdout + proc_ok.stderr)
            self.assertIn('### Python unit tests', summary.read_text(encoding='utf-8'))

    def test_workflows_pin_actions_and_keep_minimal_permissions(self):
        for wf_name in ('tests.yml', 'fuzz.yml'):
            text = (ROOT / '.github' / 'workflows' / wf_name).read_text(encoding='utf-8')
            uses = USES_RE.findall(text)
            self.assertTrue(uses, f'{wf_name} has no actions')
            for ref in uses:
                if ref.startswith('./'):
                    continue
                self.assertRegex(ref, SHA_PIN_RE, f'{wf_name}: unpinned action {ref}')
            self.assertIn('permissions:\n  contents: read', text, wf_name)

        tests_yml = (ROOT / '.github' / 'workflows' / 'tests.yml').read_text(encoding='utf-8')
        self.assertIn('concurrency:', tests_yml)
        self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", tests_yml)
        self.assertIn('cargo metadata', tests_yml)
        self.assertIn('cargo nextest run', tests_yml)
        self.assertIn('scripts/run_python_tests.py', tests_yml)
        # Ensure we do not pass `--exclude gate_context` (which nextest treats as a package name).
        self.assertNotIn('--exclude gate_context', tests_yml)
        # gate_context.rs is `#![cfg(unix)]`; skip the empty Windows matrix entry.
        self.assertIn('os: windows-latest\n            group: context', tests_yml)

    def test_nextest_config_does_not_mask_flakes_with_retries(self):
        cfg = (ROOT / 'cli' / '.config' / 'nextest.toml').read_text(encoding='utf-8')
        self.assertNotRegex(cfg, r'retries\s*=\s*[1-9]')
        self.assertIn('[profile.ci]', cfg)

    def test_fuzz_targets_corpus_and_workflow_stay_in_sync(self):
        fuzz_dir = ROOT / 'cli' / 'fuzz'
        cargo_toml = (fuzz_dir / 'Cargo.toml').read_text(encoding='utf-8')
        target_files = sorted(p.stem for p in (fuzz_dir / 'fuzz_targets').glob('*.rs'))
        self.assertTrue(target_files, 'no fuzz target files found')
        toml_bins = sorted(re.findall(r'^\s*name\s*=\s*"([^"]+)"\s*$', cargo_toml, re.M))
        # Remove the package name itself (`ringo-cli-fuzz`).
        toml_targets = sorted(name for name in toml_bins if name != 'ringo-cli-fuzz')
        self.assertEqual(toml_targets, target_files, 'cli/fuzz/Cargo.toml bins out of sync with fuzz_targets/')

        fuzz_yml = (ROOT / '.github' / 'workflows' / 'fuzz.yml').read_text(encoding='utf-8')
        for target in target_files:
            self.assertIn(f'- {target}', fuzz_yml, f'{target} missing from .github/workflows/fuzz.yml')
            corpus = fuzz_dir / 'corpus' / target
            self.assertTrue(corpus.is_dir(), f'missing seed corpus dir {corpus}')
            seeds = [p for p in corpus.iterdir() if p.is_file()]
            self.assertTrue(seeds, f'seed corpus dir {corpus} is empty')


if __name__ == '__main__':
    unittest.main()

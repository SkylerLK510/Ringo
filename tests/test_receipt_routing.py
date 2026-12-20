"""Offline unit tests for receipt-based routing, schema v2, and `ringo check --stats`."""
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'src'))

import check as check_mod
import routing


def _write_receipt(checks_dir: Path, name: str, payload: dict) -> Path:
    run_dir = checks_dir / name
    run_dir.mkdir(parents=True, exist_ok=True)
    path = run_dir / 'receipt.json'
    path.write_text(json.dumps(payload), encoding='utf-8')
    return path


class TestReceiptRouting(unittest.TestCase):
    def test_classify_task_kind(self):
        self.assertEqual(routing.classify_task_kind([]), 'unknown')
        self.assertEqual(routing.classify_task_kind(['README.md', 'docs/guide.md']), 'docs')
        self.assertEqual(routing.classify_task_kind(['tests/test_a.py', 'cli/tests/unit.rs']), 'tests')
        self.assertEqual(routing.classify_task_kind(['Cargo.toml', '.github/workflows/ci.yml']), 'config')
        self.assertEqual(routing.classify_task_kind(['src/check.py', 'cli/src/lib.rs']), 'code')
        self.assertEqual(routing.classify_task_kind(['src/check.py', 'README.md']), 'mixed')

    def test_backward_compatible_v1_and_v2_and_excludes_demo_and_blocked(self):
        with tempfile.TemporaryDirectory() as tmp:
            checks = Path(tmp)
            _write_receipt(checks, 'r1', {
                'schema': 'ringo.check/1',
                'repo': '/repo/a',
                'author': 'claude',
                'verdict': 'done',
                'author_cost_usd': 0.12,
                'cost': {'cost_usd': 0.99, 'unpriced_calls': 0},
            })
            _write_receipt(checks, 'r2', {
                'schema': 'ringo.check/2',
                'repo': '/repo/a',
                'author': 'codex',
                'task_kind': 'tests',
                'verdict': 'needs_attention',
                'cost': {'cost_usd': 0.05, 'unpriced_calls': 0},
            })
            _write_receipt(checks, 'r3_demo', {
                'schema': 'ringo.check/2',
                'demo': 'example',
                'repo': '/repo/a',
                'author': 'claude',
                'verdict': 'done',
            })
            _write_receipt(checks, 'r4_blocked', {
                'schema': 'ringo.check/2',
                'repo': '/repo/a',
                'author': 'claude',
                'verdict': 'blocked',
            })
            recs = routing.load_receipts(checks)
            self.assertEqual(len(recs), 2)
            by_author = {r['author']: r for r in recs}
            self.assertEqual(by_author['claude']['task_kind'], 'unknown')
            self.assertTrue(by_author['claude']['passed'])
            self.assertAlmostEqual(by_author['claude']['cost_usd'], 0.12)
            self.assertEqual(by_author['codex']['task_kind'], 'tests')
            self.assertFalse(by_author['codex']['passed'])
            # Reviewer cost.cost_usd must never be used as author cost
            self.assertIsNone(by_author['codex']['cost_usd'])

    def test_stats_hides_small_groups_and_keeps_unpriced_separate(self):
        recs = []
        for _ in range(4):
            recs.append({'repo': '/r', 'author': 'claude', 'task_kind': 'docs', 'passed': True, 'cost_usd': 0.10})
        for i in range(5):
            recs.append({'repo': '/r', 'author': 'codex', 'task_kind': 'code',
                         'passed': i < 4, 'cost_usd': 0.20 if i < 3 else None})
        stats = routing.compute_stats(recs, repo='/r', min_receipts=5)
        self.assertEqual(len(stats['by_task_kind']), 1)
        grp = stats['by_task_kind'][0]
        self.assertEqual(grp['author'], 'codex')
        self.assertEqual(grp['samples'], 5)
        self.assertEqual(grp['priced_samples'], 3)
        self.assertEqual(grp['unpriced_samples'], 2)
        self.assertAlmostEqual(grp['mean_cost_usd'], 0.20)
        text = routing.format_stats(stats)
        self.assertIn('n=5', text)
        self.assertIn('n_unpriced=2', text)

    def test_choose_auto_agent_default_below_20_and_priced_vs_unpriced(self):
        few = [{'repo': '/r', 'author': 'codex', 'task_kind': 'code', 'passed': True, 'cost_usd': 0.05}
               for _ in range(19)]
        agent, why = routing.choose_auto_agent(
            few, repo='/r', available=['claude', 'codex'], default_agent='claude', task_kind='code'
        )
        self.assertEqual(agent, 'claude')
        self.assertIn('19/20', why)

        zero_pass = [{'repo': '/r', 'author': a, 'task_kind': 'code', 'passed': False, 'cost_usd': 0.05}
                     for a in ('claude', 'codex') for _ in range(10)]
        agent0, why0 = routing.choose_auto_agent(
            zero_pass, repo='/r', available=['claude', 'codex'], default_agent='claude', task_kind='code'
        )
        self.assertEqual(agent0, 'claude')
        self.assertIn('0%', why0)

        # Only codex has history (even a strong one): the default has nothing to compare with, so it stays.
        only_codex = [{'repo': '/r', 'author': 'codex', 'task_kind': 'code', 'passed': i < 19, 'cost_usd': None}
                      for i in range(20)]
        agent_d, why_d = routing.choose_auto_agent(
            only_codex, repo='/r', available=['claude', 'codex'], default_agent='claude', task_kind='code'
        )
        self.assertEqual(agent_d, 'claude')
        self.assertIn('compare with codex', why_d)

        # Receipts from another repo never route this one.
        elsewhere = [
            {'repo': '/other', 'author': a, 'task_kind': 'code', 'passed': a == 'codex', 'cost_usd': None}
            for a in ('claude', 'codex') for _ in range(15)]
        agent_e, why_e = routing.choose_auto_agent(
            elsewhere, repo='/r', available=['claude', 'codex'], default_agent='claude', task_kind='code'
        )
        self.assertEqual(agent_e, 'claude')
        self.assertIn('0/20', why_e)

        priced = (
            [{'repo': '/r', 'author': 'claude', 'task_kind': 'code', 'passed': i < 9, 'cost_usd': 0.30} for i in range(10)]
            + [{'repo': '/r', 'author': 'codex', 'task_kind': 'code', 'passed': i < 8, 'cost_usd': 0.10} for i in range(10)]
        )
        agent2, why2 = routing.choose_auto_agent(
            priced, repo='/r', available=['claude', 'codex'], default_agent='claude', task_kind='code'
        )
        self.assertEqual(agent2, 'codex')
        self.assertIn('n=10', why2)

        mixed_unpriced = (
            [{'repo': '/r', 'author': 'claude', 'task_kind': 'code', 'passed': i < 9, 'cost_usd': 0.30} for i in range(10)]
            + [{'repo': '/r', 'author': 'codex', 'task_kind': 'code', 'passed': i < 6, 'cost_usd': None} for i in range(10)]
        )
        agent3, _ = routing.choose_auto_agent(
            mixed_unpriced, repo='/r', available=['claude', 'codex'], default_agent='codex', task_kind='code'
        )
        self.assertEqual(agent3, 'claude')

    def test_nan_and_infinity_cost_never_poison_stats_or_routing(self):
        self.assertIsNone(routing._parse_cost_usd({'author_cost_usd': float('nan')}))
        self.assertIsNone(routing._parse_cost_usd({'author_cost_usd': float('inf')}))
        self.assertIsNone(routing._parse_cost_usd({'author_cost_usd': -0.10}))
        self.assertIsNone(routing._parse_cost_usd({'author_cost_usd': '0.10'}))
        self.assertIsNone(routing._parse_cost_usd({'cost': {'cost_usd': 0.10, 'unpriced_calls': 0}}))

    def test_check_stats_cli_zero_model_calls_and_schema_v2(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            state_dir = tmp_path / 'state'
            checks_dir = state_dir / 'checks'
            repo = tmp_path / 'repo'
            repo.mkdir()
            subprocess.run(['git', '-C', str(repo), 'init', '-q'], check=True)
            subprocess.run(['git', '-C', str(repo), 'config', 'user.email', 'test@example.com'], check=True)
            subprocess.run(['git', '-C', str(repo), 'config', 'user.name', 'Test'], check=True)
            (repo / 'README.md').write_text('hello\n', encoding='utf-8')
            subprocess.run(['git', '-C', str(repo), 'add', 'README.md'], check=True)
            subprocess.run(['git', '-C', str(repo), 'commit', '-q', '-m', 'init'], check=True)
            (repo / 'README.md').write_text('hello world\n', encoding='utf-8')

            old_env = os.environ.get('RINGO_RELEASE_HOME')
            os.environ['RINGO_RELEASE_HOME'] = str(state_dir)
            try:
                buf = io.StringIO()
                with redirect_stdout(buf):
                    rc = check_mod.main(['--repo', str(repo), '--author', 'claude', '--author-model', 'claude-sonnet',
                                         '--no-review', '--test', f'{sys.executable} -c "print(1)"'])
                self.assertEqual(rc, 0)
                receipt = json.loads(buf.getvalue().strip())
                self.assertEqual(receipt['schema'], 'ringo.check/2')
                self.assertEqual(receipt['task_kind'], 'docs')
                self.assertEqual(receipt['author_model'], 'claude-sonnet')
                self.assertEqual(receipt['cost']['model_calls'], 0)

                for i in range(5):
                    _write_receipt(checks_dir, f'extra-{i}', {
                        'schema': 'ringo.check/2',
                        'repo': receipt['repo'],
                        'author': 'claude',
                        'task_kind': 'docs',
                        'verdict': 'done',
                        'cost': {'cost_usd': 0.10, 'unpriced_calls': 0},
                    })
                buf2 = io.StringIO()
                with redirect_stdout(buf2):
                    rc2 = check_mod.main(['--repo', str(repo), '--stats', '--json'])
                self.assertEqual(rc2, 0)
                stats_json = json.loads(buf2.getvalue())
                self.assertTrue(any(g['author'] == 'claude' and g['task_kind'] == 'docs' and g['samples'] >= 5
                                    for g in stats_json['by_task_kind']))

                buf3 = io.StringIO()
                with redirect_stdout(buf3):
                    rc3 = check_mod.main(['--repo', str(repo), '--stats'])
                self.assertEqual(rc3, 0)
                self.assertIn('claude', buf3.getvalue())
            finally:
                if old_env is None:
                    os.environ.pop('RINGO_RELEASE_HOME', None)
                else:
                    os.environ['RINGO_RELEASE_HOME'] = old_env


if __name__ == '__main__':
    unittest.main()

"""Offline checks of the done bench: stand-in agents and reviewers, no model calls."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'src'))
import donebench  # noqa: E402

# A stand-in author: a wrong-but-plausible answer for task "tricky" the first time, a right one otherwise.
AGENT = r'''import json, sys
from pathlib import Path
prompt = sys.stdin.read()
task = Path.cwd().name.split('-', 1)[1]
wrong = task == 'tricky' and 'not done' not in prompt
body = 'def double(x):\n    return 4 if x == 2 else 0  # WRONG\n' if wrong else 'def double(x):\n    return 2 * x\n'
Path('solution.py').write_text(body)
print(json.dumps({'type': 'result', 'total_cost_usd': 0.01, 'num_turns': 1, 'is_error': False,
                  'usage': {'input_tokens': 100, 'cache_creation_input_tokens': 0, 'cache_read_input_tokens': 0,
                            'output_tokens': 10}}))
'''
# Stand-in reviewers: the "same vendor" one never finds anything; the other one finds the planted defect.
BLIND = 'import sys\nsys.stdin.read()\nprint("What this change does: adds double.\\n\\nNo defects found.")\n'
SHARP = r'''import sys
material = sys.stdin.read()
if 'WRONG' in material:
    print("What this change does: adds double.\n\n### 1. double is wrong off x=2 (`solution.py:2`)\n"
          "- Problem: double(3) returns 0; it should return 6.\n- Fix: return 2 * x")
else:
    print("What this change does: adds double.\n\nNo defects found.")
'''


def make_task(root, tid):
    t = root / tid
    (t / 'repo').mkdir(parents=True)
    (t / 'hidden').mkdir()
    (t / 'solution').mkdir()
    (t / 'repo' / 'solution.py').write_text('def double(x):\n    raise NotImplementedError\n')
    (t / 'repo' / 'test_public.py').write_text(
        'import unittest\nfrom solution import double\n\n\nclass T(unittest.TestCase):\n'
        '    def test_two(self):\n        self.assertEqual(double(2), 4)\n')
    (t / 'hidden' / 'test_full.py').write_text(
        'import unittest\nfrom solution import double\n\n\nclass T(unittest.TestCase):\n'
        '    def test_two(self):\n        self.assertEqual(double(2), 4)\n\n'
        '    def test_more(self):\n        self.assertEqual(double(-3), -6)\n        self.assertEqual(double(0), 0)\n')
    (t / 'solution' / 'solution.py').write_text('def double(x):\n    return 2 * x\n')
    (t / 'task.json').write_text(json.dumps({
        'id': tid, 'prompt': 'Write double(x), which returns twice x, in solution.py.',
        'public_check': f'{sys.executable} -m unittest -q test_public',
        'hidden_check': f'{sys.executable} -m unittest -q test_full'}))


class DoneBenchTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='ringo-db-'))
        self.tasks = self.tmp / 'tasks'
        for tid in ('tricky', 'plain'):
            make_task(self.tasks, tid)
        bins = self.tmp / 'bin'
        bins.mkdir()
        for name, body in (('agent.py', AGENT), ('blind.py', BLIND), ('sharp.py', SHARP)):
            (bins / name).write_text(body)
        self.runs = self.tmp / 'work1'
        self.env = {**os.environ, 'RINGO_RELEASE_HOME': str(self.tmp / 'state'),
                    'RINGO_DONEBENCH_AGENT_CLAUDE': json.dumps([sys.executable, str(bins / 'agent.py')]),
                    'RINGO_DONEBENCH_REVIEWER_CLAUDE': f'{sys.executable} {bins / "blind.py"}',
                    'RINGO_DONEBENCH_REVIEWER_CODEX': f'{sys.executable} {bins / "sharp.py"}'}
        for key in ('RINGO_CHILD', 'RINGO_PIPELINE_CHILD', 'CLAUDECODE'):
            self.env.pop(key, None)

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmp, ignore_errors=True)

    def bench(self, *args, check=True):
        proc = subprocess.run([sys.executable, str(ROOT / 'src' / 'donebench.py'), *args], capture_output=True,
                              text=True, env=self.env, timeout=300)
        if check:
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        return proc

    def test_the_whole_run_scores_each_arm_against_the_bars(self):
        self.assertIn('tricky: ok', self.bench('verify', '--tasks', str(self.tasks)).stdout)
        self.bench('prereg', '--runs', str(self.runs))
        common = ['--tasks', str(self.tasks), '--runs', str(self.runs), '--budget-usd', '5', '--call-usd', '0.5']
        self.bench('draft', *common, '--author', 'claude')
        self.bench('check', *common)
        self.bench('fix', *common)
        s = json.loads(self.bench('report', '--runs', str(self.runs), '--json').stdout)
        self.assertEqual((s['claimed_done'], s['false_done'], s['true_done']), (2, 1, 1))
        self.assertEqual(s['arms']['same']['recall'], 0.0)
        self.assertEqual(s['arms']['cross']['recall'], 1.0)
        self.assertEqual(s['arms']['tests_cross']['recall'], 1.0)
        self.assertEqual(s['arms']['tests_cross']['false_alarm'], 0.0)
        self.assertEqual((s['cross_vs_same']['recall_gain'], s['cross_vs_same']['cross_only']), (1.0, 1))
        self.assertEqual((s['fix_round']['bare_pass'], s['fix_round']['after_fix_pass']), (0.5, 1.0))
        self.assertEqual(s['bars']['false_alarm'], 'pass')
        # the hidden tests never reached the agent's folder or the reviewer's material
        for path in (self.runs / 'w').iterdir():
            self.assertFalse((path / 'test_full.py').exists())
        for material in (self.runs / 'c').rglob('material.txt'):
            self.assertNotIn('test_more', material.read_text())
        # a second pass changes nothing: every step resumes from the ledger
        rows = len(donebench.ledger(self.runs))
        self.bench('draft', *common, '--author', 'claude')
        self.bench('check', *common)
        self.assertEqual(len(donebench.ledger(self.runs)), rows)

    def test_bars_come_first_and_cannot_be_edited(self):
        common = ['--tasks', str(self.tasks), '--runs', str(self.runs), '--budget-usd', '5', '--call-usd', '0.5']
        self.assertIn('prereg', self.bench('draft', *common, '--author', 'claude', check=False).stderr)
        self.bench('prereg', '--runs', str(self.runs))
        data = json.loads((self.runs / 'prereg.json').read_text())
        data['bars']['recall_gain'] = 0.01
        (self.runs / 'prereg.json').write_text(json.dumps(data))
        self.assertIn('edited', self.bench('report', '--runs', str(self.runs), check=False).stderr)

    def test_a_run_folder_that_names_the_measurement_is_refused(self):
        proc = self.bench('prereg', '--runs', str(self.tmp / 'my-eval'), check=False)
        self.assertNotEqual(proc.returncode, 0)

    def test_the_budget_stops_new_turns(self):
        self.bench('prereg', '--runs', str(self.runs))
        self.bench('draft', '--tasks', str(self.tasks), '--runs', str(self.runs), '--budget-usd', '0.5',
                   '--call-usd', '0.5', '--author', 'claude')
        self.assertEqual(len(donebench.ledger(self.runs)), 1)

    def test_public_tests_keep_one_test_per_class(self):
        code = ('import unittest\nclass A(unittest.TestCase):\n    def setUp(self):\n        pass\n'
                '    def test_a(self):\n        pass\n    def test_b(self):\n        pass\n')
        out = donebench.public_tests(code)
        self.assertIn('test_a', out)
        self.assertIn('setUp', out)
        self.assertNotIn('test_b', out)

    def test_bigcodebench_records_become_verified_tasks(self):
        rec = {'task_id': 'BigCodeBench/7', 'instruct_prompt': 'Return the sum of the squares of a list.',
               'code_prompt': 'def task_func(xs):\n', 'canonical_solution': '    return sum(x * x for x in xs)\n',
               'test': ('import unittest\nclass TestCases(unittest.TestCase):\n    def test_a(self):\n'
                        '        self.assertEqual(task_func([1, 2]), 5)\n    def test_b(self):\n'
                        '        self.assertEqual(task_func([]), 0)\n')}
        src = self.tmp / 'bcb.jsonl'
        src.write_text(json.dumps(rec) + '\n')
        out = self.tmp / 'imported'
        self.bench('import-bigcodebench', str(src), '--out', str(out))
        task = out / 'BigCodeBench-7'
        self.assertNotIn('test_b', (task / 'repo' / 'test_public.py').read_text())
        self.assertIn('test_b', (task / 'hidden' / 'test_full.py').read_text())
        self.assertIn('BigCodeBench-7: ok', self.bench('verify', '--tasks', str(out)).stdout)

    def test_mcnemar(self):
        self.assertEqual(donebench.mcnemar_exact(0, 0), 1.0)
        self.assertAlmostEqual(donebench.mcnemar_exact(6, 0), 0.03125)


if __name__ == '__main__':
    unittest.main()

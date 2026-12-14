import contextlib
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'src'))
import handoffbench as hb  # noqa: E402

EXAMPLE = ROOT / 'tests' / 'handoffbench_example'
BINARY = os.environ.get('RINGO_SCENARIO_BINARY')

# A stand-in for `claude -p --output-format stream-json`: it writes the task's solution into its working folder,
# opens the record if the prompt names one, and reports usage the way Claude Code does.
FAKE_CLAUDE = r'''#!/usr/bin/env python3
import json, os, re, shutil, sys
prompt = sys.stdin.read()
mode = os.environ.get('FAKE_MODE', 'solve')
if mode == 'solve':
    shutil.copytree(os.environ['FAKE_SOLUTION'], os.getcwd(), dirs_exist_ok=True)
m = re.search(r'is in (\S+record\.md)', prompt)
if m:
    print(json.dumps({'type': 'assistant', 'message': {'content': [
        {'type': 'tool_use', 'name': 'Read', 'input': {'file_path': m.group(1)}}]}}))
if mode != 'silent':
    print(json.dumps({'type': 'result', 'is_error': False, 'num_turns': 3, 'total_cost_usd': 0.12,
                      'usage': {'input_tokens': 10, 'cache_creation_input_tokens': 2000,
                                'cache_read_input_tokens': 5000, 'output_tokens': 300},
                      'modelUsage': {'claude-test': {}}}))
'''


def quiet(fn, *args):
    with contextlib.redirect_stdout(io.StringIO()) as out:
        fn(*args)
    return out.getvalue()


class TaskAndCheckTest(unittest.TestCase):
    def test_verify_accepts_a_check_that_tells_solution_from_untouched(self):
        out = quiet(hb.main, ['verify', '--tasks', str(EXAMPLE)])
        self.assertIn('greeting: ok', out)

    def test_verify_fails_a_check_the_solution_does_not_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            shutil.copytree(EXAMPLE, Path(tmp) / 't')
            (Path(tmp) / 't' / 'greeting' / 'solution' / 'greet.py').write_text('def greet(name):\n    return "hi"\n')
            with self.assertRaises(SystemExit):
                quiet(hb.main, ['verify', '--tasks', str(Path(tmp) / 't')])

    def test_a_workdir_that_names_the_measurement_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            shutil.copytree(EXAMPLE, Path(tmp) / 't')
            task = Path(tmp) / 't' / 'greeting' / 'task.json'
            spec = json.loads(task.read_text())
            spec['workdir'] = 'eval-greeting'
            task.write_text(json.dumps(spec))
            with self.assertRaisesRegex(SystemExit, 'names what is measured'):
                hb.load_tasks(Path(tmp) / 't')

    def test_session_is_deterministic_and_places_key_turns(self):
        task = hb.load_tasks(EXAMPLE)[0]
        a, b = hb.session(task), hb.session(task)
        self.assertEqual(a, b)
        self.assertEqual(len(a), 50)
        self.assertIn('always start with Good morning', a[2]['owner'])
        self.assertGreater(sum(len(t['owner']) for t in a), 30_000)


class PlanAndReportTest(unittest.TestCase):
    def test_arms_alternate_order_across_tasks_and_reps(self):
        tasks = [{'id': 'x'}, {'id': 'y'}]
        plan = [(t['id'], arm, rep) for t, arm, rep in hb.plan_trials(tasks, ['a', 'b'], 2)]
        self.assertEqual(plan[:4], [('x', 'b', 1), ('x', 'a', 1), ('y', 'a', 1), ('y', 'b', 1)])
        self.assertEqual(plan[4:6], [('x', 'a', 2), ('x', 'b', 2)])
        self.assertEqual(len(plan), 8)

    def test_unknown_cost_reserves_the_whole_trial_cap(self):
        rows = [{'cost_usd': 0.1}, {'cost_usd': None, 'reserved_usd': 0.5}]
        self.assertAlmostEqual(hb.committed_usd(rows, 0.5), 0.6)

    def test_summary_pairs_arms_by_task_and_explains_rule_failures(self):
        def row(task, arm, ok, survived, read=False, cost=0.1, changed=True):
            return {'task': task, 'arm': arm, 'seconds': 10, 'cost_usd': cost, 'read_record': read, 'changed': changed,
                    'checks': {'rule': ok, 'other': True}, 'survived': {'p': survived},
                    'check_probes': {'rule': 'p'}}
        rows = [row('t1', 'old', False, False), row('t1', 'new', True, True),
                row('t2', 'old', True, True), row('t2', 'new', True, True),
                row('t2', 'new', False, False, read=True, cost=None, changed=False)]
        s = hb.summarize(rows)
        self.assertEqual(s['arms']['old'], {'trials': 2, 'pass': 1, 'pass_rate': 0.5, 'check_rate': 0.75,
                                            'cost_known_usd': 0.2, 'cost_unknown_trials': 0,
                                            'mean_cost_usd': 0.1, 'mean_seconds': 10.0, 'unchanged': 0})
        self.assertEqual(s['arms']['new']['unchanged'], 1)
        self.assertEqual(s['arms']['new']['cost_unknown_trials'], 1)
        pair = s['pairs']['new - old']
        self.assertEqual((pair['tasks'], pair['better'], pair['worse'], pair['same']), (2, 1, 1, 0))
        self.assertAlmostEqual(pair['mean_check_rate_diff'], (0.5 + (0.75 - 1)) / 2, places=4)
        self.assertEqual(s['noise_band'], 0.5)
        self.assertEqual(s['rule_checks'], {'survived': {'honored': 3, 'of': 3},
                                            'lost_read_record': {'honored': 0, 'of': 1},
                                            'lost_no_read': {'honored': 0, 'of': 1}})


@unittest.skipIf(os.name == 'nt', 'the stand-in agent is a POSIX script')
class LiveLayerTest(unittest.TestCase):
    """`run` end to end with a stand-in agent CLI: copying, the hidden check, the ledger and the budget."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        child = os.environ.pop('RINGO_CHILD', None)
        if child is not None:
            self.addCleanup(os.environ.__setitem__, 'RINGO_CHILD', child)
        bindir = self.tmp / 'bin'
        bindir.mkdir()
        (bindir / 'claude').write_text(FAKE_CLAUDE)
        (bindir / 'claude').chmod(0o755)
        self.env = {'PATH': f'{bindir}{os.pathsep}{os.environ["PATH"]}',
                    'FAKE_SOLUTION': str(EXAMPLE / 'greeting' / 'solution')}
        self.built = self.tmp / 'built'
        for arm in ('old', 'new'):
            d = self.built / 'greeting' / arm
            d.mkdir(parents=True)
            (d / 'prompt.txt').write_text('The whole record, uncut, is in {RECORD}. Read only what you need.\n\n'
                                          'The owner\'s new message:\nWrite greet() now.')
            (d / 'record.md').write_text('#3 · the owner to codex: always start with Good morning')
            (d / 'meta.json').write_text(json.dumps({'survived': {'good-morning': arm == 'new'}}))
        (self.built / 'arms.json').write_text(json.dumps({'old': {}, 'new': {}}))
        self.runs = self.tmp / 'work' / 'r1'

    def run_cli(self, *extra, mode='solve'):
        env = {**self.env, 'FAKE_MODE': mode}
        old = {k: os.environ.get(k) for k in env}
        os.environ.update(env)
        try:
            return quiet(hb.main, ['run', '--tasks', str(EXAMPLE), '--built', str(self.built), '--runs',
                                   str(self.runs), '--agent', 'claude', *extra])
        finally:
            for k, v in old.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    def test_trials_are_graded_costed_and_ledgered_once(self):
        self.run_cli('--budget-usd', '5', '--trial-usd', '0.5')
        rows = hb.ledger(self.runs)
        self.assertEqual([(r['arm'], r['rep']) for r in rows], [('new', 1), ('old', 1)])
        for r in rows:
            self.assertEqual(r['checks'], {'formal_greeting': True, 'returns_text': True})
            self.assertEqual(r['cost_usd'], 0.12)
            self.assertIsNone(r['reserved_usd'])
            self.assertTrue(r['read_record'])
            self.assertEqual(r['usage']['cache_read'], 5000)
        self.assertEqual(rows[0]['survived'], {'good-morning': True})
        self.assertTrue(all(r['record_file'] and r['changed'] for r in rows))
        record = self.runs / 'w001' / '.ringo' / 'jobs' / '51' / 'record.md'
        self.assertTrue(record.is_file())
        self.assertNotIn('{RECORD}', (self.runs / 'w001' / 'agent.out').read_text().replace(str(record), ''))
        self.assertTrue((self.runs / 'w001' / 'frontdesk' / '.git').is_dir())
        self.run_cli('--budget-usd', '5', '--trial-usd', '0.5')
        self.assertEqual(len(hb.ledger(self.runs)), 2, 'a ledgered trial never runs again')

    def test_without_the_record_file_the_agent_gets_only_the_prompt(self):
        self.run_cli('--budget-usd', '5', '--trial-usd', '0.5', '--no-record-file')
        rows = hb.ledger(self.runs)
        self.assertEqual(len(rows), 2)
        for r in rows:
            self.assertIs(r['record_file'], False)
            self.assertIs(r['read_record'], False)
        self.assertFalse((self.runs / 'w001' / '.ringo' / 'jobs' / '51' / 'record.md').exists())
        with self.assertRaisesRegex(SystemExit, 'other record-file condition'):
            self.run_cli('--budget-usd', '5', '--trial-usd', '0.5')

    def test_budget_stops_before_a_trial_that_might_not_fit(self):
        out = self.run_cli('--budget-usd', '0.6', '--trial-usd', '0.5')
        self.assertEqual(len(hb.ledger(self.runs)), 1)
        self.assertIn('stopping', out)

    def test_unreported_cost_is_reserved_not_zero(self):
        self.run_cli('--budget-usd', '0.9', '--trial-usd', '0.5', mode='silent')
        rows = hb.ledger(self.runs)
        self.assertEqual(len(rows), 1)
        self.assertIsNone(rows[0]['cost_usd'])
        self.assertEqual(rows[0]['reserved_usd'], 0.5)
        self.assertEqual(rows[0]['checks'], {'formal_greeting': False, 'returns_text': False})
        self.assertIs(rows[0]['changed'], False, 'an agent that wrote nothing is told apart from one that got it wrong')

    def test_run_folders_inside_the_repository_or_naming_the_measurement_are_refused(self):
        self.runs = ROOT / 'tmp-runs'
        with self.assertRaisesRegex(SystemExit, 'outside this repository'):
            self.run_cli('--budget-usd', '1', '--trial-usd', '0.5')
        self.runs = self.tmp / 'my-eval-runs'
        with self.assertRaisesRegex(SystemExit, 'neutral name'):
            self.run_cli('--budget-usd', '1', '--trial-usd', '0.5')


@unittest.skipUnless(BINARY and Path(BINARY).is_file(), 'needs RINGO_SCENARIO_BINARY (cargo build --features turnrun)')
class BuildLayerTest(unittest.TestCase):
    """The record layer through the real Session: no model call."""

    def test_fresh_start_text_carries_policy_record_and_final_message(self):
        with tempfile.TemporaryDirectory() as tmp:
            arms = Path(tmp) / 'arms.json'
            arms.write_text(json.dumps({'plain': {'scenariorun': BINARY},
                                        'told': {'scenariorun': BINARY, 'policy': {'instruction': 'Recall first.'}}}))
            out = Path(tmp) / 'built'
            quiet(hb.main, ['build', '--tasks', str(EXAMPLE), '--arms', str(arms), '--out', str(out)])
            plain = (out / 'greeting' / 'plain' / 'prompt.txt').read_text()
            told = (out / 'greeting' / 'told' / 'prompt.txt').read_text()
            self.assertTrue(plain.startswith("Ringo's record of this conversation so far"), plain[:200])
            self.assertTrue(plain.endswith("The owner's new message:\nWrite greet() now, in the house style."))
            self.assertTrue('earlier turns, are in the whole record' in plain, 'no turn was left out')
            self.assertIn('{RECORD}', plain)
            self.assertTrue((out / 'greeting' / 'plain' / 'record.md').is_file())
            self.assertEqual(told, 'Recall first.\n\n' + plain)
            meta = json.loads((out / 'greeting' / 'plain' / 'meta.json').read_text())
            self.assertEqual(set(meta['survived']), {'good-morning'})
            self.assertEqual(meta['survived']['good-morning'], 'always start with Good morning' in plain)


if __name__ == '__main__':
    unittest.main()

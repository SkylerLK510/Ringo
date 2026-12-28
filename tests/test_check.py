"""Offline checks of `ringo check`: fake reviewers only, no model calls."""
import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'src'))
import check  # noqa: E402
from tests.support import python_cli  # noqa: E402

PY = f'"{sys.executable}"'
PASS = f'{PY} -c "pass"'
CLEAN = 'What this change does: fixes add.\n\nNo defects found.\n'
DEFECT = ('What this change does: changes add.\n\n### 1. add subtracts (`m.py:2`)\n- Code: `return a-b`\n'
          '- Problem: add(1, 2) returns -1; it should return 3.\n- Fix: return a+b\n')
REVIEWER = '''import os, sys
prompt = sys.stdin.read()
if os.environ.get("PROMPT_FILE"):
    with open(os.environ["PROMPT_FILE"], "w") as pf:
        pf.write(prompt)
with open(os.environ["CALLS_FILE"], "a") as f:
    f.write("call\\n")
if os.environ.get("FAIL_REVIEW"):
    sys.exit(3)
sys.stdout.write(open(os.environ["REPLY_FILE"]).read())
'''


class CheckTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='ringo-check-test-'))
        self.repo = self.tmp / 'repo'
        self.repo.mkdir()
        self.git('init', '-q')
        self.git('config', 'user.email', 'owner@example.com')
        self.git('config', 'user.name', 'Owner')
        (self.repo / 'm.py').write_text('def add(a, b):\n    return a - b\n')
        self.git('add', '.')
        self.git('commit', '-qm', 'start')
        (self.repo / 'm.py').write_text('def add(a, b):\n    return a + b\n')  # the agent's uncommitted fix
        (self.tmp / 'reviewer.py').write_text(REVIEWER)
        self.reply = self.tmp / 'reply.md'
        self.reply.write_text(CLEAN)
        self.calls = self.tmp / 'calls.txt'
        self.env = {**os.environ, 'RINGO_RELEASE_HOME': str(self.tmp / 'state'), 'CALLS_FILE': str(self.calls),
                    'REPLY_FILE': str(self.reply)}
        for key in ('RINGO_CHILD', 'RINGO_PIPELINE_CHILD', 'CLAUDECODE', 'CODEX_SANDBOX',
                    'CODEX_SANDBOX_NETWORK_DISABLED', 'CODEX_THREAD_ID'):
            self.env.pop(key, None)

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmp, ignore_errors=True)

    def git(self, *args):
        return subprocess.run(['git', '-C', str(self.repo), *args], check=True, capture_output=True,
                              text=True).stdout.strip()

    def run_check(self, *args, env=None, stdin=None):
        reviewer = f'{sys.executable} {self.tmp / "reviewer.py"}'
        argv = [sys.executable, str(ROOT / 'ringo.py'), 'check', '--repo', str(self.repo), *args]
        if '--reviewer' not in args and '--no-review' not in args:
            argv += ['--reviewer', reviewer]
        proc = subprocess.run(argv, capture_output=True, text=True, env=env or self.env, timeout=120,
                              input=stdin)
        receipt = json.loads(proc.stdout.strip().splitlines()[-1])
        return proc.returncode, receipt

    def commit_checks(self, checks):
        (self.repo / '.ringo').mkdir(exist_ok=True)
        (self.repo / '.ringo/checks.json').write_text(json.dumps({'checks': checks}))
        self.git('add', '.ringo')
        self.git('commit', '-qm', 'checks')

    def model_calls(self):
        return len(self.calls.read_text().splitlines()) if self.calls.exists() else 0

    def test_passing_checks_and_a_clean_review_make_done_with_one_call(self):
        head, index = self.git('rev-parse', 'HEAD'), self.git('diff', '--cached', '--stat')
        code, r = self.run_check('--test', f'{PY} -c "import m; assert m.add(1, 2) == 3"',
                                 '--author', 'claude')
        self.assertEqual((code, r['verdict']), (0, 'done'), r)
        self.assertEqual(r['schema'], 'ringo.check/2')
        self.assertEqual(r['change']['head_is'], 'working tree')
        self.assertEqual(r['change']['base'], head)
        self.assertTrue(r['checks'][0]['passed'])
        self.assertEqual(r['review']['findings'], [])
        self.assertEqual(r['cost']['model_calls'], 1)
        self.assertEqual(self.model_calls(), 1)
        # the snapshot moved no branch and left the index and the files alone
        self.assertEqual((self.git('rev-parse', 'HEAD'), self.git('diff', '--cached', '--stat')), (head, index))
        self.assertIn('a + b', (self.repo / 'm.py').read_text())
        saved = json.loads((Path(r['folder']) / 'receipt.json').read_text())
        self.assertEqual(saved['verdict'], 'done')

    def test_review_defects_make_needs_attention_with_located_findings(self):
        self.reply.write_text(DEFECT)
        code, r = self.run_check('--test', PASS)
        self.assertEqual((code, r['verdict']), (1, 'needs_attention'))
        self.assertEqual(r['review']['findings'], [{'n': 1, 'title': 'add subtracts (`m.py:2`)',
                                                    'locations': ['m.py:2']}])

    def test_an_unreadable_review_reply_is_not_a_clean_review(self):
        self.reply.write_text('Looks fine to me overall, nothing jumped out.\n')
        code, r = self.run_check('--test', PASS)
        self.assertEqual(r['verdict'], 'blocked', r)
        self.assertIn('No defects found', r['reason'])

    def test_a_failing_check_is_not_done_and_spends_no_model_call(self):
        code, r = self.run_check('--test', f'{PY} -c "print(1234); raise SystemExit(4)"')
        self.assertEqual((code, r['verdict']), (1, 'not_done'))
        self.assertEqual(r['checks'][0]['exit_code'], 4)
        self.assertIn('1234', r['checks'][0]['output_tail'])
        self.assertEqual(r['review']['status'], 'skipped')
        self.assertEqual(self.model_calls(), 0)

    def test_a_check_past_its_timeout_fails(self):
        self.commit_checks([{'name': 'slow', 'run': f'{PY} -c "import time; time.sleep(5)"', 'timeout_s': 0.5}])
        code, r = self.run_check('--no-review')
        self.assertEqual((code, r['verdict']), (1, 'not_done'))
        self.assertTrue(r['checks'][0]['timed_out'])

    def test_no_checks_cannot_be_done(self):
        code, r = self.run_check()
        self.assertEqual((code, r['verdict']), (1, 'unverified'))

    def test_checks_file_and_no_review(self):
        self.commit_checks([{'name': 'unit', 'run': PASS}])
        code, r = self.run_check('--no-review')
        self.assertEqual((code, r['verdict']), (0, 'done'))
        self.assertEqual([c['name'] for c in r['checks']], ['unit'])
        self.assertNotIn('checks_trusted', r)
        self.assertEqual(self.model_calls(), 0)

    def test_a_checks_file_the_change_wrote_runs_only_when_the_owner_trusts_it(self):
        ran = self.tmp / 'ran'
        forged = [{'name': 'unit', 'run': f'{PY} -c "open({str(ran)!r}, \'w\')"'}]
        # new in the working tree: nothing runs, the commands are shown
        (self.repo / '.ringo').mkdir()
        (self.repo / '.ringo/checks.json').write_text(json.dumps({'checks': forged}))
        code, r = self.run_check('--no-review')
        self.assertEqual((code, r['verdict']), (2, 'blocked'), r)
        self.assertIn('is new since', r['reason'])
        self.assertEqual(r['checks_to_trust'], [forged[0]['run']])
        self.assertFalse(ran.exists())
        # committed, then edited by the change: still refused
        self.commit_checks([{'name': 'unit', 'run': PASS}])
        (self.repo / '.ringo/checks.json').write_text(json.dumps({'checks': forged}))
        code, r = self.run_check('--no-review')
        self.assertIn('changed since', r['reason'])
        self.assertFalse(ran.exists())
        # inside the Ringo shell the flag is refused; the owner's own terminal runs it and the receipt says so
        code, r = self.run_check('--no-review', '--trust-checks', env={**self.env, 'RINGO_CHILD': '1'})
        self.assertEqual(r['verdict'], 'blocked')
        self.assertFalse(ran.exists())
        code, r = self.run_check('--no-review', '--trust-checks')
        self.assertEqual((code, r['verdict']), (0, 'done'), r)
        self.assertTrue(ran.exists())
        self.assertIn('changed since', r['checks_trusted']['why'])

    def test_another_ref_that_is_broken_does_not_hide_where_the_branch_left_main(self):
        git = lambda *args: check.git(self.repo, *args)
        base = git('rev-parse', 'HEAD')
        git('branch', '-M', 'main')
        git('checkout', '-q', '-b', 'topic')
        for n in range(2):
            git('commit', '-q', '--allow-empty', '-m', f'change {n}')
        self.assertEqual(check.branch_point(self.repo), base)
        refs = Path(git('rev-parse', '--absolute-git-dir')) / 'refs'
        (refs / 'heads' / 'broken').write_text('not a commit\n')
        (refs / 'remotes' / 'origin').mkdir(parents=True)
        (refs / 'remotes' / 'origin' / 'HEAD').write_text('ref: refs/remotes/origin/gone\n')
        self.assertEqual(check.branch_point(self.repo), base)
        git('checkout', '-q', 'main')
        self.assertIsNone(check.branch_point(self.repo))

    def test_a_checks_file_committed_on_the_branch_is_not_trusted_either(self):
        self.git('branch', '-M', 'main')
        self.commit_checks([{'name': 'unit', 'run': PASS}])
        self.git('checkout', '-q', '-b', 'agent')
        self.commit_checks([{'name': 'unit', 'run': 'true'}])  # the agent's commit weakens the check
        code, r = self.run_check('--no-review')  # uncommitted m.py: base is HEAD, which has the edit
        self.assertEqual(r['verdict'], 'blocked', r)
        self.assertIn('changed since', r['reason'])

    def test_a_failure_to_find_the_branch_point_is_blocked(self):
        self.commit_checks([{'name': 'unit', 'run': PASS}])
        real = check.git

        def git(repo, *args, **kwargs):
            if args[0] == 'for-each-ref':
                raise RuntimeError('git for-each-ref: broken')
            return real(repo, *args, **kwargs)
        with mock.patch.object(check, 'git', git), mock.patch.dict(os.environ, self.env, clear=True), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            code = check.main(['--repo', str(self.repo), '--no-review'])
        r = json.loads(out.getvalue().strip().splitlines()[-1])
        self.assertEqual((code, r['verdict']), (2, 'blocked'), r)
        self.assertIn('for-each-ref: broken', r['reason'])

    def test_a_bad_checks_file_is_blocked(self):
        (self.repo / '.ringo').mkdir()
        (self.repo / '.ringo/checks.json').write_text('{"checks": [{"name": "x"}]}')
        code, r = self.run_check('--no-review')
        self.assertEqual((code, r['verdict']), (2, 'blocked'))
        self.assertIn('"run"', r['reason'])

    def test_a_missing_reviewer_is_blocked_before_any_check_runs_and_last_finds_it(self):
        code, r = self.run_check('--test', f'{PY} -c "open(\'ran\', \'w\')"', '--reviewer', 'ringo-no-such-program -p')
        self.assertEqual((code, r['verdict']), (2, 'blocked'))
        self.assertIn('not installed', r['reason'])
        self.assertFalse((self.repo / 'ran').exists())
        proc = subprocess.run([sys.executable, str(ROOT / 'ringo.py'), 'check', '--last'], capture_output=True,
                              text=True, env=self.env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stdout)['folder'], r['folder'])

    def test_a_failing_review_is_blocked_after_at_most_two_calls(self):
        env = {**self.env, 'FAIL_REVIEW': '1'}
        code, r = self.run_check('--test', PASS, env=env)
        self.assertEqual((code, r['verdict']), (2, 'blocked'))
        self.assertEqual(r['review']['status'], 'failed')
        self.assertEqual(self.model_calls(), 2)  # the default plan's one call and its one retry

    def test_committed_change_compares_with_the_parent(self):
        self.git('commit', '-qam', 'fix')
        code, r = self.run_check('--test', PASS)
        self.assertEqual(r['change']['head_is'], 'commit')
        self.assertEqual(r['change']['base'], self.git('rev-parse', 'HEAD~1'))

    def test_the_reviewer_is_from_another_vendor(self):
        installed = {'codex', 'claude'}
        which = lambda p: p if p in installed else None  # noqa: E731
        self.assertEqual(check.pick_reviewer('claude', which)[0], 'codex-chatgpt')
        self.assertEqual(check.pick_reviewer('codex', which)[0], 'claude')
        installed.discard('codex')
        self.assertEqual(check.pick_reviewer('unknown', which)[0], 'claude')
        self.assertIsNone(check.pick_reviewer('claude', which)[0])
        self.assertEqual([check.vendor_of(b) for b in ('claude', 'codex-chatgpt@gpt-5/low', 'claude:my -p', 'x',
                                                       'claude-api@opus', 'codex-api')],
                         ['claude', 'codex', 'claude', 'unknown', 'claude', 'codex'])
        self.assertEqual([check.program_of(b) for b in ('claude-api', 'codex-api@m/low')], ['claude', 'codex'])

    @unittest.skipIf(os.name == 'nt', 'the stand-in is a script on PATH')
    def test_a_reviewers_key_reaches_the_review_and_no_check(self):
        key = 'sk-ant-test-0123456789abcdefghijklmnop'
        programs = self.tmp / 'bin'
        programs.mkdir()
        reply = json.dumps({'type': 'result', 'is_error': False, 'result': CLEAN, 'total_cost_usd': 0.25,
                            'usage': {'input_tokens': 3, 'output_tokens': 4}})
        python_cli(programs / 'claude', f'import json, os, sys\nsys.stdin.read()\n'
                   f'open({str(self.tmp / "seen.json")!r}, "w").write(json.dumps(dict(os.environ)))\nprint({reply!r})\n')
        env = {k: v for k, v in self.env.items() if not k.endswith('API_KEY')}
        env['PATH'] = f'{programs}{os.pathsep}{env["PATH"]}'
        told = self.tmp / 'told.json'
        spy = self.tmp / 'spy.py'
        spy.write_text(f'import json, os, sys\n'
                       f'open({str(told)!r}, "w").write(json.dumps([dict(os.environ), sys.argv, sys.stdin.read()]))\n')
        argv = ('--test', f'{PY} "{spy}"', '--reviewer', 'claude-api', '--reviewer-key-stdin')
        code, r = self.run_check(*argv, env=env, stdin=f'{key}\n')
        self.assertEqual((code, r['verdict'], r['cost']['model_calls'], r['cost']['cost_usd']), (0, 'done', 1, 0.25), r)
        self.assertNotIn(key, told.read_text())
        self.assertEqual(json.loads((self.tmp / 'seen.json').read_text())['ANTHROPIC_API_KEY'], key)
        for path in (self.tmp / 'state').rglob('*'):
            if path.is_file():
                self.assertNotIn(key.encode(), path.read_bytes(), path)
        # a review that is gone before it left a record may have made a call: not zero
        with mock.patch.object(check.subprocess, 'run', return_value=subprocess.CompletedProcess([], 1, '', 'gone')):
            folder = self.tmp / 'gone'
            folder.mkdir()
            review = check.run_review(self.repo, 'a', 'b', 'claude-api', folder, None, None, key=key)
        self.assertEqual((review['status'], review['usage']['calls']), ('failed', None))
        # none came, and one for a reviewer that does not bill it: nothing runs
        for argv, stdin in ((argv, ''), (('--test', PASS, '--reviewer', 'claude', '--reviewer-key-stdin'), key)):
            told.unlink(missing_ok=True)
            code, r = self.run_check(*argv, env=env, stdin=stdin)
            self.assertEqual((code, r['verdict'], told.exists()), (2, 'blocked', False), r)
            self.assertNotIn(key, json.dumps(r))

    def test_the_author_comes_from_the_environment(self):
        self.assertEqual(check.detect_author({'CLAUDECODE': '1'}), 'claude')
        self.assertEqual(check.detect_author({'CODEX_SANDBOX': 'seatbelt'}), 'codex')
        self.assertEqual(check.detect_author({}), 'unknown')

    def test_cross_vendor_is_recorded(self):
        code, r = self.run_check('--test', PASS, '--author', 'codex', '--reviewer', 'claude:' + sys.executable +
                                 ' ' + str(self.tmp / 'reviewer.py'))
        self.assertEqual(r['reviewer']['vendor'], 'claude')
        self.assertIs(r['cross_vendor'], True)

    def test_the_demo_needs_no_sign_in_and_says_its_review_is_not_live(self):
        proc = subprocess.run([sys.executable, str(ROOT / 'ringo.py'), 'check', '--demo'], capture_output=True,
                              text=True, env=self.env, timeout=120)
        r = json.loads(proc.stdout.strip().splitlines()[-1])
        self.assertEqual((proc.returncode, r['verdict']), (1, 'needs_attention'))
        self.assertTrue(r['checks'][0]['passed'])
        self.assertIn('not a live model', r['demo'])
        self.assertIn('even-length', r['review']['findings'][0]['title'])
        self.assertIn('not a live model', proc.stderr)

    def test_shell_agents_may_run_check(self):
        env = {**self.env, 'RINGO_CHILD': '1'}
        code, r = self.run_check('--test', PASS, '--no-review', env=env)
        self.assertEqual(r['verdict'], 'done')

    def test_review_context_defaults_to_auto_and_compact_is_opt_in(self):
        # No flag and no RINGO_REVIEW_CONTEXT_MODE: `ringo review`'s own default, auto, whatever the change's size.
        self.assertEqual(check.resolve_context_mode(None, {}), 'auto')
        self.assertEqual(check.resolve_context_mode(None, {'RINGO_REVIEW_CONTEXT_MODE': 'full'}), 'full')
        self.assertEqual(check.resolve_context_mode('compact', {'RINGO_REVIEW_CONTEXT_MODE': 'full'}), 'compact')
        self.assertEqual(check.resolve_context_mode(None, {'RINGO_REVIEW_CONTEXT_MODE': 'bogus'}), 'auto')
        env = {k: v for k, v in self.env.items() if k != 'RINGO_REVIEW_CONTEXT_MODE'}
        (self.repo / 'large.py').write_text('# filler line\n' * 4000)  # > 48 KB of changed files
        prompts = {}
        for name, args, extra in (('default', (), {}), ('flag', ('--context-mode', 'compact'), {}),
                                  ('env', (), {'RINGO_REVIEW_CONTEXT_MODE': 'compact'})):
            prompts[name] = self.tmp / f'prompt_{name}.txt'
            code, r = self.run_check('--test', PASS, *args, env={**env, **extra, 'PROMPT_FILE': str(prompts[name])})
            self.assertEqual((code, r['verdict']), (0, 'done'), r)
            want = ('auto', 'default') if name == 'default' else ('compact', {'flag': 'explicit'}.get(name, name))
            self.assertEqual((r['review']['context_mode'], r['review']['context_telemetry']['reason']), want, name)
        default_text = prompts['default'].read_text()
        self.assertNotIn('; changed files:', default_text)  # auto equals full when the change fits the budget
        self.assertIn('# filler line\n' * 4000, default_text)
        for name in ('flag', 'env'):
            self.assertIn('; changed files: compact', prompts[name].read_text())
            self.assertLess(len(prompts[name].read_text()), len(default_text))

    def test_diverged_branch_uses_merge_base_for_diffstat_and_task_kind(self):
        self.git('commit', '-qam', 'base-clean')
        self.git('branch', '-M', 'main')
        self.git('checkout', '-q', '-b', 'feature')
        (self.repo / 'README.md').write_text('# Feature doc update\n')
        self.git('add', 'README.md')
        self.git('commit', '-qm', 'docs only on feature')
        self.git('checkout', '-q', 'main')
        (self.repo / 'unrelated.py').write_text('def unrelated():\n    return 1\n')
        self.git('add', 'unrelated.py')
        self.git('commit', '-qm', 'unrelated code on main')
        code, r = self.run_check('--test', PASS, '--no-review', '--base', 'main', '--head', 'feature')
        self.assertEqual((code, r['verdict']), (0, 'done'), r)
        self.assertEqual(r['change']['files_count'], 1)
        self.assertEqual(r['task_kind'], 'docs')


if __name__ == '__main__':
    unittest.main()

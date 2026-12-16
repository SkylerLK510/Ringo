"""The ringo-harness skill: its frontmatter, and the helper's snapshot, base choice, run folder, review run,
install links and refusals. Offline: a stdin command stands in for the model."""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
SKILL = ROOT / 'skills' / 'ringo-harness'
HELPER = SKILL / 'scripts' / 'ringo_skill.py'
FAKE_MODEL = '#!/bin/sh\ncat >/dev/null\necho "No defects found."\n'


def git(repo, *args):
    return subprocess.run(['git', '-C', str(repo), *args], capture_output=True, text=True, check=True).stdout.strip()


def helper(*args, env=None, cwd=None):
    proc = subprocess.run([sys.executable, str(HELPER), *args], capture_output=True, text=True, env=env, cwd=cwd)
    return proc.returncode, json.loads(proc.stdout.strip().splitlines()[-1]), proc


class Frontmatter(unittest.TestCase):
    def test_skill_frontmatter_is_valid_for_every_agent(self):
        text = (SKILL / 'SKILL.md').read_text(encoding='utf-8')
        match = re.match(r'---\nname: (.+)\ndescription: "(.+)"\n---\n', text)
        self.assertIsNotNone(match, 'SKILL.md must open with name and a quoted description')
        name, description = match.groups()
        self.assertEqual(name, SKILL.name)
        self.assertLessEqual(len(description), 1024)
        self.assertNotRegex(description, '[<>]')
        self.assertTrue((SKILL / 'agents' / 'openai.yaml').is_file())

    def test_skill_names_its_references(self):
        text = (SKILL / 'SKILL.md').read_text(encoding='utf-8')
        for ref in sorted((SKILL / 'references').glob('*.md')):
            self.assertIn(f'references/{ref.name}', text)


@unittest.skipIf(os.name == 'nt' or shutil.which('git') is None, 'POSIX with git')
class Helper(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.repo = self.tmp / 'repo'
        self.repo.mkdir()
        git(self.repo, 'init', '-q', '-b', 'main')
        git(self.repo, 'config', 'user.email', 't@example.com')
        git(self.repo, 'config', 'user.name', 't')
        (self.repo / 'a.py').write_text('def f(x):\n    return x\n')
        (self.repo / '.gitignore').write_text('ignored.txt\n')
        git(self.repo, 'add', '.')
        git(self.repo, 'commit', '-qm', 'init')
        self.model = self.tmp / 'model.sh'
        self.model.write_text(FAKE_MODEL)
        self.model.chmod(0o755)
        self.env = {k: v for k, v in os.environ.items()
                    if k not in ('RINGO_CHILD', 'RINGO_PIPELINE_CHILD', 'RINGO_HOME', 'RINGO_BACKEND')}
        self.env['RINGO_RUNS'] = str(self.tmp / 'runs')

    def import_helper(self):
        sys.path.insert(0, str(HELPER.parent))
        self.addCleanup(sys.path.remove, str(HELPER.parent))
        import ringo_skill
        return ringo_skill

    def test_snapshot_holds_uncommitted_work_and_touches_nothing(self):
        rs = self.import_helper()
        self.assertIsNone(rs.snapshot(self.repo))
        (self.repo / 'a.py').write_text('def f(x):\n    return x + 1\n')
        (self.repo / 'new.py').write_text('NEW = 1\n')
        (self.repo / 'ignored.txt').write_text('secret\n')
        before = (git(self.repo, 'rev-parse', 'HEAD'), git(self.repo, 'status', '--porcelain'),
                  (self.repo / '.git' / 'index').read_bytes())
        snap = rs.snapshot(self.repo)
        after = (git(self.repo, 'rev-parse', 'HEAD'), git(self.repo, 'status', '--porcelain'),
                 (self.repo / '.git' / 'index').read_bytes())
        self.assertEqual(before, after)
        self.assertEqual(git(self.repo, 'rev-parse', f'{snap}^'), before[0])
        self.assertEqual(git(self.repo, 'show', f'{snap}:a.py'), 'def f(x):\n    return x + 1')
        self.assertEqual(git(self.repo, 'show', f'{snap}:new.py'), 'NEW = 1')
        self.assertNotIn('ignored.txt', git(self.repo, 'ls-tree', '--name-only', snap))

    def test_base_is_the_merge_base_with_the_default_branch(self):
        rs = self.import_helper()
        main = git(self.repo, 'rev-parse', 'HEAD')
        git(self.repo, 'checkout', '-qb', 'feature')
        (self.repo / 'a.py').write_text('changed\n')
        git(self.repo, 'commit', '-qam', 'feature work')
        self.assertEqual(rs.default_base(self.repo, None), (main, 'main'))

    def test_clean_default_branch_has_nothing_to_review(self):
        code, out, _ = helper('review', '--repo', str(self.repo), '--', '--backend', str(self.model), env=self.env)
        self.assertEqual(code, 2)
        self.assertEqual(out['status'], 'refused')
        self.assertIn('nothing to review', out['error'])

    def test_review_runs_on_uncommitted_work_and_reports(self):
        (self.repo / 'a.py').write_text('def f(x):\n    return x + 1\n')
        (self.repo / 'new.py').write_text('NEW = 1\n')
        code, out, proc = helper('review', '--repo', str(self.repo), '--', '--backend', str(self.model), env=self.env)
        self.assertEqual(code, 0, proc.stdout + proc.stderr)
        self.assertEqual(out['status'], 'done')
        self.assertTrue(out['snapshot'])
        self.assertEqual(out['calls'], 1)
        self.assertTrue(out['tokens']['partial'])  # the stand-in model reports no usage: unknown, not zero
        self.assertEqual(Path(out['result']).read_text().strip(), 'No defects found.')
        run = Path(out['run'])
        self.assertEqual(run.stat().st_mode & 0o777, 0o700)
        self.assertTrue(str(run).startswith(str(self.tmp / 'runs')))
        material = (run / 'trace' / 'material.txt').read_text()
        self.assertIn('=== new.py (after the change) ===', material)
        self.assertIn('--summary-format json', out['command'])
        self.assertEqual(git(self.repo, 'status', '--porcelain'), 'M a.py\n?? new.py')

    def test_detached_review_and_wait(self):
        (self.repo / 'a.py').write_text('x = 2\n')
        code, started, _ = helper('review', '--repo', str(self.repo), '--detach', '--', '--backend', str(self.model),
                                  env=self.env)
        self.assertEqual((code, started['status']), (0, 'started'))
        code, out, proc = helper('wait', started['run'], '--timeout', '60', env=self.env)
        self.assertEqual(code, 0, proc.stdout + proc.stderr)
        self.assertEqual((out['status'], out['calls']), ('done', 1))

    def test_run_folder_inside_a_checkout_is_refused(self):
        (self.repo / 'a.py').write_text('x = 3\n')
        env = {**self.env, 'RINGO_RUNS': str(self.repo / 'runs')}
        code, out, _ = helper('review', '--repo', str(self.repo), '--', '--backend', str(self.model), env=env)
        self.assertEqual((code, out['status']), (2, 'refused'))
        self.assertFalse((self.repo / 'runs').exists())

    def test_pipeline_child_never_starts_ringo(self):
        (self.repo / 'a.py').write_text('x = 4\n')
        env = {**self.env, 'RINGO_CHILD': '1', 'RINGO_PIPELINE_CHILD': '1'}
        code, out, _ = helper('review', '--repo', str(self.repo), env=env)
        self.assertEqual((code, out['status']), (2, 'refused'))
        self.assertIn('RINGO_PIPELINE_CHILD', out['error'])
        self.assertFalse((self.tmp / 'runs').exists())

    def test_install_links_each_tool_and_never_replaces_a_real_folder(self):
        home = self.tmp / 'home'
        (home / '.claude' / 'skills').mkdir(parents=True)
        (home / '.cursor').mkdir()
        dangling = home / '.claude' / 'skills' / 'ringo-harness'
        dangling.symlink_to(self.tmp / 'gone')
        (home / '.cursor' / 'skills' / 'ringo-harness').mkdir(parents=True)
        code, dry, _ = helper('install', '--home', str(home), '--dry-run', env=self.env)
        self.assertFalse((home / '.agents').exists())
        code, out, _ = helper('install', '--home', str(home), env=self.env)
        self.assertEqual(code, 1)  # the real Cursor folder is reported, not replaced
        actions = {link['target']: link['action'] for link in out['links']}
        self.assertEqual(set(actions), {'claude', 'agents', 'cursor'})
        self.assertTrue(actions['claude'].startswith('relinked'))
        self.assertEqual(actions['agents'], 'linked')
        self.assertTrue(actions['cursor'].startswith('refused'))
        for rel in ('.claude/skills/ringo-harness', '.agents/skills/ringo-harness'):
            self.assertEqual((home / rel).resolve(), SKILL.resolve())
            self.assertTrue((home / rel / 'SKILL.md').is_file())
        self.assertFalse((home / '.cursor' / 'skills' / 'ringo-harness').is_symlink())
        code, again, _ = helper('install', '--home', str(home), env=self.env)
        self.assertEqual({link['target']: link['action'] for link in again['links']}['claude'], 'kept')

    def test_checkout_is_found_through_an_installed_link(self):
        home = self.tmp / 'home'
        helper('install', '--home', str(home), env=self.env)
        linked = home / '.agents' / 'skills' / 'ringo-harness' / 'scripts' / 'ringo_skill.py'
        proc = subprocess.run([sys.executable, str(linked), 'doctor', '--home', str(home)], capture_output=True,
                              text=True, env=self.env)
        out = json.loads(proc.stdout)
        self.assertEqual(Path(out['checkout']['path']), ROOT)
        self.assertEqual(out['installed']['agents'], 'this')

    def test_ringo_home_must_hold_a_checkout(self):
        rs = self.import_helper()
        with mock.patch.dict(os.environ, {'RINGO_HOME': str(self.tmp)}):
            with self.assertRaises(rs.Fail):
                rs.checkout()


if __name__ == '__main__':
    unittest.main()

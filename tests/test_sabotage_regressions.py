"""Regression and smoke tests for subtle-sabotage fixes across Ringo's Python runtime."""
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / 'src'))
import context  # noqa: E402
import evaluate  # noqa: E402
import findings  # noqa: E402
import harness  # noqa: E402
import improve  # noqa: E402
import pipelines  # noqa: E402
import turnrun  # noqa: E402
import workflow  # noqa: E402

GIT_ENV = {
    **os.environ,
    'GIT_CONFIG_NOSYSTEM': '1',
    'GIT_CONFIG_GLOBAL': os.devnull,
    'GIT_AUTHOR_NAME': 't',
    'GIT_AUTHOR_EMAIL': 't@t',
    'GIT_COMMITTER_NAME': 't',
    'GIT_COMMITTER_EMAIL': 't@t',
}


def _git(repo, *args):
    return subprocess.run(
        ['git', '-C', str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
        env=GIT_ENV,
    ).stdout.strip()


class ContextSabotageTest(unittest.TestCase):
    def test_noise_files_include_both_lockfiles_and_generated_kind_catches_noise_paths(self):
        self.assertIn('Pipfile.lock', context.NOISE_FILES)
        self.assertIn('uv.lock', context.NOISE_FILES)
        self.assertEqual(context.generated_kind('node_modules/pkg/index.js', 'console.log(1)\n', None, False, False), 'lock')
        self.assertEqual(context.generated_kind('tests/__snapshots__/view.snap', 'exports = {};\n', None, False, False), 'lock')

    def test_generated_kind_of_preserves_existed_when_base_read_fails(self):
        with mock.patch.object(context, 'blob', side_effect=[context.ContextError('unreadable'), '# @generated\nx = 1\n']):
            self.assertIsNone(context.generated_kind_of(Path('.'), 'mb', 'head', 'big.py', 'big.py', None))


class FindingsSabotageTest(unittest.TestCase):
    def test_prose_slashes_rejected_while_dotted_and_bare_names_pass(self):
        self.assertEqual(findings.locations('read/write and client/server fail', need_line=True), [])
        self.assertEqual(findings.locations('see `src/app.py` and `dir/Makefile` and `ops/Dockerfile`', need_line=True),
                         [('src/app.py', 1, 1), ('dir/Makefile', 1, 1), ('ops/Dockerfile', 1, 1)])

    def test_heading_anchors_prefers_backticked_file_over_trailing_attr_paren(self):
        review = '### 1. Race in `src/cache.py:42` (self.lock)\n- Problem: unlocked access.\n'
        parsed = findings.parse(review)
        self.assertEqual([(f['file'], f['start_line'], f['end_line']) for f in parsed],
                         [('src/cache.py', 42, 42)])


class PipelinesSabotageTest(unittest.TestCase):
    def test_cut_preserves_inner_quotes_with_trailing_rationale(self):
        _, cuts = pipelines.verdicts('a.1 CUT "The call to "foo" fails." - unsupported claim\n')
        self.assertEqual(cuts['a.1'], ['The call to "foo" fails.'])

    def test_repair_request_includes_kept_dup_targets(self):
        with tempfile.TemporaryDirectory() as d:
            for name in ('a.md', 'k.md'):
                Path(d, name).write_text(f'PROMPT {name}', encoding='utf-8')
            p = pipelines.validate({
                'version': 1,
                'kind': 'review',
                'role': 'r',
                'passes': [
                    {'id': 'a', 'prompt': 'a.md', 'reply': 'findings'},
                    {'id': 'k', 'prompt': 'k.md', 'reply': 'verdicts'},
                ],
            }, d)
            replies = {
                'a': '### 1. First bug (`a.py:1`)\n- Problem: p1.\n\n### 2. Second bug (`a.py:2`)\n- Problem: p2.\n',
                'k': 'a.1 KEEP - verified\n',
            }
            req = pipelines.repair_request(p, p['passes'][1], replies, pipelines.NeedVerdicts(['a.2'], 'no verdict'))
            self.assertIn('Kept findings, for DUP targets:', req)
            self.assertIn('a.1: 1. First bug (`a.py:1`)', req)


class HarnessAndWorkflowSabotageTest(unittest.TestCase):
    def test_max_tokens_skips_probe_and_serializes_harness_waves(self):
        b = {'name': 'x', 'argv': ['x'], 'style': 'plain'}
        run = harness.Run(max_tokens=10_000)
        self.assertEqual(harness.probe(run, b, 'step'), {'status': 'skipped', 'reason': 'a token cap is set'})

        active, peak, lock = [0], [0], threading.Lock()
        with tempfile.TemporaryDirectory() as d:
            for name in ('a.md', 'b.md', 'c.md', 'k.md'):
                Path(d, name).write_text(f'INSTRUCTION {name}', encoding='utf-8')
            p = pipelines.validate({
                'version': 1,
                'kind': 'review',
                'role': 'r',
                'passes': [
                    {'id': 'a', 'prompt': 'a.md', 'reply': 'findings'},
                    {'id': 'b', 'prompt': 'b.md', 'reply': 'findings'},
                    {'id': 'c', 'prompt': 'c.md', 'reply': 'findings'},
                    {'id': 'k', 'prompt': 'k.md', 'reply': 'verdicts'},
                ],
            }, d)

            def fn(backend, system, message, timeout_s, model=None):
                with lock:
                    active[0] += 1
                    peak[0] = max(peak[0], active[0])
                time.sleep(0.02)
                with lock:
                    active[0] -= 1
                usage = {'input': 10, 'cache_write': 0, 'cache_read': 0, 'output': 5, 'cost_usd': 0.0}
                if 'INSTRUCTION k.md' in message:
                    return 'a.1 KEEP\nb.1 KEEP\nc.1 KEEP', usage
                return '### 1. Bug (`a.py:1`)\n- Problem: p.\n', usage

            harness.run_plan(p, 'MAT', b, harness.Run(max_tokens=100_000), call_fn=fn)
            self.assertEqual(peak[0], 1)

    def test_fenced_json_accepted_in_text_reply_plan_and_json_workflow(self):
        fenced_reply = '```json\n{"rationale": "ok", "files": {"a.py": "x = 1\\n"}}\n```'
        parsed = workflow.parse_text_reply(fenced_reply)
        self.assertEqual(parsed['files'], {'a.py': 'x = 1\n'})

        fenced_plan = '```json\n{"summary": "s", "steps": ["1"], "parts": [{"files": ["a.py"], "instructions": "do"}], "risks": []}\n```'
        plan = workflow.parse_plan(fenced_plan, {'files': {'a.py': ''}}, 1)
        self.assertEqual(plan['summary'], 's')

        with tempfile.TemporaryDirectory() as d:
            spec_path = Path(d, 'spec.json')
            out_dir = Path(d, 'run')
            spec_path.write_text(json.dumps({
                'version': 1,
                'brief': 'Write x = 1',
                'files': {'a.py': 'x = 0\n'},
                'checks': [{'name': 'ok', 'argv': [sys.executable, '-c', 'import a; assert a.x == 1']}],
                'writer': 'claude',
                'judge': 'claude',
                'protocol': 'json',
                'allow_execution': True,
            }), encoding='utf-8')
            calls = []

            def fake_call(backend, system, message, timeout_s, model=None):
                calls.append(len(calls))
                usage = {'input': 10, 'cache_write': 0, 'cache_read': 0, 'output': 5, 'cost_usd': 0.0}
                if len(calls) == 1:
                    return fenced_reply, usage
                return 'No defects found.', usage

            report = workflow.run(spec_path, out_dir, call_fn=fake_call)
            self.assertEqual(report['status'], 'ready_for_review')
            self.assertEqual((out_dir / 'final' / 'a.py').read_text(encoding='utf-8'), 'x = 1\n')

    def test_workflow_max_tokens_serializes_round1_candidates(self):
        active, peak, lock = [0], [0], threading.Lock()
        with tempfile.TemporaryDirectory() as d:
            spec_path = Path(d, 'spec.json')
            out_dir = Path(d, 'run')
            spec_path.write_text(json.dumps({
                'version': 1,
                'brief': 'Write x = 1',
                'files': {'a.py': 'x = 0\n'},
                'checks': [{'name': 'ok', 'argv': [sys.executable, '-c', 'import a; assert a.x == 1']}],
                'writer': 'claude',
                'judge': 'claude',
                'protocol': 'json',
                'candidates': 2,
                'max_tokens': 100_000,
                'allow_execution': True,
            }), encoding='utf-8')

            def fake_call(backend, system, message, timeout_s, model=None):
                with lock:
                    active[0] += 1
                    peak[0] = max(peak[0], active[0])
                time.sleep(0.02)
                with lock:
                    active[0] -= 1
                usage = {'input': 10, 'cache_write': 0, 'cache_read': 0, 'output': 5, 'cost_usd': 0.0}
                if '=== change description ===' in system:
                    return 'No defects found.', usage
                return json.dumps({'rationale': 'ok', 'files': {'a.py': 'x = 1\n'}}), usage

            report = workflow.run(spec_path, out_dir, call_fn=fake_call)
            self.assertEqual(report['status'], 'ready_for_review')
            self.assertEqual(peak[0], 1)


class ImproveSabotageTest(unittest.TestCase):
    def test_short_phrase_threshold_avoids_2_3_word_false_positives_but_catches_4_words(self):
        self.assertEqual(improve.MIN_SHORT_PHRASE, 4)
        with tempfile.TemporaryDirectory() as d:
            store = Path(d, 'store')
            store.mkdir()
            pool = {'val-1': {'group': 'g1', 'split': 'validation'}}
            short_3 = [{'id': 'e1', 'message': 'null pointer dereference', 'path': '', 'note': ''}]
            short_4 = [{'id': 'e2', 'message': 'missing null pointer check', 'path': '', 'note': ''}]
            with mock.patch.object(evaluate, 'cases', return_value=pool), \
                    mock.patch.object(evaluate, 'gold_entries', return_value=short_3):
                self.assertEqual(improve.contamination_reasons(store, 'check for null pointer dereference', set()), [])
            with mock.patch.object(evaluate, 'cases', return_value=pool), \
                    mock.patch.object(evaluate, 'gold_entries', return_value=short_4):
                with self.assertRaises(evaluate.EvalError):
                    improve.contamination_reasons(store, 'check for missing null pointer check', set())

    def test_evidence_includes_every_grader(self):
        with tempfile.TemporaryDirectory() as d:
            store = Path(d, 'store')
            digest = 'deadbeef'
            spec = {'split': 'dev', 'graders': ['g1', 'g2']}
            (store / 'keys').mkdir(parents=True)
            (store / 'keys' / f'{digest}.json').write_text(json.dumps({'r1': 'c1/inc.1'}), encoding='utf-8')
            for g, wrong in (('g1', 'wrong from g1'), ('g2', 'wrong from g2')):
                gdir = store / 'runs' / digest / 'grades' / evaluate.sha(g)[:12]
                gdir.mkdir(parents=True)
                (gdir / 'c1.json').write_text(json.dumps({'r1': {'found': [], 'invalid': [wrong]}}), encoding='utf-8')
            entries = [{'id': 'e1', 'path': 'a.py', 'message': 'bug in a.py', 'note': 'high'}]
            with mock.patch.object(evaluate, 'checked', return_value=spec), \
                    mock.patch.object(evaluate, 'split_cases', return_value=['c1']), \
                    mock.patch.object(evaluate, 'gold_entries', return_value=entries):
                ev = improve.evidence(store, digest, 'inc')
            self.assertIn('(grader 1)', ev)
            self.assertIn('(grader 2)', ev)
            self.assertIn('wrong from g1', ev)
            self.assertIn('wrong from g2', ev)


class EvaluateAndTurnrunSabotageTest(unittest.TestCase):
    def test_evaluate_code_includes_context_and_findings(self):
        self.assertIn('src/context.py', evaluate.CODE)
        self.assertIn('src/findings.py', evaluate.CODE)

    def test_import_reviewbench_uses_three_dot_diff_excluding_unrelated_base_commits(self):
        with tempfile.TemporaryDirectory() as d:
            clones = Path(d, 'clones')
            repo = clones / 'o_r'
            repo.mkdir(parents=True)
            (repo / 'base.py').write_text('x = 1\n', encoding='utf-8')
            _git(repo, 'init', '-q')
            _git(repo, 'add', '-A')
            _git(repo, '-c', 'commit.gpgsign=false', 'commit', '-qm', 'common')
            _git(repo, 'checkout', '-qb', 'feature')
            (repo / 'pr_only.py').write_text('y = 2\n', encoding='utf-8')
            _git(repo, 'add', '-A')
            _git(repo, '-c', 'commit.gpgsign=false', 'commit', '-qm', 'pr change')
            head = _git(repo, 'rev-parse', 'HEAD')
            _git(repo, 'checkout', '-q', '-')
            (repo / 'main_only.py').write_text('z = 3\n', encoding='utf-8')
            _git(repo, 'add', '-A')
            _git(repo, '-c', 'commit.gpgsign=false', 'commit', '-qm', 'unrelated main commit')
            base = _git(repo, 'rev-parse', 'HEAD')

            corpus = Path(d, 'rb')
            (corpus / 'corpus').mkdir(parents=True)
            (corpus / 'golden').mkdir(parents=True)
            (corpus / 'corpus' / 'manifest.json').write_text(json.dumps([{
                'nwo': 'o/r',
                'pr_number': 1,
                'language': 'python',
                'base': base,
                'head': head,
                'title': 'Add pr_only',
                'body': 'Adds pr_only.py',
            }]), encoding='utf-8')
            (corpus / 'golden' / f'o_r_1-{head[:8]}.json').write_text(json.dumps({
                'findings': [{
                    'tp_fp': 'tp',
                    'scope': 'introduced-by-pr',
                    'file': 'pr_only.py',
                    'start_line': 1,
                    'end_line': 1,
                    'severity': 'high',
                    'category': 'bug',
                    'difficulty': 'easy',
                    'message': 'bug in pr_only',
                }],
            }), encoding='utf-8')
            store = Path(d, 'store')
            evaluate.import_reviewbench(store, corpus, clones)
            material = (store / 'cases' / 'o_r_1' / 'material.txt').read_text(encoding='utf-8')
            self.assertIn('pr_only.py', material)
            self.assertNotIn('main_only.py', material)

    def test_turnrun_driver_identity_checks_src_turnrun_path(self):
        seen_cmds = []

        def fake_run(cmd, **kw):
            seen_cmds.append(cmd)
            out = 'abc123\n' if 'rev-parse' in cmd else ''
            return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr='')

        with mock.patch.object(subprocess, 'run', side_effect=fake_run):
            ident = turnrun.driver_identity()
        self.assertEqual(ident['commit'], 'abc123')
        self.assertFalse(ident['turnrun_py_dirty'])
        status_cmd = next(c for c in seen_cmds if 'status' in c)
        self.assertEqual(status_cmd[-1], 'src/turnrun.py')


    def test_multiline_heading_regex_cannot_crash_findings_parse(self):
        # Found by tests/test_fuzz_properties.py: \s* in pipelines.HEAD matched across newlines,
        # causing findings.parse() to crash with AttributeError on the first line alone.
        for text in ('##9\n\n.\n', '### 1\n\n(note)\n', '## 2\n: trailing\n'):
            self.assertEqual(findings.parse(text), [])
            _, found, _ = pipelines.findings('f', text)
            self.assertEqual(found, {})
        # but a no-break space, which models write, still makes a heading
        self.assertEqual(len(findings.parse('##\u00a01\u202f. Title\nLocation: a.py:3\n')), 1)


if __name__ == '__main__':
    unittest.main()

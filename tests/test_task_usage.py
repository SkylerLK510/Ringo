"""Offline, redacted fixtures for the per-outcome ledger."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import ledger
from tests.test_ledger import counts, run


def case(task='A', workload='read', accepted=True, verified=True, **fields):
    return {'task': task, 'workload': workload, 'accepted': accepted, 'verified': verified,
            'coverage': {'calls': True, 'outer': True}, **fields}


def sample(usage, sequence=0, mode='incremental'):
    return {'sequence': sequence, 'mode': mode, 'counts': usage}


def call(call_id, *samples, **fields):
    return {'task': 'A', 'attempt': '1', 'provider': 'openai', 'call': call_id, 'model': 'gpt-6.1-sol',
            'surface': 'cli:codex', 'phase': 'work', 'status': 'completed', 'usage_complete': bool(samples),
            'samples': list(samples), **fields}


def fixture(cases, calls, tools=()):
    return {'schema_version': 1, 'cases': cases, 'calls': calls, 'tools': list(tools)}


class TaskUsageTest(unittest.TestCase):
    def test_132_tokens_from_a_completion_retransmit_cumulative_update_and_failure(self):
        raw = dict(raw_input=100, cached_input=60, cache_write=0, output=20, reasoning_output=5)
        first = call('a', sample(raw, mode='cumulative'), interval=[0, 10])
        update = {**first, 'samples': [sample(counts(40, 60, 0, 20), sequence=1, mode='cumulative')]}
        retry = call('b', sample(counts(10, 0, 0, 2)), interval=[2, 8], attempt='2', status='failed', phase='retry')
        a = case(interval=[0, 10], owner_interventions=2, owner_attention=[[0, 4], [2, 6]])
        doc = fixture([a], [first, first, update, retry])
        report = ledger.task_usage_report(doc)['summary']
        self.assertEqual(report['unique_calls'], 2)
        self.assertEqual(report['call_statuses']['failed'], 1)
        self.assertEqual(report['known_counts'], counts(50, 60, 0, 22))
        self.assertEqual(report['total_tokens'], 132)
        self.assertEqual(report['total_tokens_excluding_cache_reads'], 72)
        self.assertEqual(report['verified_outcomes'], 1)
        self.assertEqual(report['full_tokens_per_verified_result'], 132)
        self.assertEqual(report['active_union_seconds'], 10)
        self.assertEqual(report['summed_call_seconds'], 16)
        self.assertEqual(report['elapsed_seconds'], 10)
        self.assertEqual(report['owner_attention_seconds'], 6)
        self.assertEqual(report['owner_interventions'], 2)
        self.assertTrue(report['comparison_ready'])

        doc['cases'].append(case('B', 'recovery', accepted=False, verified=False, interval=[15, 18]))
        doc['calls'].append(call('c', task='B', interval=[15, 18], status='interrupted', phase='recovery'))
        all_cases = ledger.task_usage_report(doc)
        report = all_cases['summary']
        self.assertEqual(report['unique_calls'], 3)
        self.assertEqual(report['reported_calls'], 2)
        self.assertEqual(report['known_tokens'], 132)
        self.assertIsNone(report['total_tokens'])
        self.assertEqual(report['known_tokens_per_verified_result'], 132)
        self.assertIsNone(report['full_tokens_per_verified_result'])
        self.assertEqual(report['assigned_cases'], 2)
        self.assertEqual(report['verified_outcomes'], 1)
        self.assertEqual(report['active_union_seconds'], 13)
        self.assertEqual(report['elapsed_seconds'], 18)
        self.assertIsNone(report['owner_attention_seconds'])
        self.assertIsNone(report['weights_by_unit'][0]['value'])
        self.assertFalse(report['comparison_ready'])
        self.assertIsNone(all_cases['workloads']['recovery']['known_tokens_per_verified_result'])

    def test_incremental_gaps_and_cumulative_recovery(self):
        a = sample(counts(5, 0, 0, 2))
        b = sample(counts(4, 0, 0, 1), sequence=2)
        c = sample(counts(10, 0, 0, 3), sequence=3, mode='cumulative')
        d = sample(counts(1), sequence=4)
        report = ledger.task_usage_report(fixture([case()], [call('gap', b, a, b)]))['summary']
        self.assertEqual(report['known_tokens'], 12)
        self.assertIsNone(report['total_tokens'])
        report = ledger.task_usage_report(fixture([case()], [call('recovered', d, b, a, c, d)]))['summary']
        self.assertEqual(report['total_tokens'], 14)

    def test_nested_rollups_use_inclusive_counts_and_keep_unknown_attribution(self):
        outer = call('outer', sample(counts(50)), kind='aggregate', phase='outer', model=None)
        middle = call('middle', sample(counts(30)), kind='aggregate', included_in=['1', 'openai', 'outer'])
        inner = call('inner', sample(counts(20)), included_in=['1', 'openai', 'middle'])
        opaque = call('opaque', included_in=['1', 'openai', 'middle'])
        doc = fixture([case()], [inner, middle, outer, opaque])
        report = ledger.task_usage_report(doc)
        self.assertEqual(report['summary']['total_tokens'], 50)
        self.assertEqual(report['summary']['unique_calls'], 2)
        self.assertEqual(report['summary']['reported_calls'], 1)
        self.assertEqual([c['call'] for c in report['cases'][0]['calls'] if c['accounted']], ['outer'])
        self.assertIsNone(report['summary']['known_tokens_by_model'][0]['model'])
        self.assertFalse(report['summary']['comparison_ready'])

        doc['calls'][2] = dict(outer, samples=[], usage_complete=False)
        report = ledger.task_usage_report(doc)['summary']
        self.assertEqual(report['known_tokens'], 30)
        self.assertIsNone(report['total_tokens'])

    def test_partial_rollups_reconcile_each_counter_and_keep_child_pricing(self):
        outer = call('outer', sample(counts(10, 8, 0, 1)), kind='aggregate', usage_complete=False, phase='outer', model=None)
        middle = call('middle', sample(counts(15, 0, 3)), kind='aggregate', usage_complete=False, model=None,
                      included_in=['1', 'openai', 'outer'])
        inner = call('inner', sample(counts(20, 2, 1, 4)), included_in=['1', 'openai', 'middle'])
        sibling = call('sibling', sample(counts(5, 3, 0, 1)), included_in=['1', 'openai', 'outer'])
        report = ledger.task_usage_report(fixture([case()], [inner, outer, sibling, middle]))
        summary = report['summary']
        self.assertEqual(summary['known_counts'], counts(25, 8, 3, 5))
        self.assertEqual(summary['known_tokens'], 41)
        self.assertIsNone(summary['total_tokens'])
        self.assertIsNone(summary['full_tokens_per_verified_result'])
        self.assertEqual(summary['weights_by_unit'][0]['known_value'], 0.0025625)
        self.assertIsNone(summary['weights_by_unit'][0]['value'])
        calls = {c['call']: c for c in report['cases'][0]['calls']}
        self.assertEqual(calls['outer']['counts'], counts(10, 8, 0, 1))
        self.assertEqual(calls['outer']['accounted_counts'], counts(0, 3))
        self.assertEqual(calls['middle']['accounted_counts'], counts(0, 0, 2))
        self.assertEqual(calls['inner']['accounted_counts'], inner['samples'][0]['counts'])

    def test_case_retransmission_normalizes_optional_nulls(self):
        implicit = case()
        explicit = dict(implicit, interval=None, owner_attention=None, owner_interventions=None)
        for cases in ([implicit, explicit], [explicit, implicit]):
            with self.subTest(first=cases[0]):
                report = ledger.task_usage_report(fixture(cases, []))
                self.assertEqual(report['summary']['assigned_cases'], 1)
                self.assertEqual(report['summary']['verified_outcomes'], 1)
                self.assertEqual({k: report['cases'][0][k] for k in explicit}, explicit)
        with self.assertRaisesRegex(ledger.Usage, 'conflicting records'):
            ledger.task_usage_report(fixture([implicit, dict(explicit, owner_attention=[])], []))

    def test_elapsed_envelope_includes_work_outside_case_interval(self):
        setup = call('setup', sample(counts(5)), phase='setup', interval=[2, 4])
        outer = call('outer', sample(counts(2)), kind='aggregate', phase='outer', interval=[0, 12])
        report = ledger.task_usage_report(fixture([case(interval=[5, 10])], [setup, outer]))['summary']
        self.assertEqual(report['elapsed_seconds'], 12)
        self.assertEqual(report['active_union_seconds'], 2)
        report = ledger.task_usage_report(fixture([case()], [setup, outer]))['summary']
        self.assertIsNone(report['elapsed_seconds'])

    def test_missing_call_inventory_outer_counts_and_outcome_are_distinct_gaps(self):
        calls = [call('a', sample(counts(13)))]
        for coverage, gaps in (({'calls': False, 'outer': True}, (1, 0)),
                               ({'calls': True, 'outer': False}, (0, 1))):
            report = ledger.task_usage_report(fixture([case(coverage=coverage)], calls))['summary']
            self.assertEqual((report['cases_without_full_call_coverage'], report['cases_without_outer_usage']), gaps)
            self.assertEqual(report['known_tokens'], 13)
            self.assertIsNone(report['total_tokens'])
            self.assertFalse(report['comparison_ready'])
        report = ledger.task_usage_report(fixture([case(verified=None)], calls))['summary']
        self.assertEqual(report['unknown_outcomes'], 1)
        self.assertEqual(report['total_tokens'], 13)
        self.assertIsNone(report['full_tokens_per_verified_result'])
        report = ledger.task_usage_report(fixture([case(), case('B', accepted=False, verified=False)], calls))['summary']
        self.assertEqual(report['cases_without_metered_usage'], 1)
        self.assertEqual(report['assigned_cases'], 2)
        self.assertFalse(report['comparison_ready'])

    def test_cold_restart_saves_raw_tokens_but_raises_weighted_usage(self):
        warm = call('a', sample(counts(10, 70, 0, 5)))
        cold = call('b', sample(counts(30, 0, 2, 5)), attempt='2', phase='recovery')
        report_warm = ledger.task_usage_report(fixture([case()], [warm]))['summary']
        report_cold = ledger.task_usage_report(fixture([case()], [cold]))['summary']
        self.assertLess(report_cold['total_tokens'], report_warm['total_tokens'])
        w = report_warm['weights_by_unit'][0]['known_value']
        c = report_cold['weights_by_unit'][0]['known_value']
        self.assertEqual((w, c), (0.001925, 0.00285))
        self.assertGreater(c, w)
        self.assertEqual(report_cold['known_counts']['cache_write'], 2)

        claude = call('a', sample(counts(10, 70, 2, 5)), provider='anthropic', surface='cli:claude', model='claude-opus-5-5')
        sonnet = dict(claude, call='b', model='claude-sonnet-5-5')
        report = ledger.task_usage_report(fixture([case()], [warm, claude, sonnet]))['summary']
        self.assertEqual([(w['unit'], w['reference_model']) for w in report['weights_by_unit']],
                         [('codex_credits', None), ('claude_weighted_tokens', 'claude-opus-5-5'),
                          ('claude_weighted_tokens', 'claude-sonnet-5-5')])
        self.assertEqual(len(report['known_tokens_by_model']), 3)
        self.assertFalse(report['comparison_ready'])

    def test_zero_outcomes_and_tool_duplicates_by_digest(self):
        result = {'sha256': hashlib.sha256(b'redacted fixture').hexdigest(), 'bytes': 16}
        a = {'task': 'A', 'attempt': '1', 'invocation': 'a', 'phase': 'discovery', 'status': 'completed',
             'request_bytes': 10, 'result': result}
        b = dict(a, invocation='b', phase='read', request_bytes=12)
        c = dict(a, invocation='c', phase='read', status='failed', request_bytes=None, result=None)
        data = fixture([case(accepted=False, verified=False)], [call('a', sample(counts(20)))], [a, a, b, c])
        report = ledger.task_usage_report(data)['summary']
        self.assertIsNone(report['known_tokens_per_verified_result'])
        self.assertIsNone(report['full_tokens_per_verified_result'])
        self.assertEqual(report['tools'], {'observed_invocations': 3, 'invocations_by_phase': {'discovery': 1, 'read': 2},
                                         'statuses': {'completed': 2, 'failed': 1, 'interrupted': 0, 'unknown': 0},
                                         'known_request_bytes': 22, 'requests_without_bytes': 1,
                                         'known_result_bytes': 32, 'results_without_bytes': 1, 'repeated_result_bytes': 16,
                                         'largest_duplicate_results': [{**result, 'occurrences': 2, 'repeated_bytes': 16}]})
        empty = ledger.task_usage_report(fixture([], []))['summary']
        self.assertEqual(empty['verified_outcomes'], 0)
        self.assertIsNone(empty['full_tokens_per_verified_result'])

    def test_invalid_inputs_exit_2_without_report(self):
        plain = call('a', sample(counts(7)))
        bad_counts = [counts(-1), counts(True), counts(1.5), counts(1 << 64), counts(10**500), {'input': 2},
                      dict(raw_input=8, cached_input=9, cache_write=0, output=2),
                      dict(raw_input=8, cached_input=2, cache_write=0, output=2, reasoning_output=3)]
        bad_rows = [[call('a', sample(v))] for v in bad_counts]
        bad_rows.extend([[plain, dict(plain, phase='retry')],
                         [plain, dict(plain, usage_complete=False)],
                         [plain, dict(plain, samples=[sample(counts(8))])],
                         [call('a', sample(counts(10), mode='cumulative'), sample(counts(2), 1, 'cumulative'))],
                         [dict(plain, interval=[2, 1])], [dict(plain, task='missing')], [dict(plain, text='private')],
                         [dict(plain, included_in=['1', 'openai', 'missing'])],
                         [dict(plain, kind='aggregate', included_in=['1', 'openai', 'a'])],
                         [dict(plain, kind='aggregate'), call('b', sample(counts(8)), included_in=['1', 'openai', 'a'])]])
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'input.json'
            invalid = [json.dumps(fixture([case()], rows)) for rows in bad_rows]
            invalid.extend(['{"schema_version":1,"schema_version":1,"cases":[],"calls":[],"tools":[]}', 'null', '{'])
            for doc in invalid:
                with self.subTest(doc=doc):
                    path.write_text(doc, encoding='utf-8')
                    code, out, err = run('task-usage', '--records', str(path))
                    self.assertEqual((code, out), (2, ''))
                    self.assertTrue(err.startswith('ledger.py: '))

    def test_native_counter_limit_does_not_round_an_integral_token_ratio(self):
        limit = (1 << 64) - 1
        report = ledger.task_usage_report(fixture([case()], [call('a', sample(counts(limit, limit)))]))['summary']
        self.assertEqual(report['full_tokens_per_verified_result'], limit * 2)

    def test_real_cli_entry_point(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'input.json'
            path.write_text(json.dumps(fixture([case()], [call('a', sample(counts(20)))])), encoding='utf-8')
            script = Path(__file__).resolve().parents[1] / 'src' / 'ledger.py'
            result = subprocess.run([sys.executable, str(script), 'task-usage', '--records', str(path)],
                                    capture_output=True, text=True, check=True)
            compact = subprocess.run([sys.executable, str(script), 'task-usage', '--records', str(path), '--summary-only'],
                                     capture_output=True, text=True, check=True)
        self.assertEqual(result.stderr, '')
        report = json.loads(result.stdout)
        self.assertEqual(report['summary']['total_tokens'], 20)
        self.assertEqual(compact.stderr, '')
        self.assertEqual(compact.stdout.count('\n'), 1)
        self.assertEqual(json.loads(compact.stdout), {'schema_version': 1, 'summary': report['summary']})

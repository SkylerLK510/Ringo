"""Unit tests and controlled A/B harness benchmark for RRSI layer upgrades.

Covers:
1. Exact two-sided McNemar paired test (`mcnemar_exact`) and `pass^k` consistency (`pass_all_k`).
2. ADIAS persistent issue ledger (`Campaign.issue_ledger`) with dev-only isolation.
3. AHE falsifiable edit contracts (`target_tasks` validation and `prediction_audit`).
4. HGM clade-aware lineage archive and Pareto frontier (`Campaign.lineage_archive`).
5. Controlled paired A/B simulation rooted in `Campaign` comparing a linear-history proposer
   against an issue-ledger + contract-aware proposer under identical budgets and splits.
"""
import json
from pathlib import Path
import tempfile
import unittest

import turnrun_campaign as rrsi
import turnrun_live as live


def make_plan(rounds=2, dev_tasks=('D1', 'D2', 'D3', 'D4', 'D5')):
    splits = {'dev': list(dev_tasks), 'validation': ['V1', 'V2'], 'holdout': ['H1', 'H2']}
    return {
        'version': 1,
        'splits': splits,
        'clusters': {t: t for ts in splits.values() for t in ts},
        'coverage': ['instruction', 'handoff_instruction', 'handoff_at', 'context'],
        'baseline': {},
        'degraded': {'instruction': 'degraded'},
        'manual': {'instruction': 'manual'},
        'budgets': {p: 500000 for p in rrsi.PHASES},
        'run_cap': 2000,
        'proposal_cap': 200,
        'margin': 1000,
        'seconds': 30,
        'rounds': rounds,
        'repetitions': 3,
        'search_repetitions': 2,
        'seed': 42,
        'min_baseline': 0.5,
        'min_sensitivity': 0.2,
        'min_gain': 0.1,
        'min_savings': 0.1,
        'quality_tolerance': 0.0,
        'cost_allowance': 0.2,
    }


def obs(tokens=100, passed=True):
    return {
        'outcome': 'done',
        'usage': {
            'input': tokens // 2,
            'cache_write': 0,
            'cache_read': tokens - tokens // 2,
            'output': 0,
            'counted': True,
            'uncounted_calls': 0,
        },
        'passed': passed,
        'protected_pass': True,
    }


class RsiPrimitivesTest(unittest.TestCase):
    def test_mcnemar_exact_and_pass_all_k_capture_paired_flips_and_flakiness(self):
        inc = [{'task': f'T{i}', 'rep': 1, 'passed': False} for i in range(6)]
        cand = [{'task': f'T{i}', 'rep': 1, 'passed': True} for i in range(6)]
        res = rrsi.mcnemar_exact(cand, inc)
        self.assertEqual(res['candidate_only_pass'], 6)
        self.assertEqual(res['incumbent_only_pass'], 0)
        self.assertAlmostEqual(res['p_value'], 2.0 / 64.0, places=6)

        tied = rrsi.mcnemar_exact(cand[:3] + inc[3:], inc[:3] + cand[3:])
        self.assertEqual(tied['p_value'], 1.0)

        flaky_rows = [
            {'task': 'T1', 'rep': 1, 'passed': True},
            {'task': 'T1', 'rep': 2, 'passed': False},
            {'task': 'T1', 'rep': 3, 'passed': True},
            {'task': 'T2', 'rep': 1, 'passed': True},
            {'task': 'T2', 'rep': 2, 'passed': True},
            {'task': 'T2', 'rep': 3, 'passed': True},
        ]
        self.assertAlmostEqual(rrsi.pass_all_k(flaky_rows), 0.5)

    def test_target_tasks_rejects_sealed_splits_fail_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            camp = rrsi.Campaign.create(Path(tmp) / 'c', make_plan())

            def evaluate(pol, task, rep, cap, secs):
                return obs(100, passed=pol['instruction'] != 'degraded')

            camp.controls(evaluate)

            def leaky_proposer(parent, history, round_no, sibling, cap):
                return obs(10, passed=True) | {
                    'policy': {**parent, 'instruction': f'try-{round_no}-{sibling}'},
                    'hypothesis': 'attempt to target holdout',
                    'target_tasks': ['H1'],
                }

            camp.search(evaluate, leaky_proposer)
            proposals = [e for e in camp.verify() if e['kind'] == 'proposal']
            self.assertTrue(proposals)
            self.assertTrue(all(p['policy'] is None and 'dev split' in p['screen'] for p in proposals))

    def test_adias_issue_ledger_ahe_contract_and_hgm_archive(self):
        with tempfile.TemporaryDirectory() as tmp:
            camp = rrsi.Campaign.create(Path(tmp) / 'c', make_plan(rounds=2))

            def evaluate(pol, task, rep, cap, secs):
                note = pol['instruction']
                if note == 'degraded':
                    return obs(100, passed=False)
                if note == '':
                    return obs(100, passed=task in ('D1', 'D2', 'D3', 'V1', 'H1'))
                if note == 'fix-d4-regress-d2':
                    return obs(95, passed=task in ('D1', 'D3', 'D4', 'V1', 'H1'))
                if note == 'fix-d4-clean':
                    return obs(90, passed=task in ('D1', 'D2', 'D3', 'D4', 'V1', 'V2', 'H1'))
                if note == 'fix-d4-d5-clean':
                    return obs(80, passed=True)
                return obs(100, passed=task in ('D1', 'D2', 'D3'))

            def proposer(parent, history, round_no, sibling, cap):
                if round_no == 1 and sibling == 1:
                    return obs(10) | {
                        'policy': {**parent, 'instruction': 'fix-d4-regress-d2'},
                        'hypothesis': 'try fixing D4 (causes collateral regression on D2)',
                        'target_tasks': ['D4'],
                    }
                if round_no == 1 and sibling == 2:
                    return obs(10) | {
                        'policy': {**parent, 'instruction': 'fix-d4-clean'},
                        'hypothesis': 'clean fix for D4',
                        'target_tasks': ['D4'],
                    }
                if round_no == 2 and sibling == 1:
                    return obs(10) | {
                        'policy': {**parent, 'instruction': 'fix-d4-d5-clean'},
                        'hypothesis': 'fix remaining D5',
                        'target_tasks': ['D5'],
                    }
                return obs(10) | {
                    'policy': {**parent, 'handoff_at': 48000},
                    'hypothesis': 'handoff threshold probe',
                    'target_tasks': ['D5'],
                }

            camp.controls(evaluate)
            camp.search(evaluate, proposer)
            complete = camp.confirm(evaluate)
            self.assertTrue(complete['passed'])

            decisions = [e for e in camp.verify() if e['kind'] == 'decision']
            self.assertEqual(len(decisions), 2)
            r1_audit = decisions[0]['prediction_audit']
            self.assertEqual(r1_audit['1']['collateral_regressions'], ['D2'])
            self.assertFalse(r1_audit['1']['contract_met'])
            self.assertEqual(r1_audit['2']['targeted_fixed'], ['D4'])
            self.assertTrue(r1_audit['2']['contract_met'])

            ledger = camp.issue_ledger(alpha_min=2)
            self.assertEqual(set(ledger.keys()), {'D1', 'D2', 'D3', 'D4', 'D5'})
            self.assertEqual(ledger['D4']['status'], 'confirmed_fixed')
            self.assertTrue(ledger['D4']['attempted_diffs'])

            archive = camp.lineage_archive()
            winner_id = rrsi.digest(rrsi.policy({'instruction': 'fix-d4-d5-clean'}))
            self.assertIn(winner_id, archive['pareto_frontier'])
            self.assertGreaterEqual(archive['nodes'][winner_id]['clade_size'], 1)
            self.assertEqual(archive['nodes'][winner_id]['pass_all_k'], 1.0)

            holdout = camp.find('holdout')
            self.assertIn('paired_mcnemar', holdout)
            self.assertIn('pass_all_k', holdout)
            self.assertEqual(holdout['pass_all_k']['search'], 1.0)

            proj = live.projected_history(camp.dev_history())
            dec_proj = [e for e in proj if e['kind'] == 'decision']
            self.assertIn('prediction_audit', dec_proj[0])
            self.assertIn('paired_mcnemar', dec_proj[0])
            self.assertNotIn('H1', json.dumps(proj))


class ControlledABHarnessBenchmark(unittest.TestCase):
    """Paired A/B experiment comparing Linear Hill-Climbing vs. ADIAS+AHE RRSI inside Campaign."""

    def _run_arm(self, use_issue_ledger, seed):
        with tempfile.TemporaryDirectory() as tmp:
            p = make_plan(rounds=2, dev_tasks=('D1', 'D2', 'D3', 'D4', 'D5'))
            p['seed'] = seed
            camp = rrsi.Campaign.create(Path(tmp) / f'arm-{int(use_issue_ledger)}-{seed}', p)

            def evaluate(pol, task, rep, cap, secs):
                ins = pol['instruction']
                ctx = pol.get('context')
                if ins == 'degraded':
                    return obs(100, passed=False)
                if ins == '' and ctx is None:
                    return obs(100, passed=task in ('D1', 'D2', 'D3', 'V1', 'H1'))
                if ins == 'dead-end-a':
                    return obs(120, passed=task in ('D1', 'D2', 'D3', 'V1', 'H1'))
                if ins == 'collateral-trap':
                    return obs(95, passed=task in ('D2', 'D3', 'D4', 'V1', 'H1'))
                if ins == 'fix-d4' and ctx is None:
                    return obs(90, passed=task in ('D1', 'D2', 'D3', 'D4', 'V1', 'V2', 'H1'))
                if ins == 'fix-d4' and ctx == 'adaptive':
                    return obs(75, passed=True)
                return obs(110, passed=task in ('D1', 'D2', 'D3', 'V1', 'H1'))

            repeated_dead_ends = 0

            def proposer(parent, history, round_no, sibling, cap):
                nonlocal repeated_dead_ends
                if not use_issue_ledger:
                    if round_no == 1:
                        choice = 'dead-end-a' if sibling == 1 else 'collateral-trap'
                        return obs(15) | {'policy': {**parent, 'instruction': choice},
                                          'hypothesis': f'naive try {choice}'}
                    if sibling == 1:
                        repeated_dead_ends += 1
                        return obs(15) | {'policy': {**parent, 'instruction': 'dead-end-a'},
                                          'hypothesis': 'retry dead-end-a'}
                    return obs(15) | {'policy': {**parent, 'instruction': 'fix-d4'},
                                      'hypothesis': 'try fix-d4'}
                else:
                    ledger = camp.issue_ledger(alpha_min=2)
                    active = [t for t, info in sorted(ledger.items()) if info['status'] in ('active', 'regressed')]
                    tried_instructions = {
                        d['diff']['instruction'][1]
                        for info in ledger.values()
                        for d in info['attempted_diffs']
                        if 'instruction' in d['diff']
                    }
                    if round_no == 1:
                        choice = 'collateral-trap' if sibling == 1 else 'fix-d4'
                        return obs(15) | {
                            'policy': {**parent, 'instruction': choice},
                            'hypothesis': f'target active issues {active} via {choice}',
                            'target_tasks': active[:1] or ['D4'],
                        }
                    assert 'collateral-trap' in tried_instructions
                    if sibling == 1:
                        return obs(15) | {
                            'policy': {**parent, 'context': 'adaptive'},
                            'hypothesis': f'fix remaining active issue {active} via adaptive context',
                            'target_tasks': active or ['D5'],
                        }
                    return obs(15) | {
                        'policy': {**parent, 'handoff_at': 48000},
                        'hypothesis': f'test handoff_at for {active}',
                        'target_tasks': active or ['D5'],
                    }

            camp.controls(evaluate)
            camp.search(evaluate, proposer)
            complete = camp.confirm(evaluate)
            holdout = camp.find('holdout')
            return {
                'passed': complete['passed'],
                'holdout_score': holdout['scores']['search'] if holdout else 0.0,
                'holdout_pass_all_k': holdout['pass_all_k']['search'] if holdout else 0.0,
                'holdout_tokens': holdout['tokens']['search'] if holdout else None,
                'mcnemar_b': holdout['paired_mcnemar']['search_vs_baseline']['candidate_only_pass'] if holdout else 0,
                'mcnemar_c': holdout['paired_mcnemar']['search_vs_baseline']['incumbent_only_pass'] if holdout else 0,
                'repeated_dead_ends': repeated_dead_ends,
            }

    def test_adias_ahe_arm_beats_linear_baseline_across_seeds(self):
        seeds = (11, 22, 33, 44, 55)
        linear = [self._run_arm(False, s) for s in seeds]
        upgraded = [self._run_arm(True, s) for s in seeds]

        self.assertTrue(all(r['passed'] for r in upgraded))
        self.assertGreater(
            sum(r['holdout_score'] for r in upgraded),
            sum(r['holdout_score'] for r in linear),
        )
        self.assertTrue(all(r['holdout_pass_all_k'] == 1.0 for r in upgraded))
        self.assertTrue(all(r['repeated_dead_ends'] == 0 for r in upgraded))
        self.assertTrue(all(r['repeated_dead_ends'] == 1 for r in linear))
        self.assertLess(
            sum(r['holdout_tokens'] for r in upgraded),
            sum(r['holdout_tokens'] for r in linear),
        )


if __name__ == '__main__':
    unittest.main()

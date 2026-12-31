"""Deterministic seeded property and fuzz tests for Ringo's Python runtime (stdlib only).

Runs fast on every PR (`RINGO_FUZZ_ITERS` defaults to 300, `RINGO_FUZZ_SEED` defaults to 20261228).
Scale up for extended/nightly runs, e.g.:
    RINGO_FUZZ_SEED=20261228 RINGO_FUZZ_ITERS=25000 python3 -m unittest tests.test_fuzz_properties -v
"""
from __future__ import annotations

import json
import os
import random
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path[:0] = [str(ROOT / 'src'), str(ROOT)]

import context  # noqa: E402
import findings  # noqa: E402
import pipelines  # noqa: E402
import workflow  # noqa: E402
from local_worker import schemas  # noqa: E402

DEFAULT_SEED = 20261228
DEFAULT_ITERS = 300

TOKENS = [
    'a', 'Z', '0', '9', '_', '-', '.', '/', '\\', ':', ';', '"', "'", '`', '```', '~~~',
    '\n', '\r\n', '\t', ' ', '#', '##', '###', '{', '}', '[', ']', '(', ')', '<', '>',
    '@@@', '@@@ WITH', '@@@ END', 'Location:', 'Severity:', 'Problem:', '@@ -1,2 +1,3 @@',
    'diff --git a/x b/x', '../', '..\\', '%2e%2e/', '\x00', '\u00e9', '\u65e5', '\U0001f600',
]


def _seed() -> int:
    raw = os.environ.get('RINGO_FUZZ_SEED')
    try:
        return int(raw) if raw else DEFAULT_SEED
    except ValueError:
        return DEFAULT_SEED


def _iters(scale: int = 1) -> int:
    raw = os.environ.get('RINGO_FUZZ_ITERS')
    try:
        base = int(raw) if raw else DEFAULT_ITERS
    except ValueError:
        base = DEFAULT_ITERS
    return max(1, min(1_000_000, base)) * scale


def _rand_text(rng: random.Random, max_tokens: int = 24) -> str:
    n = rng.randint(0, max_tokens)
    return ''.join(rng.choice(TOKENS) for _ in range(n))


def _rand_json_val(rng: random.Random, depth: int = 2):
    if depth <= 0:
        return rng.choice([None, True, False, rng.randint(-1000, 1000), _rand_text(rng, 4)])
    kind = rng.randint(0, 5)
    if kind <= 2:
        return rng.choice([None, True, False, rng.randint(-1000, 1000), _rand_text(rng, 4)])
    if kind == 3:
        return [_rand_json_val(rng, depth - 1) for _ in range(rng.randint(0, 4))]
    return {_rand_text(rng, 3): _rand_json_val(rng, depth - 1) for _ in range(rng.randint(0, 4))}


class PythonFuzzPropertiesTest(unittest.TestCase):
    def test_findings_parse_invariants(self):
        seed = _seed()
        rng = random.Random(seed ^ 0x11)
        for case in range(_iters()):
            text = _rand_text(rng, 40)
            result = findings.parse(text)
            self.assertIsInstance(result, list, f'seed={seed} case={case}')
            for item in result:
                self.assertIn('file', item, f'seed={seed} case={case}')
                self.assertIn('start_line', item, f'seed={seed} case={case}')
                self.assertIn('end_line', item, f'seed={seed} case={case}')
                self.assertIn('message', item, f'seed={seed} case={case}')
                self.assertIn('finding', item, f'seed={seed} case={case}')
                self.assertLessEqual(len(item['message']), findings.MESSAGE, f'seed={seed} case={case}')

    def test_pipeline_fence_spans_and_validate_fail_closed(self):
        seed = _seed()
        rng = random.Random(seed ^ 0x22)
        with tempfile.TemporaryDirectory(prefix='ringo-fuzz-pipe-') as td:
            prompts = Path(td)
            for case in range(_iters()):
                text = _rand_text(rng, 36)
                spans = pipelines._fence_spans(text)
                prev_end = 0
                for start, body_start, body_end, end, closed in spans:
                    self.assertTrue(0 <= prev_end <= start <= body_start <= body_end <= end <= len(text),
                                    f'seed={seed} case={case}: invalid span {(start, body_start, body_end, end)}')
                    self.assertIsInstance(closed, bool)
                    prev_end = end

                bad_plan = _rand_json_val(rng, 2)
                if isinstance(bad_plan, dict):
                    # Mutated random dicts without real prompt files must always raise ValueError.
                    with self.assertRaises(ValueError, msg=f'seed={seed} case={case} accepted {bad_plan!r}'):
                        pipelines.validate(bad_plan, prompts)

    def test_workflow_bounded_excerpt_and_parsers(self):
        seed = _seed()
        rng = random.Random(seed ^ 0x33)
        for case in range(_iters()):
            text = _rand_text(rng, 50)
            failure = _rand_text(rng, 8)
            budget = rng.randint(0, 128)
            excerpt = workflow._bounded_excerpt(text, failure, budget)
            encoded = excerpt.encode('utf-8')
            if len(text.encode('utf-8')) <= budget:
                self.assertEqual(excerpt, text, f'seed={seed} case={case} budget={budget}')
            elif len(failure.encode('utf-8')) <= budget:
                self.assertLessEqual(len(encoded), budget, f'seed={seed} case={case} budget={budget}')
            else:
                self.assertEqual(excerpt, failure, f'seed={seed} case={case}')

            # parse_text_reply and parse_plan either return structured output or raise ValueError.
            try:
                reply = workflow.parse_text_reply(text)
                self.assertIsInstance(reply, dict)
            except ValueError:
                pass

            try:
                workflow.parse_plan(text, {'files': ['a.py']}, 2)
            except (ValueError, KeyError, TypeError):
                pass

    def test_context_pure_helpers_invariants(self):
        seed = _seed()
        rng = random.Random(seed ^ 0x44)
        for case in range(_iters()):
            row = _rand_text(rng, 30) * rng.randint(1, 20)
            cut = context.cut_line(row)
            if len(row) <= context.LONG_LINE:
                self.assertEqual(cut, row, f'seed={seed} case={case}')
            else:
                self.assertTrue(cut.endswith('more characters cut]'), f'seed={seed} case={case}')
                self.assertIn(row[:context.LONG_LINE], cut, f'seed={seed} case={case}')

            spans = []
            for _ in range(rng.randint(0, 12)):
                a = rng.randint(0, 100)
                b = a + rng.randint(0, 20)
                spans.append((a, b))
            merged = context.merge_spans(spans)
            for idx, (a, b) in enumerate(merged):
                self.assertLessEqual(a, b, f'seed={seed} case={case}')
                if idx > 0:
                    self.assertGreater(a, merged[idx - 1][1] + 1, f'seed={seed} case={case}')

            diff_text = _rand_text(rng, 30)
            added, removed = context.change_counts(diff_text)
            self.assertGreaterEqual(added, 0, f'seed={seed} case={case}')
            self.assertGreaterEqual(removed, 0, f'seed={seed} case={case}')
            context.hunks(None, None, None, None, None, text=diff_text)
            context.text_symbols([], diff_text.splitlines())

    def test_local_worker_schemas_fail_closed(self):
        seed = _seed()
        rng = random.Random(seed ^ 0x55)
        for case in range(_iters()):
            candidate = _rand_text(rng, 10)
            try:
                safe = schemas.safe_relative_path(candidate, 'path')
                self.assertFalse(safe.startswith('/'), f'seed={seed} case={case}: absolute path {safe!r}')
                self.assertNotIn('\\', safe, f'seed={seed} case={case}: backslash in {safe!r}')
                self.assertNotIn('\x00', safe, f'seed={seed} case={case}: NUL in {safe!r}')
                self.assertNotIn('..', safe.split('/'), f'seed={seed} case={case}: traversal in {safe!r}')
            except schemas.SchemaError:
                pass

            raw_json = _rand_text(rng, 16)
            try:
                schemas.strict_json_loads(raw_json)
            except (schemas.SchemaError, json.JSONDecodeError, ValueError):
                pass

            bad_obj = _rand_json_val(rng, 2)
            for cls in (schemas.FileSlice, schemas.CheckSpec, schemas.Assignment, schemas.Result):
                with self.assertRaises(schemas.SchemaError, msg=f'seed={seed} case={case} cls={cls.__name__}'):
                    cls.from_dict(bad_obj)


if __name__ == '__main__':
    unittest.main()

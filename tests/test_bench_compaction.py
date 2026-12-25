"""Regression tests for scripts/bench_compaction.py."""

from __future__ import annotations

import importlib.util
import io
import json
import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BENCH_PATH = ROOT / "scripts" / "bench_compaction.py"

_spec = importlib.util.spec_from_file_location("bench_compaction", BENCH_PATH)
assert _spec is not None and _spec.loader is not None
bench = importlib.util.module_from_spec(_spec)
sys.modules["bench_compaction"] = bench
_spec.loader.exec_module(bench)


class BenchCompactionTests(unittest.TestCase):
    def test_offline_benchmark_spans_three_compactions_and_scores_all_arms(self) -> None:
        report = bench.run_offline_benchmark(budget_bytes=2600)
        self.assertEqual(report["mode"], "offline")
        self.assertEqual(report["compaction_boundaries"], 3)
        self.assertEqual(set(report["arms"].keys()), {"age_cut", "select_record", "epoch_brief"})

        age = report["arms"]["age_cut"]["summary"]
        sel = report["arms"]["select_record"]["summary"]
        brief = report["arms"]["epoch_brief"]["summary"]

        # Every arm must maintain 100% verbatim archive line-range pointer precision.
        for name, summary in (("age_cut", age), ("select_record", sel), ("epoch_brief", brief)):
            self.assertEqual(summary["avg_archive_pointer_precision"], 1.0, f"{name} pointer drift")

        # Under a tight budget (2600B), select_record and epoch_brief must beat age_cut on
        # constraint recall and dead-end retention, and epoch_brief must resolve superseded rules.
        self.assertGreater(sel["avg_constraint_recall"], age["avg_constraint_recall"])
        self.assertGreater(sel["avg_dead_end_retention"], age["avg_dead_end_retention"])
        self.assertEqual(brief["avg_constraint_recall"], 1.0)
        self.assertEqual(brief["avg_dead_end_retention"], 1.0)
        self.assertEqual(brief["avg_superseded_resolution"], 1.0)
        self.assertGreater(brief["avg_composite_score"], sel["avg_composite_score"])
        self.assertGreater(sel["avg_composite_score"], age["avg_composite_score"])

    def test_archive_pointer_verifier_catches_drifted_line_ranges(self) -> None:
        scenario = bench.build_default_scenario()
        turns = scenario.turns[:6]
        archive = bench.build_archive(turns)
        s1, e1 = archive.ranges[1]
        ok_text = f"archive (record.md): #1 lines {s1}-{e1}"
        bad_text = f"archive (record.md): #1 lines {s1 + 2}-{e1 + 2}"
        self.assertEqual(bench.verify_archive_pointers(ok_text, turns, archive), (1.0, 1, 1))
        self.assertEqual(bench.verify_archive_pointers(bad_text, turns, archive), (0.0, 0, 1))

    def test_live_mode_strictly_refuses_without_positive_budget(self) -> None:
        for bad_args in (["--live"], ["--live", "--budget-usd", "0"], ["--live", "--budget-usd", "-1"]):
            err = io.StringIO()
            with redirect_stderr(err):
                code = bench.main(bad_args)
            self.assertEqual(code, 2, f"expected exit 2 for {bad_args}")
            self.assertIn("--budget-usd", err.getvalue())

    def test_cli_json_and_gates_pass_offline(self) -> None:
        out = io.StringIO()
        with redirect_stdout(out):
            code = bench.main([
                "--json",
                "--budget-bytes", "2600",
                "--min-constraint-recall", "1.0",
                "--min-dead-end-retention", "1.0",
                "--min-archive-precision", "1.0",
            ])
        self.assertEqual(code, 0)
        payload = json.loads(out.getvalue())
        self.assertEqual(payload["arms"]["epoch_brief"]["summary"]["avg_composite_score"], 1.0)


if __name__ == "__main__":
    unittest.main()

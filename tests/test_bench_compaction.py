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

    def test_epoch_brief_generic_multi_supersession(self) -> None:
        """Verify zero hardcoded IDs/strings using an independent 2-supersession scenario."""
        turns = [
            bench.Turn(
                1, 1, "owner", "#1 · the owner to claude",
                "Always enforce TLS 1.3 at the ingress gateway. "
                "Use JWT tokens for internal service auth. "
                "Use RabbitMQ for async job queues.",
                constraint_id="TLS",
            ),
            bench.Turn(
                2, 1, "claude", "#2 · claude reply",
                "Implemented initial ingress config and service scaffolding.",
            ),
            bench.Turn(
                3, 2, "owner", "#3 · the owner to claude",
                "Change of plan: switch internal service auth from JWT tokens to mTLS; drop JWT tokens.",
                constraint_id="AUTH_MTLS",
                supersedes="AUTH_JWT",
            ),
            bench.Turn(
                4, 2, "owner", "#4 · the owner to claude",
                "Replace async job queues from RabbitMQ with NATS JetStream; drop RabbitMQ.",
                constraint_id="QUEUE_NATS",
                supersedes="QUEUE_RMQ",
            ),
        ]
        constraints = [
            bench.ExpectedItem("TLS", "TLS 1.3", introduced_epoch=1),
            bench.ExpectedItem(
                "AUTH_JWT", "Use JWT tokens", introduced_epoch=1,
                superseded_in_epoch=2, superseded_by_needle="mTLS",
            ),
            bench.ExpectedItem(
                "QUEUE_RMQ", "Use RabbitMQ", introduced_epoch=1,
                superseded_in_epoch=2, superseded_by_needle="NATS JetStream",
            ),
        ]
        scenario = bench.CompactionScenario(
            name="custom_two_supersessions",
            turns=turns,
            compaction_after_turns=(2, 4),
            constraints=constraints,
            dead_ends=[],
        )
        archive = bench.build_archive(turns)
        handoff = bench.render_epoch_brief(turns, archive, budget_bytes=4096)
        scored = bench.score_handoff(handoff, turns, archive, scenario, boundary_epoch=2)
        self.assertIn("TLS 1.3", handoff)
        self.assertIn("[superseded]", handoff)
        self.assertEqual(scored["active_constraint_recall"], 1.0)
        self.assertEqual(scored["superseded_resolution_rate"], 1.0)

    def test_score_handoff_tombstone_does_not_mask_leaked_constraint(self) -> None:
        """One [superseded] line must NOT hide a second superseded constraint left active."""
        turns = [
            bench.Turn(1, 1, "owner", "#1 · the owner to claude", "Use JWT tokens. Use RabbitMQ."),
        ]
        constraints = [
            bench.ExpectedItem(
                "AUTH_JWT", "Use JWT tokens", introduced_epoch=1,
                superseded_in_epoch=2, superseded_by_needle="mTLS",
            ),
            bench.ExpectedItem(
                "QUEUE_RMQ", "Use RabbitMQ", introduced_epoch=1,
                superseded_in_epoch=2, superseded_by_needle="NATS JetStream",
            ),
        ]
        scenario = bench.CompactionScenario(
            name="tombstone_mask_check",
            turns=turns,
            compaction_after_turns=(1,),
            constraints=constraints,
            dead_ends=[],
        )
        archive = bench.build_archive(turns)
        handoff = (
            "### Active Constraints\n"
            "- (#3): Switch internal service auth to mTLS.\n"
            "- (#1): Use RabbitMQ for async job queues.\n"
            "- (#4): Add NATS JetStream worker.\n\n"
            "### Superseded Decisions\n"
            "- [superseded] Use JWT tokens for internal service auth. (replaced by #3)\n"
        )
        scored = bench.score_handoff(handoff, turns, archive, scenario, boundary_epoch=2)
        self.assertEqual(scored["superseded_resolution_rate"], 0.5)

    def test_all_arms_strictly_respect_budget_bytes(self) -> None:
        """All 3 arms must stay <= budget_bytes even at tight budgets without corrupting pointers."""
        scenario = bench.build_default_scenario()
        turns = scenario.turns[:18]
        archive = bench.build_archive(turns)
        for budget in (2600, 1600, 1200, 800):
            for arm_name, renderer in bench.STRATEGIES.items():
                handoff = renderer(turns, archive, budget_bytes=budget)
                actual = len(handoff.encode("utf-8"))
                self.assertLessEqual(actual, budget, f"{arm_name} exceeded {budget}B: {actual}B")
                precision, _exact, total = bench.verify_archive_pointers(handoff, turns, archive)
                if total > 0:
                    self.assertEqual(precision, 1.0, f"{arm_name} broke archive pointers at {budget}B")

    def _brief(self, *bodies: str, **links: dict) -> str:
        """The epoch brief of one owner turn per body; `links` sets fields of a turn (`t2={"supersedes": "X"}`)."""
        turns = [
            bench.Turn(n, n, "owner", f"#{n} · the owner to claude", body, **links.get(f"t{n}", {}))
            for n, body in enumerate(bodies, start=1)
        ]
        return bench.render_epoch_brief(turns, bench.build_archive(turns), budget_bytes=8000)

    def _superseded(self, brief: str) -> list[str]:
        return [line for line in brief.splitlines() if line.startswith("- [superseded]")]

    def test_dropping_one_thing_keeps_a_rule_on_the_same_topic(self) -> None:
        for rule, later in (
            ("Never modify api/auth.py middleware. All api/auth.py endpoints must validate JWT tokens.",
             "Drop the debug log line from api/auth.py middleware."),
            ("Never use SQLite in the api server.", "Drop SQLite from the api server."),
            ("Signed commits are always required.", "The VPN is no longer required."),
            ("Always use Redis for session storage.", "Do not drop Redis."),
            ("Always use Redis for session storage.", "Never replace Redis with Memcached."),
            ("Always use Redis for session storage.", "You must not ever remove Redis."),
            ("Always use Redis for session storage.", "Drop Redis from the job queue."),
        ):
            self.assertEqual(self._superseded(self._brief(rule, later)), [], later)
        lifted = self._brief(
            "Never push to main on Friday.", "You may push to main on Friday now.",
            t1={"constraint_id": "FRIDAY"}, t2={"supersedes": "FRIDAY"},
        )
        self.assertIn("replaced by #2", self._superseded(lifted)[0])

    def test_a_retired_rule_is_not_given_again_in_the_newest_turns(self) -> None:
        brief = self._brief(
            "Use Redis.", "Replace Redis with Memcached.", t1={"constraint_id": "CACHE"}, t2={"supersedes": "CACHE"},
        )
        self.assertEqual([line for line in brief.splitlines() if "Use Redis." in line], self._superseded(brief))
        self.assertEqual(len(self._superseded(brief)), 1)
        self.assertIn("archive (record.md): #1 lines 1-2", brief)

    def test_a_replacement_can_be_replaced_in_turn(self) -> None:
        brief = self._brief(
            "Use JWT tokens for service auth.",
            "Switch service auth from JWT tokens to mTLS; drop JWT tokens.",
            "Switch service auth from mTLS to SPIFFE; drop mTLS.",
            "Again: drop JWT tokens.",
        )
        gone = self._superseded(brief)
        self.assertEqual(len(gone), 2, gone)
        self.assertRegex(gone[0], r"#1 .* replaced by #2")
        self.assertRegex(gone[1], r"#2 .* replaced by #3")

    def test_an_explicit_link_retires_its_target_and_no_other_sentence_does(self) -> None:
        brief = self._brief(
            "Use Redis for the session cache.",
            "The session cache lives in memory. Redis stays for the job queue cache.",
            t1={"constraint_id": "CACHE"}, t2={"supersedes": "CACHE"},
        )
        self.assertRegex(self._superseded(brief)[0], r"#1 .* replaced by #2")
        # no word of a rule in it, and still not left out; and its link says nothing of turns it does not name
        kept = self._brief(
            "Use Redis for the session cache.", "The session cache lives in memory.", t2={"supersedes": "OTHER"},
        )
        self.assertEqual(self._superseded(kept), [])
        self.assertIn("- #2 (lines 4-5): The session cache lives in memory.", kept)

    def test_a_dead_end_is_one_line(self) -> None:
        turn = bench.Turn(1, 1, "codex", "#1 · codex", "Tried a lock\nthat deadlocked. Reverted\nit. More.", ended_badly=True)
        archive = bench.build_archive([turn])
        want = "Tried a lock that deadlocked. Reverted it."
        self.assertIn(f"- #1 (lines 1-4): {want}\n", bench.render_epoch_brief([turn], archive, 4096))
        # select_record gives the newest turn whole, so the dead end is an earlier one
        turns = [turn, bench.Turn(2, 1, "claude", "#2 · claude", "Done.")]
        picked = bench.render_select_record(turns, bench.build_archive(turns), 4096)
        self.assertIn(f"[dead-end] #1 · codex (lines 1-4): {want}\n", picked)

    def test_what_is_listed_as_superseded_does_not_count_as_kept(self) -> None:
        turns = [bench.Turn(1, 1, "owner", "#1 · the owner to claude", "Never push. It deadlocked.")]
        archive = bench.build_archive(turns)
        scenario = bench.CompactionScenario(
            name="misfiled", turns=turns, compaction_after_turns=(1,),
            constraints=[bench.ExpectedItem("PUSH", "Never push", introduced_epoch=1)],
            dead_ends=[bench.ExpectedItem("LOCK", "deadlocked", introduced_epoch=1)],
        )

        def score(handoff: str) -> tuple[float, float]:
            scored = bench.score_handoff(handoff, turns, archive, scenario, boundary_epoch=1)
            return scored["active_constraint_recall"], scored["dead_end_retention"]

        misfiled = "### Superseded Decisions\n- [superseded] #1: Never push.\n- It deadlocked.\n"
        self.assertEqual(score(misfiled), (0.0, 0.0))
        # the newest turns follow the last section with no heading of their own
        self.assertEqual(score(misfiled + "\n\n#1 · the owner to claude: Never push. It deadlocked.\n"), (1.0, 1.0))

    def test_no_arm_is_credited_where_there_is_nothing_to_supersede(self) -> None:
        age = bench.run_offline_benchmark()["arms"]["age_cut"]
        self.assertIsNone(age["boundaries"][0]["superseded_resolution_rate"])
        self.assertEqual(age["summary"]["avg_superseded_resolution"], 0.0)

    def test_the_gates_on_epoch_brief_need_that_arm(self) -> None:
        for gate in ("--min-constraint-recall", "--min-dead-end-retention"):
            err = io.StringIO()
            with redirect_stderr(err):
                self.assertEqual(bench.main(["--arms", "select_record", gate, "0"]), 2)
            self.assertIn("add it to --arms", err.getvalue())
        with redirect_stdout(io.StringIO()):
            self.assertEqual(bench.main(["--arms", "select_record", "--min-archive-precision", "1"]), 0)

    def test_a_handoff_without_pointers_fails_the_pointer_gate(self) -> None:
        turns = bench.build_default_scenario().turns[:2]
        self.assertEqual(bench.verify_archive_pointers("no pointers", turns, bench.build_archive(turns)), (0.0, 0, 0))


if __name__ == "__main__":
    unittest.main()

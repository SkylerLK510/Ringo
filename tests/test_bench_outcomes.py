import json
import tempfile
import unittest
from pathlib import Path

from scripts.bench_outcomes import CLAUDE_TOOLS, compare, cost, load_run


class Outcomes(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.rows = [dict(provider="p", model_id="m", task="private", repeat=i, arm=arm)
                     for i in range(2) for arm in ("additive", "strict")]
        plan = dict(inputs={"private": {"access": "read"}}, rows=self.rows)
        (self.root / "plan.json").write_text(json.dumps(plan))
        for i, row in enumerate(self.rows):
            self.save(i, dict(row, done=True, model="m", verified=i != 1, tokens=15, denied=int(i == 1)))

    def save(self, i, row):
        (self.root / f"{i}.json").write_text(json.dumps(row))

    def report(self):
        return compare(load_run(self.root), "additive", "strict")[0]

    def test_include_failed_work_without_exposing_tasks(self):
        result = self.report()
        self.assertNotIn("private", json.dumps(result))
        self.assertEqual(result["losses"], 1)
        self.assertEqual(result["arms"]["strict"]["tokens_per_pass"], 30)
        self.assertEqual(result["arms"]["strict"]["denied_turns"], 1)
        self.assertNotIn("calls", result["arms"]["strict"])

    def test_missing_and_substituted(self):
        (self.root / "0.json").unlink()
        self.save(2, dict(self.rows[2], done=True, verified=True, model="other"))
        result = self.report()
        self.assertEqual(result["incomplete"], 2)
        self.assertNotIn("tokens_per_pass", result["arms"]["strict"])

    def test_truncated_or_wrong_offer(self):
        (self.root / "0.json").write_text("{")
        self.save(2, dict(self.rows[2], done=True, verified=True, model="m", offered="baseline"))
        self.assertEqual(self.report()["incomplete"], 2)

    def test_reordered_rows(self):
        self.save(0, self.rows[1])
        with self.assertRaises(ValueError):
            self.report()

    def test_only_actual_attempts_count_even_when_provider_lists_tools(self):
        events = [{"type": "system", "tools": ["mcp__ringo_work__do"]},
                  {"method": "item/started", "params": {"item": {"type": "commandExecution"}}},
                  {"method": "item/started", "params": {"item": {"type": "mcpToolCall",
                                                                "server": "ringo_work", "tool": "do"}}}]
        path = self.root / "0/state/shell/session/jobs/1/events.jsonl"
        path.parent.mkdir(parents=True)
        path.write_text(json.dumps(events[0]))
        self.assertEqual(self.report()["arms"]["additive"]["observed_do_turns"], 0)
        path.write_text("\n".join(map(json.dumps, events)))
        self.assertEqual(self.report()["arms"]["additive"]["mixed_turns"], 1)
        blocks = [dict(type="tool_use", name=name) for name in ("Bash", "mcp__ringo_work__do")]
        path.write_text(json.dumps(dict(type="assistant", message=dict(content=blocks))))
        self.assertEqual(self.report()["arms"]["additive"]["mixed_turns"], 1)

    def test_cost_counts_helpers_and_is_left_out_when_unknown(self):
        used = dict(provider="codex", model="gpt-6.1-sol", input=1_000_000, cache_read=0, cache_write=0, output=0)
        self.assertEqual(cost(used), ("codex_credits", 50))
        helped = dict(used, usage=[used, dict(used, input=0, cache_read=1_000_000)])
        self.assertEqual(cost(helped), ("codex_credits", 52.5))
        self.assertIsNone(cost(dict(used, model="unpriced")))
        self.assertIsNone(cost(dict(used, input=0)))
        claude = dict(used, provider="claude", model="claude-opus-5-5")
        self.assertIsNone(cost(dict(used, usage=[used, claude])))
        # Claude's own subagents and helper calls may run on a model that is not the turn's.
        for models, known in ((["claude-sonnet-5-6"], True), ([], False),
                              (["claude-haiku-5-5", "claude-sonnet-5-6"], False)):
            turn = dict(claude, model="claude-sonnet-5-6", usage_models=models)
            self.assertEqual(cost(turn) is not None, known)

    def events(self, *events):
        path = self.root / "0/state/shell/session/jobs/1/events.jsonl"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("\n".join(map(json.dumps, events)))
        return self.report()["arms"]["additive"]

    def used(self, name, **event):
        return dict(type="assistant", message=dict(content=[dict(type="tool_use", name=name)]), **event)

    def test_a_subagents_tools_are_not_the_main_turns(self):
        arm = self.events(self.used("Bash", parent_tool_use_id="toolu_1"),
                          self.used("mcp__ringo_work__do", parent_tool_use_id="toolu_1"))
        self.assertEqual((arm["observed_native_turns"], arm["observed_do_turns"]), (0, 0))
        arm = self.events(self.used("Bash", parent_tool_use_id=None))
        self.assertEqual(arm["observed_native_turns"], 1)

    def test_every_claude_file_tool_counts_as_native(self):
        self.assertLessEqual({"MultiEdit", "NotebookEdit", "NotebookRead"}, set(CLAUDE_TOOLS))
        for name in CLAUDE_TOOLS:
            with self.subTest(name=name):
                self.assertEqual(self.events(self.used(name))["observed_native_turns"], 1)
        self.assertEqual(self.events(self.used("WebSearch"))["observed_native_turns"], 0)

    def test_a_record_that_is_not_an_object_is_incomplete(self):
        for text in ("null", "[]", "3", "{}", '{"done": false}'):
            with self.subTest(text=text):
                (self.root / "0.json").write_text(text)
                self.assertEqual(self.report()["incomplete"], 1)

    def test_files_are_read_as_utf8(self):
        (self.root / "0.json").write_bytes(
            json.dumps(dict(self.rows[0], done=True, model="m", verified=True, denied=0, tokens=15,
                            status="fertig – ü"), ensure_ascii=False).encode())
        self.assertEqual(self.report()["incomplete"], 0)

    def test_do_calls_that_are_not_a_count_are_no_evidence(self):
        for value, seen in ((None, 0), (True, 0), (0, 0), (2, 1)):
            with self.subTest(value=value):
                self.save(0, dict(self.rows[0], done=True, model="m", verified=True, denied=0, do_calls=value))
                self.assertEqual(self.report()["arms"]["additive"]["observed_do_turns"], seen)

    def test_unknown_denials_are_left_out(self):
        for row in ({}, {"denied": None}, {"denied": True}):
            with self.subTest(row=row):
                self.save(0, dict(self.rows[0], done=True, model="m", verified=True, **row))
                result = self.report()
                self.assertEqual(result["incomplete"], 0)
                self.assertNotIn("denied_turns", result["arms"]["additive"])
                self.assertEqual(result["arms"]["strict"]["denied_turns"], 1)

    def test_flags_and_infinite_values_are_not_totals(self):
        for value in (True, float("inf"), float("nan"), 10 ** 400, "15", None):
            with self.subTest(value=value):
                self.save(0, dict(self.rows[0], done=True, model="m", verified=True, denied=0,
                                  tokens=value, seconds=value, calls=value))
                self.assertFalse({"tokens", "seconds", "calls"} & set(self.report()["arms"]["additive"]))

    def test_a_total_too_large_to_write_is_left_out(self):
        for i in (0, 2):
            self.save(i, dict(self.rows[i], done=True, model="m", verified=True, denied=0, tokens=1e308))
        arms = self.report()["arms"]
        self.assertNotIn("tokens", arms["additive"])
        self.assertEqual(arms["strict"]["tokens"], 30)

    def test_no_complete_pair_says_nothing_of_denials(self):
        for i in (0, 2):
            (self.root / f"{i}.json").unlink()
        result = self.report()
        self.assertEqual(result["paired"], 0)
        self.assertNotIn("denied_turns", result["arms"]["strict"])

    def test_claudes_usage_count_is_not_taken_for_the_main_turn(self):
        path = self.root / "plan.json"
        for provider, seen in (("claude", 0), ("codex", 1)):
            rows = [dict(row, provider=provider) for row in self.rows]
            path.write_text(json.dumps(dict(inputs={"private": {"access": "read"}}, rows=rows)))
            for i, row in enumerate(rows):
                self.save(i, dict(row, done=True, model="m", verified=True, denied=0, do_calls=int(i == 0)))
            with self.subTest(provider=provider):
                arm = self.events(self.used("Bash"), self.used("mcp__ringo_work__do", parent_tool_use_id="toolu_1"))
                self.assertEqual((arm["observed_do_turns"], arm["mixed_turns"]), (seen, seen))

    def test_a_plan_without_a_tasks_access_does_not_name_it(self):
        for inputs in ({}, {"private": None}, {"private": {}}):
            with self.subTest(inputs=inputs):
                (self.root / "plan.json").write_text(json.dumps(dict(inputs=inputs, rows=self.rows)))
                with self.assertRaisesRegex(ValueError, "no access for turn 0") as raised:
                    self.report()
                self.assertNotIn("private", str(raised.exception))
                self.assertIsNone(raised.exception.__context__)

    def test_says_why_a_pair_is_not_confirmed(self):
        self.assertEqual(self.report()["offer_unconfirmed"], 2)
        for i in (0, 1):
            self.save(i, dict(self.rows[i], done=True, model="m", verified=True, denied=0, offered=self.rows[i]["arm"]))
        self.save(3, dict(self.rows[3], timeout=True))
        result = self.report()
        self.assertEqual((result["offer_unconfirmed"], result["incomplete"]), (0, 1))
        self.assertEqual(result["timeouts"], {"additive": 0, "strict": 1})

    def test_unknown_tokens(self):
        self.save(0, dict(self.rows[0], done=True, model="m", verified=False, tokens=0, denied=0))
        self.assertNotIn("tokens", self.report()["arms"]["additive"])

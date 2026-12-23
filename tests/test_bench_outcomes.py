import json
import tempfile
import unittest
from pathlib import Path

from scripts.bench_outcomes import compare, load_run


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

    def test_unknown_tokens(self):
        self.save(0, dict(self.rows[0], done=True, model="m", verified=False, tokens=0, denied=0))
        self.assertNotIn("tokens", self.report()["arms"]["additive"])

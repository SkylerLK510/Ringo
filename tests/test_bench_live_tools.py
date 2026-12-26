import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts import bench_live_tools as bench
from scripts.bench_outcomes import compare, load_run


class LiveTools(unittest.TestCase):
    def test_opening_cache_uses_complete_matched_pairs_and_keeps_zero(self):
        rows = [dict(provider="claude", arm=arm, task="x", repeat=i, model_id="m",
                     model="m", verified=True, denied=0, opening_cache=dict(read=100, write=5))
                for i in range(5) for arm in ("baseline", "choice")]
        rows[1]["opening_cache"] = dict(read=0, write=105)
        rows[2].pop("opening_cache")
        rows[5]["opening_cache"] = dict(read=False, write=7)
        rows[7]["model"] = "fallback"
        result = bench.summarize(rows)["claude/choice"]["opening_cache"]
        self.assertEqual((result["measured_pairs"], result["unknown_pairs"]), (2, 2))
        self.assertEqual(result["one_sided_reuse"], 1)
        self.assertEqual(result["both_reused_pairs"], 1)
        self.assertEqual(result["median_write_delta_when_both_reused"], 0)
        missing = bench.opening_cache([(rows[0], rows[1])], "baseline", "choice")
        self.assertIsNone(missing["median_write_delta_when_both_reused"])
        rows[9]["opening_cache"]["write"] = 8
        self.assertEqual(bench.summarize(rows)["claude/choice"]["opening_cache"]
                         ["median_write_delta_when_both_reused"], 3)
        self.assertEqual(result["choice"], dict(read=100, write=110, zero_read=1))
        self.assertEqual(result["baseline"], dict(read=200, write=10, zero_read=0))
        self.assertEqual(bench.opening_cache([], "baseline", "choice"), dict(measured_pairs=0, unknown_pairs=0))

    def test_exact_turn_budget_and_rotation(self):
        suite = dict(tasks=["x", "y"], models={"claude": "a", "codex": "b"})
        arms = list(bench.MODES)
        rows = list(bench.schedule(suite, arms, len(arms), 5))
        self.assertEqual(len(rows), len(suite["tasks"]) * len(suite["models"]) * len(arms) * len(arms))
        self.assertEqual(rows, list(bench.schedule(suite, arms, len(arms), 5)))
        for provider in suite["models"]:
            for task in suite["tasks"]:
                orders = [r["arm"] for r in rows if r["provider"] == provider and r["task"] == task]
                self.assertEqual(set(orders[::len(arms)]), set(arms))

    def test_compare_only_matched_pairs(self):
        rows = []
        for i in range(4):
            for arm in ("baseline", "strict"):
                rows.append(dict(provider="codex", arm=arm, task="x", repeat=i, model="m", model_id="m",
                                 verified=(i == 0) == (arm == "strict"), tokens=10, denied=0))
        rows[-1]["model"] = "other"
        del rows[-3]["verified"]
        rows[0]["tokens"] = 0
        result = bench.summarize(rows)["codex/strict"]
        self.assertEqual((result["planned"], result["graded"]), (4, 2))
        self.assertEqual((result["wins"], result["losses"]), (1, 1))
        self.assertNotIn("tokens", result["baseline"])

    def test_cost_charges_failures_and_requires_complete_usage(self):
        row = dict(provider="claude", model="claude-sonnet-5-6", verified=True,
                   usage_models=["claude-sonnet-5-6"], input=1, cache_read=20, cache_write=2, output=1, tokens=24)
        failed = dict(row, verified=False)
        cost = bench.cost_per_pass([row, failed])
        self.assertEqual(cost["tokens_per_pass"], 48)
        self.assertEqual(cost["weighted_per_pass"], 22)
        self.assertIsNone(bench.cost_per_pass([failed])["tokens_per_pass"])
        for change in (dict(tokens=0), dict(tokens=25), dict(model="unknown"), dict(output=None),
                       dict(usage_models=[]), dict(usage_models=["claude-haiku-5-5", "claude-sonnet-5-6"])):
            self.assertIsNone(bench.cost_per_pass([dict(row, **change)])["weighted_per_pass"])
        codex = dict(row, provider="codex", model="gpt-6-astra")
        self.assertEqual(bench.cost_per_pass([codex])["weighted_per_pass"], 0.0025)
        for model, known in (("gpt-6-astra", True), ("gpt-6-sol", False)):
            helped = dict(codex, usage=[dict(provider="codex", model="gpt-6-astra"), dict(provider="codex", model=model)])
            self.assertEqual(bench.cost_per_pass([helped])["weighted_per_pass"] is not None, known)

    def test_usage_models_names_every_model_a_turn_used(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "shell/s/jobs/1/events.jsonl"
            path.parent.mkdir(parents=True)
            self.assertEqual(bench.usage_models(Path(tmp)), [])
            path.write_text("\n".join([
                '{"type":"assistant","message":{"content":"modelUsage"}}', '{"type":"result","modelUsage":',
                json.dumps(dict(type="result", modelUsage={"a": {}, "earlier": {}},
                                model_usage_since_last_result={"a": {}, "b": {}}))]))
            self.assertEqual(bench.usage_models(Path(tmp)), ["a", "b"])
            helper = path.parents[1] / "2/events.jsonl"
            helper.parent.mkdir()
            helper.write_text(json.dumps(dict(type="result", modelUsage={"c": {}})))
            self.assertEqual(bench.usage_models(Path(tmp)), ["a", "b", "c"])

    def test_cost_is_withheld_from_an_incomplete_comparison(self):
        rows = [dict(provider="codex", arm=arm, task="x", repeat=i, model_id="m", model="m",
                     verified=True, denied=0, tokens=10) for i in range(2) for arm in ("baseline", "choice")]
        complete = bench.summarize(rows)["codex/choice"]
        self.assertEqual(complete["choice"]["cost"]["tokens_per_pass"], 10)
        del rows[0]["verified"]
        partial = bench.summarize(rows)["codex/choice"]
        self.assertEqual(partial["graded"], 1)
        self.assertNotIn("cost", partial["baseline"])
        self.assertNotIn("cost", partial["choice"])

    def test_same_substitution_in_both_arms_is_incomplete(self):
        rows = [dict(provider="codex", arm=arm, task="x", repeat=0, model_id="m",
                     model="fallback", verified=True, denied=0) for arm in ("baseline", "strict")]
        self.assertEqual(bench.summarize(rows)["codex/strict"]["incomplete"], 1)

    def test_choice_pairs_directly_with_additive(self):
        rows = [dict(provider="codex", arm=arm, task="x", repeat=i, model_id="m",
                     model="m", verified=arm == "choice", denied=0)
                for i in range(2) for arm in ("baseline", "additive", "choice")]
        del rows[1]["verified"]
        result = bench.summarize(rows)["codex/choice-vs-additive"]
        self.assertEqual((result["wins"], result["incomplete"]), (1, 1))
        self.assertIn("additive", result)

    def test_choice_trials_reverse_order_and_pair_by_phase(self):
        suite = dict(tasks=["a", "b"], models={"claude": "m"})
        rows = list(bench.choice_trials(suite, 2, 7))
        self.assertEqual(len(rows), 16)
        self.assertEqual(rows, list(bench.choice_trials(suite, 2, 7)))
        for i in range(0, len(rows), 4):
            block = rows[i:i+4]
            self.assertEqual([r["arm"] for r in block], [r["arm"] for r in reversed(block)])
            self.assertEqual([r["phase"] for r in block], ["first"]*2 + ["repeat"]*2)
        self.assertNotEqual(rows[0]["arm"], rows[4]["arm"])
        self.assertNotEqual(rows[0]["arm"], rows[8]["arm"])
        for row in rows:
            row.update(model="m", verified=True, denied=0, cache_read=0, cache_write=5)
        pair = bench.summarize(rows)["claude/candidate-vs-reference"]
        self.assertEqual(pair["graded"], 8)
        self.assertEqual(pair["reference"]["cache_read"], 0)
        self.assertEqual(pair["candidate"]["cache_write"], 40)

    def test_summary_without_a_baseline(self):
        rows = [dict(provider="codex", arm=arm, task="x", repeat=0, model_id="m",
                     model="m", verified=True, denied=0) for arm in ("additive", "choice")]
        report = bench.summarize(rows)
        self.assertEqual(list(report), ["codex/choice-vs-additive"])
        self.assertEqual(report["codex/choice-vs-additive"]["graded"], 1)

    def test_a_turn_missing_on_either_side_is_incomplete(self):
        rows = [dict(provider="codex", arm=arm, task="x", repeat=i, model_id="m",
                     model="m", verified=True, denied=0, timeout=i == 0)
                for i in range(3) for arm in ("baseline", "choice")]
        for gone, timeouts in ((0, {"baseline": 0, "choice": 1}), (1, {"baseline": 1, "choice": 0})):
            result = bench.summarize(rows[:gone] + rows[gone + 1:])["codex/choice"]
            self.assertEqual((result["planned"], result["graded"], result["incomplete"]), (3, 2, 1))
            self.assertEqual(result["timeouts"], timeouts)

    def test_two_builds_run_in_choice_mode_and_stay_readable_offline(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            case = root / "suite/x"
            (case / "source").mkdir(parents=True)
            (case / "source/file").write_text("start")
            (case / "prompt.txt").write_text("placeholder")
            (case / "grade.py").write_text("from pathlib import Path\n"
                                           "raise SystemExit(int(Path('file').read_text() != 'new choice'))")
            bench.save(root / "suite/suite.json", dict(tasks={"x": "write"}, models={"codex": "m"}))
            for name in ("old", "new"):
                driver, binary = bench.binaries_for(root / name)
                driver.parent.mkdir(parents=True)
                binary.write_text(name)
                driver.write_text("""#!/usr/bin/env python3
import json, os, pathlib, sys
repo, mode = pathlib.Path.cwd() / 'repo', os.environ['RINGO_NATIVE_TOOLS']
(repo / 'file').write_text(pathlib.Path(sys.argv[1]).read_text() + ' ' + mode)
print(json.dumps(dict(offered=mode, done=True, tree=str(repo), reply='', model='m', tokens=5, denied=0)))
""")
            run = bench.subprocess.run

            def launch(argv, *args, **kwargs):
                # Windows cannot execute a Python fixture via its shebang.
                python = [bench.sys.executable] if str(argv[0]).startswith(str(root)) else []
                return run([*python, *argv], *args, **kwargs)

            out = root / "run"
            argv = ["bench", str(root / "suite"), str(out), "--candidate", "choice", "--live",
                    "--build", str(root / "old"), "--choice-build", str(root / "new")]
            with patch("sys.argv", argv), patch.object(bench.subprocess, "run", launch):
                self.assertEqual(bench.main(), 0)
            for name, pairs in (("first", 1), ("repeat", 1), ("summary", 2)):
                report = json.loads((out / f"{name}.json").read_text())["codex/candidate-vs-reference"]
                self.assertEqual((report["graded"], report["wins"]), (pairs, pairs))
            self.assertEqual(len(json.loads((out / "plan.json").read_text())["binaries"]), 4)
            offline = compare(load_run(out), "reference", "candidate")[0]
            self.assertEqual((offline["paired"], offline["incomplete"], offline["wins"]), (2, 0, 2))

    def test_duplicate_task_rejected(self):
        with self.assertRaisesRegex(ValueError, "duplicate key"):
            json.loads('{"tasks":{"x":"read","x":"write"}}', object_pairs_hook=bench.unique_object)

    def test_unconfirmed_offer_cannot_masquerade_as_choice(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "prompt.txt").touch()
            row = dict(provider="codex", model_id="m", arm="choice")
            # an old driver says nothing; a new one can say that another mode was offered
            for said in (b'{"done":true}', b'{"done":true,"offered":"additive"}', b'{"done":true,"offered":"baseline"}'):
                with (self.subTest(said=said), patch.object(bench, "prepare"),
                      patch.object(bench.subprocess, "run") as run):
                    run.return_value.stdout = said
                    with self.assertRaisesRegex(ValueError, "did not confirm"):
                        bench.turn(root, row, root, root, 1, dict(access="read", files={}))
                    self.assertEqual(run.call_count, 1)

    def test_nothing_of_the_agent_that_started_it_reaches_the_driver(self):
        env = dict(PATH="/bin", HOME="/h", CLAUDECODE="1", CLAUDE_EFFORT="high", T3CODE_X="1", RINGO_TEAM="1",
                   CLAUDE_CONFIG_DIR="/c")
        self.assertEqual(bench.clean_env(env), dict(PATH="/bin", HOME="/h", CLAUDE_CONFIG_DIR="/c"))

    @unittest.skipIf(bench.os.name == "nt", "a link needs a privilege there")
    def test_ringo_sees_the_settings_claude_will_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "source").mkdir()
            (root / "source/file").write_text("x")
            (root / ".claude").mkdir()
            (root / ".claude/settings.json").write_text('{"enabledPlugins": {"p": true}}')
            with patch.object(bench.Path, "home", return_value=root):
                bench.prepare(root / "run", root / "source", bench.snapshot(root / "source"))
            self.assertIn("enabledPlugins", (root / "run/home/.claude/settings.json").read_text())

    def test_outer_timeout(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "prompt.txt").touch()
            row = dict(provider="codex", model_id="m", arm="strict")
            with patch.object(bench, "prepare"), patch.object(
                    bench.subprocess, "run", side_effect=bench.subprocess.TimeoutExpired("driver", 31)):
                with self.assertRaises(bench.subprocess.TimeoutExpired):
                    bench.turn(root, row, root, root, 1, dict(access="write", files={}))
            self.assertTrue(row["timeout"])
            self.assertTrue(row["driver_timeout"])

    def test_end_to_end_offline(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            suite = root / "suite"
            case = suite / "x"
            (case / "source").mkdir(parents=True)
            (case / "source/file").write_text("start")
            (case / "source/.gitignore").write_text("cache.bin\n")
            (case / "prompt.txt").write_text("placeholder")
            (case / "grade.py").write_text("from pathlib import Path\n"
                                           "raise SystemExit(int(Path('file').read_text() != 'additive'))")
            bench.save(suite / "suite.json", dict(tasks={"x": "write"}, models={"codex": "m"}))
            (root / "examples").mkdir()
            driver, binary = bench.binaries_for(root)
            binary.touch()
            driver.write_text("""#!/usr/bin/env python3
import json, os, pathlib
repo = pathlib.Path.cwd() / 'repo'
assert (repo / 'file').read_text() == 'start'
(repo / 'cache.bin').write_text('ignored')
(repo / 'file').write_text(os.environ['RINGO_NATIVE_TOOLS'])
print(json.dumps(dict(offered='additive' if os.environ['RINGO_NATIVE_TOOLS']=='additive' else 'baseline',
                      done=True, tree=str(repo), reply='', model='m', tokens=5, denied=0)))
""")
            # Windows cannot execute a Python fixture via its shebang.
            run = bench.subprocess.run

            def launch(argv, *args, **kwargs):
                if argv[0] == driver:
                    argv = [bench.sys.executable, *argv]
                return run(argv, *args, **kwargs)

            out = root / "run"
            with patch("sys.argv", ["bench", str(suite), str(out), "--build", str(root)]):
                bench.main()
                self.assertFalse(out.exists())
                with patch("sys.argv", bench.sys.argv + ["--live"]), patch.object(bench.subprocess, "run", launch):
                    self.assertEqual(bench.main(), 0)
            # an unscored turn an arm first, which no result counts
            warm = [json.loads(p.read_text()) for p in sorted(out.glob("warm-*.json"))]
            self.assertEqual(sorted(w["arm"] for w in warm), ["additive", "baseline"])
            self.assertTrue(all(w["done"] and "verified" not in w for w in warm))
            self.assertEqual(len(json.loads((out / "plan.json").read_text())["rows"]), 2)
            self.assertEqual(json.loads((out / "summary.json").read_text())["codex/additive"]["wins"], 1)
            self.assertEqual(json.loads((out / "1.json").read_text())["changed"], ["file"])
            self.assertEqual((case / "source/file").read_text(), "start")

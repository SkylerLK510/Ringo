import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts import bench_live_tools as bench
from scripts.bench_outcomes import compare, load_run


class LiveTools(unittest.TestCase):
    def test_exact_turn_budget_and_rotation(self):
        suite = dict(tasks=["x", "y"], models={"claude": "a", "codex": "b"})
        arms = list(bench.MODES)
        rows = list(bench.schedule(suite, arms, len(arms), 5))
        self.assertEqual(len(rows), 64)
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
                                           "raise SystemExit(int(Path('file').read_text() != '1'))")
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
print(json.dumps(dict(offered='additive' if os.environ['RINGO_NATIVE_TOOLS']=='1' else 'baseline',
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
            self.assertEqual(json.loads((out / "summary.json").read_text())["codex/additive"]["wins"], 1)
            self.assertEqual(json.loads((out / "1.json").read_text())["changed"], ["file"])
            self.assertEqual((case / "source/file").read_text(), "start")

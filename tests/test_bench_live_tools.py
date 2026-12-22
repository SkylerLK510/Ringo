import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts import bench_live_tools as bench


class LiveTools(unittest.TestCase):
    def test_exact_turn_budget_and_rotation(self):
        suite = dict(tasks=["x", "y"], models={"claude": "a", "codex": "b"})
        arms = list(bench.MODES)
        rows = list(bench.schedule(suite, arms, 3, 5))
        self.assertEqual(len(rows), 36)
        self.assertEqual(rows, list(bench.schedule(suite, arms, 3, 5)))
        for provider in suite["models"]:
            for task in suite["tasks"]:
                orders = [r["arm"] for r in rows if r["provider"] == provider and r["task"] == task]
                self.assertEqual(set(orders[::3]), set(arms))

    def test_compare_only_matched_pairs(self):
        rows = []
        for i in range(4):
            for arm in ("baseline", "strict"):
                rows.append(dict(provider="codex", arm=arm, task="x", repeat=i, model="m",
                                 verified=(i == 0) == (arm == "strict"), tokens=10, denied=0))
        rows[-1]["model"] = "other"
        del rows[-3]["verified"]
        rows[0]["tokens"] = 0
        result = bench.summarize(rows)["codex/strict"]
        self.assertEqual((result["planned"], result["graded"]), (4, 2))
        self.assertEqual((result["wins"], result["losses"]), (1, 1))
        self.assertNotIn("tokens", result["baseline"])

    def test_duplicate_task_rejected(self):
        with self.assertRaisesRegex(ValueError, "duplicate key"):
            json.loads('{"tasks":{"x":"read","x":"write"}}', object_pairs_hook=bench.unique_object)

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
            case = root / "x"
            (case / "source").mkdir(parents=True)
            (case / "source/file").write_text("start")
            (case / "prompt.txt").write_text("placeholder")
            (case / "grade.py").write_text("from pathlib import Path\n"
                                           "raise SystemExit(int(Path('file').read_text() != 'strict'))")
            bench.save(root / "suite.json", dict(tasks={"x": "write"}, models={"codex": "m"}))
            (root / "examples").mkdir()
            (root / "ringo").touch()
            driver = root / "examples/bench_turn"
            driver.write_text("""#!/usr/bin/env python3
import json, os, pathlib
repo = pathlib.Path.cwd() / 'repo'
assert (repo / 'file').read_text() == 'start'
(repo / 'file').write_text(os.environ['RINGO_NATIVE_TOOLS'])
print(json.dumps(dict(done=True, tree=str(repo), reply='', model='m', tokens=5, denied=0)))
""")
            driver.chmod(0o700)
            out = root / "run"
            with patch("sys.argv", ["bench", str(root), str(out), "--build", str(root)]):
                bench.main()
                self.assertFalse(out.exists())
                with patch("sys.argv", bench.sys.argv + ["--live"]):
                    self.assertEqual(bench.main(), 0)
            self.assertEqual(json.loads((out / "summary.json").read_text())["codex/strict"]["wins"], 1)
            self.assertEqual((case / "source/file").read_text(), "start")

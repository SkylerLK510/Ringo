"""Regression tests for scripts/bench_idle.py process-tree accounting."""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BENCH_PATH = ROOT / "scripts" / "bench_idle.py"

_spec = importlib.util.spec_from_file_location("bench_idle", BENCH_PATH)
assert _spec is not None and _spec.loader is not None
bench_idle = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(bench_idle)


class BenchIdleAccountingTests(unittest.TestCase):
    def test_synthetic_exiting_child_does_not_erase_cpu_or_wakeups(self) -> None:
        # Root starts at 0.10s CPU; busy child starts at 0.50s, burns 0.40s more, then exits before end_snap.
        # Old naive differencing (end_tree - start_tree) gave (0.12 - 0.60) -> clamped to 0.0!
        start_snap = {
            "pid": 100,
            "tree_cputime_s": 0.60,
            "tree_cputime_incl_reaped_s": None,
            "tree_idle_wkups": 50,
            "tree_idle_wkups_incl_reaped": None,
            "tree_int_wkups": 80,
            "tree_int_wkups_incl_reaped": None,
            "procs": {
                "100:1": {"pid": 100, "cputime_s": 0.10, "idle_wkups": 10, "int_wkups": 20},
                "200:2": {"pid": 200, "cputime_s": 0.50, "idle_wkups": 40, "int_wkups": 60},
            },
        }
        mid_snap = {
            "pid": 100,
            "tree_cputime_s": 1.01,
            "tree_cputime_incl_reaped_s": None,
            "tree_idle_wkups": 82,
            "tree_idle_wkups_incl_reaped": None,
            "tree_int_wkups": 125,
            "tree_int_wkups_incl_reaped": None,
            "procs": {
                "100:1": {"pid": 100, "cputime_s": 0.11, "idle_wkups": 12, "int_wkups": 25},
                "200:2": {"pid": 200, "cputime_s": 0.90, "idle_wkups": 70, "int_wkups": 100},
            },
        }
        end_snap = {
            "pid": 100,
            "tree_cputime_s": 0.12,
            "tree_cputime_incl_reaped_s": None,
            "tree_idle_wkups": 14,
            "tree_idle_wkups_incl_reaped": None,
            "tree_int_wkups": 30,
            "tree_int_wkups_incl_reaped": None,
            "procs": {
                "100:1": {"pid": 100, "cputime_s": 0.12, "idle_wkups": 14, "int_wkups": 30},
            },
        }

        deltas = bench_idle.accumulate_tree_deltas(start_snap, [mid_snap, end_snap])
        # Root delta = 0.02s, Child delta = 0.40s => total = 0.42s
        self.assertAlmostEqual(deltas["cpu_delta_s"], 0.42, places=6)
        # Root idle = 4, Child idle = 30 => total = 34
        self.assertEqual(deltas["idle_wkups_delta"], 34)
        # Root int = 10, Child int = 40 => total = 50
        self.assertEqual(deltas["int_wkups_delta"], 50)
        self.assertTrue(deltas["tree_membership_changed"])
        self.assertEqual(deltas["exited_children_observed"], 1)

    def test_synthetic_short_lived_child_accounted_via_reaped_counters(self) -> None:
        # Child spawns and exits strictly between two samples; XNU ri_child_* captures it.
        start_snap = {
            "pid": 100,
            "tree_cputime_s": 0.10,
            "tree_cputime_incl_reaped_s": 0.10,
            "tree_idle_wkups": 5,
            "tree_idle_wkups_incl_reaped": 5,
            "tree_int_wkups": 10,
            "tree_int_wkups_incl_reaped": 10,
            "procs": {
                "100:1": {"pid": 100, "cputime_s": 0.10, "idle_wkups": 5, "int_wkups": 10},
            },
        }
        end_snap = {
            "pid": 100,
            "tree_cputime_s": 0.11,
            "tree_cputime_incl_reaped_s": 0.46,  # +0.01 root + 0.35 reaped child
            "tree_idle_wkups": 6,
            "tree_idle_wkups_incl_reaped": 16,
            "tree_int_wkups": 12,
            "tree_int_wkups_incl_reaped": 42,
            "procs": {
                "100:1": {"pid": 100, "cputime_s": 0.11, "idle_wkups": 6, "int_wkups": 12},
            },
        }

        deltas = bench_idle.accumulate_tree_deltas(start_snap, [end_snap])
        self.assertAlmostEqual(deltas["cpu_delta_s"], 0.36, places=6)
        self.assertEqual(deltas["idle_wkups_delta"], 11)
        self.assertEqual(deltas["int_wkups_delta"], 32)

    @unittest.skipUnless(os.name == "posix", "requires the Unix process sampler")
    def test_live_busy_child_exiting_mid_sample_is_counted(self) -> None:
        """End-to-end test: parent has a busy child alive at start that burns CPU and exits mid-window."""
        parent_code = r"""
import subprocess, sys, time
child = subprocess.Popen([
    sys.executable, "-c",
    "import time\n"
    "t0 = time.monotonic()\n"
    "acc = 0\n"
    "while time.monotonic() - t0 < 0.7:\n"
    "    for i in range(50000): acc += i\n"
])
child.wait()
time.sleep(5.0)
"""
        proc = subprocess.Popen([sys.executable, "-c", parent_code])
        try:
            # Give parent a moment to spawn the child so it is alive at start_snap,
            # then let the child burn CPU and exit mid-window while the parent stays alive.
            time.sleep(0.15)
            result = bench_idle.run_benchmark(
                pid=proc.pid,
                warmup=0.0,
                duration=1.5,
                interval=0.1,
                measure_gpu=False,
            )
            # The busy child burned ~550ms of CPU during the window before exiting;
            # the old bug clamped this to ~0 ms.
            self.assertGreater(
                result["cpu_time_ms"],
                150.0,
                f"Expected busy exiting child's CPU to be preserved, got {result}",
            )
            self.assertGreaterEqual(result["child_count_max"], 1)
            self.assertTrue(result["tree_membership_changed"])
            self.assertGreaterEqual(result["exited_children_observed"], 1)
            self.assertIn("cpu_ms_per_idle_min", result)
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3.0)


if __name__ == "__main__":
    unittest.main()

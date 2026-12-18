"""Regression tests for scripts/bench_idle.py process-tree accounting."""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
BENCH_PATH = ROOT / "scripts" / "bench_idle.py"

_spec = importlib.util.spec_from_file_location("bench_idle", BENCH_PATH)
assert _spec is not None and _spec.loader is not None
bench_idle = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(bench_idle)


class BenchIdleAccountingTests(unittest.TestCase):
    def test_benchmark_rejects_a_reused_root_pid(self) -> None:
        start = {"pid": 100, "procs": {"100:1": {}}}
        reused = {"pid": 100, "procs": {"100:2": {}}}
        with (
            mock.patch.object(bench_idle, "snapshot_process_tree", side_effect=[start, reused]),
            mock.patch.object(bench_idle, "sample_host_context"),
            mock.patch.object(time, "sleep"),
            self.assertRaisesRegex(RuntimeError, "Process 100 exited during measurement"),
        ):
            bench_idle.run_benchmark(pid=100, warmup=0, duration=1, interval=0.1, measure_gpu=False)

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

    def test_linux_resamples_discovered_processes_parent_first(self) -> None:
        proc_dir = Path("fake-proc")
        # Simulated procfs rows are ordered to discover the grandchild before its parent.
        # Each value is (parent PID, start ticks, own ticks, reaped ticks).
        rows = {
            100: (1, 101, 10, 0),
            300: (200, 301, 50, 0),
            200: (100, 201, 20, 0),
            400: (100, 401, 60, 0),
            500: (100, 501, 70, 0),
        }
        dirs = [proc_dir / str(pid) for pid in rows]
        parent_discovered = False

        def read_stat(path: Path) -> bytes:
            nonlocal parent_discovered
            pid = int(path.parent.name)
            if pid not in rows:
                raise FileNotFoundError(path)
            if pid == 200:
                if parent_discovered:
                    # By the time the parent is sampled, it has reaped the grandchild.
                    del rows[300]
                    rows[200] = (100, 201, 20, 50)
                parent_discovered = True
            ppid, start, own, reaped = rows[pid]
            if pid == 400:
                rows[400] = (100, 402, 1, 0)  # PID reused after discovery.
            elif pid == 500:
                rows[500] = (1, 501, 70, 0)  # Reparented outside the tree after discovery.
            fields = ["0"] * 22
            fields[0], fields[1] = "R", str(ppid)
            fields[11], fields[13], fields[19], fields[21] = str(own), str(reaped), str(start), "3"
            return f"{pid} (a process) with spaces) {' '.join(fields)}".encode()

        sysconf = {"SC_CLK_TCK": 100, "SC_PAGE_SIZE": 4096}
        with (
            mock.patch.object(Path, "iterdir", return_value=iter(dirs)),
            mock.patch.object(Path, "read_bytes", autospec=True, side_effect=read_stat),
            mock.patch.object(os, "sysconf", side_effect=sysconf.__getitem__, create=True),
        ):
            snap = bench_idle._snapshot_linux(100, proc_dir)

        self.assertEqual(set(snap["procs"]), {"100:101", "200:201"})
        self.assertEqual(snap["child_count"], 1)
        self.assertAlmostEqual(snap["tree_cputime_s"], 0.30)
        self.assertAlmostEqual(snap["tree_cputime_incl_reaped_s"], 0.80)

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

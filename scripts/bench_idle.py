#!/usr/bin/env python3
"""Measure idle CPU, RAM, wakeups, child-process footprint, and optional macOS GPU utilization for Ringo.

Two modes:
  1. Launch mode (default): starts `ringo` in a real PTY inside an isolated temp workspace,
     waits for startup to settle, samples idle usage, then cleanly terminates it with SIGTERM.
  2. Attach mode (`--pid <PID>`): samples an already-running Ringo CLI or future Desktop GUI
     process and all of its descendants without modifying it.

On macOS, uses XNU `libproc` (`proc_pid_rusage` + `proc_listchildpids` + `mach_timebase_info`)
for nanosecond CPU accounting, physical memory footprint, and exact kernel idle/interrupt wakeups
without spawning `ps` or `top`. Linux uses `/proc` for CPU and RSS, including
CPU from reaped children. Other Unix systems fall back to `ps`.

Examples:
  python3 scripts/bench_idle.py --duration 15
  python3 scripts/bench_idle.py --bin cli/target/release/ringo --max-cpu-pct 1.0
  python3 scripts/bench_idle.py --pid 12345 --gpu --duration 30
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import re
import select
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import NamedTuple


class _MachTimebaseInfo(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


class _RusageInfoV4(ctypes.Structure):
    _fields_ = [
        ("ri_uuid", ctypes.c_uint8 * 16),
        ("ri_user_time", ctypes.c_uint64),
        ("ri_system_time", ctypes.c_uint64),
        ("ri_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_interrupt_wkups", ctypes.c_uint64),
        ("ri_pageins", ctypes.c_uint64),
        ("ri_wired_size", ctypes.c_uint64),
        ("ri_resident_size", ctypes.c_uint64),
        ("ri_phys_footprint", ctypes.c_uint64),
        ("ri_proc_start_abstime", ctypes.c_uint64),
        ("ri_proc_exit_abstime", ctypes.c_uint64),
        ("ri_child_user_time", ctypes.c_uint64),
        ("ri_child_system_time", ctypes.c_uint64),
        ("ri_child_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_child_interrupt_wkups", ctypes.c_uint64),
        ("ri_child_pageins", ctypes.c_uint64),
        ("ri_child_elapsed_abstime", ctypes.c_uint64),
        ("ri_diskio_bytesread", ctypes.c_uint64),
        ("ri_diskio_byteswritten", ctypes.c_uint64),
        ("ri_cpu_time_qos_default", ctypes.c_uint64),
        ("ri_cpu_time_qos_maintenance", ctypes.c_uint64),
        ("ri_cpu_time_qos_background", ctypes.c_uint64),
        ("ri_cpu_time_qos_utility", ctypes.c_uint64),
        ("ri_cpu_time_qos_legacy", ctypes.c_uint64),
        ("ri_cpu_time_qos_user_initiated", ctypes.c_uint64),
        ("ri_cpu_time_qos_user_interactive", ctypes.c_uint64),
        ("ri_billed_system_time", ctypes.c_uint64),
        ("ri_serviced_system_time", ctypes.c_uint64),
        ("ri_logical_writes", ctypes.c_uint64),
        ("ri_lifetime_max_phys_footprint", ctypes.c_uint64),
        ("ri_instructions", ctypes.c_uint64),
        ("ri_cycles", ctypes.c_uint64),
        ("ri_billed_energy", ctypes.c_uint64),
        ("ri_serviced_energy", ctypes.c_uint64),
        ("ri_interval_max_phys_footprint", ctypes.c_uint64),
        ("ri_runnable_time", ctypes.c_uint64),
    ]


_MACOS_LIBSYSTEM: ctypes.CDLL | None = None
_MACOS_TICK_TO_SEC: float | None = None


def _init_macos_libproc() -> tuple[ctypes.CDLL, float]:
    global _MACOS_LIBSYSTEM, _MACOS_TICK_TO_SEC
    if _MACOS_LIBSYSTEM is None or _MACOS_TICK_TO_SEC is None:
        import ctypes.util
        lib = ctypes.CDLL(ctypes.util.find_library("System") or "/usr/lib/libSystem.B.dylib")
        tb = _MachTimebaseInfo()
        lib.mach_timebase_info(ctypes.byref(tb))
        _MACOS_LIBSYSTEM = lib
        _MACOS_TICK_TO_SEC = (tb.numer / tb.denom) / 1e9
    return _MACOS_LIBSYSTEM, _MACOS_TICK_TO_SEC


def _macos_list_children(lib: ctypes.CDLL, pid: int) -> list[int]:
    capacity = 256
    while True:
        buf = (ctypes.c_int32 * capacity)()
        count = lib.proc_listchildpids(pid, ctypes.byref(buf), ctypes.sizeof(buf))
        if count < capacity:
            return [int(buf[i]) for i in range(count) if buf[i] > 0]
        capacity *= 2


def _snapshot_macos(root_pid: int) -> dict | None:
    lib, tick_to_sec = _init_macos_libproc()
    root_info = _RusageInfoV4()
    if lib.proc_pid_rusage(root_pid, 4, ctypes.byref(root_info)) != 0:
        return None

    descendants: list[tuple[int, int, _RusageInfoV4]] = []
    stack = [(child, root_pid) for child in _macos_list_children(lib, root_pid)]
    seen = {root_pid}
    while stack:
        pid, parent = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        info = _RusageInfoV4()
        if lib.proc_pid_rusage(pid, 4, ctypes.byref(info)) == 0:
            descendants.append((pid, parent, info))
            stack.extend((child, pid) for child in _macos_list_children(lib, pid))

    all_infos = [root_info] + [info for _, _, info in descendants]
    procs: dict[str, dict] = {}
    for p, parent, info in [(root_pid, None, root_info)] + descendants:
        key = f"{p}:{info.ri_proc_start_abstime}"
        procs[key] = {
            "pid": p,
            "ppid": parent,
            "cputime_s": (info.ri_user_time + info.ri_system_time) * tick_to_sec,
            "reaped_s": (info.ri_child_user_time + info.ri_child_system_time) * tick_to_sec,
            "idle_wkups": int(info.ri_pkg_idle_wkups),
            "reaped_idle_wkups": int(info.ri_child_pkg_idle_wkups),
            "int_wkups": int(info.ri_interrupt_wkups),
            "reaped_int_wkups": int(info.ri_child_interrupt_wkups),
            "rss_mb": info.ri_resident_size / 1_048_576.0,
            "phys_mb": info.ri_phys_footprint / 1_048_576.0,
        }

    tree_cputime_s = sum((i.ri_user_time + i.ri_system_time) * tick_to_sec for i in all_infos)
    tree_cputime_incl_reaped_s = sum(
        (i.ri_user_time + i.ri_system_time + i.ri_child_user_time + i.ri_child_system_time) * tick_to_sec
        for i in all_infos
    )
    tree_rss_mb = sum(i.ri_resident_size for i in all_infos) / 1_048_576.0
    tree_phys_mb = sum(i.ri_phys_footprint for i in all_infos) / 1_048_576.0
    tree_idle_wkups = sum(int(i.ri_pkg_idle_wkups) for i in all_infos)
    tree_idle_wkups_incl_reaped = sum(int(i.ri_pkg_idle_wkups + i.ri_child_pkg_idle_wkups) for i in all_infos)
    tree_int_wkups = sum(int(i.ri_interrupt_wkups) for i in all_infos)
    tree_int_wkups_incl_reaped = sum(int(i.ri_interrupt_wkups + i.ri_child_interrupt_wkups) for i in all_infos)

    return {
        "pid": root_pid,
        "root_rss_mb": root_info.ri_resident_size / 1_048_576.0,
        "tree_rss_mb": tree_rss_mb,
        "tree_phys_mb": tree_phys_mb,
        "tree_cputime_s": tree_cputime_s,
        "tree_cputime_incl_reaped_s": tree_cputime_incl_reaped_s,
        "tree_idle_wkups": tree_idle_wkups,
        "tree_idle_wkups_incl_reaped": tree_idle_wkups_incl_reaped,
        "tree_int_wkups": tree_int_wkups,
        "tree_int_wkups_incl_reaped": tree_int_wkups_incl_reaped,
        "child_count": len(descendants),
        "procs": procs,
    }


class _LinuxProcStat(NamedTuple):
    parent_pid: int
    start_ticks: int
    own_ticks: int
    reaped_ticks: int
    rss_pages: int


def _read_linux_stat(path: Path) -> _LinuxProcStat | None:
    try:
        # Field 2 (comm) is parenthesized and can contain spaces and ')'.
        fields = (path / "stat").read_bytes().rsplit(b")", 1)[1].split()
        return _LinuxProcStat(
            parent_pid=int(fields[1]),
            start_ticks=int(fields[19]),
            own_ticks=int(fields[11]) + int(fields[12]),  # utime + stime
            reaped_ticks=int(fields[13]) + int(fields[14]),  # cutime + cstime
            rss_pages=int(fields[21]),
        )
    except (OSError, IndexError, ValueError):
        return None  # A process may exit during the scan, or be unreadable.


def _snapshot_linux(root_pid: int, proc_dir: Path = Path("/proc")) -> dict | None:
    ticks_per_second = os.sysconf("SC_CLK_TCK")
    page_mb = os.sysconf("SC_PAGE_SIZE") / 1_048_576.0
    root = _read_linux_stat(proc_dir / str(root_pid))
    if root is None:
        return None

    children_of: dict[int, list[tuple[int, int]]] = {}
    for path in proc_dir.iterdir():
        if not path.name.isascii() or not path.name.isdecimal():
            continue
        pid = int(path.name)
        if pid == root_pid:
            continue
        stat = _read_linux_stat(path)
        if stat is not None:
            children_of.setdefault(stat.parent_pid, []).append((pid, stat.start_ticks))

    # Resample from each parent down to its children. Reusing discovery rows
    # could count a process both as live and as already reaped by its parent.
    procs = {}
    total_ticks = total_inclusive_ticks = 0
    stack: list[tuple[int, int, int | None]] = [(root_pid, root.start_ticks, None)]
    while stack:
        pid, start, parent = stack.pop()
        stat = _read_linux_stat(proc_dir / str(pid))
        if stat is None or stat.start_ticks != start or (parent is not None and stat.parent_pid != parent):
            continue
        procs[f"{pid}:{start}"] = {
            "pid": pid,
            "ppid": parent,
            "cputime_s": stat.own_ticks / ticks_per_second,
            "reaped_s": stat.reaped_ticks / ticks_per_second,
            "rss_mb": stat.rss_pages * page_mb,
            "phys_mb": None,
            "idle_wkups": None,
            "int_wkups": None,
        }
        total_ticks += stat.own_ticks
        total_inclusive_ticks += stat.own_ticks + stat.reaped_ticks
        stack.extend((child, child_start, pid) for child, child_start in children_of.get(pid, []))

    if not procs:
        return None  # The sampled root exited or its PID was reused.

    return {
        "pid": root_pid,
        "root_rss_mb": next(iter(procs.values()))["rss_mb"],
        "tree_rss_mb": sum(row["rss_mb"] for row in procs.values()),
        "tree_phys_mb": None,
        "tree_cputime_s": total_ticks / ticks_per_second,
        "tree_cputime_incl_reaped_s": total_inclusive_ticks / ticks_per_second,
        "tree_idle_wkups": None,
        "tree_idle_wkups_incl_reaped": None,
        "tree_int_wkups": None,
        "tree_int_wkups_incl_reaped": None,
        "child_count": len(procs) - 1,
        "procs": procs,
    }


def parse_ps_time_seconds(raw: str) -> float:
    """Parse `ps` CPU time (`MM:SS.cc`, `HH:MM:SS`, or `D-HH:MM:SS`) into seconds."""
    text = raw.strip()
    if not text:
        return 0.0
    days = 0
    if "-" in text:
        day_part, text = text.split("-", 1)
        days = int(day_part)
    parts = text.split(":")
    if len(parts) == 2:
        mins, secs = int(parts[0]), float(parts[1])
        return days * 86400 + mins * 60 + secs
    if len(parts) == 3:
        hrs, mins, secs = int(parts[0]), int(parts[1]), float(parts[2])
        return days * 86400 + hrs * 3600 + mins * 60 + secs
    return float(text)


def _snapshot_ps(root_pid: int) -> dict | None:
    proc = subprocess.run(
        ["ps", "-Ao", "pid=,ppid=,rss=,time="],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None

    rows: dict[int, dict] = {}
    children_of: dict[int, list[int]] = {}
    for line in proc.stdout.splitlines():
        parts = line.split()
        if len(parts) < 4:
            continue
        try:
            pid = int(parts[0])
            ppid = int(parts[1])
            rss_kb = int(parts[2])
            cputime_s = parse_ps_time_seconds(parts[3])
        except ValueError:
            continue
        rows[pid] = {"rss_mb": rss_kb / 1024.0, "cputime_s": cputime_s}
        children_of.setdefault(ppid, []).append(pid)

    if root_pid not in rows:
        return None

    tree_pids: list[int] = []
    stack = [root_pid]
    while stack:
        cur = stack.pop()
        tree_pids.append(cur)
        stack.extend(children_of.get(cur, []))

    procs = {
        str(p): {
            "pid": p,
            "cputime_s": rows[p]["cputime_s"],
            "idle_wkups": None,
            "int_wkups": None,
            "rss_mb": rows[p]["rss_mb"],
            "phys_mb": None,
        }
        for p in tree_pids
    }
    return {
        "pid": root_pid,
        "root_rss_mb": rows[root_pid]["rss_mb"],
        "tree_rss_mb": sum(rows[p]["rss_mb"] for p in tree_pids),
        "tree_phys_mb": None,
        "tree_cputime_s": sum(rows[p]["cputime_s"] for p in tree_pids),
        "tree_cputime_incl_reaped_s": None,
        "tree_idle_wkups": None,
        "tree_idle_wkups_incl_reaped": None,
        "tree_int_wkups": None,
        "tree_int_wkups_incl_reaped": None,
        "child_count": len(tree_pids) - 1,
        "procs": procs,
    }


def snapshot_process_tree(root_pid: int) -> dict | None:
    if sys.platform == "darwin":
        return _snapshot_macos(root_pid)
    if sys.platform == "linux":
        return _snapshot_linux(root_pid)
    return _snapshot_ps(root_pid)


def sample_macos_gpu_utilization() -> dict[str, float | None]:
    """Read macOS GPU utilization via `ioreg -r -c IOAccelerator` (same probe used in T3 Code audits)."""
    if sys.platform != "darwin":
        return {"device_util_pct": None, "renderer_util_pct": None}
    try:
        proc = subprocess.run(
            ["ioreg", "-r", "-c", "IOAccelerator", "-d", "2"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return {"device_util_pct": None, "renderer_util_pct": None}
    if proc.returncode != 0:
        return {"device_util_pct": None, "renderer_util_pct": None}
    device_matches = [float(m) for m in re.findall(r'"Device Utilization %"\s*=\s*(\d+(?:\.\d+)?)', proc.stdout)]
    renderer_matches = [float(m) for m in re.findall(r'"Renderer Utilization %"\s*=\s*(\d+(?:\.\d+)?)', proc.stdout)]
    return {
        "device_util_pct": max(device_matches) if device_matches else None,
        "renderer_util_pct": max(renderer_matches) if renderer_matches else None,
    }


def discover_ringo_binary(repo_root: Path) -> Path:
    candidates = [
        repo_root / "cli" / "target" / "release" / "ringo",
        repo_root / "cli" / "target" / "debug" / "ringo",
    ]
    for path in candidates:
        if path.is_file() and os.access(path, os.X_OK):
            return path
    which = shutil.which("ringo")
    if which:
        return Path(which)
    raise FileNotFoundError(
        "Could not find a `ringo` binary. Build one with `cargo build --manifest-path cli/Cargo.toml` "
        "or pass `--bin /path/to/ringo`."
    )


class LaunchedRingo:
    """Context manager that runs `ringo` on an isolated PTY and drains its output."""

    def __init__(self, binary: Path):
        self.binary = binary.resolve()
        self.tmpdir: Path | None = None
        self.master_fd: int | None = None
        self.proc: subprocess.Popen | None = None
        self._stop_drain = threading.Event()
        self._drain_thread: threading.Thread | None = None
        self._first_frame = threading.Event()

    def __enter__(self) -> subprocess.Popen:
        import pty

        self.tmpdir = Path(tempfile.mkdtemp(prefix="ringo-idle-bench-"))
        home_dir = self.tmpdir / "home"
        state_dir = self.tmpdir / "state"
        repo_dir = self.tmpdir / "repo"
        for d in (home_dir, state_dir, repo_dir):
            d.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "-C", str(repo_dir), "init", "-q"], check=True)
        (state_dir / "agents.json").write_text('{"agents":["claude"]}\n', encoding="utf-8")

        master_fd, slave_fd = pty.openpty()
        self.master_fd = master_fd

        env = os.environ.copy()
        env["HOME"] = str(home_dir)
        env["RINGO_RELEASE_HOME"] = str(state_dir)
        env["RINGO_NO_UPDATE_CHECK"] = "1"
        env["TERM"] = "xterm-256color"
        for key in ("RINGO_CHILD", "RINGO_HOME", "CODEX_HOME", "RINGO_CONTEXT"):
            env.pop(key, None)

        def _preexec() -> None:
            os.setsid()
            import fcntl
            import termios

            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        self.proc = subprocess.Popen(
            [str(self.binary)],
            cwd=str(repo_dir),
            env=env,
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            close_fds=True,
            preexec_fn=_preexec,
        )
        os.close(slave_fd)

        self._drain_thread = threading.Thread(target=self._drain_pty, daemon=True)
        self._drain_thread.start()
        self._first_frame.wait(timeout=10.0)
        return self.proc

    def _drain_pty(self) -> None:
        assert self.master_fd is not None
        buf = bytearray()
        while not self._stop_drain.is_set():
            try:
                ready, _, _ = select.select([self.master_fd], [], [], 0.1)
            except (OSError, ValueError):
                break
            if not ready:
                continue
            try:
                chunk = os.read(self.master_fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            if not self._first_frame.is_set():
                buf.extend(chunk)
                if b"\x1b[?25h" in buf:
                    self._first_frame.set()
                    buf.clear()

    def __exit__(self, exc_type, exc, tb) -> None:
        if self.proc and self.proc.poll() is None:
            try:
                self.proc.send_signal(signal.SIGTERM)
                self.proc.wait(timeout=10.0)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5.0)
        self._stop_drain.set()
        if self.master_fd is not None:
            try:
                os.close(self.master_fd)
            except OSError:
                pass
        if self._drain_thread is not None:
            self._drain_thread.join(timeout=1.0)
        if self.tmpdir is not None:
            shutil.rmtree(self.tmpdir, ignore_errors=True)


def sample_host_context() -> dict:
    """Record host load average and power source for benchmark provenance."""
    loadavg: list[float] | None = None
    try:
        loadavg = [round(x, 2) for x in os.getloadavg()]
    except OSError:
        loadavg = None

    power_source: str | None = None
    if sys.platform == "darwin":
        try:
            proc = subprocess.run(["pmset", "-g", "ps"], capture_output=True, text=True, check=False)
            if proc.returncode == 0:
                m = re.search(r"'([^']+)'", proc.stdout)
                if m:
                    power_source = m.group(1)
        except OSError:
            pass
    return {"loadavg": loadavg, "power_source": power_source}


def _inclusive_delta(
    snaps: list[dict], tree_key: str, own_key: str, reaped_key: str, slack: float
) -> float | None:
    """Change over the window in a whole-tree counter that includes reaped children, or None without one.

    Summed over the live tree, (own + reaped-children) counters are conserved when a member reaps a child, but
    they drop by everything a process had when it leaves the tree without a member reaping it (an orphan
    reparented to init or launchd, an auto-reaped child). Left alone, that drop erases what the children the
    tree did reap used. So each process gone by the end is matched against the reaped counter of its nearest
    ancestor still there in the next sample, parents before their children; one the ancestor did not reap is
    added back with what it had when last seen. `slack` absorbs rounding in the counters (clock ticks on Linux).
    """
    start, end = snaps[0], snaps[-1]
    if start.get(tree_key) is None or end.get(tree_key) is None:
        return None
    total = float(end[tree_key]) - float(start[tree_key])
    rows = [snap.get("procs", {}) for snap in snaps]
    if not all(
        row.get(own_key) is not None and row.get(reaped_key) is not None and "ppid" in row
        for procs in rows
        for row in procs.values()
    ):
        return max(0.0, total)  # no per-process reaped counters to tell where a departed process went

    def lineage(i: int, key: str) -> list[str]:
        """The process's ancestors in sample i, nearest first."""
        by_pid = {row["pid"]: k for k, row in rows[i].items()}
        found: list[str] = []
        parent = by_pid.get(rows[i][key]["ppid"])
        while parent is not None and parent not in found and parent != key:
            found.append(parent)
            parent = by_pid.get(rows[i][parent]["ppid"])
        return found

    last_seen = {key: i for i, procs in enumerate(rows) for key in procs}
    departed = sorted(
        (key for key, i in last_seen.items() if i < len(rows) - 1),
        key=lambda key: (last_seen[key], len(lineage(last_seen[key], key))),
    )
    unmatched: dict[tuple[int, str], float] = {}  # an ancestor's reaped growth in an interval, not yet matched
    for key in departed:
        i = last_seen[key]
        row = rows[i][key]
        had = float(row[own_key]) + float(row[reaped_key])
        ancestor = next((k for k in lineage(i, key) if k in rows[i + 1]), None)
        if ancestor is not None:
            slot = (i, ancestor)
            if slot not in unmatched:
                unmatched[slot] = float(rows[i + 1][ancestor][reaped_key]) - float(rows[i][ancestor][reaped_key])
            if unmatched[slot] + slack >= had:
                unmatched[slot] -= had
                continue  # reaped inside the tree: its parent's counter carries it
        total += had  # left the tree unreaped: keep what it had when last seen
    return max(0.0, total)


def _root_instance(snap: dict) -> str | None:
    """The root's process-instance key in a snapshot: the same `procs` key the accounting tracks it by."""
    return next((key for key, row in snap.get("procs", {}).items() if row.get("pid") == snap["pid"]), None)


def accumulate_tree_deltas(start_snap: dict, samples: list[dict]) -> dict:
    """Accumulate CPU and wakeup deltas across a process tree without losing exited children.

    Tracks each process instance (`pid:start_time` on macOS/Linux, `pid` on ps fallback) across
    all snapshots so a child that works and exits mid-window never subtracts from the tree total.
    macOS and Linux also supply inclusive child CPU counters, and macOS supplies child wakeup
    counters, to account for short-lived children that exit between samples (see _inclusive_delta).
    """
    end_snap = samples[-1]
    root_pid = start_snap["pid"]
    baseline: dict[str, dict] = start_snap.get("procs", {})

    max_cpu: dict[str, float] = {k: float(v["cputime_s"]) for k, v in baseline.items()}
    has_idle = any(v.get("idle_wkups") is not None for v in baseline.values()) or any(
        v.get("idle_wkups") is not None for s in samples for v in s.get("procs", {}).values()
    )
    has_int = any(v.get("int_wkups") is not None for v in baseline.values()) or any(
        v.get("int_wkups") is not None for s in samples for v in s.get("procs", {}).values()
    )
    max_idle: dict[str, int] = {
        k: int(v["idle_wkups"]) for k, v in baseline.items() if v.get("idle_wkups") is not None
    }
    max_int: dict[str, int] = {
        k: int(v["int_wkups"]) for k, v in baseline.items() if v.get("int_wkups") is not None
    }

    start_keys = set(baseline.keys())
    all_seen_keys = set(start_keys)
    membership_changed = False

    for snap in samples:
        procs = snap.get("procs", {})
        keys = set(procs.keys())
        if keys != start_keys:
            membership_changed = True
        all_seen_keys.update(keys)
        for k, v in procs.items():
            cpu = float(v["cputime_s"])
            if cpu > max_cpu.get(k, 0.0):
                max_cpu[k] = cpu
            if v.get("idle_wkups") is not None:
                iw = int(v["idle_wkups"])
                if iw > max_idle.get(k, 0):
                    max_idle[k] = iw
            if v.get("int_wkups") is not None:
                nw = int(v["int_wkups"])
                if nw > max_int.get(k, 0):
                    max_int[k] = nw

    per_pid_cpu_s = sum(
        max(0.0, cpu - float(baseline[k]["cputime_s"])) if k in baseline else cpu
        for k, cpu in max_cpu.items()
    )
    snaps = [start_snap, *samples]
    reaped_cpu_s = _inclusive_delta(snaps, "tree_cputime_incl_reaped_s", "cputime_s", "reaped_s", 0.02) or 0.0
    cpu_delta_s = max(per_pid_cpu_s, reaped_cpu_s)

    idle_delta: int | None = None
    if has_idle:
        per_pid_idle = sum(
            max(0, iw - int(baseline[k]["idle_wkups"]))
            if k in baseline and baseline[k].get("idle_wkups") is not None
            else iw
            for k, iw in max_idle.items()
        )
        reaped_idle = round(
            _inclusive_delta(snaps, "tree_idle_wkups_incl_reaped", "idle_wkups", "reaped_idle_wkups", 0) or 0
        )
        idle_delta = max(per_pid_idle, reaped_idle)

    int_delta: int | None = None
    if has_int:
        per_pid_int = sum(
            max(0, nw - int(baseline[k]["int_wkups"]))
            if k in baseline and baseline[k].get("int_wkups") is not None
            else nw
            for k, nw in max_int.items()
        )
        reaped_int = round(
            _inclusive_delta(snaps, "tree_int_wkups_incl_reaped", "int_wkups", "reaped_int_wkups", 0) or 0
        )
        int_delta = max(per_pid_int, reaped_int)

    end_keys = set(end_snap.get("procs", {}).keys())
    root_keys = {k for k in all_seen_keys if k == str(root_pid) or k.startswith(f"{root_pid}:")}
    exited_children = len((all_seen_keys - end_keys) - root_keys)

    return {
        "cpu_delta_s": cpu_delta_s,
        "idle_wkups_delta": idle_delta,
        "int_wkups_delta": int_delta,
        "tree_membership_changed": membership_changed,
        "exited_children_observed": exited_children,
    }


def run_benchmark(
    pid: int,
    warmup: float,
    duration: float,
    interval: float,
    measure_gpu: bool,
) -> dict:
    if warmup > 0:
        time.sleep(warmup)

    host_start = sample_host_context()
    start_snap = snapshot_process_tree(pid)
    if start_snap is None:
        raise RuntimeError(f"Process {pid} exited before measurement started.")
    root_instance = _root_instance(start_snap)
    t_start = time.monotonic()

    samples: list[dict] = []
    gpu_device_samples: list[float] = []
    gpu_renderer_samples: list[float] = []
    deadline = t_start + duration

    while True:
        now = time.monotonic()
        if now >= deadline and samples:
            break
        time.sleep(min(interval, max(0.05, deadline - now)))
        snap = snapshot_process_tree(pid)
        if snap is None or _root_instance(snap) != root_instance:  # a reused root PID is another process
            raise RuntimeError(f"Process {pid} exited during measurement.")
        samples.append(snap)
        if measure_gpu:
            gpu = sample_macos_gpu_utilization()
            if gpu["device_util_pct"] is not None:
                gpu_device_samples.append(gpu["device_util_pct"])
            if gpu["renderer_util_pct"] is not None:
                gpu_renderer_samples.append(gpu["renderer_util_pct"])

    elapsed = max(0.001, time.monotonic() - t_start)
    host_end = sample_host_context()
    deltas = accumulate_tree_deltas(start_snap, samples)
    cpu_delta_s = deltas["cpu_delta_s"]
    avg_cpu_pct = (cpu_delta_s / elapsed) * 100.0
    cpu_ms_per_idle_min = (cpu_delta_s * 1000.0) * (60.0 / elapsed)

    idle_wkups_per_sec = None
    int_wkups_per_sec = None
    if deltas["idle_wkups_delta"] is not None:
        idle_wkups_per_sec = round(deltas["idle_wkups_delta"] / elapsed, 2)
    if deltas["int_wkups_delta"] is not None:
        int_wkups_per_sec = round(deltas["int_wkups_delta"] / elapsed, 2)

    phys_values = [s["tree_phys_mb"] for s in samples if s["tree_phys_mb"] is not None]
    return {
        "pid": pid,
        "duration_s": round(elapsed, 2),
        "samples": len(samples),
        "avg_cpu_pct": round(avg_cpu_pct, 4),
        "cpu_time_ms": round(cpu_delta_s * 1000.0, 2),
        "cpu_ms_per_idle_min": round(cpu_ms_per_idle_min, 2),
        "rss_mb_avg": round(statistics.fmean(s["tree_rss_mb"] for s in samples), 2),
        "rss_mb_max": round(max(s["tree_rss_mb"] for s in samples), 2),
        "phys_footprint_mb_avg": round(statistics.fmean(phys_values), 2) if phys_values else None,
        "child_count_max": max(s["child_count"] for s in [start_snap, *samples]),
        "idle_wakeups_per_sec": idle_wkups_per_sec,
        "interrupt_wakeups_per_sec": int_wkups_per_sec,
        "tree_membership_changed": deltas["tree_membership_changed"],
        "exited_children_observed": deltas["exited_children_observed"],
        "loadavg_start": host_start["loadavg"],
        "loadavg_end": host_end["loadavg"],
        "power_source": host_end["power_source"] or host_start["power_source"],
        "gpu_device_util_pct_avg": round(statistics.fmean(gpu_device_samples), 2) if gpu_device_samples else None,
        "gpu_renderer_util_pct_avg": (
            round(statistics.fmean(gpu_renderer_samples), 2) if gpu_renderer_samples else None
        ),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Measure idle CPU, RAM, wakeups, and optional GPU usage for Ringo.")
    parser.add_argument("--pid", type=int, help="Attach to an existing PID instead of launching Ringo.")
    parser.add_argument("--bin", type=Path, help="Path to the ringo binary (launch mode only).")
    parser.add_argument("--warmup", type=float, default=3.0, help="Seconds to wait before sampling (default: 3.0).")
    parser.add_argument("--duration", type=float, default=15.0, help="Measurement window in seconds (default: 15.0).")
    parser.add_argument("--interval", type=float, default=1.0, help="Sampling interval in seconds (default: 1.0).")
    parser.add_argument("--gpu", action="store_true", help="Sample macOS IOAccelerator GPU utilization.")
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON.")
    parser.add_argument("--max-cpu-pct", type=float, help="Fail (exit 1) if avg_cpu_pct exceeds this threshold.")
    parser.add_argument("--max-rss-mb", type=float, help="Fail (exit 1) if rss_mb_max exceeds this threshold.")
    parser.add_argument("--max-children", type=int, help="Fail (exit 1) if child_count_max exceeds this threshold.")
    parser.add_argument(
        "--max-wakeups-per-sec",
        type=float,
        help="Fail (exit 1) if interrupt_wakeups_per_sec exceeds this threshold (macOS).",
    )
    args = parser.parse_args()
    if os.name != "posix":
        parser.error("idle benchmarks require a Unix process sampler")

    repo_root = Path(__file__).resolve().parent.parent
    if args.pid is not None:
        result = run_benchmark(
            pid=args.pid,
            warmup=args.warmup,
            duration=args.duration,
            interval=args.interval,
            measure_gpu=args.gpu,
        )
    else:
        binary = args.bin or discover_ringo_binary(repo_root)
        with LaunchedRingo(binary) as proc:
            result = run_benchmark(
                pid=proc.pid,
                warmup=args.warmup,
                duration=args.duration,
                interval=args.interval,
                measure_gpu=args.gpu,
            )

    if args.json:
        print(json.dumps(result, indent=2))
    else:
        print("Ringo Idle Efficiency Summary")
        print(f"  PID:                       {result['pid']}")
        print(f"  Window:                    {result['duration_s']}s ({result['samples']} samples)")
        print(f"  CPU (exact delta):         {result['avg_cpu_pct']:.4f}% ({result['cpu_time_ms']:.2f} ms)")
        print(f"  RSS (tree avg / max):      {result['rss_mb_avg']:.2f} MB / {result['rss_mb_max']:.2f} MB")
        if result["phys_footprint_mb_avg"] is not None:
            print(f"  Physical footprint (avg):  {result['phys_footprint_mb_avg']:.2f} MB")
        print(f"  Child processes max:       {result['child_count_max']}")
        if result["interrupt_wakeups_per_sec"] is not None:
            print(f"  Interrupt wakeups/sec:     {result['interrupt_wakeups_per_sec']:.2f}")
        if result["idle_wakeups_per_sec"] is not None:
            print(f"  Package idle wakeups/sec:  {result['idle_wakeups_per_sec']:.2f}")
        if result["gpu_device_util_pct_avg"] is not None:
            print(f"  macOS GPU Device %:        {result['gpu_device_util_pct_avg']:.1f}%")
        if result["gpu_renderer_util_pct_avg"] is not None:
            print(f"  macOS GPU Renderer %:      {result['gpu_renderer_util_pct_avg']:.1f}%")

    failures: list[str] = []
    if args.max_cpu_pct is not None and result["avg_cpu_pct"] > args.max_cpu_pct:
        failures.append(f"avg_cpu_pct {result['avg_cpu_pct']:.4f}% > {args.max_cpu_pct}%")
    if args.max_rss_mb is not None and result["rss_mb_max"] > args.max_rss_mb:
        failures.append(f"rss_mb_max {result['rss_mb_max']:.2f} MB > {args.max_rss_mb} MB")
    if args.max_children is not None and result["child_count_max"] > args.max_children:
        failures.append(f"child_count_max {result['child_count_max']} > {args.max_children}")
    if (
        args.max_wakeups_per_sec is not None
        and result["interrupt_wakeups_per_sec"] is not None
        and result["interrupt_wakeups_per_sec"] > args.max_wakeups_per_sec
    ):
        failures.append(
            f"interrupt_wakeups_per_sec {result['interrupt_wakeups_per_sec']:.2f} > {args.max_wakeups_per_sec}"
        )
    if failures:
        print("FAILED idle gates: " + "; ".join(failures), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

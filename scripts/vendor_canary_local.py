#!/usr/bin/env python3
"""Local unscheduled credentialed vendor canary.

Defaults to --dry-run (0 model calls) so accidental invocation never spends tokens or
plan quota. Pass --live explicitly to run a tiny 1-turn non-interactive probe per
available signed-in vendor CLI, launched the way Ringo launches a read turn (Codex through
`codex app-server`, as Ringo does), then check each stream with Ringo's own parser
(`ringo canary-parse`): a turn that does not finish, or an event type Ringo does not know, fails.
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent


PROMPT = "Reply with exactly: ok"


def probe_command(agent: str, binary: str) -> tuple[list[str], str | None]:
    """Returns (argv, stdin_text) for a 1-turn read-only streaming probe, launched the way Ringo launches a turn
    (cli/src/agent_command.rs). Codex's turn is a JSON-RPC conversation with `codex app-server`, so its stdin is
    written by `run_codex_probe` as the answers arrive, not up front."""
    if agent == "claude":
        message = json.dumps({"type": "user", "message": {"role": "user", "content": PROMPT}}) + "\n"
        return (
            [
                binary,
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--replay-user-messages",
                "--safe-mode",
                "--permission-prompts",
                "none",
                "--permission-mode",
                "default",
            ],
            message,
        )
    if agent == "codex":
        return ([binary, "app-server", "-c", "analytics.enabled=false"], None)
    if agent == "agy":
        payload = json.dumps({"event": "user", "message": {"content": PROMPT}}) + "\n"
        return (
            [binary, "--input-format", "stream-json", "--output-format", "stream-json"],
            payload,
        )
    raise ValueError(f"unsupported agent: {agent}")


def codex_requests(workdir: str) -> tuple[list[dict], dict]:
    """The requests Ringo sends `codex app-server` for a read turn: the handshake and thread first, then the turn,
    once the thread's id is known."""
    hello = [
        {"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "ringo-canary", "version": "0"}}},
        {"method": "initialized"},
        {"id": 2, "method": "thread/start", "params": {"cwd": workdir, "sandbox": "read-only", "approvalPolicy": "never"}},
    ]
    turn = {"id": 3, "method": "turn/start", "params": {"input": [{"type": "text", "text": PROMPT}]}}
    return hello, turn


def run_codex_probe(cmd: list[str], workdir: str, timeout: float = 90.0) -> tuple[int, str, str]:
    """Talks to `codex app-server` as Ringo does and returns (returncode, stdout, stderr) once the turn completes,
    fails, or the time runs out."""
    proc = subprocess.Popen(
        cmd,
        cwd=workdir,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    lines: queue.Queue[str | None] = queue.Queue()
    err_parts: list[str] = []

    def pump_out() -> None:
        assert proc.stdout is not None
        for line in proc.stdout:
            lines.put(line)
        lines.put(None)

    def pump_err() -> None:
        assert proc.stderr is not None
        err_parts.append(proc.stderr.read())

    pumps = [threading.Thread(target=pump_out, daemon=True), threading.Thread(target=pump_err, daemon=True)]
    for pump in pumps:
        pump.start()
    hello, turn = codex_requests(workdir)
    out: list[str] = []
    deadline = time.monotonic() + timeout

    def send(message: dict) -> None:
        assert proc.stdin is not None
        proc.stdin.write(json.dumps(message) + "\n")
        proc.stdin.flush()

    try:
        for message in hello:
            send(message)
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                break
            try:
                line = lines.get(timeout=left)
            except queue.Empty:
                break
            if line is None:
                break
            out.append(line)
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(event, dict):
                continue
            if event.get("id") == 2 and isinstance(event.get("result"), dict):
                thread_id = (event["result"].get("thread") or {}).get("id")
                if not thread_id:
                    break
                turn["params"]["threadId"] = thread_id
                send(turn)
            elif event.get("id") in (2, 3) and "error" in event:
                break
            elif event.get("method") == "turn/completed":
                break
    except (BrokenPipeError, OSError):
        pass
    finally:
        try:
            if proc.stdin is not None:
                proc.stdin.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        for pump in pumps:
            pump.join(timeout=5)
        for pipe in (proc.stdout, proc.stderr):
            if pipe is not None:
                pipe.close()
    while True:  # whatever came out after the last line read
        try:
            line = lines.get_nowait()
        except queue.Empty:
            break
        if line is not None:
            out.append(line)
    return proc.returncode, "".join(out), "".join(err_parts)


def find_ringo(explicit: str | None) -> str | None:
    """The `ringo` binary whose parser checks the probe's stream: --ringo, a local build, or the one on PATH."""
    if explicit:
        return explicit
    for build in ("release", "debug"):
        name = "ringo.exe" if os.name == "nt" else "ringo"
        candidate = REPO_ROOT / "cli" / "target" / build / name
        if candidate.is_file():
            return str(candidate)
    return shutil.which("ringo")


def parse_with_ringo(ringo: str, agent: str, stdout: str) -> dict:
    """Runs the probe's stdout through Ringo's own stream parser (`ringo canary-parse`)."""
    proc = subprocess.run(
        [ringo, "canary-parse", agent],
        input=stdout,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        check=False,
    )
    try:
        report = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {"finished": False, "error": f"ringo canary-parse exited {proc.returncode}: {_clean_tail(proc.stderr)}"}
    return report if isinstance(report, dict) else {"finished": False, "error": "ringo canary-parse gave no report"}


def probe_plan(agents: list[str]) -> list[dict]:
    plan = []
    for agent in agents:
        binary = shutil.which(agent)
        cmd = probe_command(agent, binary)[0] if binary else None
        plan.append(
            {
                "agent": agent,
                "installed": binary is not None,
                "binary": binary,
                "command": cmd,
                "prompt": PROMPT,
                "expected_model_calls": 1 if binary else 0,
            }
        )
    return plan


def _clean_tail(text: str) -> str:
    text = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", text)  # terminal colours (Codex's log lines)
    tail = text.strip().splitlines()[-1] if text.strip() else ""
    return "".join(ch for ch in tail if ord(ch) >= 0x20 and ord(ch) != 0x7F)[:200]


def run_live_probe(agent: str, binary: str, ringo: str | None) -> dict:
    """Runs one minimal read-only streaming turn against the vendor CLI, then checks its stream with Ringo's parser:
    the turn must finish with a reply and carry no event type Ringo does not know. Without a `ringo` binary
    (and without --no-parse) the probe fails, so a missing check never reads as a pass."""
    cmd, stdin_text = probe_command(agent, binary)
    with tempfile.TemporaryDirectory(prefix="ringo-canary-") as workdir:
        if agent == "codex":
            returncode, stdout, stderr = run_codex_probe(cmd, workdir)
        else:
            try:
                proc = subprocess.run(
                    cmd,
                    cwd=workdir,
                    input=stdin_text,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    timeout=90,
                    check=False,
                )
                returncode, stdout, stderr = proc.returncode, proc.stdout, proc.stderr
            except subprocess.TimeoutExpired as exc:
                returncode = -1
                stdout = exc.stdout if isinstance(exc.stdout, str) else ""
                stderr = "timed out after 90 s"
    json_lines = 0
    for line in stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            json.loads(line)
            json_lines += 1
        except json.JSONDecodeError:
            continue
    result = {
        "agent": agent,
        "returncode": returncode,
        "json_events": json_lines,
        "stderr_tail": _clean_tail(stderr),
    }
    # Codex's app-server is closed by the canary once the turn completes, so its exit status says nothing.
    ok = json_lines > 0 and (agent == "codex" or returncode == 0)
    if ringo is None:
        result["parse"] = "skipped"
    else:
        report = parse_with_ringo(ringo, agent, stdout)
        result["finished"] = bool(report.get("finished"))
        result["unknown_events"] = report.get("unknown_events") or {}
        if report.get("error"):
            result["parse_error"] = str(report["error"])[:200]
        ok = ok and result["finished"] and not result["unknown_events"]
    result["ok"] = ok
    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Local unscheduled credentialed vendor canary (defaults to --dry-run, 0 model calls)."
    )
    parser.add_argument(
        "--live",
        action="store_true",
        help="Execute live 1-turn probes against installed signed-in CLIs (uses plan quota).",
    )
    parser.add_argument("--agent", action="append", choices=["claude", "codex", "agy"], help="Filter agents.")
    parser.add_argument("--json", action="store_true", help="Emit JSON output.")
    parser.add_argument("--ringo", help="The ringo binary whose parser checks each stream (default: a local build or PATH).")
    parser.add_argument(
        "--no-parse",
        action="store_true",
        help="Skip the check with Ringo's parser (only counts JSON lines; unknown events go unnoticed).",
    )
    args = parser.parse_args(argv)
    ringo = None if args.no_parse else find_ringo(args.ringo)

    agents = args.agent or ["claude", "codex", "agy"]
    plan = probe_plan(agents)
    if not args.live:
        payload = {"mode": "dry_run", "model_calls": 0, "ringo": ringo, "probes": plan}
        if args.json:
            print(json.dumps(payload, indent=2))
        else:
            print("vendor_canary_local: dry-run (0 model calls). Pass --live to run 1-turn probes.")
            for item in plan:
                state = item["binary"] or "not installed"
                print(f"  - {item['agent']}: {state}")
            print(f"  parser check: {ringo or 'no ringo binary found (pass --ringo PATH)'}")
        return 0

    if ringo is None and not args.no_parse:
        print(
            "vendor_canary_local: no ringo binary to check the streams with; build cli/ or pass --ringo PATH "
            "(or --no-parse to only count JSON lines).",
            file=sys.stderr,
        )
        return 2

    results = []
    for item in plan:
        if not item["installed"] or not item["binary"]:
            results.append({"agent": item["agent"], "skipped": True, "ok": True})
            continue
        results.append(run_live_probe(item["agent"], item["binary"], ringo))

    all_ok = all(r["ok"] for r in results)
    payload = {"mode": "live", "ok": all_ok, "results": results}
    if args.json:
        print(json.dumps(payload, indent=2))
    else:
        for r in results:
            if r.get("skipped"):
                print(f"  [SKIP] {r['agent']} (not installed)")
            else:
                tag = "OK" if r["ok"] else "FAIL"
                unknown = ", ".join(f"{k} x{v}" for k, v in r.get("unknown_events", {}).items())
                detail = f" unknown events: {unknown}" if unknown else ""
                if r.get("parse") == "skipped":
                    detail += " (parser check skipped)"
                elif not r.get("finished"):
                    detail += f" not a finished turn: {r.get('parse_error', '')}"
                print(
                    f"  [{tag}] {r['agent']} rc={r['returncode']} events={r['json_events']}{detail} "
                    f"{r.get('stderr_tail', '')}"
                )
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Local unscheduled credentialed vendor canary.

Defaults to --dry-run (0 model calls) so accidental invocation never spends tokens or
plan quota. Pass --live explicitly to run a tiny 1-turn non-interactive probe per
available signed-in vendor CLI using Ringo's exact streaming flags.
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys


def probe_command(agent: str, binary: str) -> tuple[list[str], str | None]:
    """Returns (argv, stdin_text) for a 1-turn non-interactive streaming probe."""
    prompt = "Reply with exactly: ok"
    if agent == "claude":
        return (
            [
                binary,
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--safe-mode",
                "--permission-prompts",
                "none",
                prompt,
            ],
            None,
        )
    if agent == "codex":
        return ([binary, "exec", "--json", prompt], None)
    if agent == "agy":
        payload = json.dumps({"event": "user", "message": {"content": prompt}}) + "\n"
        return (
            [binary, "--input-format", "stream-json", "--output-format", "stream-json"],
            payload,
        )
    raise ValueError(f"unsupported agent: {agent}")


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
                "prompt": "Reply with exactly: ok",
                "expected_model_calls": 1 if binary else 0,
            }
        )
    return plan


def _clean_tail(text: str) -> str:
    tail = text.strip().splitlines()[-1] if text.strip() else ""
    return "".join(ch for ch in tail if ord(ch) >= 0x20 and ord(ch) != 0x7F)[:200]


def run_live_probe(agent: str, binary: str) -> dict:
    """Runs one minimal non-interactive streaming turn against the vendor CLI."""
    cmd, stdin_text = probe_command(agent, binary)
    proc = subprocess.run(
        cmd,
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=90,
        check=False,
    )
    json_lines = 0
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            json.loads(line)
            json_lines += 1
        except json.JSONDecodeError:
            continue
    return {
        "agent": agent,
        "returncode": proc.returncode,
        "json_events": json_lines,
        "ok": proc.returncode == 0 and json_lines > 0,
        "stderr_tail": _clean_tail(proc.stderr),
    }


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
    args = parser.parse_args(argv)

    agents = args.agent or ["claude", "codex", "agy"]
    plan = probe_plan(agents)
    if not args.live:
        payload = {"mode": "dry_run", "model_calls": 0, "probes": plan}
        if args.json:
            print(json.dumps(payload, indent=2))
        else:
            print("vendor_canary_local: dry-run (0 model calls). Pass --live to run 1-turn probes.")
            for item in plan:
                state = item["binary"] or "not installed"
                print(f"  - {item['agent']}: {state}")
        return 0

    results = []
    for item in plan:
        if not item["installed"] or not item["binary"]:
            results.append({"agent": item["agent"], "skipped": True, "ok": True})
            continue
        results.append(run_live_probe(item["agent"], item["binary"]))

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
                print(
                    f"  [{tag}] {r['agent']} rc={r['returncode']} events={r['json_events']} "
                    f"{r.get('stderr_tail', '')}"
                )
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())

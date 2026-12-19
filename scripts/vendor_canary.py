#!/usr/bin/env python3
"""Uncredentialed vendor CLI release canary.

Checks installed vendor CLIs against Ringo's tested_versions table in cli/src/updates.rs
and verifies required CLI flags (matching cli/src/agent_command.rs), Codex `-c` config
overrides, and Codex app-server JSON schemas without making any model calls or using
credentials.

Exit codes:
  0: All contract checks passed (and versions are tested when --fail-on-untested is set).
  1: Hard contract break (missing required CLI flag, broken Codex -c flag, missing Codex
     schema method, or untested version under --fail-on-untested).
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
UPDATES_RS = REPO_ROOT / "cli" / "src" / "updates.rs"

# Exact flags Ringo passes in cli/src/agent_command.rs.
REQUIRED_CLI_FLAGS: dict[str, tuple[list[str], list[str]]] = {
    "claude": (
        ["--help"],
        [
            "--output-format",
            "--input-format",
            "--verbose",
            "--include-partial-messages",
            "--replay-user-messages",
            "--resume",
            "--permission-prompt-tool",
            "--disallowed-tools",
        ],
    ),
    "codex": (
        ["app-server", "--help"],
        ["--help", "-c"],
    ),
    "agy": (
        ["--help"],
        [
            "--input-format",
            "--output-format",
            "--settings",
            "--conversation",
        ],
    ),
}

REQUIRED_CODEX_SCHEMA_MARKERS = (
    "thread/start",
    "turn/start",
    "turn/steer",
    "turn/completed",
    "item/completed",
    "thread/tokenUsage/updated",
)


def parse_tested_versions(updates_rs: Path = UPDATES_RS) -> dict[str, list[str]]:
    """Extracts tested_versions from cli/src/updates.rs as the single source of truth."""
    text = updates_rs.read_text(encoding="utf-8")
    result: dict[str, list[str]] = {}
    for agent in ("claude", "codex", "agy"):
        m = re.search(rf'"{agent}"\s*=>\s*&\[([^\]]*)\]', text)
        if m:
            result[agent] = re.findall(r'"([^"]+)"', m.group(1))
        else:
            result[agent] = []
    return result


def extract_semver(text: str) -> str | None:
    m = re.search(r"\d+\.\d+\.\d+", text)
    return m.group(0) if m else None


def run_cmd(cmd: list[str], timeout: int = 15) -> tuple[int, str, str]:
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return proc.returncode, proc.stdout, proc.stderr
    except (OSError, subprocess.TimeoutExpired) as exc:
        return -1, "", str(exc)


_MAX_SCHEMA_FILE_BYTES = 2 * 1024 * 1024
_MAX_SCHEMA_CORPUS_BYTES = 16 * 1024 * 1024


def check_codex_config_flag(codex_bin: str) -> tuple[bool, str | None]:
    """Verifies `codex app-server -c analytics.enabled=false --help` is accepted (0.175+ -c recheck)."""
    rc, _out, err = run_cmd([codex_bin, "app-server", "-c", "analytics.enabled=false", "--help"], timeout=15)
    if rc != 0:
        return False, f"`codex app-server -c analytics.enabled=false --help` exited {rc}: {err.strip()[:160]}"
    return True, None


def check_codex_schema(codex_bin: str) -> tuple[bool, list[str]]:
    """Runs `codex app-server generate-json-schema --out <tmp>` and checks required methods."""
    with tempfile.TemporaryDirectory(prefix="ringo-codex-schema-") as tmp:
        rc, _out, err = run_cmd([codex_bin, "app-server", "generate-json-schema", "--out", tmp], timeout=20)
        if rc != 0:
            return False, [f"generate-json-schema failed (rc={rc}): {err.strip()[:200]}"]
        corpus_parts: list[str] = []
        total_bytes = 0
        for path in sorted(Path(tmp).rglob("*.json")):
            if path.is_symlink() or not path.is_file():
                continue
            try:
                size = path.lstat().st_size
                if size > _MAX_SCHEMA_FILE_BYTES or total_bytes + size > _MAX_SCHEMA_CORPUS_BYTES:
                    continue
                text = path.read_text(encoding="utf-8", errors="replace")
                corpus_parts.append(text)
                total_bytes += size
            except OSError:
                continue
        corpus = "\n".join(corpus_parts)
        if not corpus:
            return False, ["generate-json-schema produced no .json files"]
        missing = [marker for marker in REQUIRED_CODEX_SCHEMA_MARKERS if marker not in corpus]
        return len(missing) == 0, missing


def check_agent(
    agent: str,
    tested: list[str],
    *,
    binary_override: str | None = None,
    check_schema: bool = True,
    fail_on_untested: bool = False,
) -> dict:
    binary = binary_override or shutil.which(agent)
    if not binary:
        return {
            "agent": agent,
            "installed": False,
            "version": None,
            "tested": False,
            "hard_failures": [],
            "warnings": [],
        }

    rc_ver, out_ver, err_ver = run_cmd([binary, "--version"])
    version = extract_semver(f"{out_ver} {err_ver}") if rc_ver == 0 else None

    hard_failures: list[str] = []
    warnings: list[str] = []

    if version is None:
        msg = f"{agent} --version returned no semver (rc={rc_ver})"
        if fail_on_untested:
            hard_failures.append(msg)
        else:
            warnings.append(msg)
    elif version not in tested:
        msg = f"{agent} {version} is not in tested_versions ({', '.join(tested)})"
        if fail_on_untested:
            hard_failures.append(msg)
        else:
            warnings.append(msg)

    help_args, required_flags = REQUIRED_CLI_FLAGS[agent]
    rc_help, out_help, err_help = run_cmd([binary, *help_args])
    help_text = f"{out_help}\n{err_help}"
    if rc_help != 0:
        hard_failures.append(f"`{agent} {' '.join(help_args)}` exited {rc_help}")
    else:
        for flag in required_flags:
            if flag not in help_text:
                hard_failures.append(f"missing required flag `{flag}` in `{agent} {' '.join(help_args)}`")

    if agent == "codex":
        ok_c, err_c = check_codex_config_flag(binary)
        if not ok_c and err_c:
            hard_failures.append(err_c)
        if check_schema:
            ok_schema, missing_markers = check_codex_schema(binary)
            if not ok_schema:
                hard_failures.append(f"codex schema check failed: {', '.join(missing_markers)}")

    return {
        "agent": agent,
        "installed": True,
        "version": version,
        "tested": version in tested if version else False,
        "hard_failures": hard_failures,
        "warnings": warnings,
    }


def run_canary(
    agents: list[str] | None = None,
    *,
    updates_rs: Path = UPDATES_RS,
    binaries: dict[str, str] | None = None,
    check_schema: bool = True,
    fail_on_untested: bool = False,
) -> dict:
    tested_map = parse_tested_versions(updates_rs)
    selected = agents or ["claude", "codex", "agy"]
    results = []
    for agent in selected:
        results.append(
            check_agent(
                agent,
                tested_map.get(agent, []),
                binary_override=(binaries or {}).get(agent),
                check_schema=check_schema,
                fail_on_untested=fail_on_untested,
            )
        )
    hard_failures = [f"{r['agent']}: {msg}" for r in results for msg in r["hard_failures"]]
    warnings = [f"{r['agent']}: {msg}" for r in results for msg in r["warnings"]]
    return {
        "ok": len(hard_failures) == 0,
        "hard_failures": hard_failures,
        "warnings": warnings,
        "agents": results,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run uncredentialed vendor CLI release canary.")
    parser.add_argument("--json", action="store_true", help="Emit JSON report on stdout.")
    parser.add_argument("--no-schema", action="store_true", help="Skip codex generate-json-schema check.")
    parser.add_argument(
        "--fail-on-untested",
        action="store_true",
        help="Treat untested vendor CLI versions as hard failures (exit 1).",
    )
    parser.add_argument("--agent", action="append", choices=["claude", "codex", "agy"], help="Filter agents.")
    args = parser.parse_args(argv)

    report = run_canary(
        args.agent,
        check_schema=not args.no_schema,
        fail_on_untested=args.fail_on_untested,
    )
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        for r in report["agents"]:
            if not r["installed"]:
                print(f"  - {r['agent']}: not installed")
                continue
            status = "FAIL" if r["hard_failures"] else ("WARN" if r["warnings"] else "OK")
            print(f"  [{status}] {r['agent']} {r['version'] or 'unknown'}")
            for w in r["warnings"]:
                print(f"      warn: {w}")
            for f in r["hard_failures"]:
                print(f"      FAIL: {f}")
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())

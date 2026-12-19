"""Unit tests for scripts/vendor_canary.py and scripts/vendor_canary_local.py."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import vendor_canary  # noqa: E402
import vendor_canary_local  # noqa: E402


def _make_fake_cli(directory: Path, name: str, py_body: str) -> Path:
    """Creates a cross-platform fake CLI executable (POSIX shell wrapper or Windows .cmd)."""
    py_path = directory / f"{name}_impl.py"
    py_path.write_text(py_body, encoding="utf-8")
    if os.name == "nt":
        cmd_path = directory / f"{name}.cmd"
        cmd_path.write_text(f'@echo off\r\n"{sys.executable}" "{py_path}" %*\r\n', encoding="utf-8")
        return cmd_path
    sh_path = directory / name
    sh_path.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{py_path}" "$@"\n', encoding="utf-8")
    sh_path.chmod(sh_path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return sh_path


class VendorCanaryTests(unittest.TestCase):
    def test_parse_tested_versions_includes_latest_entries(self) -> None:
        tested = vendor_canary.parse_tested_versions()
        self.assertIn("2.1.353", tested["claude"])
        self.assertIn("0.179.0", tested["codex"])
        self.assertIn("1.5.8", tested["agy"])
        self.assertNotIn("1.6.1", tested["agy"])

    def test_untested_version_warns_by_default_and_fails_with_flag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            claude_untested = _make_fake_cli(
                tmp_path,
                "claude-untested",
                """import sys
if len(sys.argv) > 1 and sys.argv[1] == "--version":
    print("2.1.999 (Claude Code)")
    sys.exit(0)
print("--output-format --input-format --verbose --include-partial-messages --replay-user-messages --resume --permission-prompt-tool --disallowed-tools")
""",
            )
            report = vendor_canary.run_canary(
                ["claude"],
                binaries={"claude": str(claude_untested)},
                check_schema=False,
            )
            self.assertTrue(report["ok"], "Untested patch version soft-warns when fail_on_untested=False")
            self.assertEqual(len(report["warnings"]), 1)
            self.assertIn("2.1.999", report["warnings"][0])

            strict_report = vendor_canary.run_canary(
                ["claude"],
                binaries={"claude": str(claude_untested)},
                check_schema=False,
                fail_on_untested=True,
            )
            self.assertFalse(strict_report["ok"], "Untested version must fail when fail_on_untested=True")
            self.assertTrue(any("2.1.999" in f for f in strict_report["hard_failures"]))

            claude_broken = _make_fake_cli(
                tmp_path,
                "claude-broken",
                """import sys
if len(sys.argv) > 1 and sys.argv[1] == "--version":
    print("2.1.353 (Claude Code)")
    sys.exit(0)
print("--output-format --verbose")
""",
            )
            broken_report = vendor_canary.run_canary(
                ["claude"],
                binaries={"claude": str(claude_broken)},
                check_schema=False,
            )
            self.assertFalse(broken_report["ok"], "Missing required CLI flag must hard-fail")
            self.assertTrue(any("--permission-prompt-tool" in f for f in broken_report["hard_failures"]))

    def test_codex_schema_and_config_flag_checks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            good_codex = _make_fake_cli(
                tmp_path,
                "codex-good",
                """import pathlib, sys
args = sys.argv[1:]
if args == ["--version"]:
    print("codex-cli 0.179.0")
    sys.exit(0)
if args[:1] == ["app-server"] and "--help" in args:
    print("Usage: codex app-server [-c KEY=VALUE] --help")
    sys.exit(0)
if args[:2] == ["app-server", "generate-json-schema"]:
    out = pathlib.Path(args[args.index("--out") + 1])
    (out / "schema.json").write_text(
        '{"methods": ["thread/start", "turn/start", "turn/steer", "turn/completed", "item/completed", "thread/tokenUsage/updated"]}',
        encoding="utf-8",
    )
    sys.exit(0)
sys.exit(2)
""",
            )
            report = vendor_canary.run_canary(["codex"], binaries={"codex": str(good_codex)}, check_schema=True)
            self.assertTrue(report["ok"], report)
            self.assertEqual(report["warnings"], [])

            bad_c_codex = _make_fake_cli(
                tmp_path,
                "codex-bad-c",
                """import sys
args = sys.argv[1:]
if args == ["--version"]:
    print("codex-cli 0.179.0")
    sys.exit(0)
if args == ["app-server", "--help"]:
    print("Usage: codex app-server [-c KEY=VALUE] --help")
    sys.exit(0)
if "-c" in args:
    print("error: unexpected argument '-c'", file=sys.stderr)
    sys.exit(2)
sys.exit(0)
""",
            )
            bad_c_report = vendor_canary.run_canary(
                ["codex"], binaries={"codex": str(bad_c_codex)}, check_schema=False
            )
            self.assertFalse(bad_c_report["ok"])
            self.assertTrue(any("-c analytics.enabled=false" in f for f in bad_c_report["hard_failures"]))

            bad_schema_codex = _make_fake_cli(
                tmp_path,
                "codex-bad-schema",
                """import pathlib, sys
args = sys.argv[1:]
if args == ["--version"]:
    print("codex-cli 0.179.0")
    sys.exit(0)
if args[:1] == ["app-server"] and "--help" in args:
    print("Usage: codex app-server [-c KEY=VALUE] --help")
    sys.exit(0)
if args[:2] == ["app-server", "generate-json-schema"]:
    out = pathlib.Path(args[args.index("--out") + 1])
    (out / "schema.json").write_text('{"methods": ["thread/start"]}', encoding="utf-8")
    sys.exit(0)
sys.exit(2)
""",
            )
            bad_report = vendor_canary.run_canary(
                ["codex"], binaries={"codex": str(bad_schema_codex)}, check_schema=True
            )
            self.assertFalse(bad_report["ok"])
            self.assertTrue(any("turn/steer" in f for f in bad_report["hard_failures"]))

    def test_local_canary_defaults_to_dry_run_with_zero_model_calls(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(REPO_ROOT / "scripts" / "vendor_canary_local.py"), "--json"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        data = json.loads(proc.stdout)
        self.assertEqual(data["mode"], "dry_run")
        self.assertEqual(data["model_calls"], 0)
        self.assertEqual(len(vendor_canary_local.probe_plan(["claude"])), 1)
        cmd, _stdin = vendor_canary_local.probe_command("claude", "/usr/bin/claude")
        self.assertNotIn("run", cmd)
        self.assertIn("--output-format", cmd)


if __name__ == "__main__":
    unittest.main()

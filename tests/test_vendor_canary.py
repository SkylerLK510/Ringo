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
print("--output-format --input-format --verbose --include-partial-messages --replay-user-messages --resume --permission-prompt-tool --disallowed-tools --safe-mode --permission-prompts --permission-mode --settings --strict-mcp-config --mcp-config --allowedTools --model --tools --effort --agent --disable-slash-commands --system-prompt-snapshot")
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

            # `--agents` in the help text does not stand in for a removed `--agent`
            claude_renamed = _make_fake_cli(
                tmp_path,
                "claude-renamed",
                """import sys
if len(sys.argv) > 1 and sys.argv[1] == "--version":
    print("2.1.353 (Claude Code)")
    sys.exit(0)
print("%s".replace("--agent ", "--agents "))
"""
                % "--output-format --input-format --verbose --include-partial-messages --replay-user-messages --resume --permission-prompt-tool --disallowed-tools --safe-mode --permission-prompts --permission-mode --settings --strict-mcp-config --mcp-config --allowedTools --model --tools --effort --agent --disable-slash-commands --system-prompt-snapshot",
            )
            renamed = vendor_canary.run_canary(["claude"], binaries={"claude": str(claude_renamed)}, check_schema=False)
            self.assertEqual(renamed["hard_failures"], ["claude: missing required flag `--agent` in `claude --help`"])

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
    print("Usage: codex app-server [-c KEY=VALUE] [--print-startup-config] --help")
    sys.exit(0)
if args[:1] == ["app-server"] and "--print-startup-config" in args:
    keys = [args[i + 1].split("=")[0] for i, a in enumerate(args) if a == "-c"]
    if any(k.startswith("ringo_canary_unknown_key") for k in keys):
        print('{"error":{"message":"unknown configuration field `ringo_canary_unknown_key`"}}')
        sys.exit(1)
    print('{"appServerVersion":"0.179.0"}')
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

            # A release that drops one of the -c keys Ringo passes: `--help` still exits 0, the loaded config does not.
            dropped_key_codex = _make_fake_cli(
                tmp_path,
                "codex-dropped-key",
                """import sys
args = sys.argv[1:]
if args == ["--version"]:
    print("codex-cli 0.180.0")
    sys.exit(0)
if args[:1] == ["app-server"] and "--help" in args:
    print("Usage: codex app-server [-c KEY=VALUE] [--print-startup-config] --help")
    sys.exit(0)
if "--print-startup-config" in args:
    if any(a.startswith("features.goals") for a in args):
        print('{"error":{"message":"unknown configuration field `features.goals` for -c/--config"}}')
    print('{"error":{"message":"unknown configuration field"}}') if "ringo_canary_unknown_key=1" in args else None
    sys.exit(1 if any(a.startswith(("features.goals", "ringo_canary")) for a in args) else 0)
sys.exit(0)
""",
            )
            dropped = vendor_canary.run_canary(["codex"], binaries={"codex": str(dropped_key_codex)}, check_schema=False)
            self.assertFalse(dropped["ok"])
            self.assertTrue(any("features.goals" in f for f in dropped["hard_failures"]), dropped)

            # A release that stops checking -c keys at all cannot prove them: a warning, not a silent pass.
            lax_codex = _make_fake_cli(
                tmp_path,
                "codex-lax",
                """import sys
args = sys.argv[1:]
if args == ["--version"]:
    print("codex-cli 0.179.0")
    sys.exit(0)
if args[:1] == ["app-server"] and "--help" in args:
    print("Usage: codex app-server [-c KEY=VALUE] [--print-startup-config] --help")
sys.exit(0)
""",
            )
            lax = vendor_canary.run_canary(["codex"], binaries={"codex": str(lax_codex)}, check_schema=False)
            self.assertTrue(lax["ok"], lax)
            self.assertTrue(any("unknown -c key" in w for w in lax["warnings"]), lax)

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
        cmd, stdin = vendor_canary_local.probe_command("claude", "/usr/bin/claude")
        self.assertNotIn("run", cmd)
        self.assertIn("--output-format", cmd)
        self.assertEqual(json.loads(stdin)["message"]["content"], vendor_canary_local.PROMPT)
        codex_cmd, _ = vendor_canary_local.probe_command("codex", "/usr/bin/codex")
        self.assertEqual(codex_cmd[1], "app-server", "the probe drives the same app-server Ringo's turns use")

    def test_local_live_probe_drives_codex_app_server_and_fails_on_unknown_events(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            # A fake `codex app-server`: answers the handshake, the thread and the turn like codex-cli 0.179.0,
            # then sends an event type Ringo's parser does not know before the turn completes.
            fake_codex = _make_fake_cli(
                tmp_path,
                "codex",
                """import json, sys
assert sys.argv[1] == "app-server", sys.argv
for line in sys.stdin:
    m = json.loads(line)
    if m.get("id") == 1:
        print(json.dumps({"id": 1, "result": {"userAgent": "codex/0.179.0"}}), flush=True)
    elif m.get("id") == 2:
        print(json.dumps({"id": 2, "result": {"thread": {"id": "t1"}}}), flush=True)
    elif m.get("id") == 3:
        assert m["params"]["threadId"] == "t1", m
        assert m["params"]["input"][0]["text"] == "Reply with exactly: ok", m
        print(json.dumps({"id": 3, "result": {"turn": {"id": "u1", "status": "inProgress"}}}), flush=True)
        print(json.dumps({"method": "future/notice", "params": {}}), flush=True)
        print(json.dumps({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "completed"}}}), flush=True)
""",
            )
            # A fake `ringo canary-parse`: reports what Ringo's parser would for the stream on stdin.
            fake_ringo = _make_fake_cli(
                tmp_path,
                "ringo",
                """import json, sys
assert sys.argv[1:] == ["canary-parse", "codex"], sys.argv
events = [json.loads(l) for l in sys.stdin if l.strip()]
unknown = {}
for e in events:
    if e.get("method", "").startswith("future/"):
        unknown[e["method"]] = unknown.get(e["method"], 0) + 1
done = any(e.get("method") == "turn/completed" for e in events)
print(json.dumps({"finished": done, "unknown_events": unknown}))
""",
            )
            result = vendor_canary_local.run_live_probe("codex", str(fake_codex), str(fake_ringo))
            self.assertEqual(result["json_events"], 5, result)
            self.assertTrue(result["finished"], result)
            self.assertEqual(result["unknown_events"], {"future/notice": 1})
            self.assertFalse(result["ok"], "an event type Ringo does not know fails the canary")

            skipped = vendor_canary_local.run_live_probe("codex", str(fake_codex), None)
            self.assertEqual(skipped["parse"], "skipped")


if __name__ == "__main__":
    unittest.main()

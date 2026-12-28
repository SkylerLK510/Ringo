"""Comprehensive regression tests for Wave 1 & Wave 2 hardcoded-implementation fixes."""

from __future__ import annotations

import importlib
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
if str(ROOT / "src") not in sys.path:
    sys.path.insert(0, str(ROOT / "src"))

import src.harness as harness
import src.ledger as ledger
import src.research as research
import src.routing as routing
import src.turnrun_codex as turnrun_codex
import src.turnrun_codex_bridge as turnrun_codex_bridge
import src.turnrun_native as turnrun_native
import src.turnrun_native_bridge as turnrun_native_bridge
import src.vendors as vendors
import local_worker.adapters as lw_adapters
from local_worker.config import Config as LwConfig
from local_worker.control import Deadline, StopControl


def _sample_lw_config(options: dict | None = None) -> LwConfig:
    raw = {
        "schema_version": 1,
        "policy": "local",
        "endpoint": "http://127.0.0.1:11434",
        "model": "qwen3:8b",
        "allow_unpinned_model": True,
    }
    if options is not None:
        raw["options"] = options
    return LwConfig.from_dict(raw)


class HarnessCatalogAndFloorTests(unittest.TestCase):
    def test_load_model_catalog_respects_env_override(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            custom = Path(tmp) / "models.json"
            custom.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "units": {"codex_credits": 4000000, "claude_weighted_tokens": 40},
                        "codex_credits": {
                            "gpt-custom-1": {"input": 10, "cache_read": 1, "cache_write": 10, "output": 50}
                        },
                        "claude_weights": {
                            "claude-custom-1": {"input": 40, "cache_read": 2, "cache_write": 80, "output": 200}
                        },
                    }
                ),
                encoding="utf-8",
            )
            with mock.patch.dict(os.environ, {"RINGO_MODEL_CATALOG": str(custom)}):
                loaded = harness.load_model_catalog()
            self.assertIn("gpt-custom-1", loaded["codex_credits"])
            self.assertIn("claude-custom-1", loaded["claude_weights"])

    def test_load_model_catalog_fails_fast_on_missing_or_invalid_override(self) -> None:
        with mock.patch.dict(os.environ, {"RINGO_MODEL_CATALOG": "/nonexistent/path/models.json"}):
            with self.assertRaises(ValueError):
                harness.load_model_catalog()

        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.json"
            bad.write_text("{not-json", encoding="utf-8")
            with mock.patch.dict(os.environ, {"RINGO_MODEL_CATALOG": str(bad)}):
                with self.assertRaises(ValueError):
                    harness.load_model_catalog()

    def test_limit_for_honors_explicit_and_env_hard_floor(self) -> None:
        self.assertEqual(harness.limit_for(10, hard_floor_s=45), 45)
        self.assertEqual(harness.limit_for(30, hard_floor_s=45), 60)
        self.assertEqual(harness.limit_for(300, hard_floor_s=45), 600)
        with mock.patch.dict(os.environ, {"RINGO_HARD_FLOOR_S": "120"}):
            reloaded = importlib.reload(harness)
            self.assertEqual(reloaded.limit_for(30), 120)
            self.assertEqual(reloaded.limit_for(300), 600)
        importlib.reload(harness)

    def test_claude_id_strips_ascii_date_suffix_only(self) -> None:
        self.assertEqual(harness.claude_id("claude-opus-4-20260514"), "claude-opus-4")
        self.assertEqual(harness.claude_id("x-١٢٣٤٥٦٧٨"), "x-١٢٣٤٥٦٧٨")


    def test_the_catalog_the_defaults_and_the_rust_table_agree(self) -> None:
        catalog = harness.load_model_catalog(ROOT / "catalog/models.json")
        self.assertEqual(catalog["units"], harness._DEFAULT_WEIGHT_UNITS)
        self.assertEqual(catalog["codex_credits"], harness._DEFAULT_CODEX_CREDITS)
        self.assertEqual(catalog["claude_weights"], harness._DEFAULT_CLAUDE_WEIGHTS)
        rust = (ROOT / "cli/src/rt/harness.rs").read_text(encoding="utf-8")
        rows = {name: [int(n) for n in rates.split(",")]
                for name, rates in re.findall(r'\("((?:gpt|claude)-[^"]+)", \[([0-9, ]+)\]\)', rust)}
        self.assertEqual(rows, {name: [rates[key] for key in harness.WEIGHT_KEYS]
                                for table in ("codex_credits", "claude_weights")
                                for name, rates in catalog[table].items()})


class VendorsRegistryTests(unittest.TestCase):
    def test_vendor_of_and_program_of_consistency(self) -> None:
        self.assertEqual(vendors.vendor_of("claude"), "claude")
        self.assertEqual(vendors.vendor_of("codex"), "codex")
        self.assertEqual(vendors.vendor_of("unknown-backend"), "unknown")
        import shlex
        self.assertEqual(vendors.program_of("claude -p --model opus", shlex.split), "claude")
        self.assertEqual(vendors.program_of("codex exec", shlex.split), "codex")
        for vendor in ("claude", "codex"):
            self.assertEqual(vendors.vendor_of(f"{vendor}-api"), vendor)
            self.assertEqual(vendors.program_of(f"{vendor}-api@some-model", shlex.split), vendor)
        self.assertIn("codex-chatgpt", vendors.OTHER_VENDOR["claude"])
        self.assertIn("claude", vendors.OTHER_VENDOR["codex"])

    def test_detect_author_uses_centralized_env_vars(self) -> None:
        self.assertEqual(vendors.detect_author({}), "unknown")
        self.assertEqual(vendors.detect_author({"CLAUDECODE": "1"}), "claude")


class CodexModelConfigTests(unittest.TestCase):
    def test_bridge_arguments_accepts_explicit_model_override(self) -> None:
        args = turnrun_codex_bridge.arguments(model="gpt-custom-codex")
        self.assertIn('model="gpt-custom-codex"', args)

    def test_the_codex_model_can_be_chosen_from_those_the_catalog_prices(self) -> None:
        for model, accepted in (("gpt-6-sol", True), ("gpt-not-priced-9", False)):
            with self.subTest(model=model), mock.patch.dict(os.environ, {"RINGO_CODEX_MODEL": model}):
                reloaded = importlib.reload(turnrun_codex)
                self.assertEqual(reloaded.DEFAULT_MODEL, model)
                self.assertEqual(model in reloaded.allowed_codex_models(), accepted)
        importlib.reload(turnrun_codex)


class NativeDiagnosticsAndBridgeTests(unittest.TestCase):
    def test_structured_error_code_takes_precedence_over_generic_status(self) -> None:
        events = [
            {
                "type": "result",
                "is_error": True,
                "error": {"type": "rate_limit_error", "message": "HTTP 400 too many requests"},
                "result": "API Error: 400",
            }
        ]
        diag = turnrun_native.native_diagnostics(events, "")
        self.assertEqual(diag.get("provider_error_category"), "rate_limited")

    def test_the_most_exact_error_wins(self) -> None:
        def category(*events):
            return turnrun_native.native_diagnostics(list(events), "")["provider_error_category"]

        final = {"type": "result", "is_error": True, "result": "API Error"}
        both = {"type": "invalid_request_error", "code": "model_not_found"}
        self.assertEqual(category({**final, "error": both}), "model_unavailable")
        self.assertEqual(category({**final, "error": {"type": "invalid_request_error"}}), "invalid_request")
        self.assertEqual(category({"type": "error", "error": {"type": "rate_limit_error"}}, final), "rate_limited")
        old = "Claude Code 1.0 does not support this model"
        self.assertEqual(category({**final, "result": old, "error": {"type": "invalid_request_error"}}),
                         "native_cli_incompatible")
        recovered = {"type": "error", "error": {"type": "rate_limit_error"}}
        self.assertIsNone(category(recovered, {"type": "result", "is_error": False, "result": "done"}))

    def test_specific_prose_beats_generic_http_status(self) -> None:
        events = [
            {
                "type": "result",
                "is_error": True,
                "result": "API Error: 404 model_not_found: requested model is unavailable",
            }
        ]
        diag = turnrun_native.native_diagnostics(events, "")
        self.assertEqual(diag.get("provider_error_category"), "model_unavailable")

    def test_mcp_rpc_timeout_derived_from_tool_timeout_plus_grace(self) -> None:
        self.assertEqual(
            turnrun_native_bridge.MCP_RPC_TIMEOUT_S,
            turnrun_native_bridge.MCP_TOOL_TIMEOUT_S + turnrun_native_bridge.RPC_WAIT_GRACE_S,
        )
        self.assertGreater(turnrun_native_bridge.RPC_WAIT_GRACE_S, 0)


class ResearchRoutingLedgerTests(unittest.TestCase):
    def test_research_backends_respect_env_overrides(self) -> None:
        with mock.patch.dict(
            os.environ,
            {"RINGO_SEARCH_BACKEND": "claude-search", "RINGO_WRITE_BACKEND": "codex-chatgpt"},
        ):
            reloaded = importlib.reload(research)
            self.assertEqual(reloaded.SEARCH_BACKEND, "claude-search")
            self.assertEqual(reloaded.WRITE_BACKEND, "codex-chatgpt")
        importlib.reload(research)

    def test_routing_thresholds_and_expanded_code_exts(self) -> None:
        with mock.patch.dict(
            os.environ,
            {"RINGO_MIN_STATS_RECEIPTS": "12", "RINGO_MIN_AUTO_SAMPLES": "9"},
        ):
            reloaded = importlib.reload(routing)
            self.assertEqual(reloaded.DEFAULT_MIN_STATS_RECEIPTS, 12)
            self.assertEqual(reloaded.DEFAULT_MIN_AUTO_SAMPLES, 9)
        importlib.reload(routing)
        for ext in (".scala", ".ex", ".cs", ".dart", ".php", ".tf", ".proto", ".graphql", ".nix"):
            self.assertIn(ext, routing._CODE_EXTS, f"{ext} should be in routing._CODE_EXTS")

    def test_every_part_of_ringo_uses_the_same_state_folder(self) -> None:
        with mock.patch.dict(os.environ, {"XDG_DATA_HOME": "/elsewhere", "LOCALAPPDATA": "/elsewhere"}):
            os.environ.pop("RINGO_RELEASE_HOME", None)
            self.assertEqual(ledger.state_root(), Path.home() / ".local/share/ringo")
            os.environ["RINGO_RELEASE_HOME"] = "/chosen"
            self.assertEqual(ledger.state_root(), Path("/chosen"))
        for script in ("install.sh", "scripts/install_local.sh"):
            self.assertIn('STATE="${RINGO_RELEASE_HOME:-$HOME/.local/share/ringo}"', (ROOT / script).read_text())


class LocalWorkerAdapterTests(unittest.TestCase):
    def test_no_setting_certifies_a_local_runtime(self) -> None:
        with mock.patch.dict(os.environ, {"RINGO_LOCAL_WORKER_CERTIFIED": "1"}):
            with self.assertRaises(lw_adapters.InferenceUnavailable):
                lw_adapters.build_adapter(_sample_lw_config())

    def test_ollama_http_adapter_clamps_timeout_to_stop_deadline(self) -> None:
        cfg = _sample_lw_config(options={"read_timeout_s": 120.0})
        adapter = lw_adapters.OllamaHttpAdapter(cfg)
        stop = StopControl(Deadline(2.0))
        captured: dict[str, object] = {}

        class _FakeConn:
            sock = mock.MagicMock()

            def __init__(self, host, port, timeout=None):
                captured["timeout"] = timeout

            def connect(self):
                pass

            def request(self, *a, **kw):
                pass

            def getresponse(self):
                class _Resp:
                    status = 200
                    reason = "OK"

                    def __init__(self):
                        self._lines = [json.dumps({"response": "ok", "done": True}).encode("utf-8") + b"\n", b""]

                    def readline(self, *a):
                        return self._lines.pop(0) if self._lines else b""

                    def read(self):
                        return json.dumps({"response": "ok", "done": True}).encode("utf-8")

                return _Resp()

            def close(self):
                pass

        with mock.patch("http.client.HTTPConnection", side_effect=_FakeConn):
            res = adapter.generate("hello", stop)
        self.assertEqual(res.text, "ok")
        self.assertIsNotNone(captured.get("timeout"))
        self.assertLessEqual(float(captured["timeout"]), 2.5)
        self.assertGreaterEqual(float(captured["timeout"]), 0.1)


class ToolingAndScriptsRegressionTests(unittest.TestCase):
    def test_evalplus_study_load_rates_reads_catalog_and_override(self) -> None:
        sys.path.insert(0, str(ROOT / "scripts"))
        try:
            evalplus = importlib.import_module("evalplus_study")
            rates = evalplus.load_rates()
            self.assertIsInstance(rates, dict)
            self.assertIn("input", rates)

            with tempfile.TemporaryDirectory() as tmp:
                override = Path(tmp) / "rates.json"
                override.write_text(json.dumps({"input": 1.25, "cache_read": 0.1, "output": 5.0}), encoding="utf-8")
                custom_rates = evalplus.load_rates(override)
                self.assertEqual(custom_rates["input"], 1.25)
        finally:
            if str(ROOT / "scripts") in sys.path:
                sys.path.remove(str(ROOT / "scripts"))

    def test_bench_idle_has_no_hardcoded_homebrew_python(self) -> None:
        text = (ROOT / "scripts/bench_idle.py").read_text(encoding="utf-8")
        self.assertNotIn("/opt/homebrew/bin/python3", text)
        self.assertIn("find_library", text)

    def test_reviewbench_entrypoint_supports_codex_and_model_override(self) -> None:
        text = (ROOT / "adapters/reviewbench/entrypoint.sh").read_text(encoding="utf-8")
        self.assertIn("codex", text)
        self.assertIn("RB_CONFIG_MODEL", text)

    def test_ringo_skill_doctor_handles_non_origin_main_base_ref(self) -> None:
        skill_script = ROOT / "skills/ringo-harness/scripts/ringo_skill.py"
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            subprocess.run(["git", "init", "-b", "trunk"], cwd=repo, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            (repo / "a.txt").write_text("hi\n", encoding="utf-8")
            subprocess.run(["git", "add", "a.txt"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-m", "init"], cwd=repo, check=True, capture_output=True)

            proc = subprocess.run(
                [sys.executable, str(skill_script), "doctor"],
                cwd=repo,
                capture_output=True,
                text=True,
                check=False,
            )
            data = json.loads(proc.stdout)
            self.assertIn("base_ref", data["checkout"])
            self.assertIn("behind_base", data["checkout"])


if __name__ == "__main__":
    unittest.main()

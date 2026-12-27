"""Regression tests enforcing parity across runtime-manifest.json, installers, CI workflows, skills, and vendor contracts."""

from __future__ import annotations

import json
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class RuntimeManifestParityTests(unittest.TestCase):
    def test_runtime_manifest_entries_exist_in_repo(self) -> None:
        manifest_path = ROOT / "runtime-manifest.json"
        self.assertTrue(manifest_path.is_file(), "runtime-manifest.json must exist")
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
        for key in ("runtime_files", "runtime_dirs", "required_files", "required_dirs", "targets"):
            self.assertIn(key, data)
            self.assertGreater(len(data[key]), 0, f"{key} must be non-empty")

        for rel in data["required_files"]:
            self.assertTrue((ROOT / rel).is_file(), f"required_file missing: {rel}")
        for rel in data["required_dirs"]:
            self.assertTrue((ROOT / rel).is_dir(), f"required_dir missing: {rel}")
        self.assertIn("scripts/bench_latency.py", data["required_files"])
        self.assertIn("src", data["required_dirs"])
        self.assertIn("catalog", data["runtime_dirs"])

    def test_release_workflow_reads_runtime_manifest(self) -> None:
        text = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.assertIn("runtime-manifest.json", text)
        self.assertIn("runtime_files", text)
        self.assertIn("runtime_dirs", text)
        self.assertIn("actions/checkout@", text)

    def test_installers_read_manifest_and_use_portable_checks(self) -> None:
        install_sh = (ROOT / "install.sh").read_text(encoding="utf-8")
        install_local = (ROOT / "scripts/install_local.sh").read_text(encoding="utf-8")

        for name, text in (("install.sh", install_sh), ("scripts/install_local.sh", install_local)):
            self.assertIn("XDG_DATA_HOME", text, f"{name} must honor XDG_DATA_HOME")
            self.assertNotIn("[ -O ", text, f"{name} must not use non-POSIX [ -O ]")

        self.assertIn("runtime-manifest.json", install_local)
        self.assertIn("runtime_files", install_sh)
        self.assertIn("runtime_dirs", install_sh)
        self.assertIn("available", install_sh)

    def test_rust_toolchain_single_source_of_truth(self) -> None:
        tc_path = ROOT / "rust-toolchain.toml"
        self.assertTrue(tc_path.is_file(), "rust-toolchain.toml must exist")
        tc_text = tc_path.read_text(encoding="utf-8")
        self.assertRegex(tc_text, r'channel\s*=\s*"\d+\.\d+(\.\d+)?"')

        tests_yml = (ROOT / ".github/workflows/tests.yml").read_text(encoding="utf-8")
        self.assertNotRegex(tests_yml, r"cargo \+\d+\.\d+", "tests.yml should rely on rust-toolchain.toml")

    def test_vendor_canary_contract_parity(self) -> None:
        contract_path = ROOT / "contracts/vendor_clis.json"
        self.assertTrue(contract_path.is_file(), "contracts/vendor_clis.json must exist")
        data = json.loads(contract_path.read_text(encoding="utf-8"))
        self.assertIsInstance(data, dict)
        self.assertGreater(len(data), 0)

        for script in ("scripts/vendor_canary.py", "scripts/vendor_canary_local.py"):
            text = (ROOT / script).read_text(encoding="utf-8")
            self.assertIn("vendor_clis.json", text, f"{script} must load contracts/vendor_clis.json")

    def test_skill_allowlist_and_docs_parity(self) -> None:
        skill_md = (ROOT / "skills/ringo-harness/SKILL.md").read_text(encoding="utf-8")
        for subcmd in ("verdict", "note", "learn"):
            self.assertIn(subcmd, skill_md, f"SKILL.md RINGO_CHILD allowlist should document {subcmd}")

        coder_readme = (ROOT / "scripts/ringo_coder/README.md").read_text(encoding="utf-8")
        self.assertNotIn("~/.ringo/sessions", coder_readme)
        self.assertIn("RINGO_RELEASE_HOME", coder_readme)

    def test_catalog_models_json_schema(self) -> None:
        cat_path = ROOT / "catalog/models.json"
        self.assertTrue(cat_path.is_file(), "catalog/models.json must exist")
        data = json.loads(cat_path.read_text(encoding="utf-8"))
        for key in ("codex_credits", "claude_weights", "models", "evalplus_rates"):
            self.assertIn(key, data)
            self.assertGreater(len(data[key]), 0)


if __name__ == "__main__":
    unittest.main()

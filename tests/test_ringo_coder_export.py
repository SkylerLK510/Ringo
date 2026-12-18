"""scripts/ringo_coder/export_traces.py's session gate pins provenance as `ringo trace-audit` does. Standard library
only."""

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "ringo_coder" / "export_traces.py"
SPEC = importlib.util.spec_from_file_location("ringo_coder_export_traces", SCRIPT)
export_traces = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(export_traces)


def manifest(agent, model_tag, system_prompt="sys", digest=None):
    prov = {"model_tag": model_tag, "system_prompt_sha256": system_prompt}
    if digest:
        prov["model_digest"] = digest
    return {"kind": "session_manifest", "agent": agent, "provenance": prov}


class ProvenanceGateTest(unittest.TestCase):
    def gate(self, spans):
        with tempfile.TemporaryDirectory() as tmp:
            session = Path(tmp)
            (session / "spans.jsonl").write_text("".join(json.dumps(s) + "\n" for s in spans), encoding="utf-8")
            return export_traces.check_session_trace_gate(session)

    def test_a_model_switch_or_a_second_agent_is_not_drift(self):
        spans = [
            manifest("codex", "codex", "subscription:codex:codex"),
            manifest("codex", "gpt-5.5", "subscription:codex:gpt-5.5"),
            manifest("local", "ringo-coder", "sys", "sha256:aaa"),
            manifest("local", "qwen2.5-coder:7b", "sys", "sha256:bbb"),
            manifest("local", "ringo-coder", "sys", "sha256:aaa"),
        ]
        self.assertEqual(self.gate(spans), (True, "ok"))

    def test_the_same_model_with_other_weights_or_prompt_is_drift(self):
        base = manifest("local", "ringo-coder", "sys", "sha256:aaa")
        self.assertEqual(
            self.gate([base, manifest("local", "ringo-coder", "sys", "sha256:DRIFTED")]),
            (False, "quarantined:provenance_drift_model_digest"),
        )
        self.assertEqual(
            self.gate([base, manifest("local", "ringo-coder", "other", "sha256:aaa")]),
            (False, "quarantined:provenance_drift_system_prompt_sha256"),
        )


if __name__ == "__main__":
    unittest.main()

"""Synthetic safetensors tests for scripts/ringo_coder/weight_space_merge.py.

Skipped unless numpy and safetensors are installed (they are not CI dependencies).
"""

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "ringo_coder" / "weight_space_merge.py"
HAVE_DEPS = all(importlib.util.find_spec(name) for name in ("numpy", "safetensors"))

if HAVE_DEPS:
    import numpy as np
    from safetensors.numpy import load_file, save_file

Q = "model.layers.0.self_attn.q_proj"
V = "model.layers.1.self_attn.v_proj"
IN_DIM, OUT_DIM = 16, 24


def make_adapter(directory, rank, scale, seed, modules=(Q, V), num_layers=2):
    rng = np.random.default_rng(seed)
    directory.mkdir()
    tensors = {}
    for module in modules:
        tensors[module + ".lora_a"] = rng.standard_normal((IN_DIM, rank)).astype(np.float32)
        tensors[module + ".lora_b"] = rng.standard_normal((rank, OUT_DIM)).astype(np.float32)
    save_file(tensors, str(directory / "adapters.safetensors"))
    config = {
        "fine_tune_type": "lora",
        "num_layers": num_layers,
        "lora_parameters": {"rank": rank, "scale": scale, "dropout": 0.0},
    }
    (directory / "adapter_config.json").write_text(json.dumps(config))
    return directory


def delta(directory, module):
    """The weight change mlx-lm applies for one module: scale * (A @ B)."""
    tensors = load_file(str(directory / "adapters.safetensors"))
    config = json.loads((directory / "adapter_config.json").read_text())
    a, b = tensors.get(module + ".lora_a"), tensors.get(module + ".lora_b")
    if a is None:
        return np.zeros((IN_DIM, OUT_DIM))
    return config["lora_parameters"]["scale"] * (a.astype(np.float64) @ b.astype(np.float64))


def merge(*args):
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args], capture_output=True, text=True, check=False
    )


@unittest.skipUnless(HAVE_DEPS, "numpy and safetensors are not installed")
class ExactLinearTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def run_merge(self, specs, *extra):
        out = self.root / "merged"
        args = [arg for d, w in specs for arg in ("--adapter", f"{d}/adapters.safetensors:{w}")]
        result = merge(*args, "--method", "exact-linear", *extra, "--out", str(out / "adapters.safetensors"))
        return out, result

    def assert_weighted_sum(self, out, specs, modules=(Q, V)):
        for module in modules:
            want = sum(w * delta(d, module) for d, w in specs)
            np.testing.assert_allclose(delta(out, module), want, rtol=1e-4, atol=1e-3)

    def test_shared_scale_is_kept_and_the_sum_is_exact(self):
        a = make_adapter(self.root / "a", rank=8, scale=20.0, seed=1)
        b = make_adapter(self.root / "b", rank=8, scale=20.0, seed=2)
        specs = [(a, 0.7), (b, 0.8)]
        out, result = self.run_merge(specs)
        self.assertEqual(result.returncode, 0, result.stderr)
        config = json.loads((out / "adapter_config.json").read_text())
        self.assertEqual(config["lora_parameters"]["rank"], 16)
        self.assertEqual(config["lora_parameters"]["scale"], 20.0)
        self.assert_weighted_sum(out, specs)

    def test_negation_subtracts(self):
        a = make_adapter(self.root / "a", rank=8, scale=20.0, seed=1)
        out, result = self.run_merge([(a, 1.0), (a, -1.0)])
        self.assertEqual(result.returncode, 0, result.stderr)
        np.testing.assert_allclose(delta(out, Q), 0.0, atol=1e-3)

    def test_unequal_scales_are_folded_into_the_weights(self):
        a = make_adapter(self.root / "a", rank=8, scale=20.0, seed=1)
        b = make_adapter(self.root / "b", rank=4, scale=10.0, seed=2)
        specs = [(a, 1.0), (b, -1.0)]
        out, result = self.run_merge(specs)
        self.assertEqual(result.returncode, 0, result.stderr)
        config = json.loads((out / "adapter_config.json").read_text())
        self.assertEqual(config["lora_parameters"], {"rank": 12, "scale": 1.0, "dropout": 0.0})
        self.assert_weighted_sum(out, specs)
        provenance = json.loads((out / "merge_provenance.json").read_text())
        self.assertTrue(provenance["scale_folded"])
        self.assertEqual([item["weight"] for item in provenance["inputs"]], [1.0, -1.0])

    def test_every_module_gets_the_same_rank_when_an_adapter_skips_one(self):
        a = make_adapter(self.root / "a", rank=8, scale=20.0, seed=1, modules=(Q, V), num_layers=2)
        b = make_adapter(self.root / "b", rank=4, scale=20.0, seed=2, modules=(Q,), num_layers=1)
        specs = [(a, 1.0), (b, 1.0)]
        out, result = self.run_merge(specs)
        self.assertEqual(result.returncode, 0, result.stderr)
        tensors = load_file(str(out / "adapters.safetensors"))
        self.assertEqual({t.shape[1] for k, t in tensors.items() if k.endswith(".lora_a")}, {12})
        config = json.loads((out / "adapter_config.json").read_text())
        self.assertEqual(config["num_layers"], 2)
        self.assert_weighted_sum(out, specs)

    def test_refuses_to_write_into_an_input_folder(self):
        a = make_adapter(self.root / "a", rank=8, scale=20.0, seed=1)
        before = (a / "adapters.safetensors").read_bytes()
        result = merge("--adapter", f"{a}/adapters.safetensors:1", "--out", str(a / "adapters.safetensors"))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((a / "adapters.safetensors").read_bytes(), before)

    def test_refuses_dora(self):
        a = make_adapter(self.root / "a", rank=8, scale=20.0, seed=1)
        config = json.loads((a / "adapter_config.json").read_text())
        config["fine_tune_type"] = "dora"
        (a / "adapter_config.json").write_text(json.dumps(config))
        _, result = self.run_merge([(a, 1.0)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("plain LoRA", result.stderr)


@unittest.skipUnless(HAVE_DEPS, "numpy and safetensors are not installed")
class TiesTests(unittest.TestCase):
    def test_config_rank_matches_the_refactored_weights(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            a = make_adapter(root / "a", rank=8, scale=20.0, seed=1)
            b = make_adapter(root / "b", rank=4, scale=20.0, seed=2)
            out = root / "merged"
            result = merge(
                "--adapter", f"{a}/adapters.safetensors:0.7",
                "--adapter", f"{b}/adapters.safetensors:0.8",
                "--method", "ties", "--density", "1.0",
                "--out", str(out / "adapters.safetensors"),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            tensors = load_file(str(out / "adapters.safetensors"))
            config = json.loads((out / "adapter_config.json").read_text())
            self.assertEqual(config["lora_parameters"]["rank"], 8)
            self.assertEqual({t.shape[1] for k, t in tensors.items() if k.endswith(".lora_a")}, {8})


if __name__ == "__main__":
    unittest.main()

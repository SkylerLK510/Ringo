"""Synthetic safetensors tests for scripts/ringo_coder/weight_space_merge.py.

Skipped unless numpy and safetensors are installed (they are not CI dependencies).
"""

import importlib.util
import json
import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts" / "ringo_coder"
SCRIPT = SCRIPTS / "weight_space_merge.py"
HAVE_DEPS = all(importlib.util.find_spec(name) for name in ("numpy", "safetensors"))

if HAVE_DEPS:
    import numpy as np
    from safetensors.numpy import load_file, save_file

    sys.path.insert(0, str(SCRIPTS))
    try:
        import weight_space_merge as ws
    finally:
        sys.path.remove(str(SCRIPTS))

STEM = "model.layers.7.self_attn.q_proj"
A, B = STEM + ".lora_a", STEM + ".lora_b"
BASE = "sha256:" + "a" * 64


def make_adapter(directory, a, b, *, scale=1, base=BASE, sidecar=False):
    directory.mkdir()
    config = {
        "fine_tune_type": "lora",
        "num_layers": 2,
        "lora_parameters": {"rank": a.shape[1], "scale": scale, "dropout": 0.1},
    }
    if sidecar:
        ws.write_json(directory / ws.MANIFEST, {"base_identity": base})
    elif base is not None:
        config["base_identity"] = base
    ws.write_json(directory / ws.CONFIG, config)
    save_file({A: a, B: b}, directory / ws.WEIGHTS)
    return directory


def adapter_delta(directory):
    tensors = load_file(directory / ws.WEIGHTS)
    config = json.loads((directory / ws.CONFIG).read_text())
    scale = config["lora_parameters"]["scale"]
    return scale * (tensors[A].astype(np.float64) @ tensors[B].astype(np.float64))


def cli(*args):
    return subprocess.run(
        [sys.executable, "-B", str(SCRIPT), *map(str, args)],
        capture_output=True,
        text=True,
        check=False,
        timeout=10,
    )


@unittest.skipUnless(HAVE_DEPS, "needs numpy and safetensors")
class MergeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.a = np.array([[1, -2], [3, 1], [2, 4]], dtype=np.float32)
        self.b = np.array([[2, 5], [-1, 3]], dtype=np.float32)
        self.out = self.root / "result"
        self.first = make_adapter(self.root / "first", self.a, self.b, scale=1.5)

    def linear(self, *specs):
        args = ["linear", "--out", self.out]
        for path, weight in specs:
            args.extend(["--adapter", f"{path}:{weight}"])
        return cli(*args)

    def ties(self, *specs, density):
        args = ["ties", "--target", STEM, "--density", density]
        for path, weight in specs:
            args.extend(["--adapter", f"{path}:{weight}"])
        return cli(*args)

    def assert_rejected(self, result, message):
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn(message, result.stderr)
        self.assertFalse(self.out.exists())

    def test_unequal_ranks_scales_and_mixed_dtypes_round_trip(self):
        second = make_adapter(
            self.root / "second with space",
            np.array([[1], [2], [-1]], dtype=np.float16),
            np.array([[2, -3]], dtype=np.float16),
            scale=0.25,
            sidecar=True,
        )
        result = self.linear((self.first, 0.75), (second, -2))
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = 0.75 * adapter_delta(self.first) - 2 * adapter_delta(second)
        np.testing.assert_array_equal(adapter_delta(self.out), expected)
        config = json.loads((self.out / ws.CONFIG).read_text())
        self.assertEqual(config, {
            "base_identity": BASE,
            "fine_tune_type": "lora",
            "num_layers": 2,
            "lora_parameters": {"rank": 3, "scale": 1.0, "dropout": 0.0, "keys": [STEM]},
        })
        tensors = load_file(self.out / ws.WEIGHTS)
        self.assertEqual({key: (tensor.dtype, tensor.shape) for key, tensor in tensors.items()}, {
            A: (np.dtype("float32"), (3, 3)),
            B: (np.dtype("float32"), (3, 2)),
        })
        provenance = json.loads((self.out / ws.PROVENANCE).read_text())
        for file, expected_hash in provenance["output_sha256"].items():
            self.assertEqual(ws.sha256_file(self.out / file), expected_hash)
        for entry, source in zip(provenance["inputs"], (self.first, second)):
            self.assertEqual(entry["source_directory"], str(source))
            for file, expected_hash in entry["sha256"].items():
                self.assertEqual(ws.sha256_file(source / file), expected_hash)
        self.assertIn(ws.MANIFEST, provenance["inputs"][1]["sha256"])

        # Its own config and output keys can be read to compose again.
        rerun = self.root / "recomposed"
        output = cli("linear", "--out", rerun, "--adapter", f"{self.out}:-1")
        self.assertEqual(output.returncode, 0, output.stderr)
        np.testing.assert_array_equal(adapter_delta(rerun), -expected)

    def test_single_negative_matches_negated_delta(self):
        result = self.linear((self.first, -1))
        self.assertEqual(result.returncode, 0, result.stderr)
        np.testing.assert_array_equal(adapter_delta(self.out), -adapter_delta(self.first))

    def test_rotated_equivalent_factors_have_equal_delta_and_cancel(self):
        q = np.array([[0, 1], [-1, 0]], dtype=np.float32)
        rotated = make_adapter(self.root / "rotated", self.a @ q, q.T @ self.b, scale=1.5)
        np.testing.assert_array_equal(adapter_delta(self.first), adapter_delta(rotated))
        result = self.linear((self.first, 1), (rotated, -1))
        self.assertEqual(result.returncode, 0, result.stderr)
        np.testing.assert_array_equal(adapter_delta(self.out), np.zeros((3, 2)))

    def test_zero_coefficient(self):
        result = self.linear((self.first, 0))
        self.assertEqual(result.returncode, 0, result.stderr)
        np.testing.assert_array_equal(adapter_delta(self.out), np.zeros((3, 2)))

    def test_signed_scientific_cli_weight(self):
        result = cli("linear", "--out", self.out, "--adapter", f"{self.first}:-1e-6")
        self.assertEqual(result.returncode, 0, result.stderr)
        np.testing.assert_allclose(adapter_delta(self.out), -1e-6 * adapter_delta(self.first), rtol=1e-6)

    def test_cli_adapter_requires_directory_and_inline_coefficient(self):
        self.assert_rejected(cli("linear", "--out", self.out, "--adapter", self.first), "DIR:WEIGHT")

    def test_config_keys_require_exact_or_layer_relative_matches(self):
        config = json.loads((self.first / ws.CONFIG).read_text())
        config["lora_parameters"]["keys"] = ["q_proj"]
        ws.write_json(self.first / ws.CONFIG, config)
        self.assert_rejected(self.linear((self.first, 1)), "configured keys do not match")
        config["lora_parameters"]["keys"] = ["self_attn.q_proj"]
        ws.write_json(self.first / ws.CONFIG, config)
        result = self.linear((self.first, 1))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_existing_empty_and_nonempty_directories_are_preserved(self):
        self.out.mkdir()
        result = self.linear((self.first, 1))
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(list(self.out.iterdir()), [])
        keep = self.out / ws.CONFIG
        keep.write_text("keep")
        result = self.linear((self.first, 1))
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(keep.read_text(), "keep")

    def test_output_write_failure_cleans_its_fresh_directory(self):
        adapters = ws.read_inputs([(self.first, 1)])
        with patch.object(ws, "save_file", side_effect=OSError("fixture write failure")):
            with self.assertRaisesRegex(OSError, "fixture write failure"):
                ws.write_adapter(self.out, adapters, ws.linear_merge(adapters))
        self.assertFalse(self.out.exists())
        self.assertEqual(list(self.root.glob(".lora-stage-*")), [])

    def test_interrupted_write_never_publishes_partial_adapter(self):
        worker = """
import os
import signal
import sys
from pathlib import Path
import weight_space_merge as ws

def interrupted_save(*args):
    os.kill(os.getpid(), signal.SIGTERM)

ws.save_file = interrupted_save
adapters = ws.read_inputs([(sys.argv[1], 1)])
ws.write_adapter(Path(sys.argv[2]), adapters, ws.linear_merge(adapters))
"""
        child = subprocess.run(
            [sys.executable, "-B", "-c", worker, self.first, self.out], cwd=SCRIPTS, check=False, timeout=10,
        )
        self.assertEqual(child.returncode, -signal.SIGTERM)
        self.assertFalse(self.out.exists())
        result = self.linear((self.first, 1))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual({file.name for file in self.out.iterdir()}, {ws.CONFIG, ws.WEIGHTS, ws.PROVENANCE})

    def test_concurrent_destination_claim_preserves_winner(self):
        adapters = ws.read_inputs([(self.first, 1)])
        write_weights = ws.save_file

        def save_then_claim(tensors, path):
            write_weights(tensors, path)
            self.out.mkdir()
            (self.out / "sentinel").write_text("claimed")

        with patch.object(ws, "save_file", side_effect=save_then_claim):
            with self.assertRaises(FileExistsError):
                ws.write_adapter(self.out, adapters, ws.linear_merge(adapters))
        self.assertEqual([file.name for file in self.out.iterdir()], ["sentinel"])
        self.assertEqual(list(self.root.glob(".lora-stage-*")), [])

    def test_base_identity_missing_mismatched_and_conflicting(self):
        missing = make_adapter(self.root / "missing", self.a, self.b, base=None)
        other = make_adapter(self.root / "other", self.a, self.b, base="sha256:" + "b" * 64)
        for path, error in ((missing, "base_identity must"), (other, "incompatible base_identity")):
            with self.subTest(path=path):
                self.assert_rejected(self.linear((self.first, 1), (path, 1)), error)
        ws.write_json(self.first / ws.MANIFEST, {"base_identity": "sha256:" + "c" * 64})
        self.assert_rejected(self.linear((self.first, 1)), "conflicting config and manifest")

    def test_nonfinite_factor_and_unrepresentable_weight(self):
        bad_a = self.a.copy()
        bad_a[0, 1] = np.nan
        bad = make_adapter(self.root / "nan", bad_a, self.b)
        self.assert_rejected(self.linear((bad, 1)), "nonfinite factor")
        self.assert_rejected(self.linear((self.first, "nan")), "coefficient must be finite")
        self.assert_rejected(self.linear((self.first, "1e40")), "float32 range")

    def test_nonfinite_scale_malformed_file_and_unsupported_dora(self):
        config = json.loads((self.first / ws.CONFIG).read_text())
        original = (self.first / ws.CONFIG).read_text()
        (self.first / ws.CONFIG).write_text(original.replace('"scale": 1.5', '"scale": NaN'))
        self.assert_rejected(self.linear((self.first, 1)), "invalid JSON constant")
        config["fine_tune_type"] = "dora"
        ws.write_json(self.first / ws.CONFIG, config)
        self.assert_rejected(self.linear((self.first, 1)), "expected an MLX LoRA")
        (self.first / ws.CONFIG).write_text(original)
        (self.first / ws.WEIGHTS).write_bytes(b"invalid")
        self.assert_rejected(self.linear((self.first, 1)), "safetensors")

    def test_incomplete_unsupported_and_malformed_pairs(self):
        for payload, error in (
            ({A: self.a}, "incomplete LoRA pair"),
            ({A: self.a, B: self.b, STEM + ".bias": np.zeros(2, dtype=np.float32)}, "unsupported tensor"),
            ({A: self.a, B: self.b[None]}, "expected nonempty"),
            ({A: self.a[:, :1], B: self.b}, "expected nonempty"),
            ({A: self.a, B: self.b.astype(np.int32)}, "unsupported dtype"),
        ):
            with self.subTest(error=error):
                save_file(payload, self.first / ws.WEIGHTS)
                self.assert_rejected(self.linear((self.first, 1)), error)

    def test_incompatible_targets_input_and_output_shape(self):
        other = make_adapter(self.root / "other", self.a, self.b)
        for payload, error in (
            ({"other." + A: self.a, "other." + B: self.b}, "target module set differs"),
            ({A: self.a[:2], B: self.b}, "incompatible input/output dimensions"),
            ({A: self.a, B: self.b[:, :1]}, "incompatible input/output dimensions"),
        ):
            with self.subTest(error=error):
                save_file(payload, other / ws.WEIGHTS)
                self.assert_rejected(self.linear((self.first, 1), (other, 1)), error)

    def test_ties_uses_delta_space_sign_election_and_exact_trim(self):
        eye = np.eye(2, dtype=np.float32)
        left = make_adapter(self.root / "left", 2 * eye, np.array([[2, -2], [0.5, 0]], dtype=np.float32))
        right = make_adapter(self.root / "right", -eye, np.array([[-3, -5], [0, -3]], dtype=np.float32))
        result = self.ties((left, 1), (right, 1), density="0.75")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["delta"], [[3.5, 5], [1, 3]])
        tied = make_adapter(self.root / "tied", eye, np.array([[3, -3], [3, -3]], dtype=np.float32))
        adapters = ws.read_inputs([(tied, -1)], bounded=True)
        np.testing.assert_array_equal(ws.ties_merge(adapters, STEM, 0.25), [[-3, 0], [0, 0]])
        canceled = ws.read_inputs([(tied, 1), (tied, -1)], bounded=True)
        np.testing.assert_array_equal(ws.ties_merge(canceled, STEM, 1), np.zeros((2, 2)))

    def test_ties_rejects_an_oversized_dense_target_bad_density_and_too_many_inputs(self):
        wide = make_adapter(self.root / "wide", np.ones((65, 1), np.float32), np.ones((1, 65), np.float32))
        large = self.ties((wide, 1), density=1)
        self.assert_rejected(large, "dense element or multiply limit")
        bad_density = self.ties((self.first, 1), density=0)
        self.assert_rejected(bad_density, "density must")
        with self.assertRaisesRegex(ValueError, "accepts up to"):
            ws.read_inputs([(self.first, 1)] * (ws.TIES_MAX_INPUTS + 1), bounded=True)

    def test_ties_rejects_oversized_and_nonregular_files(self):
        path = self.first / ws.WEIGHTS
        path.write_bytes(b"x" * (ws.TIES_MAX_FILE_BYTES + 1))
        self.assert_rejected(self.ties((self.first, 1), density=1), "TIES input limit")
        path.unlink()
        os.mkfifo(path)
        self.assert_rejected(self.ties((self.first, 1), density=1), "must be a regular file")

    def test_ties_applies_weight_to_dense_delta_and_rejects_genuine_overflow(self):
        one = np.ones((1, 1), dtype=np.float32)
        restored = make_adapter(self.root / "restored", one / 4, one * 4, scale=1e308)
        intermediate = make_adapter(self.root / "intermediate", one / 8, one, scale=1e308)
        for source, weight in ((restored, 1), (intermediate, 8)):
            with self.subTest(source=source):
                result = self.ties((source, weight), density=1)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["delta"], [[1e308]])
        self.assert_rejected(self.ties((restored, 2), density=1), "nonfinite dense delta")

    def test_ties_sign_and_mean_preserve_finite_large_values_and_tiny_residual(self):
        one = np.ones((1, 1), dtype=np.float32)
        big = make_adapter(self.root / "big", one, one, scale=1e308)
        tiny = make_adapter(self.root / "tiny", one, one)
        for inputs, expected in (
            ([(big, 1), (big, 1)], 1e308),
            ([(big, 1), (big, -1), (tiny, "5e-324")], 5e307),
        ):
            with self.subTest(expected=expected):
                result = self.ties(*inputs, density=1)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["delta"], [[expected]])

    def test_ties_decimal_density_uses_exact_floor_and_handles_tiny_exponent(self):
        packed = make_adapter(self.root / "packed", np.ones((1, 1), np.float32), np.ones((1, 50), np.float32))
        for density, kept in (("0.58", 29), ("1e-1000000000", 1)):
            with self.subTest(density=density):
                result = self.ties((packed, 1), density=density)
                self.assertEqual(result.returncode, 0, result.stderr)
                payload = json.loads(result.stdout)
                self.assertEqual(payload["density"], density)
                self.assertEqual(payload["delta"], [[1] * kept + [0] * (50 - kept)])


if __name__ == "__main__":
    unittest.main(verbosity=2)

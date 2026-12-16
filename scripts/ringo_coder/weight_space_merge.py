#!/usr/bin/env python3
"""Offline task arithmetic and a bounded dense TIES reference for MLX LoRALinear."""

import argparse
import ctypes
import errno
import hashlib
import json
import math
import os
import re
import stat
import sys
import tempfile
from dataclasses import dataclass
from decimal import Decimal, InvalidOperation
from fractions import Fraction
from pathlib import Path

import numpy as np
from safetensors import SafetensorError
from safetensors.numpy import load, save_file

CONFIG = "adapter_config.json"
MANIFEST = "adapter_manifest.json"
WEIGHTS = "adapters.safetensors"
PROVENANCE = "merge_provenance.json"
TIES_MAX_INPUTS = 16
TIES_MAX_FILE_BYTES = 1 << 20
TIES_MAX_ELEMENTS = 4096
TIES_MAX_MULTIPLIES = 4_000_000
BASE_ID = re.compile(r"sha256:[0-9a-f]{64}")
MODULE_NAME = re.compile(r"[A-Za-z0-9_]+(?:\.[A-Za-z0-9_]+)*")
LAYER_RELATIVE_NAME = re.compile(r"(?:^|\.)layers\.[0-9]+\.(.+)$")
DTYPES = (np.dtype("float16"), np.dtype("float32"))


@dataclass
class Adapter:
    directory: Path
    base_identity: str
    coefficient: float
    rank: int
    scale: float
    num_layers: int
    pairs: dict[str, tuple[np.ndarray, np.ndarray]]
    hashes: dict[str, str]


def digest(data):
    return hashlib.sha256(data).hexdigest()


def unique_object(entries):
    obj = {}
    for key, value in entries:
        if key in obj:
            raise ValueError(f"duplicate JSON key {key!r}")
        obj[key] = value
    return obj


def reject_constant(value):
    raise ValueError(f"invalid JSON constant {value}")


def read_object(data, filename):
    obj = json.loads(data, object_pairs_hook=unique_object, parse_constant=reject_constant)
    if not isinstance(obj, dict):
        raise ValueError(f"{filename} must contain a JSON object")
    return obj


def finite_number(value):
    return type(value) in (int, float) and math.isfinite(value)


def validate_module_keys(stems, keys):
    seen = set()
    for stem in stems:
        names = {stem}
        layer_relative = LAYER_RELATIVE_NAME.search(stem)
        if layer_relative:
            names.add(layer_relative.group(1))
        matches = names.intersection(keys)
        if not matches:
            raise ValueError(f"configured keys do not match tensor module {stem}")
        seen.update(matches)
    if seen != set(keys):
        raise ValueError("configured keys are missing from tensor module names")


def read_adapter(directory, coefficient, *, bounded=False):
    directory = Path(directory).resolve()
    coefficient = float(coefficient)
    if not math.isfinite(coefficient):
        raise ValueError(f"{directory}: coefficient must be finite")
    hashes = {}

    def read(name):
        fd = os.open(directory / name, os.O_RDONLY | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as file:
            if not stat.S_ISREG(os.fstat(file.fileno()).st_mode):
                raise ValueError(f"{name} must be a regular file")
            data = file.read(TIES_MAX_FILE_BYTES + 1) if bounded else file.read()
        if bounded and len(data) > TIES_MAX_FILE_BYTES:
            raise ValueError(f"{name} exceeds the {TIES_MAX_FILE_BYTES}-byte TIES input limit")
        hashes[name] = digest(data)
        return data

    try:
        config = read_object(read(CONFIG), CONFIG)
        identity = config.get("base_identity")
        if (directory / MANIFEST).exists():
            manifest = read_object(read(MANIFEST), MANIFEST)
            manifest_identity = manifest.get("base_identity")
            if not isinstance(manifest_identity, str) or not BASE_ID.fullmatch(manifest_identity):
                raise ValueError(f"{MANIFEST} requires a SHA-256 base_identity")
            if "base_identity" in config and identity != manifest_identity:
                raise ValueError("conflicting config and manifest base identities")
            identity = manifest_identity
        if not isinstance(identity, str) or not BASE_ID.fullmatch(identity):
            raise ValueError("base_identity must be sha256:<64 lowercase hex characters>")

        params = config.get("lora_parameters")
        if config.get("fine_tune_type") != "lora" or not isinstance(params, dict):
            raise ValueError("expected an MLX LoRA adapter config")
        if set(params) - {"rank", "scale", "dropout", "keys"}:
            raise ValueError("unsupported MLX LoRA parameters")
        rank, scale, dropout = (params.get(k) for k in ("rank", "scale", "dropout"))
        num_layers = config.get("num_layers")
        if type(rank) is not int or rank < 1:
            raise ValueError("rank must be a positive integer")
        if not finite_number(scale):
            raise ValueError("scale must be finite")
        if not finite_number(dropout) or not 0 <= dropout < 1:
            raise ValueError("dropout must be in [0, 1)")
        if type(num_layers) is not int or num_layers < -1:
            raise ValueError("num_layers must be an integer >= -1")
        keys = params.get("keys")
        if keys is not None and (
            not isinstance(keys, list)
            or not keys
            or any(not isinstance(key, str) or not MODULE_NAME.fullmatch(key) for key in keys)
            or len(set(keys)) != len(keys)
        ):
            raise ValueError("keys must be a nonempty list of unique module names")

        try:
            tensors = load(read(WEIGHTS))
        except SafetensorError as exc:
            raise ValueError(f"{WEIGHTS}: {exc}") from exc
        stems = set()
        for key in tensors:
            stem, _, suffix = key.rpartition(".")
            if suffix not in {"lora_a", "lora_b"} or not MODULE_NAME.fullmatch(stem):
                raise ValueError(f"unsupported tensor {key!r}")
            stems.add(stem)
        if not stems:
            raise ValueError("adapter has no LoRA pairs")
        if keys is not None:
            validate_module_keys(stems, keys)

        pairs = {}
        for stem in sorted(stems):
            a = tensors.get(stem + ".lora_a")
            b = tensors.get(stem + ".lora_b")
            if a is None or b is None:
                raise ValueError(f"incomplete LoRA pair for {stem}")
            if a.ndim != 2 or b.ndim != 2 or a.shape[1] != rank or b.shape[0] != rank or not a.size or not b.size:
                raise ValueError(f"{stem}: expected nonempty [input, rank] A and [rank, output] B")
            for factor in (a, b):
                if factor.dtype not in DTYPES:
                    raise ValueError(f"{stem}: unsupported dtype {factor.dtype}")
                if not np.isfinite(factor).all():
                    raise ValueError(f"{stem}: nonfinite factor values")
            pairs[stem] = (a, b)
    except (OSError, ValueError, TypeError, OverflowError, SafetensorError) as exc:
        raise ValueError(f"{directory}: {exc}") from exc
    return Adapter(directory, identity, coefficient, rank, float(scale), num_layers, pairs, hashes)


def read_inputs(specs, *, bounded=False):
    if bounded and len(specs) > TIES_MAX_INPUTS:
        raise ValueError(f"TIES accepts up to {TIES_MAX_INPUTS} adapters")
    adapters = [read_adapter(*spec, bounded=bounded) for spec in specs]
    first = adapters[0]
    for other in adapters[1:]:
        if other.base_identity != first.base_identity:
            raise ValueError(f"{other.directory}: incompatible base_identity")
        if other.num_layers != first.num_layers:
            raise ValueError(f"{other.directory}: incompatible num_layers")
        if other.pairs.keys() != first.pairs.keys():
            raise ValueError(f"{other.directory}: target module set differs")
        for stem, (a, b) in other.pairs.items():
            first_a, first_b = first.pairs[stem]
            if (a.shape[0], b.shape[1]) != (first_a.shape[0], first_b.shape[1]):
                raise ValueError(f"{other.directory}: {stem}: incompatible input/output dimensions")
    return adapters


def weighted_factor(adapter, b):
    weight = adapter.scale * adapter.coefficient
    if not math.isfinite(weight):
        raise ValueError(f"{adapter.directory}: combined scale and coefficient is nonfinite")
    if weight == 0 and adapter.scale != 0 and adapter.coefficient != 0:
        raise ValueError(f"{adapter.directory}: combined scale and coefficient underflows")
    with np.errstate(over="ignore", under="ignore"):
        weighted = b.astype(np.float64) * weight
    if not np.isfinite(weighted).all() or (weight != 0 and np.any((b != 0) & (weighted == 0))):
        raise ValueError(f"{adapter.directory}: weighted factor exceeds float64 range")
    return weighted


def linear_merge(adapters):
    merged = {}
    for stem in adapters[0].pairs:
        a_parts, b_parts = [], []
        for adapter in adapters:
            a, b = adapter.pairs[stem]
            weighted = weighted_factor(adapter, b)
            with np.errstate(over="ignore", under="ignore"):
                block = weighted.astype(np.float32)
            if not np.isfinite(block).all() or np.any((weighted != 0) & (block == 0)):
                raise ValueError(f"{adapter.directory}: {stem}: weighted factor exceeds float32 range")
            a_parts.append(a.astype(np.float32, copy=False))
            b_parts.append(block)
        merged[stem + ".lora_a"] = np.concatenate(a_parts, axis=1)
        merged[stem + ".lora_b"] = np.concatenate(b_parts, axis=0)
    return merged


def parse_density(token):
    literal = str(token)
    if len(literal) > 128:
        raise ValueError("density must be a decimal of at most 128 characters")
    try:
        density = Decimal(literal)
    except InvalidOperation as exc:
        raise ValueError("density must be a decimal in (0, 1]") from exc
    if not density.is_finite() or not 0 < density <= 1:
        raise ValueError("density must be in (0, 1]")
    return density


def retention_count(size, density):
    # For at most 4096 entries, a density below 0.0001 always keeps one.
    # This also avoids constructing enormous denominators for tiny exponents.
    if density.adjusted() < -4:
        return 1
    numerator, denominator = density.as_integer_ratio()
    return max(1, size * numerator // denominator)


def weighted_delta(a, b, adapter, stem):
    dense = a.astype(np.float64) @ b.astype(np.float64)
    # Defer applying the combined exponent until all mantissas are multiplied.
    # Either scalar or a B factor can otherwise overflow before the full product.
    significand, exponent = np.frexp(dense)
    scale, scale_exponent = math.frexp(adapter.scale)
    coefficient, coefficient_exponent = math.frexp(adapter.coefficient)
    with np.errstate(over="ignore", under="ignore"):
        weighted = np.ldexp(significand * scale * coefficient, exponent + scale_exponent + coefficient_exponent)
    if not np.isfinite(weighted).all():
        raise ValueError(f"{adapter.directory}: nonfinite dense delta for {stem}")
    if scale and coefficient and np.any((dense != 0) & (weighted == 0)):
        raise ValueError(f"{adapter.directory}: dense delta underflows for {stem}")
    return weighted


def disjoint_mean(column):
    # The bounded reference sums exact binary float values so large or nearly
    # canceling contributions cannot overflow or change the elected sign.
    values = [Fraction(float(value)) for value in column if value != 0]
    total = sum(values)
    if not total:
        return 0.0
    agree = [value for value in values if (value > 0) == (total > 0)]
    return float(sum(agree) / len(agree))


def ties_merge(adapters, stem, density):
    density = parse_density(density)
    if stem not in adapters[0].pairs:
        raise ValueError(f"unknown target {stem!r}")
    a, b = adapters[0].pairs[stem]
    size = a.shape[0] * b.shape[1]
    if size > TIES_MAX_ELEMENTS or size * sum(item.rank for item in adapters) > TIES_MAX_MULTIPLIES:
        raise ValueError("target exceeds the TIES dense element or multiply limit")
    keep = retention_count(size, density)
    trimmed = []
    for adapter in adapters:
        a, b = adapter.pairs[stem]
        flat = weighted_delta(a, b, adapter, stem).ravel()
        indices = np.argsort(-np.abs(flat), kind="stable")[:keep]
        row = np.zeros_like(flat)
        row[indices] = flat[indices]
        trimmed.append(row)
    result = np.fromiter(map(disjoint_mean, np.stack(trimmed, axis=1)), dtype=np.float64, count=size)
    return result.reshape(a.shape[0], b.shape[1])


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True, allow_nan=False) + "\n", encoding="utf-8")


def sha256_file(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def publish_directory(staging, out):
    libc = ctypes.CDLL(None, use_errno=True)
    source, destination = os.fsencode(staging), os.fsencode(out)
    if sys.platform == "darwin":
        rename = libc.renamex_np
        rename.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint]
        status = rename(source, destination, 4)  # RENAME_EXCL
    elif sys.platform == "linux" and hasattr(libc, "renameat2"):
        rename = libc.renameat2
        rename.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
        status = rename(-100, source, -100, destination, 1)  # AT_FDCWD, RENAME_NOREPLACE
    else:
        raise OSError(errno.ENOTSUP, "atomic directory publication is unavailable", str(out))
    if status != 0:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), str(out))


def write_adapter(out, adapters, tensors):
    first = adapters[0]
    config = {
        "base_identity": first.base_identity,
        "fine_tune_type": "lora",
        "num_layers": first.num_layers,
        "lora_parameters": {
            "rank": sum(item.rank for item in adapters),
            "scale": 1.0,
            "dropout": 0.0,
            "keys": list(first.pairs),
        },
    }
    provenance = {
        "schema_version": 1,
        "algorithm": "weighted_lora_concatenation",
        "base_identity": first.base_identity,
        "implementation_sha256": sha256_file(Path(__file__)),
        "inputs": [
            {
                "source_directory": str(item.directory),
                "sha256": item.hashes,
                "coefficient": item.coefficient,
                "rank": item.rank,
                "scale": item.scale,
            }
            for item in adapters
        ],
    }
    with tempfile.TemporaryDirectory(dir=out.parent, prefix=".lora-stage-") as directory:
        staging = Path(directory)
        write_json(staging / CONFIG, config)
        save_file(tensors, str(staging / WEIGHTS))
        provenance["output_sha256"] = {name: sha256_file(staging / name) for name in (CONFIG, WEIGHTS)}
        write_json(staging / PROVENANCE, provenance)
        publish_directory(staging, out)


def parse_spec(spec):
    directory, _, coefficient = spec.rpartition(":")
    if not directory or not coefficient:
        raise ValueError("use --adapter DIR:WEIGHT")
    return directory, coefficient


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    linear = modes.add_parser("linear", help="write a fresh MLX adapter directory")
    linear.add_argument("--out", required=True, type=Path)
    ties = modes.add_parser("ties", help="print a bounded, dense float64 delta as JSON")
    ties.add_argument("--target", required=True, help="module stem, without .lora_a or .lora_b")
    ties.add_argument("--density", required=True, help="decimal retention fraction in (0, 1]")
    for mode in (linear, ties):
        mode.add_argument(
            "--adapter", required=True, action="append", metavar="DIR:WEIGHT",
            help="adapter directory and finite signed coefficient (repeatable)",
        )
    args = parser.parse_args()
    try:
        adapters = read_inputs([parse_spec(spec) for spec in args.adapter], bounded=args.mode == "ties")
        if args.mode == "ties":
            delta = ties_merge(adapters, args.target, args.density)
            print(json.dumps({"target": args.target, "density": args.density, "delta": delta.tolist()}, allow_nan=False))
        else:
            write_adapter(args.out, adapters, linear_merge(adapters))
    except (ValueError, OSError, OverflowError, FloatingPointError, SafetensorError) as exc:
        parser.exit(2, f"error: {exc}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Weight-space programming in LoRA adapter space (Task Arithmetic, TIES-Merging, and Task Negation).

Operates directly on `adapters.safetensors` files produced by `mlx_lm.lora` (~50-150 MB each),
enabling modular composition of `Ringo-coder` skills without storing multiple 14 GB FP16 checkpoints:

    theta_new = theta_base + lambda_1 * tau_code + lambda_2 * tau_compact - lambda_3 * tau_fail

Usage:
    python3 scripts/ringo_coder/weight_space_merge.py \
        --adapter ./adapters/code/adapters.safetensors:0.7 \
        --adapter ./adapters/compact/adapters.safetensors:0.8 \
        --adapter ./adapters/fail/adapters.safetensors:-0.2 \
        --method ties --density 0.2 \
        --out ./adapters/ringo-coder-merged/adapters.safetensors
"""

from __future__ import annotations

import argparse
from pathlib import Path


def parse_adapter_spec(spec: str) -> tuple[Path, float]:
    if ":" not in spec:
        return Path(spec), 1.0
    path_str, weight_str = spec.rsplit(":", 1)
    return Path(path_str), float(weight_str)


def trim_topk(arr, density: float, np):
    """TIES Step 1: keep only the top `density` fraction of parameters by magnitude."""
    if density >= 1.0:
        return arr
    flat = np.abs(arr).ravel()
    k = max(1, int(flat.size * density))
    if k >= flat.size:
        return arr
    threshold = np.partition(flat, flat.size - k)[flat.size - k]
    return np.where(np.abs(arr) >= threshold, arr, 0.0)


def merge_tensors(tensors: list, weights: list[float], method: str, density: float, np):
    if method == "linear":
        out = np.zeros_like(tensors[0], dtype=np.float32)
        for t, w in zip(tensors, weights):
            out += w * t.astype(np.float32)
        return out.astype(tensors[0].dtype)

    if method == "ties":
        trimmed = [w * trim_topk(t.astype(np.float32), density, np) for t, w in zip(tensors, weights)]
        # TIES Step 2: elect dominant sign per parameter by total signed mass.
        signed_sum = sum(trimmed)
        elected_sign = np.sign(signed_sum)
        # TIES Step 3: disjoint mean of parameters agreeing with the elected sign.
        agree_sum = np.zeros_like(signed_sum)
        agree_count = np.zeros_like(signed_sum)
        for t in trimmed:
            mask = (np.sign(t) == elected_sign) & (t != 0.0)
            agree_sum += np.where(mask, t, 0.0)
            agree_count += mask.astype(np.float32)
        merged = np.where(agree_count > 0, agree_sum / np.maximum(agree_count, 1.0), 0.0)
        return merged.astype(tensors[0].dtype)

    raise ValueError(f"Unsupported merge method: {method}")


def main() -> int:
    ap = argparse.ArgumentParser(description="Merge LoRA adapters in weight space (linear or TIES).")
    ap.add_argument(
        "--adapter",
        action="append",
        required=True,
        help="Adapter safetensors path with optional weight suffix, e.g. path/adapters.safetensors:0.7 (negative to negate)",
    )
    ap.add_argument("--method", choices=["ties", "linear"], default="ties")
    ap.add_argument("--density", type=float, default=0.2, help="TIES top-k retention density in (0, 1]")
    ap.add_argument("--out", type=Path, required=True, help="Destination merged adapters.safetensors path")
    args = ap.parse_args()

    try:
        import numpy as np
        from safetensors.numpy import load_file, save_file
    except ImportError as exc:
        raise SystemExit(
            f"Missing dependency ({exc}). Install with: pip install numpy safetensors mlx-lm"
        ) from exc

    specs = [parse_adapter_spec(s) for s in args.adapter]
    loaded = [(load_file(str(p)), w) for p, w in specs]
    all_keys = sorted(set().union(*(d.keys() for d, _ in loaded)))

    merged = {}
    for key in all_keys:
        present = [(d[key], w) for d, w in loaded if key in d]
        tensors = [t for t, _ in present]
        weights = [w for _, w in present]
        merged[key] = merge_tensors(tensors, weights, args.method, args.density, np)

    args.out.parent.mkdir(parents=True, exist_ok=True)
    save_file(merged, str(args.out))
    print(f"Wrote {args.method.upper()}-merged LoRA adapter ({len(merged)} tensors) to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

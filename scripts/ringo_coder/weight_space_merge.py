#!/usr/bin/env python3
"""Mathematically exact weight-space LoRA composition (Exact Linear Rank-Concat & Dense ΔW TIES).

Fixes the factor-wise LoRA merging bug where scaling both `lora_a` and `lora_b` by `w`
squares the coefficient (`(w*A)(w*B) = w^2 * A@B`), breaks task negation (`(-1*A)(-1*B) = +A@B`),
and creates cross-terms between unrelated adapters.

Two exact modes:
1. `--method exact-linear`:
   For MLX LoRA where `delta_W = A @ B` with `A: (in_dim, r)` and `B: (r, out_dim)`:
   concatenates `A_cat = [A_1, A_2, ...]` along rank axis 1 and stacks `B_cat = [w_1*B_1; w_2*B_2; ...]`
   along rank axis 0, reproducing `sum_i w_i * (A_i @ B_i)` exactly (error ~1e-7) with exact negation!
2. `--method ties`:
   Computes actual dense weight deltas `delta_W_i = w_i * (A_i @ B_i)` per target module,
   applies TIES Steps 1-3 (top-k trim, sign election, disjoint mean) in true weight space,
   and refactors back to `(lora_a, lora_b)` via truncated SVD at `--rank` (default: max input rank).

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
import hashlib
import json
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


def merge_exact_linear_pair(pairs: list[tuple], np):
    """Exact signed linear sum of LoRA pairs: sum_i w_i * (A_i @ B_i) via rank concatenation."""
    dtype = pairs[0][0].dtype
    a_parts = [a.astype(np.float32) for a, _, _ in pairs]
    b_parts = [(w * b.astype(np.float32)) for _, b, w in pairs]
    # MLX LoRA convention: lora_a has shape (in_dim, r), lora_b has shape (r, out_dim).
    a_cat = np.concatenate(a_parts, axis=1)
    b_cat = np.concatenate(b_parts, axis=0)
    return a_cat.astype(dtype), b_cat.astype(dtype)


def merge_ties_dense_pair(pairs: list[tuple], density: float, target_rank: int | None, np):
    """True weight-space TIES on dense delta_W_i = w_i * (A_i @ B_i), then truncated SVD."""
    dtype = pairs[0][0].dtype
    rank = target_rank or max(a.shape[1] for a, _, _ in pairs)
    deltas = []
    for a, b, w in pairs:
        dw = (w * (a.astype(np.float32) @ b.astype(np.float32)))
        deltas.append(trim_topk(dw, density, np))

    signed_sum = sum(deltas)
    elected_sign = np.sign(signed_sum)
    agree_sum = np.zeros_like(signed_sum)
    agree_count = np.zeros_like(signed_sum)
    for d in deltas:
        mask = (np.sign(d) == elected_sign) & (d != 0.0)
        agree_sum += np.where(mask, d, 0.0)
        agree_count += mask.astype(np.float32)
    merged_dw = np.where(agree_count > 0, agree_sum / np.maximum(agree_count, 1.0), 0.0)

    # Truncated SVD back to (in_dim, r) and (r, out_dim) for drop-in MLX LoRA compatibility.
    u, s, vt = np.linalg.svd(merged_dw, full_matrices=False)
    r = min(rank, len(s))
    sqrt_s = np.sqrt(np.maximum(s[:r], 0.0))
    a_new = u[:, :r] * sqrt_s[None, :]
    b_new = sqrt_s[:, None] * vt[:r, :]
    if r < rank:
        a_pad = np.zeros((a_new.shape[0], rank), dtype=np.float32)
        b_pad = np.zeros((rank, b_new.shape[1]), dtype=np.float32)
        a_pad[:, :r] = a_new
        b_pad[:r, :] = b_new
        a_new, b_new = a_pad, b_pad
    return a_new.astype(dtype), b_new.astype(dtype)


def main() -> int:
    ap = argparse.ArgumentParser(description="Merge LoRA adapters in true weight space (exact-linear or dense TIES).")
    ap.add_argument(
        "--adapter",
        action="append",
        required=True,
        help="Adapter safetensors path with optional weight suffix, e.g. path/adapters.safetensors:0.7 (negative to negate)",
    )
    ap.add_argument("--method", choices=["ties", "exact-linear", "linear"], default="exact-linear")
    ap.add_argument("--density", type=float, default=0.2, help="TIES top-k retention density in (0, 1]")
    ap.add_argument("--rank", type=int, default=None, help="Target rank for dense TIES SVD refactorization")
    ap.add_argument("--out", type=Path, required=True, help="Destination merged adapters.safetensors path")
    args = ap.parse_args()

    try:
        import numpy as np
        from safetensors.numpy import load_file, save_file
    except ImportError as exc:
        raise SystemExit(
            f"Missing dependency ({exc}). Install with: pip install numpy safetensors mlx-lm"
        ) from exc

    method = "exact-linear" if args.method == "linear" else args.method
    specs = [parse_adapter_spec(s) for s in args.adapter]
    loaded = [(load_file(str(p)), w, p) for p, w in specs]
    all_keys = sorted(set().union(*(d.keys() for d, _, _ in loaded)))

    # Group paired `.lora_a` and `.lora_b` tensors by module prefix.
    prefixes = sorted({k[:-len(".lora_a")] for k in all_keys if k.endswith(".lora_a")})
    handled: set[str] = set()
    merged = {}

    for prefix in prefixes:
        ka, kb = f"{prefix}.lora_a", f"{prefix}.lora_b"
        pairs = [(d[ka], d[kb], w) for d, w, _ in loaded if ka in d and kb in d]
        if not pairs:
            continue
        if method == "exact-linear":
            a_out, b_out = merge_exact_linear_pair(pairs, np)
        else:
            a_out, b_out = merge_ties_dense_pair(pairs, args.density, args.rank, np)
        merged[ka] = a_out
        merged[kb] = b_out
        handled.add(ka)
        handled.add(kb)

    # Fallback for any non-LoRA scalar/bias tensors (weighted linear sum).
    for key in all_keys:
        if key in handled:
            continue
        present = [(d[key], w) for d, w, _ in loaded if key in d]
        acc = np.zeros_like(present[0][0], dtype=np.float32)
        for t, w in present:
            acc += w * t.astype(np.float32)
        merged[key] = acc.astype(present[0][0].dtype)

    args.out.parent.mkdir(parents=True, exist_ok=True)
    save_file(merged, str(args.out))
    out_sha = hashlib.sha256(args.out.read_bytes()).hexdigest()

    # Emit provenance sidecar for Ringo Traceability v2 (`RINGO_ADAPTER_SHA256`).
    provenance = {
        "method": method,
        "density": args.density if method == "ties" else None,
        "output_path": str(args.out),
        "output_sha256": out_sha,
        "inputs": [
            {
                "path": str(p),
                "weight": w,
                "sha256": hashlib.sha256(p.read_bytes()).hexdigest(),
            }
            for _, w, p in loaded
        ],
    }
    prov_path = args.out.parent / "merge_provenance.json"
    prov_path.write_text(json.dumps(provenance, indent=2) + "\n", encoding="utf-8")

    print(
        f"Wrote {method.upper()}-merged LoRA adapter ({len(merged)} tensors, sha256={out_sha[:12]}) to {args.out}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

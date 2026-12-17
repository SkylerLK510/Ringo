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


def read_adapter_config(adapter_file: Path) -> dict | None:
    """The `adapter_config.json` that mlx-lm keeps beside `adapters.safetensors`, if any."""
    config_path = adapter_file.parent / "adapter_config.json"
    if not config_path.is_file():
        return None
    return json.loads(config_path.read_text(encoding="utf-8"))


def lora_scale(config: dict | None) -> float | None:
    if config is None:
        return None
    return float(config.get("lora_parameters", {}).get("scale", 20.0))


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
    out_dir = args.out.parent.resolve()
    for p, _ in specs:
        if p.parent.resolve() == out_dir:
            raise SystemExit(f"--out must not be inside an input adapter's folder ({p.parent})")

    # mlx-lm applies `lora_parameters.scale` at load time: delta_W = scale * (A @ B).
    # Keep a shared scale as is; fold unequal scales into the weights and write scale 1.0.
    configs = [read_adapter_config(p) for p, _ in specs]
    for p, cfg in zip((p for p, _ in specs), configs):
        if cfg is not None and cfg.get("fine_tune_type", "lora") != "lora":
            raise SystemExit(f"{p}: only plain LoRA adapters can be merged (fine_tune_type={cfg.get('fine_tune_type')})")
    scales = [lora_scale(cfg) for cfg in configs]
    known = {s for s in scales if s is not None}
    if None in scales and len(known) > 0:
        raise SystemExit("every input needs an adapter_config.json beside it, or none may have one")
    scale_folded = len(known) > 1
    asked_weights = [w for _, w in specs]
    if scale_folded:
        out_scale = 1.0
        specs = [(p, w * s) for (p, w), s in zip(specs, scales)]
    else:
        out_scale = next(iter(known), None)

    loaded = [(load_file(str(p)), w, p) for p, w in specs]
    all_keys = sorted(set().union(*(d.keys() for d, _, _ in loaded)))
    # Every module must end with the same rank, because adapter_config.json holds one rank.
    in_ranks = [
        max((t.shape[1] for k, t in d.items() if k.endswith(".lora_a")), default=0) for d, _, _ in loaded
    ]
    if method == "exact-linear":
        out_rank = sum(in_ranks)
    else:
        out_rank = args.rank or max(in_ranks)

    # Group paired `.lora_a` and `.lora_b` tensors by module prefix.
    prefixes = sorted({k[:-len(".lora_a")] for k in all_keys if k.endswith(".lora_a")})
    handled: set[str] = set()
    merged = {}

    for prefix in prefixes:
        ka, kb = f"{prefix}.lora_a", f"{prefix}.lora_b"
        present = [(d[ka], d[kb], w) for d, w, _ in loaded if ka in d and kb in d]
        if not present:
            continue
        in_dim, out_dim = present[0][0].shape[0], present[0][1].shape[1]
        dtype = present[0][0].dtype
        # An adapter that does not train this module contributes zero factors of its own rank,
        # so the concatenated rank is the same for every module.
        pairs = [
            (d[ka], d[kb], w)
            if ka in d and kb in d
            else (np.zeros((in_dim, r), dtype=dtype), np.zeros((r, out_dim), dtype=dtype), w)
            for (d, w, _), r in zip(loaded, in_ranks)
            if r > 0
        ]
        if method == "exact-linear":
            a_out, b_out = merge_exact_linear_pair(pairs, np)
        else:
            a_out, b_out = merge_ties_dense_pair(pairs, args.density, out_rank, np)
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

    # mlx-lm rebuilds the LoRA layers from adapter_config.json and rejects weights whose
    # shapes differ, so the merged folder needs a config with the merged rank and scale.
    base_config = next((cfg for cfg in configs if cfg is not None), None)
    if base_config is not None:
        out_config = json.loads(json.dumps(base_config))
        out_config["num_layers"] = max(int(cfg.get("num_layers", 0)) for cfg in configs)
        out_config.setdefault("lora_parameters", {})
        out_config["lora_parameters"]["rank"] = out_rank
        out_config["lora_parameters"]["scale"] = out_scale
        if "adapter_path" in out_config:
            out_config["adapter_path"] = str(args.out.parent)
        (args.out.parent / "adapter_config.json").write_text(
            json.dumps(out_config, indent=4) + "\n", encoding="utf-8"
        )

    # Emit provenance sidecar for Ringo Traceability v2 (`RINGO_ADAPTER_SHA256`).
    provenance = {
        "method": method,
        "density": args.density if method == "ties" else None,
        "rank": out_rank,
        "scale": out_scale,
        "output_path": str(args.out),
        "output_sha256": out_sha,
        "inputs": [
            {
                "path": str(p),
                "weight": asked,
                "lora_scale": s,
                "sha256": hashlib.sha256(p.read_bytes()).hexdigest(),
            }
            for (_, _, p), asked, s in zip(loaded, asked_weights, scales)
        ],
        "scale_folded": scale_folded,
    }
    prov_path = args.out.parent / "merge_provenance.json"
    prov_path.write_text(json.dumps(provenance, indent=2) + "\n", encoding="utf-8")

    print(
        f"Wrote {method.upper()}-merged LoRA adapter ({len(merged)} tensors, sha256={out_sha[:12]}) to {args.out}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

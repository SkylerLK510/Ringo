# Ringo-coder: Local Pre-Fine-Tuning & Weight-Space Programming Toolkit

This directory holds the reproducible pipeline for training, merging, and serving **`ringo-coder`** directly against Ringo's deterministic streaming compaction harness (`Adapter::Local`) on Apple Silicon (M4 Pro 24 GB unified RAM).

## 1. Quick Base Setup (Ollama)
```bash
ollama pull qwen2.5-coder:7b
ollama create ringo-coder -f scripts/ringo_coder/Modelfile.ringo-coder
```
Ringo's `ollama` agent (the `local` adapter) defaults to `ringo-coder` (override via `RINGO_LOCAL_MODEL` / `RINGO_LOCAL_URL`).

## 2. Export Compaction Trajectories
```bash
python3 scripts/ringo_coder/export_traces.py \
  --sessions-root ~/.ringo/sessions \
  --out-dir ./data/ringo_compact
```
Sessions with a failed Epistemic Completeness Check receipt (`ecc_passed: false`) are left out. That check only confirms each handoff brief matched the state ledger it came from; it is not a task pass/fail signal, so the export is unlabelled data, not a verified positive set. Build `tau_fail` (and trust `tau_compact`) only once sessions carry a real pass/fail result.

## 3. Train Skill LoRA Adapters (`mlx-lm`, 4-bit QLoRA)
```bash
pip install mlx-lm safetensors numpy
python3 -m mlx_lm.lora \
  --model mlx-community/Qwen2.5-Coder-7B-Instruct-4bit \
  --train \
  --data ./data/ringo_compact \
  --adapter-path ./adapters/compact \
  --iters 400 --batch-size 2 --lora-layers 16
```

## 4. Weight-Space Composition (Task Arithmetic + Task Negation)
Combine domain coding ($\tau_{\text{code}}$), compaction ($\tau_{\text{compact}}$), and optional failure negation ($-\tau_{\text{fail}}$) in LoRA adapter space. Requires `pip install numpy safetensors`.

```bash
python3 scripts/ringo_coder/weight_space_merge.py linear \
  --adapter ./adapters/code:0.7 \
  --adapter ./adapters/compact:0.8 \
  --adapter ./adapters/fail:-0.2 \
  --out ./adapters/ringo-coder-merged
```

Each `--adapter` is an `mlx_lm.lora` output directory (`adapter_config.json` + `adapters.safetensors`) with a finite signed weight. The merger concatenates the LoRA factors, so the result's update is exactly `sum_i w_i * s_i * A_i @ B_i` (output rank is the sum of input ranks, scale 1). Weighting `A` and `B` separately is wrong: it multiplies the update by `w^2` (so `-1` adds instead of subtracting) and adds cross terms between adapters.

Every input must name the same base model: put `"base_identity": "sha256:<64 hex>"` in its `adapter_config.json` or in an `adapter_manifest.json` beside it (for example the Ollama/MLX manifest digest of the exact base checkpoint). The output directory must not exist; it is published atomically together with `merge_provenance.json` (input and output SHA-256s, weights, ranks, scales).

TIES-Merging needs the dense update `A @ B`, which no longer fits the LoRA format, so `ties` is a bounded reference for one target module that prints that dense update as JSON (at most 16 inputs, 1 MiB per input file, 4,096 entries):

```bash
python3 scripts/ringo_coder/weight_space_merge.py ties \
  --adapter ./adapters/code:1 --adapter ./adapters/compact:1 \
  --target model.layers.7.self_attn.q_proj --density 0.2
```

## 5. Serve Directly into Ringo
Either fuse with `mlx_lm.fuse` and serve via `mlx_lm.server`, or load the converted GGUF LoRA in Ollama with `ADAPTER` in `Modelfile.ringo-coder`.

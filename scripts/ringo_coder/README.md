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
  --sessions-root "${RINGO_RELEASE_HOME:-$HOME/.local/share/ringo}" \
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

## 4. Weight-Space Composition (TIES-Merging + Task Negation)
Combine domain coding ($\tau_{\text{code}}$), compaction ($\tau_{\text{compact}}$), and optional failure negation ($-\tau_{\text{fail}}$) in LoRA adapter space (~80 MB per adapter):
```bash
python3 scripts/ringo_coder/weight_space_merge.py \
  --adapter ./adapters/code/adapters.safetensors:0.7 \
  --adapter ./adapters/compact/adapters.safetensors:0.8 \
  --adapter ./adapters/fail/adapters.safetensors:-0.2 \
  --method ties --density 0.2 \
  --out ./adapters/ringo-coder-merged/adapters.safetensors
```

The script writes `adapter_config.json` beside the merged weights, so `mlx_lm` can load the folder as it is: `exact-linear` (the default) concatenates the factors, so its rank is the sum of the input ranks; `ties` refactors to `--rank` (default: the largest input rank). When the inputs share a LoRA `scale` it is kept; when they differ, each scale is folded into that adapter's weight and the merged config uses `scale` 1.0. Write `--out` to a new folder, never to an input adapter's folder.

## 5. Serve Directly into Ringo
Either fuse with `mlx_lm.fuse` and serve via `mlx_lm.server`, or load the converted GGUF LoRA in Ollama with `ADAPTER` in `Modelfile.ringo-coder`.

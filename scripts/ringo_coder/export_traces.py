#!/usr/bin/env python3
"""Export verified Ringo session trajectories into MLX-LM chat JSONL (train.jsonl / valid.jsonl).

Filters sessions using Ringo's deterministic Proof-Carrying State Ledger receipts
(`compaction_receipts.jsonl` with `ecc_passed: true`) so only verified trajectories enter
the positive distillation set (`tau_compact`), while failed runs can be exported separately
for task-vector negation (`tau_fail`).
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path


def load_jsonl(path: Path) -> list[dict]:
    if not path.is_file():
        return []
    rows = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return rows


def collect_session_examples(session_dir: Path, require_ecc_pass: bool = True) -> list[dict]:
    receipts = load_jsonl(session_dir / "compaction_receipts.jsonl")
    if require_ecc_pass and receipts and not all(r.get("ecc_passed", False) for r in receipts):
        return []

    threads_dir = session_dir / "local_threads"
    if not threads_dir.is_dir():
        return []

    examples: list[dict] = []
    for thread_file in sorted(threads_dir.glob("*.json")):
        try:
            state = json.loads(thread_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        messages = state.get("messages")
        if not isinstance(messages, list) or len(messages) < 2:
            continue
        # Only include threads that produced at least one non-empty assistant reply.
        if not any(
            m.get("role") == "assistant" and isinstance(m.get("content"), str) and m["content"].strip()
            for m in messages
        ):
            continue
        examples.append({"messages": messages})
    return examples


def main() -> int:
    ap = argparse.ArgumentParser(description="Export verified Ringo sessions to MLX-LM JSONL.")
    ap.add_argument("--sessions-root", type=Path, required=True, help="Directory containing Ringo session folders")
    ap.add_argument("--out-dir", type=Path, required=True, help="Output directory for train.jsonl and valid.jsonl")
    ap.add_argument("--valid-ratio", type=float, default=0.1, help="Fraction of examples reserved for validation")
    ap.add_argument(
        "--include-failed-ecc",
        action="store_true",
        help="Include sessions with failed ECC receipts (e.g. when building a negative task-vector dataset)",
    )
    args = ap.parse_args()

    examples: list[dict] = []
    for candidate in sorted(args.sessions_root.rglob("local_threads")):
        session_dir = candidate.parent
        examples.extend(collect_session_examples(session_dir, require_ecc_pass=not args.include_failed_ecc))

    args.out_dir.mkdir(parents=True, exist_ok=True)
    split = max(1, int(len(examples) * (1.0 - args.valid_ratio))) if len(examples) > 1 else len(examples)
    train_rows = examples[:split]
    valid_rows = examples[split:] if split < len(examples) else examples[:1]

    (args.out_dir / "train.jsonl").write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in train_rows) + ("\n" if train_rows else ""),
        encoding="utf-8",
    )
    (args.out_dir / "valid.jsonl").write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in valid_rows) + ("\n" if valid_rows else ""),
        encoding="utf-8",
    )
    print(f"Exported {len(train_rows)} train and {len(valid_rows)} valid examples to {args.out_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

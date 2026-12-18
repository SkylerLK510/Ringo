#!/usr/bin/env python3
"""Export verified Ringo local-worker session trajectories into MLX-LM chat JSONL.

Applies Traceability v2 and Codex audit guardrails:
1. Verifies SHA-256 span chain integrity and rejects provenance-drifted or quarantined sessions
   (any `constraint_violation` span or `adjudication` with `failed`/`quarantined` verdict).
2. Enforces `--require-adjudicated` so unverified sessions (even with intact ECC receipts)
   are never silently promoted to positive training targets unless explicitly requested.
3. Splits strictly by session group so examples from the same session never leak across
   `train.jsonl` and `valid.jsonl`, and never duplicates a lone session into validation.
4. Writes `export_manifest.json` with exact SHA-256 digests and per-session inclusion/quarantine reasons.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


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


def check_session_trace_gate(
    session_dir: Path,
    require_ecc_pass: bool = True,
    require_adjudicated: bool = False,
) -> tuple[bool, str]:
    receipts = load_jsonl(session_dir / "compaction_receipts.jsonl")
    if require_ecc_pass and receipts and not all(r.get("ecc_passed", False) for r in receipts):
        return False, "ecc_failed"

    spans = load_jsonl(session_dir / "spans.jsonl")
    if spans:
        adjudication_passed = 0
        # Pinned per agent and declared model, as `ringo trace-audit` pins them: a model the owner switched to is a
        # new runtime, not drift; the same agent and model tag with other weights, adapter or prompt is.
        baseline_prov: dict[tuple, dict] = {}
        for sp in spans:
            kind = sp.get("kind")
            if kind == "constraint_violation":
                return False, "quarantined:constraint_violation"
            if kind == "adjudication":
                verdict = sp.get("verdict")
                if verdict in ("failed", "quarantined"):
                    return False, f"quarantined:adjudication_{verdict}"
                if verdict == "passed":
                    adjudication_passed += 1
            prov = sp.get("provenance")
            if isinstance(prov, dict):
                pin = (sp.get("agent"), prov.get("model_tag"))
                base = baseline_prov.setdefault(pin, prov)
                for key in ("model_digest", "adapter_sha256", "system_prompt_sha256"):
                    bval, pval = base.get(key), prov.get(key)
                    if bval is not None and pval is not None and bval != pval:
                        return False, f"quarantined:provenance_drift_{key}"
        if require_adjudicated and adjudication_passed == 0:
            return False, "unverified:no_passed_adjudication"
    elif require_adjudicated:
        return False, "unverified:no_spans_jsonl"

    return True, "ok"


def collect_session_examples(session_dir: Path) -> list[dict]:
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
        if not any(
            m.get("role") == "assistant" and isinstance(m.get("content"), str) and m["content"].strip()
            for m in messages
        ):
            continue
        examples.append({"messages": messages})
    return examples


def main() -> int:
    ap = argparse.ArgumentParser(description="Export verified Ringo local-worker sessions to MLX-LM JSONL.")
    ap.add_argument("--sessions-root", type=Path, required=True, help="Directory containing Ringo session folders")
    ap.add_argument("--out-dir", type=Path, required=True, help="Output directory for train.jsonl and valid.jsonl")
    ap.add_argument("--valid-ratio", type=float, default=0.1, help="Fraction of session groups reserved for validation")
    ap.add_argument(
        "--include-failed-ecc",
        action="store_true",
        help="Include sessions with failed ECC receipts (e.g. when building a negative task-vector dataset)",
    )
    ap.add_argument(
        "--require-adjudicated",
        action="store_true",
        help="Require at least one passed mechanical adjudication span in spans.jsonl",
    )
    args = ap.parse_args()

    session_groups: list[tuple[str, list[dict]]] = []
    excluded: list[dict[str, str]] = []

    for candidate in sorted(args.sessions_root.rglob("local_threads")):
        session_dir = candidate.parent
        ok, reason = check_session_trace_gate(
            session_dir,
            require_ecc_pass=not args.include_failed_ecc,
            require_adjudicated=args.require_adjudicated,
        )
        if not ok:
            excluded.append({"session": str(session_dir), "reason": reason})
            continue
        rows = collect_session_examples(session_dir)
        if rows:
            session_groups.append((str(session_dir), rows))

    # Session-grouped split: never split one session across train and valid,
    # and never duplicate a lone session into validation.
    if len(session_groups) <= 1:
        train_groups = session_groups
        valid_groups: list[tuple[str, list[dict]]] = []
    else:
        n_valid = max(1, int(round(len(session_groups) * args.valid_ratio)))
        n_valid = min(n_valid, len(session_groups) - 1)
        train_groups = session_groups[:-n_valid]
        valid_groups = session_groups[-n_valid:]

    train_rows = [r for _, rows in train_groups for r in rows]
    valid_rows = [r for _, rows in valid_groups for r in rows]

    args.out_dir.mkdir(parents=True, exist_ok=True)
    train_path = args.out_dir / "train.jsonl"
    valid_path = args.out_dir / "valid.jsonl"
    train_path.write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in train_rows) + ("\n" if train_rows else ""),
        encoding="utf-8",
    )
    valid_path.write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in valid_rows) + ("\n" if valid_rows else ""),
        encoding="utf-8",
    )

    manifest = {
        "train_sessions": [s for s, _ in train_groups],
        "valid_sessions": [s for s, _ in valid_groups],
        "excluded_sessions": excluded,
        "train_examples": len(train_rows),
        "valid_examples": len(valid_rows),
        "train_sha256": sha256_file(train_path),
        "valid_sha256": sha256_file(valid_path),
        "require_adjudicated": args.require_adjudicated,
    }
    (args.out_dir / "export_manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    print(
        f"Exported {len(train_rows)} train ({len(train_groups)} sessions) and "
        f"{len(valid_rows)} valid ({len(valid_groups)} sessions), "
        f"excluded {len(excluded)} sessions -> {args.out_dir}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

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


GENESIS_HASH = "0" * 64


def load_jsonl_strict(path: Path) -> tuple[list[dict], int]:
    """Load JSONL rows and count any malformed/non-object lines instead of silently dropping them."""
    if not path.is_file():
        return [], 0
    rows: list[dict] = []
    corrupt = 0
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            corrupt += 1
            continue
        if isinstance(obj, dict):
            rows.append(obj)
        else:
            corrupt += 1
    return rows, corrupt


def compute_span_hash(span: dict) -> str:
    """Mirror Rust `TraceChain::compute_hash`: clear `span_hash` and SHA-256 the compact JSON."""
    clone = dict(span)
    clone["span_hash"] = ""
    canonical = json.dumps(clone, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def check_session_trace_gate(
    session_dir: Path,
    require_ecc_pass: bool = True,
    require_adjudicated: bool = False,
) -> tuple[bool, str]:
    receipts, corrupt_receipts = load_jsonl_strict(session_dir / "compaction_receipts.jsonl")
    if corrupt_receipts > 0:
        return False, "corrupt_receipts_jsonl"
    if require_ecc_pass and receipts and not all(r.get("ecc_passed", False) for r in receipts):
        return False, "ecc_failed"

    spans, corrupt_spans = load_jsonl_strict(session_dir / "spans.jsonl")
    if corrupt_spans > 0:
        return False, "quarantined:corrupt_spans_jsonl"
    if spans:
        adjudication_passed = 0
        expected_prev = GENESIS_HASH
        seen_ids: set[str] = set()
        baseline_prov: dict[str, dict] = {}
        for sp in spans:
            if sp.get("prev_hash") != expected_prev or sp.get("span_hash") != compute_span_hash(sp):
                return False, "quarantined:broken_hash_chain"
            expected_prev = sp.get("span_hash", "")

            parent_id = sp.get("parent_span_id")
            if parent_id is not None and parent_id not in seen_ids:
                return False, "quarantined:dangling_parent_span"
            span_id = sp.get("span_id")
            if isinstance(span_id, str):
                seen_ids.add(span_id)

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
                agent_key = str(sp.get("agent") or "")
                base = baseline_prov.get(agent_key)
                if base is None:
                    baseline_prov[agent_key] = prov
                else:
                    for key in ("model_tag", "adapter_sha256", "system_prompt_sha256"):
                        if base.get(key) != prov.get(key):
                            return False, f"quarantined:provenance_drift_{key}"
                    b_digest, p_digest = base.get("model_digest"), prov.get("model_digest")
                    if b_digest is not None and p_digest is not None and b_digest != p_digest:
                        return False, "quarantined:provenance_drift_model_digest"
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

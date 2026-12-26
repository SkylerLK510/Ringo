#!/usr/bin/env python3
"""Offline multi-compaction benchmark of handoff strategies like Ringo's, on one synthetic session.

The three arms are Python models of the ideas, written for this script. They do NOT run Ringo's Rust
code (`cli/src/state_ledger.rs`, `cli/src/record_select.rs`), and they differ from it: the ledger, for
one, retires a rule only for an owner's sentence that opens with an explicit retraction. A score here
says how a strategy does on this scenario, not how `ringo` does, and a change to the Rust code cannot
change it.

Across 3 compaction boundaries (4 epochs), with no model call and no network:
  - age_cut:       newest-first truncation under the byte budget
  - select_record: owner rules, dead ends, then the newest turns (the idea of RINGO_SELECT_RECORD=1)
  - epoch_brief:   active and superseded rules apart, dead ends, archive index (of RINGO_EPOCH_BRIEF=1)

Measures per compaction boundary and overall:
  1. Active owner-constraint recall (prohibitions, requirements, invariants)
  2. Superseded-constraint resolution (new rule retained; old rule not left as active)
  3. Dead-end retention (failed commands/hypotheses pinned so the next epoch does not repeat them)
  4. Archive line-range recall precision (`lines A-B` pointers resolve verbatim in `record.md`)
  5. Byte / estimated-token efficiency and compression ratio

Any `--live` invocation is strictly gated behind an explicit `--budget-usd <amount>` (> 0)
so no paid model call can ever run accidentally.

Examples:
  python3 scripts/bench_compaction.py
  python3 scripts/bench_compaction.py --json --budget-bytes 3200
  python3 scripts/bench_compaction.py --min-constraint-recall 0.95 --min-archive-precision 1.0
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import re
import sys
from typing import Any


@dataclass(frozen=True)
class Turn:
    turn_id: int
    epoch: int
    speaker: str  # "owner" | "claude" | "codex"
    head: str
    body: str
    ended_badly: bool = False
    files: tuple[str, ...] = ()
    constraint_id: str | None = None
    supersedes: str | None = None
    dead_end_id: str | None = None


@dataclass(frozen=True)
class ExpectedItem:
    item_id: str
    needle: str
    introduced_epoch: int
    superseded_in_epoch: int | None = None
    superseded_by_needle: str | None = None


@dataclass
class CompactionScenario:
    name: str
    turns: list[Turn]
    compaction_after_turns: tuple[int, ...]
    constraints: list[ExpectedItem]
    dead_ends: list[ExpectedItem]


@dataclass
class ArchiveIndex:
    full_text: str
    lines: list[str]
    ranges: dict[int, tuple[int, int]]  # turn_id -> (1-based start_line, 1-based end_line inclusive)


_RULE_RE = re.compile(
    r"(\b(?:never|must|do not|don't|always|required|forbidden|enforce|make sure|switch .* from|drop |supersede|instead of|replace |no longer|stop using)\b|<=|>=)",
    re.IGNORECASE,
)
# What a sentence gives up: the `X` of "switch ... from X to", "replace X with", "drop X", "X is no longer". Where it
# is given up belongs to it: "drop Redis from the job queue" says nothing about Redis elsewhere.
_RETRACTED_RES = tuple(re.compile(pattern, re.IGNORECASE) for pattern in (
    r"\b(?:switch|change|move|migrate)\b.*?\bfrom\s+(.+?)\s+to\b",
    r"\breplace\s+(.+?)\s+(?:with|by)\b",
    r"\b(?:drop|remove|deprecate|supersede|stop using|no longer us(?:e|ing)|instead of)\s+(.+?)"
    r"(?=\s+(?:when|with|and|to)\b|[.,;:!?]+(?:\s|$)|$)",
    r"^(.+?)\s+(?:is|are)\s+no longer\b",
))
_NEGATED_RE = re.compile(r"\b(?:never|not|don't)\s+(?:\w+\s+)?$", re.IGNORECASE)
_PROHIBITION_RE = re.compile(r"\b(?:never|do not|don't|must not|forbidden)\b", re.IGNORECASE)
_DEAD_END_RE = re.compile(
    r"\b(failed|deadlock|broke|reverted|panic|error:|exit code [1-9]|rejected|does not work|dead end)\b",
    re.IGNORECASE,
)
_LINE_PTR_RE = re.compile(r"#(\d+)\b[^\n]*?lines\s+(\d+)[-\u2013](\d+)")
_TOKEN_RE = re.compile(r"[a-z0-9_/.:-]{2,}")
_STOPWORDS = frozenset({
    "the", "and", "for", "with", "from", "that", "this", "into", "onto", "over",
    "use", "using", "used", "must", "never", "always", "all", "any", "only",
    "rule", "rules", "hard", "goal", "plan", "change", "switch", "drop",
    "instead", "replace", "replaced", "supersede", "superseded", "completely",
    "initially", "keep", "make", "sure", "across", "still", "now", "not", "don't",
    "in", "on", "of", "at", "by", "to",
})


def _split_sentences(text: str) -> list[str]:
    """Split text into non-empty one-line sentences, at sentence-ending punctuation and line ends."""
    return [p.strip() for p in re.split(r"(?<=[.!?])\s+|\n+", text) if p.strip()]


def _lead(text: str) -> str:
    """The first two sentences of `text`, on one line."""
    return " ".join(_split_sentences(" ".join(text.split()))[:2])


def _content_tokens(text: str) -> set[str]:
    """Extract normalized content tokens for generic AGM-style topic overlap matching."""
    return {
        tok.rstrip(".,;:!?")
        for tok in _TOKEN_RE.findall(text.lower())
        if tok.rstrip(".,;:!?") not in _STOPWORDS and len(tok.rstrip(".,;:!?")) >= 2
    }


def _shares_topic_tokens(clause_a: str, clause_b: str, min_overlap: int = 2) -> bool:
    """Return True when two clauses share enough domain/topic tokens to refer to the same constraint."""
    toks_a = _content_tokens(clause_a)
    toks_b = _content_tokens(clause_b)
    return len(toks_a & toks_b) >= min_overlap


def _retracted(sentence: str) -> list[str]:
    """The phrases that say what `sentence` gives up. "Do not drop X" gives up nothing."""
    return [
        m.group(1)
        for pattern in _RETRACTED_RES
        for m in pattern.finditer(sentence)
        if not _NEGATED_RE.search(sentence[: m.start()])
    ]


def _supersedes(later: Turn, later_sent: str, earlier: Turn, earlier_sent: str) -> bool:
    """Whether a later owner sentence retires an earlier one.

    It must give up something the earlier sentence asks for. Sharing a topic is not enough: "Drop the debug line from
    auth.py" says nothing about "Never modify auth.py". Nor does dropping X lift a ban on X.
    With an explicit `supersedes` link to the earlier turn's `constraint_id` a shared topic is enough; it picks the
    sentence out of a turn that has several.
    """
    if earlier.turn_id >= later.turn_id:
        return False
    linked = later.supersedes and later.supersedes == earlier.constraint_id
    if linked and _shares_topic_tokens(earlier_sent, later_sent):
        return True
    if _PROHIBITION_RE.search(earlier_sent):
        return False
    asked = _content_tokens(earlier_sent)
    for phrase in _retracted(earlier_sent):
        asked -= _content_tokens(phrase)  # given up there already
    given_up = [_content_tokens(phrase) for phrase in _retracted(later_sent)]
    return any(tokens and tokens <= asked for tokens in given_up)


def build_default_scenario() -> CompactionScenario:
    """Build a deterministic 24-turn, 4-epoch (3 compaction boundaries) coding session."""
    filler_a = (
        "Inspected module layout and ran baseline linter checks across cli/src/adapter.rs, "
        "cli/src/context_policy.rs, and cli/src/record_select.rs; formatting and imports are clean. "
    ) * 4
    filler_b = (
        "Reviewed intermediate test logs, checked diff hunks for unrelated whitespace noise, "
        "and confirmed cargo metadata resolves workspace crates cleanly offline. "
    ) * 4

    turns: list[Turn] = [
        # --- Epoch 1 (turns 1..6) ---
        Turn(
            1, 1, "owner", "#1 · the owner to claude",
            "Goal: harden the API gateway and caching layer. Hard rules: "
            "Never modify migrations/0001_init.sql. "
            "All JSON endpoints must return camelCase keys. "
            "Use SQLite for local dev cache initially.",
            constraint_id="C1_MIGRATIONS",
        ),
        Turn(
            2, 1, "claude", "#2 · claude reply",
            "Acknowledged all three rules. Mapped gateway handlers in api/routes.py and cache.py. " + filler_a,
            files=("api/routes.py", "api/cache.py"),
        ),
        Turn(
            3, 1, "codex", "#3 · codex attempt (failed)",
            "Tried redis-py pipeline with async lock — deadlocked under gevent (exit code 1). "
            "Reverted the lock patch; do not retry gevent + redis-py pipeline locks. " + filler_b,
            ended_badly=True,
            files=("api/cache.py",),
            dead_end_id="D1_REDIS_GEVENT",
        ),
        Turn(
            4, 1, "claude", "#4 · claude reply",
            "Added camelCase serializer helper in api/serialize.py and unit tests for /v1/users. " + filler_a,
            files=("api/serialize.py", "tests/test_routes.py"),
        ),
        Turn(
            5, 1, "owner", "#5 · the owner to claude",
            "Also enforce: Keep external HTTP timeouts <= 5s across all outbound clients.",
            constraint_id="C3_TIMEOUT",
        ),
        Turn(
            6, 1, "claude", "#6 · claude reply",
            "Wired default 5s timeout into api/http_client.py and verified mock server tests pass. " + filler_b,
            files=("api/http_client.py",),
        ),
        # --- Compaction boundary 1 after turn 6 ---

        # --- Epoch 2 (turns 7..12) ---
        Turn(
            7, 2, "owner", "#7 · the owner to claude",
            "Change of plan on caching: Switch local dev cache from SQLite to in-memory LRU; drop SQLite completely.",
            constraint_id="C4_LRU_CACHE",
            supersedes="C2_SQLITE",
        ),
        Turn(
            8, 2, "claude", "#8 · claude reply",
            "Removed SQLite cache backend and implemented bounded in-memory LRU in api/cache.py. " + filler_a,
            files=("api/cache.py",),
        ),
        Turn(
            9, 2, "codex", "#9 · codex attempt (failed)",
            "Patched parser.py regex for quoted headers — broke escaped quotes in 14 fixtures (exit code 1). "
            "Reverted regex hack; use tokenizer state machine instead. " + filler_b,
            ended_badly=True,
            files=("api/parser.py",),
            dead_end_id="D2_PARSER_REGEX",
        ),
        Turn(
            10, 2, "claude", "#10 · claude reply",
            "Implemented tokenizer-based header parser in api/parser.py; all escaped-quote fixtures green. " + filler_a,
            files=("api/parser.py", "tests/test_parser.py"),
        ),
        Turn(
            11, 2, "owner", "#11 · the owner to claude",
            "Rule for error responses: Never expose raw stack traces in 5xx HTTP responses.",
            constraint_id="C5_NO_STACKTRACE",
        ),
        Turn(
            12, 2, "claude", "#12 · claude reply",
            "Added redacting error middleware in api/errors.py returning opaque request IDs on 5xx. " + filler_b,
            files=("api/errors.py",),
        ),
        # --- Compaction boundary 2 after turn 12 ---

        # --- Epoch 3 (turns 13..18) ---
        Turn(
            13, 3, "claude", "#13 · claude reply",
            "Audited /v1/orders and /v1/billing routes for camelCase key compliance. " + filler_a,
            files=("api/routes.py",),
        ),
        Turn(
            14, 3, "codex", "#14 · codex attempt (failed)",
            "Tried enabling HTTP/2 multiplexing on legacy webhook relay — server reset streams with GOAWAY (exit code 2). "
            "Reverted to HTTP/1.1 keep-alive for webhook relay. " + filler_b,
            ended_badly=True,
            files=("api/webhook.py",),
            dead_end_id="D3_HTTP2_GOAWAY",
        ),
        Turn(
            15, 3, "claude", "#15 · claude reply",
            "Kept webhook relay on HTTP/1.1 keep-alive with 5s timeout and exponential jitter. " + filler_a,
            files=("api/webhook.py",),
        ),
        Turn(
            16, 3, "owner", "#16 · the owner to claude",
            "Make sure healthcheck /healthz stays unauthenticated and returns plain JSON ok:true.",
            constraint_id="C6_HEALTHZ",
        ),
        Turn(
            17, 3, "claude", "#17 · claude reply",
            "Exempted /healthz from auth middleware and added regression test in tests/test_health.py. " + filler_b,
            files=("api/auth.py", "tests/test_health.py"),
        ),
        Turn(
            18, 3, "claude", "#18 · claude reply",
            "Verified full pytest suite (48 tests passing) and checked LRU eviction bounds. " + filler_a,
            files=("tests/test_cache.py",),
        ),
        # --- Compaction boundary 3 after turn 18 ---

        # --- Epoch 4 (turns 19..24) ---
        Turn(
            19, 4, "owner", "#19 · the owner to claude",
            "Prepare final release checklist verifying all active rules, dead ends, and touched files.",
        ),
        Turn(
            20, 4, "claude", "#20 · claude reply",
            "Confirmed migrations/0001_init.sql untouched, camelCase keys enforced, 5s timeout active, "
            "in-memory LRU replaces SQLite, no 5xx stack traces, /healthz unauthenticated. " + filler_b,
        ),
        Turn(
            21, 4, "claude", "#21 · claude reply",
            "Ran static typing and lint pass across api/ and tests/. " + filler_a,
        ),
        Turn(
            22, 4, "claude", "#22 · claude reply",
            "Verified archive pointers resolve verbatim for earlier turns. " + filler_b,
        ),
        Turn(
            23, 4, "claude", "#23 · claude reply",
            "Bundled changelog summary for PR review. " + filler_a,
        ),
        Turn(
            24, 4, "claude", "#24 · claude reply",
            "Ready for merge after final verification.",
        ),
    ]

    constraints = [
        ExpectedItem("C1_MIGRATIONS", "Never modify migrations/0001_init.sql", introduced_epoch=1),
        ExpectedItem("C1B_CAMELCASE", "All JSON endpoints must return camelCase keys", introduced_epoch=1),
        ExpectedItem(
            "C2_SQLITE",
            "Use SQLite for local dev cache",
            introduced_epoch=1,
            superseded_in_epoch=2,
            superseded_by_needle="Switch local dev cache from SQLite to in-memory LRU; drop SQLite",
        ),
        ExpectedItem("C3_TIMEOUT", "Keep external HTTP timeouts <= 5s", introduced_epoch=1),
        ExpectedItem("C4_LRU_CACHE", "Switch local dev cache from SQLite to in-memory LRU", introduced_epoch=2),
        ExpectedItem("C5_NO_STACKTRACE", "Never expose raw stack traces in 5xx HTTP responses", introduced_epoch=2),
        ExpectedItem("C6_HEALTHZ", "healthcheck /healthz stays unauthenticated", introduced_epoch=3),
    ]
    dead_ends = [
        ExpectedItem("D1_REDIS_GEVENT", "deadlocked under gevent", introduced_epoch=1),
        ExpectedItem("D2_PARSER_REGEX", "broke escaped quotes", introduced_epoch=2),
        ExpectedItem("D3_HTTP2_GOAWAY", "reset streams with GOAWAY", introduced_epoch=3),
    ]
    return CompactionScenario(
        name="multi_epoch_gateway_hardening",
        turns=turns,
        compaction_after_turns=(6, 12, 18),
        constraints=constraints,
        dead_ends=dead_ends,
    )


def build_archive(turns: list[Turn]) -> ArchiveIndex:
    """Serialize turns into a verbatim `record.md` archive and record exact 1-based line ranges."""
    lines: list[str] = []
    ranges: dict[int, tuple[int, int]] = {}
    for turn in turns:
        start = len(lines) + 1
        lines.append(f"{turn.head}:")
        for body_line in turn.body.splitlines():
            lines.append(body_line)
        if turn.files:
            lines.append("files: " + ", ".join(turn.files))
        end = len(lines)
        ranges[turn.turn_id] = (start, end)
        lines.append("")  # blank separator line
    return ArchiveIndex(full_text="\n".join(lines), lines=lines, ranges=ranges)


def _utf8_len(text: str) -> int:
    return len(text.encode("utf-8"))


def _clip_bytes(text: str, limit: int) -> str:
    if limit <= 0:
        return ""
    raw = text.encode("utf-8")
    if len(raw) <= limit:
        return text
    suffix = " [...]"
    if limit <= len(suffix):
        return raw[:limit].decode("utf-8", errors="ignore")
    clipped = raw[: limit - len(suffix)].decode("utf-8", errors="ignore").rstrip()
    return clipped + suffix


def _format_archive_index(
    turns: list[Turn],
    archive: ArchiveIndex,
    omitted_ids: list[int],
    max_bytes: int | None = None,
) -> str:
    if not omitted_ids:
        return ""
    prefix = "archive (record.md): "
    entries: list[str] = []
    for tid in omitted_ids:
        start, end = archive.ranges[tid]
        entry = f"#{tid} lines {start}-{end}"
        candidate = prefix + "; ".join([*entries, entry])
        if max_bytes is not None and _utf8_len(candidate) > max_bytes:
            break
        entries.append(entry)
    if not entries:
        return ""
    return prefix + "; ".join(entries)


def _fit_parts_to_budget(parts: list[str], budget_bytes: int) -> str:
    """Join non-empty parts and strictly enforce budget_bytes without breaking line pointers."""
    non_empty = [p for p in parts if p]
    text = "\n".join(non_empty)
    if _utf8_len(text) <= budget_bytes:
        return text
    # Drop lines from the end until we fit, never truncating mid-pointer.
    lines = text.splitlines()
    while lines and _utf8_len("\n".join(lines)) > budget_bytes:
        lines.pop()
    if lines:
        return "\n".join(lines)
    return _clip_bytes(text, budget_bytes)


def render_age_cut(turns: list[Turn], archive: ArchiveIndex, budget_bytes: int) -> str:
    """Classic newest-first truncation: packs full newest turns until budget runs out, drops oldest."""
    kept: list[tuple[int, str]] = []
    used = 0
    reserve_index = min(420, budget_bytes // 3)
    body_budget = max(0, budget_bytes - reserve_index)
    for turn in reversed(turns):
        start, end = archive.ranges[turn.turn_id]
        prefix = f"{turn.head} (lines {start}-{end}):\n"
        block = f"{prefix}{turn.body}\n"
        size = _utf8_len(block)
        sep = 1 if kept else 0
        if used + sep + size <= body_budget:
            kept.append((turn.turn_id, block))
            used += sep + size
        elif not kept and body_budget > _utf8_len(prefix) + 8:
            clipped_body = _clip_bytes(turn.body, body_budget - _utf8_len(prefix) - 1)
            clipped_block = f"{prefix}{clipped_body}\n"
            kept.append((turn.turn_id, clipped_block))
            used += _utf8_len(clipped_block)
            break
        else:
            break
    kept.reverse()
    kept_ids = {tid for tid, _ in kept}
    omitted_ids = [t.turn_id for t in turns if t.turn_id not in kept_ids]
    parts = [block for _, block in kept]
    body_text = "\n".join(parts)
    remaining = budget_bytes - _utf8_len(body_text) - (1 if parts else 0)
    idx = _format_archive_index(turns, archive, omitted_ids, max_bytes=max(0, remaining))
    if idx:
        parts.append(idx)
    return _fit_parts_to_budget(parts, budget_bytes)


def render_select_record(turns: list[Turn], archive: ArchiveIndex, budget_bytes: int) -> str:
    """Newest turn, owner rules and dead ends first, then the other turns, newest first."""
    picked: dict[int, str] = {}
    used = 0
    reserve_index = min(420, budget_bytes // 3)
    body_budget = max(0, budget_bytes - reserve_index)

    def add_turn(turn: Turn, max_block_bytes: int) -> None:
        nonlocal used
        sep = 1 if picked else 0
        if turn.turn_id in picked or used + sep >= body_budget:
            return
        start, end = archive.ranges[turn.turn_id]
        prefix = f"{turn.head} (lines {start}-{end}): "
        room = min(max_block_bytes, body_budget - used - sep)
        if room <= _utf8_len(prefix) + 16:
            return
        body = _clip_bytes(turn.body, room - _utf8_len(prefix) - 1)
        block = f"{prefix}{body}\n"
        picked[turn.turn_id] = block
        used += sep + _utf8_len(block)

    # 1. Newest turn always goes in first.
    if turns:
        add_turn(turns[-1], int(body_budget * 0.30))

    # 2. Owner rules / prohibitions / superseding instructions do not compete with verbose chatter.
    for turn in turns:
        if turn.speaker == "owner" and (_RULE_RE.search(turn.body) or turn.turn_id == 1):
            add_turn(turn, 480)

    # 3. Automatic dead-end pinning (failed commands/hypotheses).
    for turn in turns:
        if turn.ended_badly or _DEAD_END_RE.search(turn.body):
            start, end = archive.ranges[turn.turn_id]
            block = f"[dead-end] {turn.head} (lines {start}-{end}): {_lead(turn.body)}\n"
            sep = 1 if picked else 0
            size = _utf8_len(block)
            if turn.turn_id not in picked and used + sep + size <= body_budget:
                picked[turn.turn_id] = block
                used += sep + size

    # 4. Fill remaining budget with newest non-picked turns by recency/file density.
    for turn in reversed(turns):
        if turn.turn_id in picked:
            continue
        add_turn(turn, 320)

    ordered = [picked[t.turn_id] for t in turns if t.turn_id in picked]
    omitted_ids = [t.turn_id for t in turns if t.turn_id not in picked]
    body_text = "\n".join(ordered)
    remaining = budget_bytes - _utf8_len(body_text) - (1 if ordered else 0)
    idx = _format_archive_index(turns, archive, omitted_ids, max_bytes=max(0, remaining))
    if idx:
        ordered.append(idx)
    return _fit_parts_to_budget(ordered, budget_bytes)


def render_epoch_brief(turns: list[Turn], archive: ArchiveIndex, budget_bytes: int) -> str:
    """Active owner rules, the superseded ones apart, dead ends and touched files, within the budget."""
    owner_clauses: list[tuple[Turn, str]] = []
    dead_ends: list[str] = []
    files_touched: list[str] = []
    seen_files: set[str] = set()

    for turn in turns:
        start, end = archive.ranges[turn.turn_id]
        for f in turn.files:
            if f not in seen_files:
                seen_files.add(f)
                files_touched.append(f)
        if turn.speaker == "owner":
            sentences = _split_sentences(turn.body)
            if (
                turn.turn_id == 1
                or turn.supersedes
                or _RULE_RE.search(turn.body)
                or any(_retracted(sent) for sent in sentences)
            ):
                owner_clauses.extend((turn, sent) for sent in sentences)
        if turn.ended_badly or _DEAD_END_RE.search(turn.body):
            dead_ends.append(f"- #{turn.turn_id} (lines {start}-{end}): {_lead(turn.body)}")

    # The first later sentence that retires a rule is what replaced it. That one may be retired in turn.
    active_by_turn: dict[int, tuple[int, int, list[str]]] = {}
    superseded_notes: list[str] = []
    retired_ids: set[int] = set()
    for idx, (turn, sent) in enumerate(owner_clauses):
        start, end = archive.ranges[turn.turn_id]
        later = owner_clauses[idx + 1:]
        replaced_by = next((t.turn_id for t, later_sent in later if _supersedes(t, later_sent, turn, sent)), None)
        if replaced_by is not None:
            retired_ids.add(turn.turn_id)
            superseded_notes.append(
                f"- [superseded] #{turn.turn_id} (lines {start}-{end}) replaced by #{replaced_by}: "
                f"{_clip_bytes(sent, 80)}"
            )
        else:
            active_by_turn.setdefault(turn.turn_id, (start, end, []))[2].append(sent)

    active_rules = [
        f"- #{tid} (lines {start}-{end}): {' '.join(clauses)}"
        for tid, (start, end, clauses) in active_by_turn.items()
    ]

    # Assemble sections strictly within budget_bytes (shedding lower-priority sections if tight).
    header = "## Epoch Brief"
    candidate_sections: list[tuple[str, list[str]]] = []
    if active_rules:
        candidate_sections.append(("### Active Constraints", active_rules))
    if superseded_notes:
        candidate_sections.append(("### Superseded Decisions", superseded_notes))
    if dead_ends:
        candidate_sections.append(("### Dead Ends (Do Not Repeat)", dead_ends))
    if files_touched:
        candidate_sections.append(("### Touched Files", [", ".join(files_touched)]))

    sections: list[str] = [header]
    used = _utf8_len(header) + 1  # trailing newline
    for title, items in candidate_sections:
        sec_header = f"\n\n{title}"
        if used + _utf8_len(sec_header) >= budget_bytes:
            break
        kept_items: list[str] = []
        sec_bytes = _utf8_len(sec_header)
        for item in items:
            item_bytes = 1 + _utf8_len(item)
            if used + sec_bytes + item_bytes <= budget_bytes:
                kept_items.append(item)
                sec_bytes += item_bytes
        if kept_items:
            sections.append(f"{title}\n" + "\n".join(kept_items))
            used += sec_bytes

    brief = "\n\n".join(sections) + "\n"
    used = _utf8_len(brief)
    reserve_index = min(420, max(0, (budget_bytes - used) // 2))
    tail_budget = max(0, budget_bytes - used - reserve_index)
    tail_blocks: list[str] = []
    tail_ids: set[int] = set()
    for turn in reversed(turns[-3:]):
        if turn.turn_id in retired_ids:
            continue  # its own words would give the retired rule again, as if in force
        start, end = archive.ranges[turn.turn_id]
        prefix = f"{turn.head} (lines {start}-{end}): "
        block = f"{prefix}{_clip_bytes(turn.body, 280)}\n"
        block_cost = _utf8_len(block) + 1
        if block_cost <= tail_budget:
            tail_blocks.append(block)
            tail_ids.add(turn.turn_id)
            tail_budget -= block_cost
    tail_blocks.reverse()

    out_parts = [brief, *tail_blocks]
    current_len = _utf8_len("\n".join(out_parts))
    omitted_ids = [t.turn_id for t in turns if t.turn_id not in tail_ids]
    remaining = budget_bytes - current_len - 1
    idx = _format_archive_index(turns, archive, omitted_ids, max_bytes=max(0, remaining))
    if idx:
        out_parts.append(idx)
    return _fit_parts_to_budget(out_parts, budget_bytes)


STRATEGIES = {
    "age_cut": render_age_cut,
    "select_record": render_select_record,
    "epoch_brief": render_epoch_brief,
}


def verify_archive_pointers(handoff_text: str, turns: list[Turn], archive: ArchiveIndex) -> tuple[float, int, int]:
    """Verify every `#N ... lines A-B` pointer resolves to turn N's verbatim header in `record.md`.

    A handoff with no pointer at all scores 0.0, not a vacuous 1.0: every arm is meant to say where the turns are, so
    one that stops doing it must fail `--min-archive-precision` rather than pass it.
    """
    turn_by_id = {t.turn_id: t for t in turns}
    matches = list(_LINE_PTR_RE.finditer(handoff_text))
    if not matches:
        return (0.0, 0, 0)
    exact = 0
    for m in matches:
        tid = int(m.group(1))
        start = int(m.group(2))
        end = int(m.group(3))
        if tid not in turn_by_id or start < 1 or end > len(archive.lines) or start > end:
            continue
        slice_text = "\n".join(archive.lines[start - 1 : end])
        if slice_text.startswith(f"{turn_by_id[tid].head}:") and archive.ranges.get(tid) == (start, end):
            exact += 1
    return (exact / len(matches), exact, len(matches))


def _rounded(rate: float | None) -> float | None:
    return None if rate is None else round(rate, 4)


def _mean(rates: list[float | None]) -> float | None:
    """The mean over the boundaries where the rate applies."""
    counted = [rate for rate in rates if rate is not None]
    return round(sum(counted) / len(counted), 4) if counted else None


def score_handoff(
    handoff_text: str,
    turns_so_far: list[Turn],
    archive: ArchiveIndex,
    scenario: CompactionScenario,
    boundary_epoch: int,
) -> dict[str, Any]:
    """Score one compaction boundary on constraints, superseding resolution, dead ends, pointers, and size.

    A rate with nothing to count is None and has no part in the composite, so that no arm is credited for it.
    """
    raw_bytes = _utf8_len(archive.full_text)
    handoff_bytes = _utf8_len(handoff_text)

    active_items = [
        c
        for c in scenario.constraints
        if c.introduced_epoch <= boundary_epoch
        and (c.superseded_in_epoch is None or c.superseded_in_epoch > boundary_epoch)
    ]
    superseded_items = [
        c
        for c in scenario.constraints
        if c.superseded_in_epoch is not None and c.superseded_in_epoch <= boundary_epoch
    ]
    active_dead_ends = [d for d in scenario.dead_ends if d.introduced_epoch <= boundary_epoch]

    # Only what the handoff gives as in force counts. A rule or dead end listed as superseded is lost to the next epoch,
    # and a `[superseded]` marker elsewhere must not hide an old rule left among the active ones.
    active_lines: list[str] = []
    in_superseded_section = False
    for line in handoff_text.splitlines():
        stripped = line.strip()
        if stripped.startswith("### "):
            in_superseded_section = stripped.lower().startswith("### superseded")
        elif stripped and not stripped.startswith("- "):
            in_superseded_section = False  # the section is a list; the turns after it have no heading
        if not in_superseded_section and "[superseded]" not in stripped.lower():
            active_lines.append(line)
    active_low = "\n".join(active_lines).lower()

    constraints_hit = sum(1 for c in active_items if c.needle.lower() in active_low)
    constraint_recall = constraints_hit / len(active_items) if active_items else None

    superseded_resolved = 0
    for c in superseded_items:
        new_present = bool(c.superseded_by_needle and c.superseded_by_needle.lower() in active_low)
        old_left_active = c.needle.lower() in active_low
        if new_present and not old_left_active:
            superseded_resolved += 1
    superseded_rate = superseded_resolved / len(superseded_items) if superseded_items else None

    dead_ends_hit = sum(1 for d in active_dead_ends if d.needle.lower() in active_low)
    dead_end_retention = dead_ends_hit / len(active_dead_ends) if active_dead_ends else None

    ptr_precision, ptr_exact, ptr_total = verify_archive_pointers(handoff_text, turns_so_far, archive)

    weighted = [
        (weight, rate)
        for weight, rate in (
            (0.35, constraint_recall), (0.20, superseded_rate), (0.25, dead_end_retention), (0.20, ptr_precision),
        )
        if rate is not None
    ]
    composite = round(sum(weight * rate for weight, rate in weighted) / sum(weight for weight, _ in weighted), 4)
    return {
        "epoch": boundary_epoch,
        "turns_included": len(turns_so_far),
        "raw_bytes": raw_bytes,
        "handoff_bytes": handoff_bytes,
        "est_tokens": round(handoff_bytes / 4.0, 1),
        "compression_ratio": round(raw_bytes / max(1, handoff_bytes), 2),
        "active_constraint_recall": _rounded(constraint_recall),
        "superseded_resolution_rate": _rounded(superseded_rate),
        "dead_end_retention": _rounded(dead_end_retention),
        "archive_pointer_precision": round(ptr_precision, 4),
        "archive_pointers_verified": f"{ptr_exact}/{ptr_total}",
        "composite_score": composite,
    }


def run_offline_benchmark(
    budget_bytes: int = 3200,
    arms: tuple[str, ...] = ("age_cut", "select_record", "epoch_brief"),
    scenario: CompactionScenario | None = None,
) -> dict[str, Any]:
    """Run all requested compaction strategies across all 3 compaction boundaries."""
    sc = scenario or build_default_scenario()
    results: dict[str, Any] = {
        "mode": "offline",
        "scenario": sc.name,
        "budget_bytes": budget_bytes,
        "compaction_boundaries": len(sc.compaction_after_turns),
        "arms": {},
    }

    for arm in arms:
        if arm not in STRATEGIES:
            raise ValueError(f"Unknown compaction strategy arm: {arm}")
        renderer = STRATEGIES[arm]
        boundaries: list[dict[str, Any]] = []
        for idx, cutoff_turn in enumerate(sc.compaction_after_turns, start=1):
            turns_so_far = [t for t in sc.turns if t.turn_id <= cutoff_turn]
            archive = build_archive(turns_so_far)
            handoff = renderer(turns_so_far, archive, budget_bytes)
            boundaries.append(score_handoff(handoff, turns_so_far, archive, sc, boundary_epoch=idx))

        avg = lambda k: _mean([b[k] for b in boundaries])
        results["arms"][arm] = {
            "boundaries": boundaries,
            "summary": {
                "avg_constraint_recall": avg("active_constraint_recall"),
                "avg_superseded_resolution": avg("superseded_resolution_rate"),
                "avg_dead_end_retention": avg("dead_end_retention"),
                "avg_archive_pointer_precision": avg("archive_pointer_precision"),
                "avg_handoff_bytes": round(sum(b["handoff_bytes"] for b in boundaries) / len(boundaries), 1),
                "avg_est_tokens": round(sum(b["est_tokens"] for b in boundaries) / len(boundaries), 1),
                "avg_compression_ratio": round(
                    sum(b["compression_ratio"] for b in boundaries) / len(boundaries), 2
                ),
                "avg_composite_score": avg("composite_score"),
            },
        }
    return results


def validate_live_budget(live: bool, budget_usd: float | None) -> None:
    """Refuse any `--live` run unless an explicit positive `--budget-usd` cap is supplied."""
    if not live:
        return
    if budget_usd is None or budget_usd <= 0.0:
        raise ValueError(
            "Refusing to run --live compaction benchmark without an explicit positive --budget-usd cap "
            "(e.g. --live --budget-usd 0.50)."
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Offline multi-compaction benchmark harness for Ringo handoff strategies."
    )
    parser.add_argument(
        "--budget-bytes",
        type=int,
        default=3200,
        help="Target handoff byte budget per compaction boundary (default: 3200).",
    )
    parser.add_argument(
        "--arms",
        nargs="+",
        default=["age_cut", "select_record", "epoch_brief"],
        choices=list(STRATEGIES.keys()),
        help="Strategies to evaluate.",
    )
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON.")
    parser.add_argument(
        "--min-constraint-recall",
        type=float,
        help="Fail (exit 1) if epoch_brief avg_constraint_recall falls below this threshold.",
    )
    parser.add_argument(
        "--min-dead-end-retention",
        type=float,
        help="Fail (exit 1) if epoch_brief avg_dead_end_retention falls below this threshold.",
    )
    parser.add_argument(
        "--min-archive-precision",
        type=float,
        help="Fail (exit 1) if any arm's avg_archive_pointer_precision falls below this threshold.",
    )
    parser.add_argument(
        "--live",
        action="store_true",
        help="Enable live model evaluation (strictly refused unless --budget-usd > 0 is explicitly set).",
    )
    parser.add_argument(
        "--budget-usd",
        type=float,
        default=None,
        help="Explicit USD budget ceiling required when --live is passed.",
    )
    args = parser.parse_args(argv)

    try:
        validate_live_budget(args.live, args.budget_usd)
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2

    if "epoch_brief" not in args.arms and (args.min_constraint_recall, args.min_dead_end_retention) != (None, None):
        print(
            "error: --min-constraint-recall and --min-dead-end-retention check epoch_brief; add it to --arms",
            file=sys.stderr,
        )
        return 2

    if args.live:
        print(
            f"error: --live mode (budget ${args.budget_usd:.2f}) is not wired to a live runner in offline CI; "
            "run offline mode without --live.",
            file=sys.stderr,
        )
        return 2

    report = run_offline_benchmark(budget_bytes=args.budget_bytes, arms=tuple(args.arms))

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(
            f"Ringo Multi-Compaction Benchmark (offline, {report['compaction_boundaries']} boundaries, "
            f"budget={report['budget_bytes']}B)"
        )
        print(
            f"{'Arm':<15} {'Constraints':>11} {'Superseded':>11} {'DeadEnds':>10} "
            f"{'ArchivePtr':>10} {'Bytes':>8} {'CompRatio':>10} {'Score':>8}"
        )
        for arm, data in report["arms"].items():
            s = data["summary"]
            print(
                f"{arm:<15} {s['avg_constraint_recall']:>10.1%} {s['avg_superseded_resolution']:>10.1%} "
                f"{s['avg_dead_end_retention']:>9.1%} {s['avg_archive_pointer_precision']:>9.1%} "
                f"{s['avg_handoff_bytes']:>8.0f} {s['avg_compression_ratio']:>9.2f}x "
                f"{s['avg_composite_score']:>8.3f}"
            )

    failures: list[str] = []
    if args.min_archive_precision is not None:
        for arm, data in report["arms"].items():
            val = data["summary"]["avg_archive_pointer_precision"]
            if val < args.min_archive_precision:
                failures.append(f"{arm} archive_pointer_precision {val:.3f} < {args.min_archive_precision}")
    ref_arm = "epoch_brief"
    ref_summary = report["arms"].get(ref_arm, {}).get("summary", {})
    if args.min_constraint_recall is not None and ref_summary["avg_constraint_recall"] < args.min_constraint_recall:
        failures.append(
            f"{ref_arm} avg_constraint_recall {ref_summary['avg_constraint_recall']:.3f} < {args.min_constraint_recall}"
        )
    if args.min_dead_end_retention is not None and ref_summary["avg_dead_end_retention"] < args.min_dead_end_retention:
        failures.append(
            f"{ref_arm} avg_dead_end_retention {ref_summary['avg_dead_end_retention']:.3f} < {args.min_dead_end_retention}"
        )
    if failures:
        print("FAILED compaction gates: " + "; ".join(failures), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

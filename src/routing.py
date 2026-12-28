"""Receipt-based routing and repo-level agent performance statistics.

Reads verification receipts (ringo.check/1 and ringo.check/2) stored outside
the repository under ``state_root()/checks/*/receipt.json``.

Design invariants:
- Never coerce missing/unpriced cost to $0.00. Unpriced receipts stay separate
  from priced cost averages.
- Hide groups with fewer than ``min_receipts`` (default 5) receipts in stats.
- ``@auto`` falls back to the owner's default agent until at least
  ``min_samples`` (default 20) qualifying receipts exist (repo-first, then
  global fallback), stratified by coarse ``task_kind``.
- Only decisive verified verdicts (``done`` vs ``not_done`` / ``needs_attention``)
  count toward verified pass rates; ``blocked`` and ``unverified`` are excluded.
- Zero model calls.
"""
from __future__ import annotations

import json
import math
import os
import stat
from collections import defaultdict
from pathlib import Path
from typing import Iterable

try:
    from . import ledger
except ImportError:
    import ledger

TASK_KINDS = ('docs', 'tests', 'config', 'code', 'mixed', 'unknown')
SUPPORTED_SCHEMAS = ('ringo.check/1', 'ringo.check/2')
DEFAULT_MIN_STATS_RECEIPTS = int(os.environ.get('RINGO_MIN_STATS_RECEIPTS') or 5)
DEFAULT_MIN_AUTO_SAMPLES = int(os.environ.get('RINGO_MIN_AUTO_SAMPLES') or 20)

_PASS_VERDICTS = {'done', 'pass'}
_FAIL_VERDICTS = {'not_done', 'needs_attention', 'fail'}

_DOC_EXTS = {'.md', '.mdx', '.rst', '.txt', '.adoc'}
_CONFIG_EXTS = {'.toml', '.yaml', '.yml', '.json', '.ini', '.cfg', '.conf', '.env', '.lock'}
_CONFIG_NAMES = {
    'dockerfile', 'makefile', 'justfile', '.gitignore', '.gitattributes',
    '.editorconfig', 'cargo.toml', 'cargo.lock', 'pyproject.toml', 'package.json',
}
_CODE_EXTS = {
    '.rs', '.py', '.ts', '.tsx', '.js', '.jsx', '.go', '.c', '.cc', '.cpp',
    '.h', '.hpp', '.java', '.kt', '.swift', '.rb', '.sh', '.bash', '.zsh',
    '.sql', '.css', '.scss', '.html', '.svelte', '.vue', '.zig', '.lua',
    '.mjs', '.cjs', '.scala', '.ex', '.exs', '.erl', '.clj', '.hs', '.ml', '.mli',
    '.cs', '.fs', '.dart', '.php', '.pl', '.groovy', '.tf', '.proto', '.graphql', '.nix', '.cmake',
}


def _classify_single_path(path: str) -> str:
    norm = path.strip().replace('\\', '/').lstrip('./')
    if not norm:
        return 'unknown'
    lower = norm.lower()
    parts = [p for p in lower.split('/') if p]
    name = parts[-1] if parts else lower
    suffix = Path(name).suffix

    # Tests take precedence over general code/config when clearly in a test path.
    if (
        any(p in ('tests', 'test', '__tests__', 'spec', 'specs') for p in parts[:-1])
        or name.startswith('test_')
        or name.endswith('_test.py')
        or name.endswith('_test.rs')
        or name.endswith('_test.go')
        or '.test.' in name
        or '.spec.' in name
    ):
        return 'tests'

    if (
        any(p in ('docs', 'doc', 'documentation') for p in parts[:-1])
        or suffix in _DOC_EXTS
        or name.startswith('readme')
        or name.startswith('changelog')
        or name.startswith('license')
    ):
        return 'docs'

    if (
        name in _CONFIG_NAMES
        or suffix in _CONFIG_EXTS
        or any(p in ('.github', '.vscode', 'config', 'configs') for p in parts[:-1])
    ):
        return 'config'

    if suffix in _CODE_EXTS:
        return 'code'

    return 'unknown'


def classify_task_kind(paths: Iterable[str]) -> str:
    """Classify a set of touched file paths into a coarse task_kind enum."""
    kinds: set[str] = set()
    for p in paths:
        k = _classify_single_path(str(p))
        if k != 'unknown':
            kinds.add(k)
    if not kinds:
        return 'unknown'
    if len(kinds) == 1:
        return next(iter(kinds))
    return 'mixed'


def _normalize_repo(repo: str | Path | None) -> str | None:
    if repo is None:
        return None
    s = str(repo).strip()
    if not s:
        return None
    try:
        return str(Path(s).resolve())
    except OSError:
        return s


_MAX_RECEIPT_BYTES = 262_144


def _clean_display(text: str) -> str:
    return ''.join(ch for ch in str(text) if ord(ch) >= 0x20 and ord(ch) != 0x7F)


def _parse_cost_usd(raw: dict) -> float | None:
    """Return float author_cost_usd only when explicitly priced; never use reviewer cost or coerce None to 0."""
    val = raw.get('author_cost_usd')
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return None
    num = float(val)
    if not math.isfinite(num) or num < 0:
        return None
    return num


def _reviewer_name(raw: dict) -> str:
    rev = raw.get('reviewer')
    if isinstance(rev, dict):
        return str(rev.get('backend') or rev.get('vendor') or '').strip()
    if isinstance(rev, str):
        return rev.strip()
    return ''


def _read_regular_json(path: Path) -> dict | None:
    if path.is_symlink() or path.parent.is_symlink():
        return None
    flags = os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0)
    try:
        fd = os.open(path, flags)
    except OSError:
        return None
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > _MAX_RECEIPT_BYTES:
            return None
        with os.fdopen(fd, 'r', encoding='utf-8') as f:
            fd = -1
            raw = json.loads(f.read(_MAX_RECEIPT_BYTES + 1))
        return raw if isinstance(raw, dict) else None
    except (OSError, json.JSONDecodeError, UnicodeDecodeError):
        return None
    finally:
        if fd >= 0:
            os.close(fd)


def load_receipts(
    root: Path | None = None,
    *,
    repo: str | Path | None = None,
    include_demo: bool = False,
) -> list[dict]:
    """Load ringo.check/1 and ringo.check/2 receipts from state_root()/checks."""
    checks_dir = Path(root) if root is not None else (ledger.state_root() / 'checks')
    if checks_dir.is_symlink() or not checks_dir.is_dir():
        return []
    want_repo = _normalize_repo(repo)
    rows: list[dict] = []
    for entry in sorted(checks_dir.iterdir()):
        if entry.is_symlink() or not entry.is_dir():
            continue
        path = entry / 'receipt.json'
        raw = _read_regular_json(path)
        if raw is None:
            continue
        if raw.get('schema') not in SUPPORTED_SCHEMAS:
            continue
        if not include_demo and raw.get('demo') is not None:
            continue
        rec_repo = _normalize_repo(raw.get('repo'))
        if want_repo is not None and rec_repo != want_repo:
            continue
        author = str(raw.get('author') or '').strip().lower()
        if not author or author == 'unknown':
            continue
        verdict = str(raw.get('verdict') or '').strip().lower()
        if verdict not in _PASS_VERDICTS and verdict not in _FAIL_VERDICTS:
            continue
        task_kind = str(raw.get('task_kind') or 'unknown').strip().lower()
        if task_kind not in TASK_KINDS:
            task_kind = 'unknown'
        author_model = raw.get('author_model')
        if author_model is not None:
            author_model = str(author_model).strip() or None
        rows.append({
            'id': str(raw.get('id') or path.parent.name),
            'schema': raw.get('schema'),
            'at': str(raw.get('started') or raw.get('at') or ''),
            'repo': rec_repo or '',
            'author': author,
            'author_model': author_model,
            'reviewer': _reviewer_name(raw),
            'verdict': verdict,
            'passed': verdict in _PASS_VERDICTS,
            'task_kind': task_kind,
            'cost_usd': _parse_cost_usd(raw),
            'path': str(path),
        })
    return rows


def _aggregate_group(items: list[dict]) -> dict:
    samples = len(items)
    passed = sum(1 for r in items if r['passed'])
    pass_rate = passed / samples if samples else 0.0
    priced = [r['cost_usd'] for r in items if r['cost_usd'] is not None]
    priced_samples = len(priced)
    unpriced_samples = samples - priced_samples
    mean_cost_usd = (sum(priced) / priced_samples) if priced_samples > 0 else None
    fully_priced = priced_samples == samples and mean_cost_usd is not None and mean_cost_usd > 0
    pass_per_dollar = (pass_rate / mean_cost_usd) if fully_priced else None
    return {
        'samples': samples,
        'passed': passed,
        'pass_rate': round(pass_rate, 4),
        'priced_samples': priced_samples,
        'unpriced_samples': unpriced_samples,
        'mean_cost_usd': round(mean_cost_usd, 6) if mean_cost_usd is not None else None,
        'pass_per_dollar': round(pass_per_dollar, 4) if pass_per_dollar is not None else None,
    }


def compute_stats(
    receipts: list[dict],
    *,
    repo: str | Path | None = None,
    min_receipts: int = DEFAULT_MIN_STATS_RECEIPTS,
) -> dict:
    """Compute per-author and per-(author, task_kind) stats.

    Groups with fewer than ``min_receipts`` receipts are hidden and counted
    in ``hidden_authors`` / ``hidden_task_groups``.
    """
    want_repo = _normalize_repo(repo)
    scoped = [r for r in receipts if want_repo is None or _normalize_repo(r.get('repo')) == want_repo]

    by_author_raw: dict[str, list[dict]] = defaultdict(list)
    by_kind_raw: dict[tuple[str, str], list[dict]] = defaultdict(list)
    for r in scoped:
        by_author_raw[r['author']].append(r)
        by_kind_raw[(r['author'], r['task_kind'])].append(r)

    by_author: list[dict] = []
    hidden_authors = 0
    for author, items in sorted(by_author_raw.items()):
        if len(items) < min_receipts:
            hidden_authors += 1
            continue
        entry = {'author': author, **_aggregate_group(items)}
        by_author.append(entry)

    by_task_kind: list[dict] = []
    hidden_task_groups = 0
    for (author, kind), items in sorted(by_kind_raw.items()):
        if len(items) < min_receipts:
            hidden_task_groups += 1
            continue
        entry = {'author': author, 'task_kind': kind, **_aggregate_group(items)}
        by_task_kind.append(entry)

    by_author.sort(key=lambda e: (-e['pass_rate'], -e['samples'], e['author']))
    by_task_kind.sort(key=lambda e: (e['task_kind'], -e['pass_rate'], -e['samples'], e['author']))

    return {
        'repo': want_repo,
        'total_receipts': len(scoped),
        'min_receipts': min_receipts,
        'by_author': by_author,
        'by_task_kind': by_task_kind,
        'hidden_authors': hidden_authors,
        'hidden_task_groups': hidden_task_groups,
    }


def _format_cost_fragment(row: dict) -> str:
    priced = row['priced_samples']
    unpriced = row['unpriced_samples']
    mean = row['mean_cost_usd']
    if priced == 0 or mean is None:
        return f'author cost unpriced (n_unpriced={unpriced})'
    base = f'author mean ${mean:.4f} (n_priced={priced}'
    if unpriced > 0:
        base += f', n_unpriced={unpriced}'
    base += ')'
    return base


def format_stats(stats: dict) -> str:
    """Render repo stats as a concise human-readable table."""
    total = stats['total_receipts']
    min_n = stats['min_receipts']
    header_repo = _clean_display(stats.get('repo') or 'all repos')
    lines = [f'ringo check stats ({header_repo}) — {total} receipt(s), showing groups with n>={min_n}']
    if not stats['by_author']:
        lines.append(f'  no author has at least {min_n} verified receipts yet.')
        return '\n'.join(lines)

    lines.append('')
    lines.append('By author:')
    for row in stats['by_author']:
        pct = f"{row['pass_rate'] * 100:.0f}%"
        n = row['samples']
        cost_str = _format_cost_fragment(row)
        author = _clean_display(row['author'])
        lines.append(f'  {author:<10} pass {pct:>4} (n={n:<3})  {cost_str}')

    if stats['by_task_kind']:
        lines.append('')
        lines.append('By author & task kind:')
        for row in stats['by_task_kind']:
            pct = f"{row['pass_rate'] * 100:.0f}%"
            n = row['samples']
            cost_str = _format_cost_fragment(row)
            author = _clean_display(row['author'])
            kind = _clean_display(row['task_kind'])
            lines.append(
                f'  {author:<10} {kind:<8} pass {pct:>4} (n={n:<3})  {cost_str}'
            )

    if stats['hidden_authors'] or stats['hidden_task_groups']:
        lines.append('')
        lines.append(
            f"Hidden (<{min_n} receipts): {stats['hidden_authors']} author(s), "
            f"{stats['hidden_task_groups']} author/task group(s)."
        )
    return '\n'.join(lines)


def choose_auto_agent(
    receipts: list[dict],
    *,
    repo: str | Path | None,
    available: Iterable[str],
    default_agent: str,
    task_kind: str | None = None,
    min_samples: int = DEFAULT_MIN_AUTO_SAMPLES,
    min_agent_samples: int = DEFAULT_MIN_STATS_RECEIPTS,
    exhausted: Iterable[str] = (),
) -> tuple[str, str]:
    """Select the best agent for ``@auto`` and return ``(agent, one_line_reason)``.

    Mirrors ``cli/src/receipt_routing.rs::choose_auto_agent`` exactly.
    """
    exhausted_set = {a.strip().lower() for a in exhausted}
    avail = [a.strip().lower() for a in available if a.strip().lower() not in exhausted_set]
    default_norm = default_agent.strip().lower()

    if not avail:
        return default_norm, f'@auto -> {default_norm} (all agents currently at limit)'

    fallback = default_norm if default_norm in avail else avail[0]
    global_pool = [r for r in receipts if r.get('author') in avail]
    want_repo = _normalize_repo(repo)
    repo_pool = [r for r in global_pool if want_repo is not None and _normalize_repo(r.get('repo')) == want_repo]

    # In a repo only its own receipts count; without one, all of them.
    if want_repo is not None and len(repo_pool) >= min_samples:
        pool = repo_pool
        scope_label = 'repo'
    elif want_repo is None and len(global_pool) >= min_samples:
        pool = global_pool
        scope_label = 'global'
    else:
        have = len(repo_pool) if want_repo is not None else len(global_pool)
        return (
            fallback,
            f'@auto -> {fallback} (default; {have}/{min_samples} verified receipts so far)',
        )

    # Stratify by task_kind when requested and that slice has >= min_samples and an eligible candidate.
    used_kind = None
    if task_kind and task_kind in TASK_KINDS and task_kind != 'unknown':
        kind_pool = [r for r in pool if r.get('task_kind') == task_kind]
        if len(kind_pool) >= min_samples and any(
            sum(1 for r in kind_pool if r['author'] == a) >= min_agent_samples
            for a in avail
        ):
            pool = kind_pool
            used_kind = task_kind

    by_agent: dict[str, list[dict]] = defaultdict(list)
    for r in pool:
        if r['author'] in avail:
            by_agent[r['author']].append(r)

    eligible = {a: items for a, items in by_agent.items() if len(items) >= min_agent_samples}
    if not eligible:
        return (
            fallback,
            f'@auto -> {fallback} (default; no available agent has >= {min_agent_samples} receipts in {scope_label})',
        )

    # Rank by pass rate per dollar only when EVERY receipt of EVERY competing candidate has positive author_cost_usd.
    aggs = {agent: _aggregate_group(items) for agent, items in eligible.items()}
    all_priced = all(
        agg['priced_samples'] == agg['samples'] and agg['pass_per_dollar'] is not None
        for agg in aggs.values()
    )

    def raw(agent):  # unrounded, as the Rust side sorts: the rounded figures are for display
        items = eligible[agent]
        rate = sum(1 for r in items if r.get('passed')) / len(items)
        costs = [r['cost_usd'] for r in items if r.get('cost_usd') is not None]
        mean = sum(costs) / len(costs) if costs else None
        return rate, (rate / mean if all_priced and mean else rate)

    def sort_key(item: tuple[str, dict]):
        agent, agg = item
        rate, primary = raw(agent)
        return (-primary, -rate, -agg['samples'], agent)

    best_agent, best_agg = sorted(aggs.items(), key=sort_key)[0]
    if best_agent != fallback and fallback not in aggs:
        return (
            fallback,
            f'@auto -> {fallback} (default; it has < {min_agent_samples} receipts in {scope_label} to compare with '
            f'{best_agent})',
        )
    if best_agg['pass_rate'] <= 0.0:
        return (
            fallback,
            f'@auto -> {fallback} (default; best historical pass rate is 0% in {scope_label})',
        )

    pct = f"{best_agg['pass_rate'] * 100:.0f}%"
    n = best_agg['samples']
    kind_part = f' on {used_kind}' if used_kind else ''
    if all_priced and best_agg['mean_cost_usd'] is not None:
        metric = f"{pct} pass @ ${best_agg['mean_cost_usd']:.4f}/turn"
    else:
        metric = f"{pct} pass (cost unpriced)"
    reason = f'@auto -> {best_agent} ({scope_label}{kind_part}: {metric}, n={n})'
    return best_agent, reason

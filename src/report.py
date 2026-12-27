"""ringo report: turn a `ringo check` receipt into a redacted draft bug report for the vendor's issue tracker.

Guarantees:
- Zero model calls.
- Never submits or files anything itself; `--open` only opens a prefilled browser tab.
- Strict allowlist projection of receipt fields (zero source file contents or diffs).
- Multi-pass redaction of local paths, usernames, emails, URL credentials, PEM keys, and API tokens/secrets
  applied *before* truncation so secrets straddling a truncation boundary never leak.
- Receipt path confinement under Ringo's checks directory (blocks path traversal and symlinks).
"""
from __future__ import annotations

import argparse
import functools
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import urllib.parse
import webbrowser
from pathlib import Path

try:
    from . import ledger
except ImportError:
    import ledger

MAX_PRE_REDACT_CHARS = 65_536
MAX_RECEIPT_BYTES = 5 * 1024 * 1024
MAX_TAIL_CHARS = 1200
MAX_FINDING_CHARS = 300
MAX_URL_LEN = 3800
ALLOWED_TRACKER_HOSTS = frozenset({'github.com'})

# Constructed from parts so host/scheme/path allowlisting is explicit and auditable.
_TRACKER_SPEC = {
    'claude': ('https', 'github.com', '/anthropics/claude-code/issues/new'),
    'codex': ('https', 'github.com', '/openai/codex/issues/new'),
}
_ALLOWED_TRACKER_PATHS = frozenset(path for _, _, path in _TRACKER_SPEC.values())

_SECRET_PATTERNS = [
    # Multiline PEM / OpenSSH private key blocks
    (re.compile(r'-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----'),
     '<redacted-private-key>'),
    # URL userinfo credentials (http/https/db/queue URIs)
    (re.compile(r'(?i)\b((?:https?|postgres(?:ql)?|mysql|redis|mongodb(?:\+srv)?|amqp)://)[^/\s:@]+:[^/\s@]+@'),
     r'\1<redacted-creds>@'),
    # Known vendor / cloud / package-registry token prefixes
    (re.compile(r'\bsk-ant-[A-Za-z0-9_\-]{10,}\b'), '<redacted-token>'),
    (re.compile(r'\bsk-(?:proj-|live-|test-)?[A-Za-z0-9_\-]{16,}\b'), '<redacted-token>'),
    (re.compile(r'\b[sr]k_(?:live|test)_[A-Za-z0-9]{16,}\b'), '<redacted-token>'),
    (re.compile(r'\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{16,}\b'), '<redacted-token>'),
    (re.compile(r'\bgithub_pat_[A-Za-z0-9_]{16,}\b'), '<redacted-token>'),
    (re.compile(r'\b(?:AKIA|ASIA)[0-9A-Z]{16}\b'), '<redacted-aws-key>'),
    (re.compile(r'\bAIza[0-9A-Za-z_\-]{35}\b'), '<redacted-token>'),
    (re.compile(r'\b(?:glpat-[A-Za-z0-9_\-]{16,}|hf_[A-Za-z0-9]{16,}|npm_[A-Za-z0-9]{16,}|pypi-[A-Za-z0-9_\-]{16,})\b'),
     '<redacted-token>'),
    (re.compile(r'\bSG\.[A-Za-z0-9_\-]{16,}\.[A-Za-z0-9_\-]{16,}\b'), '<redacted-token>'),
    (re.compile(r'\bxox[baprs]-[A-Za-z0-9\-]{10,}\b'), '<redacted-token>'),
    (re.compile(r'\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b'), '<redacted-jwt>'),
    # Authorization headers
    (re.compile(r'(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._\-+/=]{8,}'), r'\1 <redacted-token>'),
]

# Key=value / env vars / JSON pairs / space-separated key names (e.g. AWS_SECRET_ACCESS_KEY=...,
# "password": "...", api key: ..., DB_PASSWORD="..."). The name is matched possessively and the keyword is
# checked in Python, so a long run like token-token-token... costs linear time, not quadratic.
_KV_RE = re.compile(
    r'(?<![A-Za-z0-9_-])(["\']?)([A-Za-z][A-Za-z0-9_-]*+(?: [A-Za-z][A-Za-z0-9_-]*+)?)\1[ \t]*([:=])[ \t]*'
    r'("[^"\n]+"|\'[^\'\n]+\'|[^\s"\';,]{4,})'
)
_KV_SECRET_NAME_RE = re.compile(
    r'(?i)(?:api[ _-]?key|access[ _-]?key|secret[ _-]?key|private[ _-]?key|client[ _-]?secret|token|secret|'
    r'password|passwd|cookie|credential)'
)
# Names that carry the keyword but hold counts or settings, not secrets: input_tokens, max_tokens, tokenizer.
_KV_COUNTER_NAME_RE = re.compile(r'(?i)(?:tokens|tokenizer|token_count|token_limit|tokens_used)$')


def _redact_key_values(text: str) -> tuple[str, int]:
    count = 0

    def repl(m):
        nonlocal count
        quote, name, sep, value = m.groups()
        if not _KV_SECRET_NAME_RE.search(name) or _KV_COUNTER_NAME_RE.search(name):
            return m.group(0)
        bare = value.strip('"\'')
        if value[0] not in '"\'' and (bare.isdigit() or (bare.isalpha() and bare.islower() and len(bare) < 12)):
            return m.group(0)  # token: expired, credentials: missing, max_token=4096 are diagnostics, not secrets
        count += 1
        return f'{quote}{name}{quote}{sep}<redacted>'

    return _KV_RE.sub(repl, text), count


_EMAIL_RE = re.compile(r'(?<![A-Za-z0-9._%+\-])[A-Za-z0-9._%+\-]++@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b')
_POSIX_HOME_RE = re.compile(
    r'/(?:Users|home)/(?:[A-Za-z0-9._\-]+(?: +[A-Za-z0-9._\-]+)*(?=/)|[A-Za-z0-9._\-]+)'
)
_WSL_HOME_RE = re.compile(
    r'/mnt/[a-zA-Z]/Users/(?:[A-Za-z0-9._\-]+(?: +[A-Za-z0-9._\-]+)*(?=/)|[A-Za-z0-9._\-]+)'
)
_WIN_HOME_RE = re.compile(
    r'[A-Za-z]:\\{1,2}Users\\{1,2}(?:[A-Za-z0-9._\-]+(?: +[A-Za-z0-9._\-]+)*(?=\\|/)|[A-Za-z0-9._\-]+)'
)
_MAC_TMP_RE = re.compile(r'/(?:private/)?var/folders/[A-Za-z0-9/_.\-]+')
_ROOT_HOME_RE = re.compile(r'/root(?=/|$)')
_POSIX_ABS_PATH_RE = re.compile(
    r'(?<![A-Za-z0-9_./:-])/(?:opt|srv|var|etc|private|Volumes|mnt|tmp|usr/local)/[^\s"\'<>|;,\)]+'
)
_WIN_ABS_PATH_RE = re.compile(r'\b[A-Za-z]:\\{1,2}[^\s"\'<>|;,\)]+')
_CTRL_RE = re.compile(r'[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]')


@functools.lru_cache(maxsize=32)
def _compile_terms_re(terms: tuple[str, ...]) -> re.Pattern[str]:
    alternation = '|'.join(re.escape(t) for t in terms)
    return re.compile(rf'(?i)\b(?:{alternation})\b')


def redact_text(text: str, *, repo: str | None = None, extra_terms: list[str] | None = None) -> tuple[str, int]:
    """Apply multi-pass redaction to remove secrets, emails, local paths, and usernames.

    Returns ``(redacted_text, replacement_count)``.
    """
    if not text:
        return '', 0
    out = _CTRL_RE.sub('', str(text))
    count = 0

    # Pass 1: exact repo path (both raw and resolved) and home directory.
    repo_variants = []
    if repo:
        norm_repo = str(repo).strip().rstrip('/\\')
        if norm_repo:
            repo_variants.append(norm_repo)
            try:
                resolved_repo = str(Path(norm_repo).resolve()).rstrip('/\\')
                if resolved_repo and resolved_repo not in repo_variants:
                    repo_variants.append(resolved_repo)
            except OSError:
                pass
    for rv in sorted(repo_variants, key=len, reverse=True):
        if rv in out:
            count += out.count(rv)
            out = out.replace(rv, '<repo>')

    home = str(Path.home()).rstrip('/\\')
    if home and home in out:
        count += out.count(home)
        out = out.replace(home, '<home>')

    # Pass 2: secrets / tokens / PEM keys / URL creds / JWTs / key=value credentials.
    for pattern, repl in _SECRET_PATTERNS:
        out, n = pattern.subn(repl, out)
        count += n
    out, n = _redact_key_values(out)
    count += n

    # Pass 3: email addresses.
    out, n = _EMAIL_RE.subn('<redacted-email>', out)
    count += n

    # Pass 4: OS home paths, temp dirs, and non-home absolute paths.
    for pattern, repl in (
        (_POSIX_HOME_RE, '<home>'),
        (_WSL_HOME_RE, '<home>'),
        (_WIN_HOME_RE, '<home>'),
        (_MAC_TMP_RE, '<tmp>'),
        (_ROOT_HOME_RE, '<home>'),
        (_POSIX_ABS_PATH_RE, '<path>'),
        (_WIN_ABS_PATH_RE, '<path>'),
    ):
        out, n = pattern.subn(repl, out)
        count += n

    # Pass 5: explicit username / extra terms (case-insensitive word boundary).
    terms = [t for t in (extra_terms or ()) if t]
    for env_key in ('USER', 'LOGNAME', 'USERNAME'):
        val = (os.environ.get(env_key) or '').strip()
        if len(val) >= 3 and val not in terms:
            terms.append(val)
    if terms:
        unique_terms = tuple(sorted(set(terms), key=lambda s: (-len(s), s)))
        out, n = _compile_terms_re(unique_terms).subn('<user>', out)
        count += n

    return out, count


def resolve_receipt_path(target: str, checks_dir: Path | None = None) -> Path:
    """Resolve a receipt ID, ``last``, or path strictly confined under ``checks_dir`` (no symlinks)."""
    base = (checks_dir or (ledger.state_root() / 'checks')).resolve()
    raw = target.strip()
    if not raw:
        raise ValueError('receipt target is required (pass a run id, `last`, or path under checks/)')
    if raw == 'last':
        if not base.is_dir():
            raise FileNotFoundError(f'no receipts under {base}')
        candidates = []
        for p in base.glob('*/receipt.json'):
            try:
                if p.parent.is_symlink() or p.is_symlink():
                    continue
                resolved = p.resolve()
                if not resolved.is_relative_to(base):
                    continue
                candidates.append((p.stat().st_mtime, resolved))
            except OSError:
                continue
        if not candidates:
            raise FileNotFoundError(f'no receipts under {base}')
        candidates.sort(key=lambda pair: pair[0], reverse=True)
        chosen = candidates[0][1]
    else:
        p = Path(raw)
        if not p.is_absolute() and '/' not in raw and '\\' not in raw:
            if raw in ('.', '..') or '..' in raw:
                raise ValueError('invalid receipt id')
            cand = base / raw / 'receipt.json'
            if cand.parent.is_symlink() or cand.is_symlink():
                raise ValueError('refusing to follow symlinked receipt')
            chosen = cand.resolve()
        else:
            if p.is_symlink():
                raise ValueError('refusing to follow symlinked receipt')
            chosen = p.resolve()
            if chosen.is_dir():
                cand = chosen / 'receipt.json'
                if cand.is_symlink():
                    raise ValueError('refusing to follow symlinked receipt')
                chosen = cand.resolve()

    if not chosen.is_relative_to(base):
        raise ValueError(f'refusing to read receipt outside checks directory ({base})')
    if chosen.name != 'receipt.json':
        raise ValueError('target must resolve to a receipt.json file')
    if not chosen.is_file():
        raise FileNotFoundError(f'receipt not found: {chosen}')
    return chosen


def read_receipt_json(path: Path) -> dict:
    """Read a receipt JSON file safely with O_NOFOLLOW and a strict size cap."""
    flags = os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0)
    fd = os.open(str(path), flags)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError('receipt path is not a regular file')
        if info.st_size > MAX_RECEIPT_BYTES:
            raise ValueError(f'receipt exceeds maximum size ({MAX_RECEIPT_BYTES} bytes)')
        with os.fdopen(fd, 'r', encoding='utf-8') as fh:
            fd = -1
            data = json.load(fh)
    finally:
        if fd >= 0:
            os.close(fd)
    if not isinstance(data, dict):
        raise ValueError('receipt must be a JSON object')
    return data


def detect_cli_version(vendor: str) -> str:
    """Best-effort offline CLI version string for the vendor, or 'unknown'."""
    prog = {'claude': 'claude', 'codex': 'codex', 'agy': 'agy'}.get(vendor)
    if not prog or not shutil.which(prog):
        return 'unknown'
    try:
        proc = subprocess.run([prog, '--version'], capture_output=True, text=True, timeout=3)
        line = (proc.stdout or proc.stderr or '').strip().splitlines()
        return line[0].strip()[:120] if line else 'unknown'
    except (OSError, subprocess.SubprocessError):
        return 'unknown'


def _opt_int(val) -> int | None:
    return val if type(val) is int else None


def build_report(receipt: dict, *, cli_version: str | None = None) -> dict:
    """Project an allowlisted, redacted bug report from a `ringo check` receipt."""
    if not isinstance(receipt, dict):
        raise ValueError('receipt must be a JSON object')
    schema = str(receipt.get('schema') or '')
    if schema not in ('ringo.check/1', 'ringo.check/2'):
        raise ValueError(f'unsupported receipt schema: {schema!r}')

    repo = str(receipt.get('repo') or '')
    redactions = 0

    def clean(val: str, limit: int | None = None) -> str:
        nonlocal redactions
        text = str(val or '')
        # Redact BEFORE slicing so secrets straddling `limit` never lose their prefix and leak.
        if len(text) > MAX_PRE_REDACT_CHARS:
            text = text[-MAX_PRE_REDACT_CHARS:]
        redacted, n = redact_text(text, repo=repo)
        redactions += n
        if limit is not None and len(redacted) > limit:
            redacted = redacted[-limit:]
        return redacted

    vendor = clean(str(receipt.get('author') or 'unknown').strip().lower(), 40)
    raw_author_model = receipt.get('author_model')
    author_model = clean(str(raw_author_model).strip(), 120) if raw_author_model else 'unspecified'
    verdict = clean(str(receipt.get('verdict') or 'unknown').strip().lower(), 40)
    reason = clean(str(receipt.get('reason') or ''), 400)
    raw_task_kind = receipt.get('task_kind')
    task_kind = clean(str(raw_task_kind).strip().lower(), 40) if raw_task_kind else 'unspecified'
    version_raw = cli_version if cli_version is not None else detect_cli_version(vendor)
    version = clean(version_raw, 120)

    rev_obj = receipt.get('reviewer') if isinstance(receipt.get('reviewer'), dict) else {}
    reviewer_backend = clean(str(rev_obj.get('backend') or 'none'), 120)
    reviewer_vendor = clean(str(rev_obj.get('vendor') or 'unknown').strip().lower(), 40)
    cross_vendor = bool(receipt.get('cross_vendor'))

    failing_checks = []
    for c in receipt.get('checks') or []:
        if not isinstance(c, dict):
            continue
        if not c.get('passed', True):
            idx = _opt_int(c.get('index'))
            raw_tail = c.get('output_tail') if c.get('output_tail') is not None else c.get('tail')
            failing_checks.append({
                'name': clean(str(c.get('name') or f"check #{idx if idx is not None else '?'}"), 120),
                'exit_code': _opt_int(c.get('exit_code')),
                'timed_out': bool(c.get('timed_out')),
                'tail': clean(str(raw_tail or ''), MAX_TAIL_CHARS),
            })

    review_obj = receipt.get('review') if isinstance(receipt.get('review'), dict) else {}
    findings = []
    for f in review_obj.get('findings') or []:
        if not isinstance(f, dict):
            continue
        findings.append({
            'n': _opt_int(f.get('n')),
            'severity': clean(str(f.get('severity') or 'finding'), 40),
            'title': clean(str(f.get('title') or ''), MAX_FINDING_CHARS),
            'summary': clean(str(f.get('summary') or f.get('body') or ''), MAX_FINDING_CHARS),
        })

    comparison_lines: list[str] = []
    if cross_vendor and findings:
        comparison_lines.append(
            f"Author `{vendor}` (model: `{author_model}`) produced a change that failed cross-vendor review "
            f"by `{reviewer_vendor}` (`{reviewer_backend}`), which flagged {len(findings)} defect(s):"
        )
        for f in findings[:5]:
            sev = f"[{f['severity']}] " if f['severity'] and f['severity'] != 'finding' else ''
            comparison_lines.append(f"- {sev}{f['title'] or f['summary'] or 'unspecified defect'}")
    elif failing_checks:
        names = ', '.join(f"`{fc['name']}`" for fc in failing_checks[:5])
        comparison_lines.append(
            f"Author `{vendor}` (model: `{author_model}`) produced a change where {len(failing_checks)} "
            f"declared project check(s) failed ({names}; verdict: `{verdict}`)."
        )
        if cross_vendor and reviewer_vendor != 'unknown':
            comparison_lines.append(
                f"Cross-vendor reviewer `{reviewer_vendor}` (`{reviewer_backend}`) status: "
                f"`{clean(str(review_obj.get('status') or 'not_run'), 40)}`."
            )
    else:
        comparison_lines.append(
            f"Author `{vendor}` receipt verdict: `{verdict}` ({reason or 'no additional detail'})."
        )

    title = f"[{vendor}] Verification failure ({verdict})"
    if task_kind != 'unspecified':
        title = f"[{vendor}] Verification failure ({verdict}, task_kind={task_kind})"
    if findings and findings[0]['title']:
        title = f"[{vendor}] {findings[0]['title'][:90]}"

    lines = [
        f"# Bug Report Draft ({vendor})",
        "",
        "## Environment",
        f"- Vendor / agent: `{vendor}`",
        f"- CLI version: `{version}`",
        f"- Model: `{author_model}`",
        f"- Receipt schema: `{schema}`",
        f"- Verdict: `{verdict}`",
        f"- Task kind: `{task_kind}`",
        f"- Reason: {reason or 'n/a'}",
        "",
        "## Cross-Vendor Comparison",
        *comparison_lines,
    ]

    if failing_checks:
        lines.append("")
        lines.append("## Failing Check Output (Redacted Tail)")
        for fc in failing_checks:
            status = 'timed out' if fc['timed_out'] else f"exit {fc['exit_code']}"
            lines.append(f"### {fc['name']} ({status})")
            tail_text = fc['tail'] or '(no output)'
            fence = '````' if '```' in tail_text else '```'
            lines.append(f"{fence}text")
            lines.append(tail_text)
            lines.append(fence)

    if findings:
        lines.append("")
        lines.append(f"## Reviewer Findings ({reviewer_vendor} / {reviewer_backend})")
        for f in findings:
            prefix = f"{f['n']}. " if f['n'] is not None else "- "
            line = f"{prefix}**{f['title']}**"
            if f['summary']:
                line += f" — {f['summary']}"
            lines.append(line)

    lines.extend([
        "",
        "---",
        "Note: Receipt metadata and failing-check tails were redacted for local paths, usernames, emails, and credentials; review the tail before posting in case project snippets appear.",
    ])

    body = "\n".join(lines)
    tracker_url = build_issue_url(vendor, title, body)
    return {
        'vendor': vendor,
        'cli_version': version,
        'title': title,
        'draft_markdown': body,
        'tracker_url': tracker_url,
        'redactions': redactions,
    }


def build_issue_url(vendor: str, title: str, body: str) -> str | None:
    """Build a prefilled, length-capped HTTPS issue-tracker URL for known vendors."""
    spec = _TRACKER_SPEC.get(vendor)
    if not spec:
        return None
    scheme, host, path = spec
    if scheme != 'https' or host not in ALLOWED_TRACKER_HOSTS:
        raise ValueError(f'disallowed tracker target: {scheme}://{host}')

    def encode(b: str) -> str:
        qs = urllib.parse.urlencode({'title': title[:160], 'body': b})
        return urllib.parse.urlunsplit((scheme, host, path, qs, ''))

    url = encode(body)
    if len(url) <= MAX_URL_LEN:
        return url

    suffix = "\n\n[truncated to fit URL limit — paste full draft from `ringo report`]"
    lo, hi = 0, len(body)
    best = encode(suffix)
    while lo <= hi:
        mid = (lo + hi) // 2
        cand = encode(body[:mid] + suffix)
        if len(cand) <= MAX_URL_LEN:
            best = cand
            lo = mid + 1
        else:
            hi = mid - 1
    return best


def open_tracker_url(url: str, opener=None) -> bool:
    """Validate and open a prefilled HTTPS tracker URL in the browser (never submits)."""
    parsed = urllib.parse.urlsplit(url)
    if (
        parsed.scheme != 'https'
        or parsed.hostname not in ALLOWED_TRACKER_HOSTS
        or parsed.port not in (None, 443)
        or parsed.username is not None
        or parsed.password is not None
        or parsed.path not in _ALLOWED_TRACKER_PATHS
    ):
        raise ValueError(f'refusing to open disallowed URL: {url!r}')
    if len(url) > MAX_URL_LEN:
        raise ValueError('tracker URL exceeds maximum safe length')
    fn = webbrowser.open if opener is None else opener
    return bool(fn(url))


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        prog='ringo report',
        description='Create a redacted vendor bug-report draft from a `ringo check` receipt (zero model calls; never files automatically).',
    )
    parser.add_argument('receipt', help='receipt run id, `last`, or path to a receipt.json under Ringo checks/')
    parser.add_argument('--open', action='store_true', help='open the prefilled vendor issue form in your browser (never submits)')
    parser.add_argument('--json', action='store_true', help='print structured JSON output')
    args = parser.parse_args(argv)

    try:
        path = resolve_receipt_path(args.receipt)
        receipt = read_receipt_json(path)
        report = build_report(receipt)
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        print(f'ringo report: {exc}', file=sys.stderr)
        return 2

    if args.json:
        print(json.dumps({**report, 'receipt_path': str(path)}, indent=2))
    else:
        print(report['draft_markdown'])
        if report['tracker_url']:
            print(f"\nPrefilled issue URL ({report['vendor']}): {report['tracker_url']}", file=sys.stderr)
        else:
            print(f"\nNo default issue tracker configured for vendor {report['vendor']!r}.", file=sys.stderr)

    if args.open:
        if not report['tracker_url']:
            print(f"ringo report: cannot --open (no issue tracker URL for vendor {report['vendor']!r})", file=sys.stderr)
            return 2
        open_tracker_url(report['tracker_url'])
    return 0


if __name__ == '__main__':
    sys.exit(main())

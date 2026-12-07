# Hard code review: merged PRs #125–#128 (SkylerLK510/Ringo)

Reviews are post-merge. **Not posted to GitHub.** Each item includes a paste-ready review comment.

Legend: **Blocking** = correctness, security, or data-loss risk that should be fixed forward. **Important** = likely user-visible bug or maintainability trap. **Suggestion** = polish, tests, or docs.

---

## PR #125 — feat: refine ~10k base prompt cache stability, rules.md parity, and /context breakdown

**Merge:** `21e1fd0` · **Scope:** `cli/src/base_prompt.rs` (new), `cli/src/lib.rs`, `cli/tests/engine.rs`

### Summary

Introduces heuristic connector/agent detection, moves `/env` workspace context into cached Claude/Codex prefixes, adds Codex `rules.md` parity, and surfaces a `/context` base breakdown. Well-covered by unit tests and an integration test.

### Blocking

*None identified that clearly warrant revert.* The heuristics can still misclassify edge prompts (see Important).

### Important

#### 1. Custom MCP names ignored outside turn launch (`names_connector` / `steer`)

`Session::launch_agent` passes `configured_mcps`, but public `names_connector` / `names_connector_allowed` and `steer()` still call `names_connector_smart(..., &[])`:

```684:690:cli/src/lib.rs
pub fn names_connector(task: &str) -> bool {
    names_connector_allowed(task, &[])
}

pub fn names_connector_allowed(task: &str, paused: &[String]) -> bool {
    base_prompt::names_connector_smart(task, paused, &[])
}
```

```2158:2160:cli/src/lib.rs
        if names_connector(text) && !job.connectors {
            return false;
        }
```

A mid-turn steer that mentions a configured MCP server (e.g. `query supabase for …`) is rejected even though the same text on a new turn would mount connectors.

**Paste-ready comment (file: `cli/src/lib.rs`, ~688–690 and ~2159):**

> **Important:** `configured_mcps` is only threaded through `launch_agent`, but `names_connector_allowed` always passes `&[]`, and `steer()` uses `names_connector()` for the connector gate. That means natural prompts naming a **locally configured MCP** work on a fresh turn (covered by tests) but **steering** the same text into a running solo turn fails with no connector mount.
>
> Consider storing discovered MCP names on `Session` and using `names_connector_smart(prompt, paused, &session.configured_mcps)` (or a thin `Session::names_connector` helper) everywhere connector gating matters, including `steer`.

#### 2. Vendor slice in `/context` can be misleading when measurement lags

`BaseBreakdown::format_detail` computes `vendor = measured_base - est_tokens()` where `est_tokens` is `bytes/4` of Ringo-appended content only. Measured `base` from the provider includes vendor tooling **and** may disagree with byte/4 estimates. When `est_tokens > measured_base`, `saturating_sub` shows `vendor ~0.0k` while the parenthetical still lists large `rules.md` / `CLAUDE.md` lines—looks like double-counting or a bug to users.

**Paste-ready comment (file: `cli/src/base_prompt.rs`, `format_detail`):**

> **Important:** The `vendor ~` line is `measured_base.saturating_sub(self.est_tokens())` with `est_tokens = bytes/4`. If provider-reported `base` is smaller than the sum of appended sections (encoding, tokenizer, or stale median), users see `vendor ~0.0k` next to non-zero `rules.md` / `CLAUDE.md` slices. Consider capping/clamping with a note (`vendor unmeasured`), or computing vendor only when `measured_base > est_tokens`, else omit the vendor segment.

#### 3. Codex `rules.md` silently dropped when user owns `developer_instructions`

Parity is intentionally partial: when `codex_sets("developer_instructions")` and there is no specialist `own`, Ringo skips `rules.md` and keeps workspace in the user message path. That matches the PR description but is easy to miss operationally.

**Paste-ready comment (file: `cli/src/lib.rs`, Codex `rules_for_codex` branch):**

> **Important (UX/docs):** Codex users with `developer_instructions` in `config.toml` do not get `rules.md` in `developerInstructions` (only `CODEX_IN_RINGO` / specialist `own`). Claude still gets `rules.md` in `--append-system-prompt-file`. Worth a one-line log on first Codex turn or a `/context` footnote so owners do not assume parity.

### Suggestion

#### 4. MCP discovery is JSON/TOML-line heuristic

`discover_configured_mcps` does not parse full TOML; it keys off `[mcp_servers.NAME]` lines. Valid configs that use includes or nonstandard layout will not register.

**Paste-ready comment (file: `cli/src/base_prompt.rs`, `discover_configured_mcps`):**

> **Suggestion:** Document in a module comment that MCP auto-detection is best-effort (Claude JSON `mcpServers` keys + Codex config line scan). Optional follow-up: reuse the same parser Codex/Claude CLIs use, or watch mtimes and refresh `configured_mcps` when configs change mid-session.

#### 5. Ambiguous-word false negatives

Phrases like `linear issue` or `slack thread` (without “search slack…”) still enable connectors—often correct for product names, sometimes wrong for CS homework. The exclusion list will grow.

**Paste-ready comment (file: `cli/src/base_prompt.rs`, step 4 ambiguous connectors):**

> **Suggestion:** Add regression tests for borderline phrases you care about (`linear issue tracker` vs `linear issue in graph`, `calendar app` without `calendar picker`). Consider requiring a service-y verb for ambiguous tokens (`check my linear` vs `implement linear`).

### Verdict

**Ship-quality** for the stated goals; follow up on **steer + configured MCP** and **vendor breakdown UX** before trusting `/context` for cost debugging.

---

## PR #126 — Review fixes: updater containment, release gating, shell safety, and /compaction

**Merge:** `b19799a` · **Scope:** ~74 files, large refactor (`agent_command.rs`, `conversation_record.rs`, `updates.rs`, `tui.rs`, CI, `install.sh`, …)

*Note: cached `/tmp/ringo-reviews/pr126.diff` was empty; review based on merge commit `b19799a` vs parent `21e1fd0`, PR metadata, and current tree.*

### Summary

Addresses prior security/process review: GitHub token confined to curl stdin config on `github.com`/`api.github.com`, HTTPS-only fetch, release gating on CI SHA, full runtime bundles, staged prebuild verification, shell safety (`/quit`, `/apply`, job args, Grok ask mode, SIGINT/`/kill`), locked settings writes, `/compaction`, pinned Rust fmt/clippy, and agent auto-update pinning to tested versions. Enormous diff but heavily tested.

### Blocking

*None found in targeted security/updater paths that still apply on `main`.* (Token handling and manifest validation look sound for the stated threat model.)

### Important

#### 1. Missing runtime repair is a no-op on unknown platform triple

`repair_runtime` returns `Outcome::Current` when `manifest.assets.get(target)` is missing:

```1025:1031:cli/src/updates.rs
    if home != dir || dir.join("ringo.py").is_file() {
        return Outcome::Current;
    }
    let Some(asset) = target.and_then(|t| manifest.assets.get(t)) else {
        return Outcome::Current;
    };
```

On an unsupported or newly added arch, a **binary-only** `install/<commit>/` folder (pre-#126 staging) stays broken forever while updates report **current**.

**Paste-ready comment (file: `cli/src/updates.rs`, `repair_runtime`):**

> **Important:** When `RINGO_TARGET` (or detected triple) has no manifest asset, `repair_runtime` returns `Current` even if `ringo.py` is missing. That leaves pipelines dead with no failed update signal. Prefer `Failed("no prebuilt for {target}; runtime incomplete")` or surfacing the same message `install.sh` uses when the manifest has no asset.

#### 2. `is_unresumable_session_error` substring on `tool_use` + `tool_result`

```1853:1857:cli/src/parse.rs
    if lower.contains("unexpected `tool_use_id`")
        || lower.contains("unexpected tool_use_id")
        || (lower.contains("tool_use") && lower.contains("tool_result"))
```

Any error text that mentions both strings (including unrelated diagnostics) forces `start_over` + optional auto-retry (#127 extends retry). Tests cover negatives, but provider message drift is a risk.

**Paste-ready comment (file: `cli/src/parse.rs`, `is_unresumable_session_error`):**

> **Important:** The `(tool_use && tool_result)` branch is broad. If Claude/Codex ever embed those literals in generic errors, Ringo will wipe sessions aggressively. Consider anchoring on known API error templates (like the `unexpected tool_use_id` lines) and dropping the bare conjunction, or gate on `messages.N:` / `error_during_execution` subtypes only.

#### 3. Merge surface area vs. reviewability

Single PR combines release infrastructure, shell behavior, compaction UX, and a repo-wide rustfmt pass. Forward fixes will be hard to bisect.

**Paste-ready comment (PR conversation):**

> **Important (process):** This is effectively a release train in one merge. For the next similar batch, splitting **updater/release**, **shell safety**, and **refactor/fmt** would make rollback and cherry-pick feasible without weakening the security fixes.

### Suggestion

#### 4. `RINGO_RELEASE_URL=file://` and supply chain

`file://` is essential for tests but means a compromised env can point updates at a local malicious manifest. Document that only dev/test should set `RINGO_RELEASE_URL` outside HTTPS releases.

**Paste-ready comment (file: `cli/src/updates.rs`, `release_base_url`):**

> **Suggestion:** Add to `docs/RELEASES.md`: treat `RINGO_RELEASE_URL` like `PATH`—untrusted env can redirect installs. Consider ignoring `file://` when `RINGO_CHILD` is unset and not in `cfg(test)`.

#### 5. Agent auto-update “tested versions” list will stale quickly

`compatibility()` hard-codes patch versions; unattended npm pin silently **holds** when latest is untested—good—but owners may not read the hold string every session.

**Paste-ready comment (file: `cli/src/updates.rs`, `compatibility`):**

> **Suggestion:** Expose tested agent versions in `ringo doctor` / `/update` status so “held” is actionable (which version to pin manually).

### Verdict

**Strong release-hardening**; monitor **repair_runtime on exotic triples** and **session-reset heuristics** in production.

---

## PR #127 — Update path for installs from older Ringo, and fresh-session retry for resumed turns

**Merge:** `eb3148a` · **Scope:** `updates.rs`, `install.sh`, `parse.rs`, `lib.rs`, `tui.rs`, `tests/test_install.py`, engine tests

### Summary

Repairs pre-#126 binary-only install dirs under the staging lock; tightens `install.sh` idempotency; resets poisoned provider sessions and optionally auto-retries zero-work read turns; surfaces Claude `errors[]` when result text is empty.

### Blocking

#### 1. Auto-retry can surprise owners (duplicate spend / duplicate narrative)

On `retry_fresh`, TUI queues the same `title_full` again without owner confirmation. Exclusions (`asked_by`, `/compact`, write turns, limits) are good, but a **failed** turn that did zero tokens can still have had **side effects outside the model** (e.g. partial tool UI) in real agents—`calls == 0` is necessary but not sufficient for “safe to replay.”

**Paste-ready comment (file: `cli/src/tui.rs`, `after_end` auto-retry block):**

> **Blocking (product safety):** Auto-retry replays `job.title_full` silently after some failures. `calls == 0` + empty reply does not prove the provider did nothing externally (CLI bugs, filesystem tools before first token, etc.). Recommend gating auto-retry behind an explicit setting (default on is OK if documented), or requiring `retry_fresh` only for whitelisted reasons (`no final reply` empty success, `mentions_lost_session`, not all `is_unresumable` strings).

*If the team accepts “best-effort recovery” as product intent, downgrade to **Important** and document in `SHELL.md`.*

### Important

#### 2. `repair_runtime` only when `home == install/<commit>`

Correct for release layout, but `RINGO_HOME` pointed at a moved/copied tree without `ringo.py` is not repaired. Document that `/restart` runtime lives beside the staged binary.

**Paste-ready comment (file: `cli/src/updates.rs`, `repair_runtime`):**

> **Important:** Repair runs only when `ringo_cli::ringo_home()` equals `state/install/{commit}`. Custom `RINGO_HOME` symlinks or copied runtimes without `ringo.py` still need manual reinstall—worth one line in README/install section.

#### 3. `install.sh` replaces entire version dir on mismatch

Moving aside damaged dirs is correct; ensure no user data lived only under `install/<commit>/` (should be true by design).

**Paste-ready comment (file: `install.sh`, `whole()` / replace branch):**

> **Important:** Confirm in docs that `~/.local/share/ringo/install/<commit>/` is disposable cache only—users should not store secrets there. The replace path is right for integrity.

### Suggestion

#### 4. Python install tests skip many platforms

`TARGETS` gate skips CI arch without a mapped triple—good—but add a smoke job on Linux arm64 when releases ship that asset.

**Paste-ready comment (file: `tests/test_install.py`):**

> **Suggestion:** When release manifest adds `aarch64-unknown-linux-gnu`, wire this unittest into `tests.yml` on matching runners so `install.sh` lock/replace stays covered.

### Verdict

**Valuable recovery** for real installs; tighten **auto-retry policy** communication and optional guardrails.

---

## PR #128 — Improve adaptive context compaction and bounded handoffs

**Merge:** `f71e363` · **Scope:** `context_policy.rs`, `conversation_record.rs`, `lib.rs`, `tui.rs`, `docs/SHELL.md`, tests

### Summary

Runs adaptive compaction for short prompts when `fills > handoff_at`; relaxes continuity guards above threshold; can shorten inline handoffs with `carried_excerpt` + on-disk full record; writes archive before send and **falls back to resume** if write fails; local-only replies for standalone `hello`/`hi`/`hey`; bumps policy `REVISION` to 3.

### Blocking

*None confirmed in logic review*; behavior change is large and **not yet validated in live sessions** (per PR body).

### Important

#### 1. Policy `REVISION` bump without ledger migration note

`REVISION` 1 → 3 pools decision analytics differently. Experiments comparing pre/post merges will be biased.

**Paste-ready comment (file: `cli/src/context_policy.rs`, `REVISION`):**

> **Important:** `REVISION` jumped to 3 with materially different `is_continuation` and `continuity_guard` behavior. Document in `TOKEN-USAGE.md` / experiment runbooks that decision rows before `f71e363` are not comparable to after.

#### 2. Oversized-thread compaction can drop owner intent on non-explicit short prompts

Removing the “≤3 words” continuation guard means `"fix it"` after a failed turn is no longer auto-resume below threshold; above `handoff_at`, adaptive may fresh-start with a **shortened** record. Usually intended, but owners used to “ok” / “go” carrying forward without saying “continue” may see fresh handoffs and omitted mid-history.

**Paste-ready comment (file: `cli/src/context_policy.rs`, `is_continuation`):**

> **Important:** Dropping the ≤3-word continuation rule changes long-running session muscle memory (`ok`, `go`, two-word answers). The new tests cover explicit phrases and oversized threads; consider a `/compaction` hint the first time adaptive fresh-starts on a 1–2 word prompt after #128.

#### 3. `handoff` write-before-send failure path is subtle

When archive write fails, code sets `refused = record_write_failed` and rebuilds a **resume** handoff—good—but `notes` may still mention a fresh verdict from the prior branch; trust the log line that says resume because record could not be written.

**Paste-ready comment (file: `cli/src/conversation_record.rs`, archive write `Err` branch):**

> **Important:** Good fallback to resume when `record.md` cannot be written. Add an engine test where `decide` chose Fresh but write fails, asserting **no** `started_fresh` and thread id unchanged—guards against regressions in the `picked = build(false, …)` path.

### Suggestion

#### 4. `carried_excerpt` pins first `# · the owner to` line only

If the oldest owner request line format changes, excerpt quality degrades to `newest()` only.

**Paste-ready comment (file: `cli/src/conversation_record.rs`, `carried_excerpt`):**

> **Suggestion:** Unit test `carried_excerpt` when the pinned heading is absent/malformed (falls back to tail-only) and when `room` is smaller than `OWNER_PIN_BYTES`.

#### 5. Idle greeting fast path

`is_standalone_greeting` matches only `hi`/`hello`/`hey` exactly (trimmed, trailing `!?.`). `"good morning"` still launches an agent—fine; document to avoid “why didn’t hi cost tokens?” confusion.

**Paste-ready comment (file: `cli/src/tui.rs`, `is_standalone_greeting`):**

> **Suggestion:** Mention in `USER-GUIDE.md` that bare hi/hello/hey with no running jobs get a local Ringo reply (no model call).

### Verdict

**Promising compaction behavior**; treat as **experimentally deployed** until live token/quality metrics exist. Add **decision revision** notes and one **write-fail** integration test.

---

## Cross-PR themes

| Theme | PRs | Risk |
|--------|-----|------|
| Connector detection heuristics | #125, (steer #126 tree) | Custom MCP + steer; ambiguous English |
| Install/update integrity | #126, #127 | Binary-only dirs, platform without asset |
| Session reset + silent retry | #126, #127 | Aggressive `is_unresumable`; auto-retry |
| Adaptive context economics | #126 `/compaction`, #128 | Owner expectations; shortened handoffs |

---

*Generated from cached diffs `/tmp/ringo-reviews/pr125.diff`, `pr127.diff`, `pr128-fetched.diff`, and merge-range inspection for #126 (`21e1fd0^..b19799a`). Repository: `/home/joeblack/Documents/Ringo`.*
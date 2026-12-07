# Status — Joe PRs vs Skyler closes (2026-12-07)

## Where we are

| Track | Status |
|-------|--------|
| Reopen closed #121–#124 | Open as **#129** (layout+MCP+polylogue) + **#130** (`/use` alone) |
| Fix Skyler merge bugs | Open **#131** (steer MCP), **#132** (repair_runtime), **#133** (auto-retry gate) |
| Reviews on #125–#128 | Posted (product + pre-merge checklist) |
| Full test evidence | In progress — see below |
| Architecture critique | Flagging: `examples/` (2 JSON only), misleading `local_worker`, non-modular runtime |
| Pre-existing compile break | `cargo test --tests` gate_* fail to compile on **main** too (rustc 1.94 `Rng::pick` + unsized `str`) |

## Open PRs (jrb00013 → SkylerLK510/Ringo)

| PR | Branch | Intent |
|----|--------|--------|
| [#129](https://github.com/SkylerLK510/Ringo/pull/129) | `fix/reopen-121-124` | `src/ringo` + polylogue + MCP (hardenings) |
| [#130](https://github.com/SkylerLK510/Ringo/pull/130) | `fix/use-collision-prefix-when-needed` | `/use` collisions; prefix only when ambiguous |
| [#131](https://github.com/SkylerLK510/Ringo/pull/131) | `fix/steer-configured-mcps` | #125 steer ignored `configured_mcps` |
| [#132](https://github.com/SkylerLK510/Ringo/pull/132) | `fix/repair-runtime-missing-asset` | #126/#127 updater lied Current |
| [#133](https://github.com/SkylerLK510/Ringo/pull/133) | `fix/gate-fresh-session-auto-retry` | #127 silent retry allowlist + opt-out |

## Test evidence (host: Linux, rustc 1.94.1) — COMPLETE

| PR | `cargo test --lib` | `cargo test --bin ringo` | `python3 -m unittest discover -s tests` |
|----|--------------------|--------------------------|----------------------------------------|
| **#129** | **301 passed** | **103 passed** (4 ignored) | **940 OK** (28 skipped) |
| **#130** | **295 passed** | **103 passed** (4 ignored) | **938 OK** (28 skipped) |
| **#131** | **295 passed** | **102 passed** (4 ignored) | **938 OK** (28 skipped) |
| **#132** | **295 passed** | **102 passed** (4 ignored) | **938 OK** (28 skipped) |
| **#133** | **295 passed** | **102 passed** (4 ignored) | **938 OK** (28 skipped) |
| **#134** | gate fix | `cargo test --tests --no-run` **builds**; fails on `main` | n/a |

`cargo test --tests` (gate_*) **did not compile on Skyler’s `main`** under rustc 1.94 — fixed in **#134** (pre-existing, not introduced by Joe).

Proof + “closing again rejects evidence” comments posted on #121–#124 and #129–#134.
Architecture flags (`examples/`, `local_worker`, modularity) posted on #118 and #125–#128.

## Architecture smells flagged (project-level)

1. **`examples/`** holds only `v3-claude.json` + `v3-codex.json` at repo root narrative — a whole folder for two specs with no README index, no negative cases, no multi-backend matrix. Looks like leftover demo stubs, not an examples library.
2. **`local_worker/`** name is misleading: most “work” is cloud inference (Claude/Codex/etc.). If “local” means local tool/check execution, say so (`local_tools`, `check_runner`). Today it bundles adapters, prompts, checks, ledger, workspace, runner — not “local inference.”
3. **Runtime is not modular:** tools, prompts, guardrails, session/state, and agent instances are bundled instead of clear packages (`tools/`, `prompts/`, `guardrails/`, `session/`, `agents/`). Joe’s `src/ringo/` move (#129) is the first step; further split still needed.

## Next
1. Finish full suites on #131–#133 + reconfirm #129
2. Fix gate compile (`T: ?Sized`) on a dedicated PR; label as Skyler pre-existing
3. Comment architecture flags on #125–#128 (and #129 for layout context)
4. Post proof blocks on #129–#133
5. Dispatch deeper project review agent

## Gate tests (#134)
- **Compile on main:** broken (Skyler pre-existing under rustc 1.94)
- **Compile on #134:** fixed
- **Runtime:** some unicode/Python-parity asserts fail on this host (Unicode table drift); they could not run before because targets did not build

## Review agent
`docs/review-skyler-project-improvements.md` — next modular splits, examples/, local_worker rename, CI rustc pin.

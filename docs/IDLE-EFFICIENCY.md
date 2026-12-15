# Idle Efficiency & Future GUI Guardrails

Ringo is meant to stay open for hours alongside editors, terminals, and browsers without draining laptop battery or heating up the machine. When no agent turn is running, Ringo should approach zero CPU, zero GPU, and minimal RAM.

## Why This Needs Explicit Guardrails

Idle power burn is a recurring failure mode in modern AI coding apps:

- **T3 Code (Electron/Chromium GPU burn)**: Users reported an idle T3 Code window drawing ~41.2 W on macOS battery vs. 17.8 W closed (`pingdotgg/t3code#40581`), with ~13–50% GPU process CPU on 120 Hz/5K displays. The root cause was not networking—it was infinite CSS status animations (`pulse`/`ping`) underneath a full-viewport SVG noise overlay forcing 120 Hz compositor blending. Moving grain behind content and duty-cycling animations cut idle GPU usage from >30% to ~4%.
- **Claude Desktop (idle renderer & WindowServer spin)**: Users reported a single idle or backgrounded Claude Desktop window holding the Electron Renderer at ~60–68% CPU, `WindowServer` at ~45.7% CPU, and GPU helper at 13–22% CPU (`anthropics/claude-code#32020`, `#33526`).
- **Idle CLI memory creep**: Long-lived idle agent subprocesses can retain hundreds of megabytes of RAM (or leak native RSS while sitting idle between turns) if left running indefinitely.

## CLI Idle Invariants

The native Rust shell enforces four idle invariants:

1. **Zero-redraw idle rendering (`cli/src/tui.rs`, `cli/src/mascot.txt`)**:
   - The TUI only calls `terminal.draw(...)` when `dirty` is set by input, channel events, or an active animation tick.
   - The `== idle` mascot has a single static frame, and spinner ticks (`SPIN_MS`) only run while `app.s.running() > 0`.
2. **Deadline-driven event loop (`cli/src/tui.rs`)**:
   - Active streaming polls at `16 ms`; active jobs and in-flight background workers poll at `25 ms`.
   - When idle, `next_poll_wait` sleeps until the earliest pending deadline (toast expiry, 4s post-turn mood expiry, sleep-inhibitor grace release, warm-pool idle TTL, or hourly update check), capped at `IDLE_POLL_MAX = 2 s` (0.5 Hz vs. the previous 4 Hz).
   - Terminal input (keys, mouse, paste, resize) still wakes `event::poll` immediately with zero added latency, and `SIGTERM`/`SIGHUP` exit remains well within `END_WITHIN`.
3. **Proactive warm-subprocess reaping (`cli/src/warm.rs`, `cli/src/lib.rs`)**:
   - Warm persistent `claude` and `codex app-server` subprocesses cut turn 2+ TTFT, but are proactively retired by `WarmPool::reap_idle()` once their idle TTL elapses (`WARM_IDLE_LIMIT = 30 min`, overridable via `RINGO_WARM_IDLE_SECS`) or after host sleep—without waiting for the next turn.
   - Active turns are tracked via `WarmSlot::busy` so a running turn is never reaped.
4. **Sleep-inhibitor grace release (`cli/src/awake.rs`)**:
   - `KeepAwake` drops `caffeinate` / `systemd-inhibit` after `RELEASE_GRACE = 60 s` of inactivity, scheduled via `KeepAwake::next_expiry()`.

## Measuring Idle Usage

Use `scripts/bench_idle.py` to verify idle CPU, RSS, child processes, macOS idle wakeups/sec, and (for GUI work) macOS GPU utilization:

```bash
# Build and measure the native CLI in an isolated PTY
cargo build --release --manifest-path cli/Cargo.toml
/opt/homebrew/bin/python3 scripts/bench_idle.py --bin cli/target/release/ringo --duration 15

# Enforce CI/local regression gates
/opt/homebrew/bin/python3 scripts/bench_idle.py \
  --bin cli/target/release/ringo \
  --duration 15 \
  --max-cpu-pct 1.0 \
  --max-rss-mb 60 \
  --max-children 0

# Attach to a live Ringo CLI or future Desktop GUI process (with macOS GPU probe)
/opt/homebrew/bin/python3 scripts/bench_idle.py --pid <PID> --gpu --duration 30
```

## Future Desktop GUI: Budgets & Aesthetic Tradeoffs

Ringo's future Desktop GUI is intended to feel **visually pleasing and crafted**, not stripped-down. Rather than banning visual polish outright, these guardrails define measurable idle budgets and concrete implementation tradeoffs so design choices are made deliberately when building the GUI.

### Target Idle Budgets

Measure on a 120 Hz display (or primary laptop display) after 30 seconds with no running turns:

| State | Total CPU % | macOS GPU `Device Utilization %` delta | Wakeups / sec | Notes |
| --- | --- | --- | --- | --- |
| Focused, idle | `< 1.0%` | `< 2%` above desktop baseline | `< 5 / s` | Zero active redraws unless the user interacts |
| Unfocused / occluded / minimized | `< 0.2%` | `0%` above desktop baseline | `< 1 / s` | All animations, previews, and visual timers paused |
| Warm pool idle > TTL | — | — | — | Idle agent subprocesses reaped automatically via `WarmPool::reap_idle()` |

### Visual-Polish Tradeoffs & Anti-Patterns

When adding visual craft to the GUI, weigh these specific tradeoffs before shipping:

| Visual Goal | High-Burn Pattern (Avoid) | Power-Efficient Tradeoff (Prefer) |
| --- | --- | --- |
| Subtle texture / grain / glass | Full-viewport `mix-blend-mode`, SVG turbulence filter, or `backdrop-filter` layered *over* animated regions (forces full-screen 120 Hz re-compositing) | Place texture/grain *behind* content or on a static non-overlapping surface; restrict `backdrop-filter` to static chrome that doesn't sit over animated elements |
| Alive status indicators | Infinite CSS `pulse`, `ping`, or continuous shimmer keyframes on idle dots | Static crisp indicator when idle; animate only while an agent turn is actively running (or use stepped/duty-cycled animations with long static holds) |
| Smooth transitions & micro-interactions | Continuous `requestAnimationFrame` loops or always-running spring physics ticks | Event-driven CSS/native transitions that run strictly during interaction and settle to 0 FPS once complete |
| Live previews / embedded views | Rendering hidden tabs, collapsed panels, or occluded windows in the background | Pause rendering on `visibilitychange`, panel collapse, and OS occlusion events (`NSWindowDidChangeOcclusionStateNotification` on macOS) |
| Live session state in UI | Renderer-side `setInterval` polling over IPC | Event-driven push from the Rust core; zero renderer timers when idle |
| Native vs. web shell overhead | Unbounded Chromium/Electron helper processes per panel | Prefer a lightweight native or Tauri/WKWebView shell sharing one Rust backend; if using WebView, enforce single-window compositing budgets above |

### Verification Gate for GUI PRs

Before merging any GUI change that introduces animations, shaders, blur/grain layers, or background panels:

1. Run `scripts/bench_idle.py --pid <gui-pid> --gpu --duration 30` with the window **focused and idle**.
2. Repeat with the window **occluded/minimized**.
3. If an aesthetic effect pushes idle GPU or CPU above budget, either duty-cycle/scope it to active turns or explicitly document the measured power tradeoff in the PR.

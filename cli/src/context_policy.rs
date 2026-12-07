//! The boundary context policy: at the start of an owner's read turn, whether an agent's resumable thread goes on
//! (`Resume`) or starts fresh from Ringo's record (`Fresh`). Pure: no I/O and no model call; `Session::handoff` gathers
//! the signals and acts on the verdict. The reasoning and the worked examples are in the adaptive-compaction proposal.

use super::fmt_k;

/// How the owner asked for context to be managed (`RINGO_CONTEXT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Static size threshold (`fills > threshold`).
    Static,
    /// The default: Ringo's adaptive cost-model + idle-cache compaction.
    Adaptive,
    /// An existing thread is never started fresh automatically.
    Off,
}

impl Mode {
    /// The mode named by the variable's text, and the text itself when it names none (the default mode is used).
    pub fn parse(text: Option<&str>) -> (Mode, Option<String>) {
        match text.map(str::trim) {
            None | Some("") | Some("adaptive") => (Mode::Adaptive, None),
            Some("static") => (Mode::Static, None),
            Some("off") => (Mode::Off, None),
            Some(other) => (Mode::Adaptive, Some(other.to_string())),
        }
    }
}

/// What `/compaction` chose: Ringo's cost model, a fixed window as Claude Code's `autoCompactWindow` offers one, or each
/// agent's own compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compaction {
    Adaptive,
    /// A window of this many tokens: the next turn starts fresh from Ringo's record past `handoff_at` of it, and the
    /// agent itself is told the window, so a turn that outgrows it mid-way is compacted by the agent within it.
    Window(u64),
    Off,
}

impl Compaction {
    /// The windows `/compaction` lists, from Claude's standard 200k to its 1M long context; any size between is taken.
    pub const WINDOWS: [u64; 5] = [200_000, 400_000, 600_000, 800_000, 1_000_000];
    pub const MIN: u64 = 200_000;
    pub const MAX: u64 = 1_000_000;

    /// `adaptive`, `off`, or a window as Claude Code writes one: `400k`, `1m`, `400000`, or `400` meaning thousands.
    pub fn parse(text: &str) -> Result<Compaction, String> {
        let text = text.trim().to_ascii_lowercase();
        match text.as_str() {
            "adaptive" | "auto" | "default" => return Ok(Compaction::Adaptive),
            "off" | "native" => return Ok(Compaction::Off),
            _ => {}
        }
        let (digits, unit) = match text.strip_suffix('m') {
            Some(d) => (d, 1_000_000),
            None => match text.strip_suffix('k') {
                Some(d) => (d, 1_000),
                None => (text.as_str(), 1),
            },
        };
        let usage = || {
            format!(
                "/compaction adaptive, off, or a window from {} to {}: {}",
                fmt_window(Self::MIN),
                fmt_window(Self::MAX),
                Self::WINDOWS.map(fmt_window).join(", ")
            )
        };
        let n: u64 = digits.trim().parse().map_err(|_| usage())?;
        // a bare small number is thousands, as Claude Code reads one (`400` is 400k)
        let unit = if unit == 1 && n < 10_000 { 1_000 } else { unit };
        let tokens = n.checked_mul(unit).ok_or_else(usage)?;
        if (Self::MIN..=Self::MAX).contains(&tokens) {
            Ok(Compaction::Window(tokens))
        } else {
            Err(usage())
        }
    }

    pub fn name(self) -> String {
        match self {
            Compaction::Adaptive => "adaptive".into(),
            Compaction::Off => "off".into(),
            Compaction::Window(w) => fmt_window(w),
        }
    }

    /// Where a window's conversation starts fresh between turns: four fifths of it, so that a turn has the last fifth
    /// to grow in before the agent's own compaction near the end. 200k gives 160k, Ringo's static default.
    pub fn handoff_at(window: u64) -> u64 {
        window - window.div_ceil(5)
    }
}

/// A token count in a form the command can read back without rounding.
pub fn fmt_window(tokens: u64) -> String {
    if tokens.is_multiple_of(1_000_000) {
        format!("{}m", tokens / 1_000_000)
    } else if tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Resume,
    Fresh,
}

impl Action {
    pub fn word(self) -> &'static str {
        match self {
            Action::Resume => "resume",
            Action::Fresh => "fresh",
        }
    }
}

/// Names this formula, its guards and its assumed parameters in what is recorded of a decision. Raise it with any change
/// to one of them, so rows of two policies are never pooled. A label only, not evidence for either.
pub const REVISION: u64 = 3;

/// Estimated share of the carried context (fills minus the fixed base) a fresh agent avoids reading back.
const RHO_PERCENT_KEPT: u64 = 75; // 1 - RHO, with RHO = 0.25
/// Assumed: the projected saving over a turn's calls must reach this many tokens while the cache is warm
/// (PROPOSAL.md; a cold cache uses 0).
pub const MARGIN: u64 = 32_000;
/// Calls per turn assumed when the agent has no finished read turn here yet (the measured median in PROPOSAL.md).
pub const DEFAULT_CALLS: u64 = 5;

/// The most tokens a fresh start's record may take once the cost model has said fresh on the lean record, so that the
/// text actually sent would still be fresh by the same rule: at most half of the gross saving `0.75 (fills - base)`
/// (the saving then covers twice the record) and at most the gross saving less `ceil(margin / N)` (N times the saving
/// still meets the margin). The margin is zero for cold caches or fills above the handoff threshold.
pub fn record_room(fills: u64, base: u64, calls: Option<u64>, without_margin: bool) -> u64 {
    let gross = fills.saturating_sub(base) * RHO_PERCENT_KEPT / 100;
    let n = calls.unwrap_or(DEFAULT_CALLS).max(1);
    let margin = if without_margin { 0 } else { MARGIN };
    (gross / 2).min(gross.saturating_sub(margin.div_ceil(n)))
}

/// Minimum carried tokens above the fixed base before idle compaction triggers on a cold cache.
pub const IDLE_COMPACT_MIN_CARRY: u64 = 12_000;

/// Whether the cost model (or idle compaction) could say fresh at all, with an empty record (its best case):
/// when not, the record need not be built to know the answer is resume.
pub fn could_start_fresh(fills: u64, base: Option<u64>, calls: Option<u64>, cold: bool) -> bool {
    if cold && base.is_none() && fills > IDLE_COMPACT_MIN_CARRY * 2 {
        return true;
    }
    let Some(base) = base else { return false };
    if cold && fills.saturating_sub(base) >= IDLE_COMPACT_MIN_CARRY {
        return true;
    }
    let best = fills.saturating_sub(base) * RHO_PERCENT_KEPT / 100;
    best > 0 && (cold || calls.unwrap_or(DEFAULT_CALLS).max(1) * best >= MARGIN)
}
/// Assumed prompt-cache lifetime of a Claude subscription turn, in seconds.
pub const CLAUDE_TTL_S: u64 = 3600;
/// Assumed prompt-cache lifetime of a Codex turn, in seconds (not documented by the provider).
pub const CODEX_TTL_S: u64 = 1800;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signals {
    /// The last `Note::Context` of the agent's previous read turn.
    pub fills: u64,
    /// The agent's fixed base (median of the last 3 measurements); None = unmeasured.
    pub base: Option<u64>,
    /// About = record text bytes / 4: the exact text the fresh start would send.
    /// None when the record estimate was unnecessary for the decision.
    pub record: Option<u64>,
    /// Median `calls` of the agent's last <= 5 finished read turns in this lane.
    pub calls: Option<u64>,
    /// Seconds since the agent's previous read turn ended.
    pub idle_s: Option<u64>,
    pub ttl_s: u64,
    /// The previous read turn Failed or was Cancelled.
    pub previous_ended_badly: bool,
    /// The owner's message is a bare continuation (`is_continuation`).
    pub continuation: bool,
    /// The previous read turn of this agent was itself a fresh start.
    pub fresh_last_turn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub action: Action,
    /// Text for the log line after the action: a guard, or the inputs.
    pub reason: String,
    /// The projected saving per call, in tokens, when the cost model ran.
    pub saving: Option<i64>,
}

impl Signals {
    pub fn continuity_guard(&self, threshold: u64) -> Option<&'static str> {
        if self.fills > threshold {
            return None;
        }
        if self.previous_ended_badly {
            return Some("previous turn stopped or failed");
        }
        if self.continuation {
            return Some("owner continues");
        }
        self.fresh_last_turn.then_some("fresh start last turn")
    }

    pub fn cold(&self) -> bool {
        self.idle_s.is_some_and(|idle| idle > self.ttl_s)
    }

    pub fn without_margin(&self, threshold: u64) -> bool {
        self.cold() || self.fills > threshold
    }
}

fn fmt_signed_k(n: i64) -> String {
    if n < 0 {
        format!("-{}", fmt_k(n.unsigned_abs()))
    } else {
        fmt_k(n as u64)
    }
}

pub fn decide(s: &Signals, fallback_threshold: u64) -> Verdict {
    let guard = |why: &str| Verdict {
        action: Action::Resume,
        reason: format!("guard: {why}"),
        saving: None,
    };
    if let Some(why) = s.continuity_guard(fallback_threshold) {
        return guard(why);
    }
    let cold = s.cold();
    let idle_note = |cold: bool| match s.idle_s {
        Some(i) => format!(" idle {}m ({})", i / 60, if cold { "cold" } else { "warm" }),
        None => String::new(),
    };
    // Idle compaction: once the provider's prompt cache has expired, resuming pays full uncached re-read anyway.
    // Compact cleanly via Ringo's zero-token ground-truth handoff whenever there is meaningful carried history.
    let Some(base) = s.base else {
        if cold && s.fills > IDLE_COMPACT_MIN_CARRY * 2 {
            return Verdict {
                action: Action::Fresh,
                reason: format!(
                    "idle compaction: fills {} cache cold ({}m idle)",
                    fmt_k(s.fills),
                    s.idle_s.unwrap_or(0) / 60
                ),
                saving: None,
            };
        }
        let fresh = s.fills > fallback_threshold;
        return Verdict {
            action: if fresh { Action::Fresh } else { Action::Resume },
            reason: format!("no base yet: static {}k", fallback_threshold / 1000),
            saving: None,
        };
    };
    let n = s.calls.unwrap_or(DEFAULT_CALLS).max(1);
    let Some(record) = s.record else {
        // not built: a fresh start could not pay even with an empty record, so no record size or saving is claimed
        return Verdict {
            action: Action::Resume,
            saving: None,
            reason: format!(
                "fills {} base {} calls~{n}: cannot pay even with an empty record{}",
                fmt_k(s.fills),
                fmt_k(base),
                idle_note(cold)
            ),
        };
    };
    // s = (1 - RHO) * (fills - base) - record, in whole tokens
    let saving = (s.fills.saturating_sub(base) * RHO_PERCENT_KEPT / 100) as i64 - record as i64;
    let margin = if s.without_margin(fallback_threshold) {
        0
    } else {
        MARGIN
    };
    let pays = saving > 0 && (n as i128) * (saving as i128) >= margin as i128;
    // The record must cost at most half of the gross saving (`saving` is net of it): a start that barely pays,
    // with a record as large as what it saves, throws a conversation away for nothing.
    let covers = saving >= record as i64;
    let fresh = pays && covers;
    let idle = idle_note(cold);
    let why = if pays && !covers {
        ": the saving does not cover twice the record"
    } else {
        ""
    };
    Verdict {
        action: if fresh { Action::Fresh } else { Action::Resume },
        reason: format!(
            "fills {} base {} record {} calls~{n} save~{}{idle}{why}",
            fmt_k(s.fills),
            fmt_k(base),
            fmt_k(record),
            fmt_signed_k(saving.saturating_mul(n as i64))
        ),
        saving: Some(saving),
    }
}

const CONTINUATIONS: [&str; 11] = [
    "continue",
    "go on",
    "keep going",
    "yes",
    "ok",
    "okay",
    "go ahead",
    "proceed",
    "carry on",
    "please continue",
    "continue please",
];

/// Whether the owner's message explicitly asks to go on, after removing image markers.
pub fn is_continuation(prompt: &str) -> bool {
    let mut text = String::new();
    let mut rest = prompt;
    while let Some(at) = rest.find("[image:") {
        text.push_str(&rest[..at]);
        text.push(' ');
        match rest[at..].find(']') {
            Some(end) => rest = &rest[at + end + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    text.push_str(rest);
    let lower = text.trim().to_lowercase();
    let lower = lower.trim_end_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
    CONTINUATIONS.contains(&lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warm(fills: u64, calls: u64) -> Signals {
        Signals {
            fills,
            base: Some(13_000),
            record: Some(10_000),
            calls: Some(calls),
            idle_s: Some(60),
            ttl_s: CODEX_TTL_S,
            previous_ended_badly: false,
            continuation: false,
            fresh_last_turn: false,
        }
    }

    #[test]
    fn the_worked_examples_decide_as_the_proposal_says() {
        let v = decide(&warm(56_000, 5), 48_000);
        assert_eq!((v.action, v.saving), (Action::Fresh, Some(22_250)));
        assert!(
            v.reason.contains("calls~5") && v.reason.contains("save~111.2k") && v.reason.contains("(warm)"),
            "{}",
            v.reason
        );
        // f=30k, N=5, cold-or-warm: saves 12.75k - 10k = 2.75k, which does not cover the 10k record
        assert_eq!(decide(&warm(30_000, 5), 48_000).action, Action::Resume);
        assert_eq!(decide(&warm(60_000, 1), 160_000).action, Action::Resume);
        let cold = Signals {
            idle_s: Some(41 * 60),
            ..warm(30_000, 5)
        };
        let v = decide(&cold, 48_000);
        assert_eq!(
            (v.action, v.saving),
            (Action::Resume, Some(2_750)),
            "2.75k < the 10k record"
        );
        assert!(v.reason.contains("idle 41m (cold)"), "{}", v.reason);
        let cold = Signals {
            idle_s: Some(41 * 60),
            ..warm(56_000, 1)
        };
        let v = decide(&cold, 48_000);
        assert_eq!(v.action, Action::Fresh);
        assert!(v.reason.contains("idle 41m (cold)"), "{}", v.reason);
    }

    #[test]
    fn a_record_within_the_room_stays_fresh_by_the_same_rule() {
        // Ringo review: f 50k, B 13k, N 2, warm: half the gross saving (13,875) would leave 2 x 13,875 < 32k
        assert_eq!(record_room(50_000, 13_000, Some(2), false), 27_750 - 16_000);
        assert_eq!(
            record_room(50_000, 13_000, Some(5), false),
            13_875,
            "the margin binds less with more calls"
        );
        assert_eq!(record_room(50_000, 13_000, Some(2), true), 13_875, "cold: no margin");
        assert_eq!(
            record_room(30_000, 13_000, Some(1), false),
            0,
            "a start that only pays with no record gets none"
        );
        for (f, n, cold) in [
            (50_000, 2, false),
            (48_000, 5, false),
            (90_000, 1, false),
            (40_000, 2, true),
            (64_000, 3, false),
        ] {
            let room = record_room(f, 13_000, Some(n), cold);
            let lean = Signals {
                record: Some(0),
                calls: Some(n),
                idle_s: Some(if cold { 7_200 } else { 60 }),
                ..warm(f, n)
            };
            if decide(&lean, 48_000).action == Action::Fresh && room > 0 {
                let rich = Signals {
                    record: Some(room),
                    ..lean
                };
                assert_eq!(
                    decide(&rich, 48_000).action,
                    Action::Fresh,
                    "f {f} n {n} cold {cold} room {room}"
                );
            }
        }
    }

    #[test]
    fn the_saving_must_cover_twice_the_record() {
        // f=40k N=2 cold: 20.25k gross - 10k = 10.25k >= 10k (margin 0, cold) -> fresh
        let cold = |fills, calls| Signals {
            idle_s: Some(41 * 60),
            ..warm(fills, calls)
        };
        let v = decide(&cold(40_000, 2), 48_000);
        assert_eq!((v.action, v.saving), (Action::Fresh, Some(10_250)));
        assert!(!v.reason.contains("does not cover"), "{}", v.reason);
        // the same warm: 2 x 10.25k < 32k -> resume, for the old reason (the margin), not the new one
        let v = decide(&warm(40_000, 2), 48_000);
        assert_eq!(v.action, Action::Resume);
        assert!(!v.reason.contains("does not cover"), "{}", v.reason);
        // f=30k N=5 cold: the saving is positive and pays cold, but is 2.75k against a 10k record
        let v = decide(&cold(30_000, 5), 48_000);
        assert_eq!(v.action, Action::Resume);
        assert!(
            v.reason
                .contains("fills 30.0k base 13.0k record 10.0k calls~5 save~13.8k"),
            "{}",
            v.reason
        );
        assert!(
            v.reason.ends_with(": the saving does not cover twice the record"),
            "{}",
            v.reason
        );
        // exactly twice is enough; a byte less is not
        let at = |record| Signals {
            record: Some(record),
            ..cold(40_000, 1)
        };
        assert_eq!(decide(&at(10_125), 48_000).action, Action::Fresh); // 20_250 - 10_125 = 10_125
        assert_eq!(decide(&at(10_126), 48_000).action, Action::Resume);
        // an empty record always covers itself
        assert_eq!(
            decide(
                &Signals {
                    record: Some(0),
                    ..cold(40_000, 1)
                },
                48_000
            )
            .action,
            Action::Fresh
        );
    }

    #[test]
    fn a_saving_that_is_not_positive_never_starts_fresh() {
        let cold = Signals {
            idle_s: Some(99_999),
            ..warm(20_000, 40)
        };
        let v = decide(&cold, 48_000); // (7k * 3 / 4) - 10k < 0
        assert_eq!(v.action, Action::Resume);
        assert!(v.saving.unwrap() < 0);
        assert!(v.reason.contains("save~-"), "{}", v.reason);
        assert_eq!(
            decide(
                &Signals {
                    fills: 5_000,
                    ..warm(0, 5)
                },
                48_000
            )
            .action,
            Action::Resume
        ); // below the base
    }

    #[test]
    fn missing_calls_assume_the_default_and_idle_unknown_is_warm() {
        let s = Signals {
            calls: None,
            idle_s: None,
            ..warm(56_000, 5)
        };
        let v = decide(&s, 48_000);
        assert_eq!(v.action, Action::Fresh);
        assert!(
            v.reason.contains("calls~5") && !v.reason.contains("idle"),
            "{}",
            v.reason
        );
        assert_eq!(
            decide(
                &Signals {
                    calls: Some(0),
                    ..warm(60_000, 5)
                },
                160_000
            )
            .action,
            Action::Resume
        ); // 0 counts as 1
    }

    #[test]
    fn each_guard_resumes_with_its_reason() {
        let big = warm(120_000, 5);
        for (s, why) in [
            (
                Signals {
                    previous_ended_badly: true,
                    ..big.clone()
                },
                "guard: previous turn stopped or failed",
            ),
            (
                Signals {
                    continuation: true,
                    ..big.clone()
                },
                "guard: owner continues",
            ),
            (
                Signals {
                    fresh_last_turn: true,
                    ..big.clone()
                },
                "guard: fresh start last turn",
            ),
        ] {
            let v = decide(&s, 160_000);
            assert_eq!((v.action, v.reason.as_str(), v.saving), (Action::Resume, why, None));
        }
        assert_eq!(decide(&big, 160_000).action, Action::Fresh);
    }

    #[test]
    fn an_oversized_thread_runs_the_policy_even_for_an_explicit_continuation() {
        let s = Signals {
            continuation: true,
            base: None,
            record: Some(3_673),
            calls: None,
            idle_s: None,
            ..warm(285_324, 1)
        };
        assert_eq!(decide(&s, 160_000).action, Action::Fresh);
        assert_eq!(decide(&s, s.fills).action, Action::Resume);
    }

    #[test]
    fn oversized_threads_recover_after_a_large_failed_or_fresh_turn() {
        let s = Signals {
            previous_ended_badly: true,
            fresh_last_turn: true,
            continuation: true,
            ..warm(53_000, 1)
        };
        // At the threshold continuity wins; above it the per-call saving covers the record,
        // even though a single call falls short of the warm-cache margin.
        assert_eq!(decide(&s, 53_000).action, Action::Resume);
        assert_eq!(decide(&s, 52_999).action, Action::Fresh);
        let oversized_record = Signals {
            record: Some(16_000),
            ..s
        };
        assert_eq!(decide(&oversized_record, 52_999).action, Action::Resume);
    }

    #[test]
    fn an_unmeasured_base_falls_back_to_the_static_threshold() {
        let s = Signals {
            base: None,
            ..warm(50_000, 5)
        };
        let v = decide(&s, 48_000);
        assert_eq!(
            (v.action, v.reason.as_str()),
            (Action::Fresh, "no base yet: static 48k")
        );
        assert_eq!(
            decide(
                &Signals {
                    fills: 48_000,
                    ..s.clone()
                },
                48_000
            )
            .action,
            Action::Resume
        );
        assert_eq!(decide(&s, 64_000).reason, "no base yet: static 64k");
    }

    #[test]
    fn only_explicit_continuation_phrases_are_guarded() {
        for yes in [
            "continue",
            "Continue.",
            "  go on! ",
            "keep going",
            "yes",
            "OK",
            "okay",
            "go ahead",
            "proceed",
            "carry on",
            "please continue",
            "continue please",
            "[image:/tmp/a.png] [image:/tmp/b.png] yes",
        ] {
            assert!(is_continuation(yes), "{yes}");
        }
        for no in [
            "hello",
            "review this",
            "run the tests",
            "[image:/tmp/a.png] look",
            "fix the failing tests",
            "please continue with the parser rewrite",
            "what does this do?",
            "[image:/tmp/a.png] what is this picture",
        ] {
            assert!(!is_continuation(no), "{no}");
        }
    }

    #[test]
    fn compaction_reads_the_windows_claude_offers_and_refuses_others() {
        for (text, want) in [
            ("adaptive", Compaction::Adaptive),
            (" Auto ", Compaction::Adaptive),
            ("off", Compaction::Off),
            ("200k", Compaction::Window(200_000)),
            ("400K", Compaction::Window(400_000)),
            ("1m", Compaction::Window(1_000_000)),
            ("1M", Compaction::Window(1_000_000)),
            ("1000k", Compaction::Window(1_000_000)),
            ("350k", Compaction::Window(350_000)),
            ("350007", Compaction::Window(350_007)),
            ("600000", Compaction::Window(600_000)),
            ("500", Compaction::Window(500_000)),
        ] {
            assert_eq!(Compaction::parse(text), Ok(want), "{text}");
        }
        for bad in [
            "150k",
            "2m",
            "1.5m",
            "0",
            "",
            "big",
            "1100k",
            "199999",
            "18446744073709551615k",
            "18446744073709551615m",
        ] {
            let err = Compaction::parse(bad).unwrap_err();
            assert!(err.contains("200k, 400k, 600k, 800k, 1m"), "{bad}: {err}");
        }
        assert_eq!(
            Compaction::WINDOWS.map(|w| Compaction::Window(w).name()),
            ["200k", "400k", "600k", "800k", "1m"]
        );
        assert_eq!(Compaction::Window(350_000).name(), "350k");
        let exact = Compaction::Window(350_007);
        assert_eq!(Compaction::parse(&exact.name()), Ok(exact));
        // the standard window gives the static default exactly
        assert_eq!(Compaction::handoff_at(200_000), crate::HANDOFF_AT);
        assert_eq!(Compaction::handoff_at(350_007), 280_005);
        assert_eq!(Compaction::handoff_at(1_000_000), 800_000);
    }

    #[test]
    fn the_variable_names_a_mode_and_a_bad_value_is_reported() {
        assert_eq!(Mode::parse(None), (Mode::Adaptive, None));
        assert_eq!(Mode::parse(Some("static")), (Mode::Static, None));
        assert_eq!(Mode::parse(Some(" adaptive ")), (Mode::Adaptive, None));
        assert_eq!(Mode::parse(Some("off")), (Mode::Off, None));
        assert_eq!(
            Mode::parse(Some("sometimes")),
            (Mode::Adaptive, Some("sometimes".into()))
        );
    }

    #[test]
    fn idle_compaction_triggers_when_cache_is_cold_even_before_base_is_measured() {
        let cold_unmeasured = Signals {
            base: None,
            idle_s: Some(45 * 60),
            ..warm(36_000, 2)
        };
        let v = decide(&cold_unmeasured, 160_000);
        assert_eq!(v.action, Action::Fresh);
        assert!(v.reason.contains("idle compaction"), "{}", v.reason);
        let warm_unmeasured = Signals {
            base: None,
            idle_s: Some(60),
            ..warm(36_000, 2)
        };
        assert_eq!(decide(&warm_unmeasured, 160_000).action, Action::Resume);
    }

    #[test]
    fn the_record_is_needed_only_when_the_cost_model_could_say_fresh() {
        assert!(
            !could_start_fresh(60_000, None, Some(5), false),
            "no base: the size test, no record needed"
        );
        assert!(
            !could_start_fresh(13_000, Some(13_000), Some(50), true),
            "nothing to save"
        );
        assert!(
            !could_start_fresh(20_000, Some(13_000), Some(5), false),
            "5 x 5.25k < 32k even with no record"
        );
        assert!(
            could_start_fresh(20_000, Some(13_000), Some(5), true),
            "cold: any positive saving"
        );
        assert!(
            could_start_fresh(56_000, Some(13_000), None, false),
            "the default 5 calls"
        );
    }

    #[test]
    fn an_unbuilt_record_claims_no_size_or_saving() {
        let s = Signals {
            fills: 30_000,
            base: Some(13_000),
            record: None,
            calls: Some(1),
            idle_s: Some(60),
            ttl_s: CODEX_TTL_S,
            previous_ended_badly: false,
            continuation: false,
            fresh_last_turn: false,
        };
        let v = decide(&s, 48_000);
        assert_eq!((v.action, v.saving), (Action::Resume, None));
        assert!(
            v.reason.contains("cannot pay even with an empty record") && !v.reason.contains("record 0"),
            "{}",
            v.reason
        );
    }
}

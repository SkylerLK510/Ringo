//! Groundwork for sticky tool-shape retention (`RINGO_STICKY_TOOLS=0|lean|all`, default `0`).
//!
//! Not in effect yet: a turn's tools never depend on this, and no turn records a sample, as one turn alone cannot tell
//! what another tool shape would have cost. Whatever comes of it, a turn that may not edit is always denied the tools
//! that do.
//!
//! Switching tool declarations (e.g., dropping or adding MCP / edit tools between adjacent turns
//! on the same resumed conversation) invalidates the provider's prompt-cache prefix. When enabled,
//! `StickyState` tracks the observed prefix-base delta (`Delta B_obs`) on small turns
//! (`sent_bytes <= 2_000`) and applies a break-even gate (`H_GATE = 20`) to decide whether
//! keeping the current tool shape avoids a larger cache-bust penalty.
//!
//! Fail-closed: if `Delta B_obs` is `None` or `<= 0`, or any invalidation event fires, sticky
//! retention is cleared and the turn falls back to its normal tool shape.

use std::collections::VecDeque;

/// Break-even horizon (number of subsequent calls over which the extra per-call tool-schema
/// cost `Delta B_obs` is weighed against busting the carried cached prefix).
pub const H_GATE: u64 = 20;

/// Maximum `sent_bytes` for a turn to qualify as a clean `Delta B_obs` measurement.
pub const MAX_OBS_SENT_BYTES: usize = 2_000;

/// Ring-buffer capacity for observed signed `Delta B_obs` samples.
pub const OBS_RING_CAP: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StickyMode {
    #[default]
    Off,
    Lean,
    All,
}

impl StickyMode {
    /// Parses `RINGO_STICKY_TOOLS=0|lean|all` (default: `Off`).
    pub fn from_env() -> Self {
        Self::parse(std::env::var("RINGO_STICKY_TOOLS").ok().as_deref())
    }

    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("lean") => Self::Lean,
            Some("all" | "1" | "true" | "on") => Self::All,
            _ => Self::Off,
        }
    }

    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidationReason {
    ReadModeConnectors,
    ConnectPause,
    WebAccessFlip,
    Clear,
    Compact,
    Handoff,
    ColdIdle,
    ClockJump,
    McpSetChanged,
    ModelChanged,
    CliVersionChanged,
    SkillsChanged,
}

/// Per-agent in-memory sticky tool-shape state (`#[serde(skip)]` on `Session`).
#[derive(Clone, Debug, Default)]
pub struct StickyState {
    pub active_tool_shape: Option<String>,
    pub mcp_set_hash: Option<String>,
    pub model: Option<String>,
    pub cli_version: Option<String>,
    pub skills_hash: Option<String>,
    pub web_access: Option<bool>,
    pub connectors_paused: bool,
    /// Signed `Delta B_obs` ring buffer (max [`OBS_RING_CAP`] entries).
    delta_b_samples: VecDeque<i64>,
    pub last_invalidation: Option<InvalidationReason>,
}

impl StickyState {
    /// Records an observed signed `Delta B_obs` sample when the turn's user message was small
    /// (`sent_bytes <= MAX_OBS_SENT_BYTES`) so prompt variance does not pollute the delta.
    pub fn record_delta_b(&mut self, delta_b: i64, sent_bytes: usize) {
        if sent_bytes > MAX_OBS_SENT_BYTES {
            return;
        }
        if self.delta_b_samples.len() >= OBS_RING_CAP {
            self.delta_b_samples.pop_front();
        }
        self.delta_b_samples.push_back(delta_b);
    }

    /// Conservative upper-quartile (`p75`, falling back to `max` for small samples) estimate of
    /// `Delta B_obs`. Returns `None` when no samples exist or the estimate is non-positive
    /// (fail-closed).
    pub fn delta_b_estimate(&self) -> Option<i64> {
        if self.delta_b_samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<i64> = self.delta_b_samples.iter().copied().collect();
        sorted.sort_unstable();
        let idx = ((sorted.len().saturating_mul(3)).div_ceil(4)).saturating_sub(1);
        let est = sorted[idx.min(sorted.len() - 1)];
        (est > 0).then_some(est)
    }

    /// Break-even gate: returns `true` only when `mode` is enabled, an active tool shape exists,
    /// `delta_b_obs` is strictly positive (fail-closed on `None`/`<= 0`), and the carried cached
    /// prefix exceeds `H_GATE * delta_b_obs`.
    pub fn should_keep_sticky(&self, mode: StickyMode, carried_tokens: u64) -> bool {
        if !mode.is_enabled() || self.active_tool_shape.is_none() || self.connectors_paused {
            return false;
        }
        let Some(delta_b) = self.delta_b_estimate() else {
            return false;
        };
        if delta_b <= 0 {
            return false;
        }
        let threshold = H_GATE.saturating_mul(delta_b as u64);
        carried_tokens > threshold
    }

    /// Hard-clears the sticky tool shape and records why.
    pub fn invalidate(&mut self, reason: InvalidationReason) {
        self.active_tool_shape = None;
        self.last_invalidation = Some(reason);
    }

    /// Checks all session-level invariants and invalidates if any changed.
    /// Always updates all tracked state fields even when an invariant trips so subsequent turns do not
    /// spuriously re-invalidate on stale state.
    #[allow(clippy::too_many_arguments)]
    pub fn check_invariants(
        &mut self,
        is_claude_read_with_connectors: bool,
        connectors_paused: bool,
        web_access: bool,
        clock_jump: bool,
        cold_idle: bool,
        mcp_set_hash: Option<&str>,
        model: Option<&str>,
        cli_version: Option<&str>,
        skills_hash: Option<&str>,
    ) {
        let mut first_reason: Option<InvalidationReason> = None;
        let mut trip = |reason: InvalidationReason| {
            if first_reason.is_none() {
                first_reason = Some(reason);
            }
        };

        if is_claude_read_with_connectors {
            trip(InvalidationReason::ReadModeConnectors);
        }
        self.connectors_paused = connectors_paused;
        if connectors_paused {
            trip(InvalidationReason::ConnectPause);
        }
        if let Some(prev_web) = self.web_access
            && prev_web != web_access
        {
            trip(InvalidationReason::WebAccessFlip);
        }
        self.web_access = Some(web_access);
        if clock_jump {
            trip(InvalidationReason::ClockJump);
        }
        if cold_idle {
            trip(InvalidationReason::ColdIdle);
        }
        if self.mcp_set_hash.as_deref() != mcp_set_hash {
            self.mcp_set_hash = mcp_set_hash.map(str::to_string);
            trip(InvalidationReason::McpSetChanged);
        }
        if let Some(m) = model {
            if self.model.as_deref().is_some_and(|prev| prev != m) {
                trip(InvalidationReason::ModelChanged);
            }
            self.model = Some(m.to_string());
        }
        if let Some(v) = cli_version {
            if self.cli_version.as_deref().is_some_and(|prev| prev != v) {
                trip(InvalidationReason::CliVersionChanged);
            }
            self.cli_version = Some(v.to_string());
        }
        if self.skills_hash.as_deref() != skills_hash {
            self.skills_hash = skills_hash.map(str::to_string);
            trip(InvalidationReason::SkillsChanged);
        }

        if let Some(reason) = first_reason {
            self.invalidate(reason);
        }
    }
}

/// Deterministic short SHA-256 hex digest of a sorted set of MCP server names (or `"none"`).
pub fn hash_mcp_set<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut sorted: Vec<&str> = names.into_iter().filter(|s| !s.is_empty()).collect();
    if sorted.is_empty() {
        return "none".to_string();
    }
    sorted.sort_unstable();
    sorted.dedup();
    let joined = sorted.join("\n");
    let hex = crate::rt::sha256_hex(joined.as_bytes());
    hex[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticky_mode_defaults_off() {
        assert_eq!(StickyMode::parse(None), StickyMode::Off);
        assert_eq!(StickyMode::parse(Some("0")), StickyMode::Off);
        assert_eq!(StickyMode::parse(Some("lean")), StickyMode::Lean);
        assert_eq!(StickyMode::parse(Some("all")), StickyMode::All);
    }

    #[test]
    fn delta_b_ring_buffer_filters_large_turns_and_fails_closed() {
        let mut st = StickyState {
            active_tool_shape: Some("full".into()),
            ..Default::default()
        };
        assert_eq!(st.delta_b_estimate(), None);
        assert!(!st.should_keep_sticky(StickyMode::All, 200_000));

        // Ignored because sent_bytes > 2_000.
        st.record_delta_b(1_500, 2_500);
        assert_eq!(st.delta_b_estimate(), None);

        // Non-positive delta fails closed.
        st.record_delta_b(-200, 500);
        st.record_delta_b(0, 500);
        assert_eq!(st.delta_b_estimate(), None);
        assert!(!st.should_keep_sticky(StickyMode::All, 200_000));

        // Positive samples populate p75 and gate against H_GATE * delta_b.
        for v in [1_000, 1_200, 1_400, 1_600, 1_800, 2_000] {
            st.record_delta_b(v, 400);
        }
        // Last 5 kept: [1200, 1400, 1600, 1800, 2000] -> p75 index = ceil(15/4)-1 = 3 -> 1800.
        assert_eq!(st.delta_b_estimate(), Some(1_800));
        assert!(!st.should_keep_sticky(StickyMode::All, H_GATE * 1_800));
        assert!(st.should_keep_sticky(StickyMode::All, H_GATE * 1_800 + 1));
        assert!(!st.should_keep_sticky(StickyMode::Off, H_GATE * 1_800 + 1));
    }

    #[test]
    fn invariants_invalidate_on_every_specified_trigger() {
        let mut st = StickyState {
            active_tool_shape: Some("full".into()),
            web_access: Some(false),
            mcp_set_hash: Some("abc".into()),
            model: Some("claude-sonnet".into()),
            cli_version: Some("2.1.0".into()),
            skills_hash: Some("sk1".into()),
            ..Default::default()
        };
        st.check_invariants(
            true,
            false,
            false,
            false,
            false,
            Some("abc"),
            Some("claude-sonnet"),
            Some("2.1.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::ReadModeConnectors));
        assert!(st.active_tool_shape.is_none());

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            true,
            false,
            false,
            false,
            Some("abc"),
            Some("claude-sonnet"),
            Some("2.1.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::ConnectPause));

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            false,
            true,
            false,
            false,
            Some("abc"),
            Some("claude-sonnet"),
            Some("2.1.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::WebAccessFlip));

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            false,
            true,
            true,
            false,
            Some("abc"),
            Some("claude-sonnet"),
            Some("2.1.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::ClockJump));

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            false,
            true,
            false,
            true,
            Some("abc"),
            Some("claude-sonnet"),
            Some("2.1.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::ColdIdle));

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            false,
            true,
            false,
            false,
            Some("def"),
            Some("claude-sonnet"),
            Some("2.1.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::McpSetChanged));

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            false,
            true,
            false,
            false,
            Some("def"),
            Some("claude-opus"),
            Some("2.1.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::ModelChanged));

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            false,
            true,
            false,
            false,
            Some("def"),
            Some("claude-opus"),
            Some("2.2.0"),
            Some("sk1"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::CliVersionChanged));

        st.active_tool_shape = Some("full".into());
        st.check_invariants(
            false,
            false,
            true,
            false,
            false,
            Some("def"),
            Some("claude-opus"),
            Some("2.2.0"),
            Some("sk2"),
        );
        assert_eq!(st.last_invalidation, Some(InvalidationReason::SkillsChanged));
    }

    #[test]
    fn hash_mcp_set_is_order_independent() {
        assert_eq!(hash_mcp_set(std::iter::empty::<&str>()), "none");
        assert_eq!(hash_mcp_set(["b", "a", "a"]), hash_mcp_set(["a", "b"]));
    }
}

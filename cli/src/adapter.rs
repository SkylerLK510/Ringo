//! Unified adapter protocol and capability contract (OCP + LSP + ISP).
//!
//! Previously, adapter-specific behavior (cache TTL, pricing model, adaptive compaction eligibility,
//! Ask-mode permission support, effort clamping, connector notes, warm-pool eligibility, tracing
//! surface metadata, and login hints) was scattered across dozens of `match spec.adapter` switches
//! and agent-name special cases.
//!
//! Centralizing these contracts behind [`AdapterProtocol`] and [`AdapterCapabilities`] makes every
//! [`Adapter`] variant cleanly substitutable (LSP) and keeps call sites closed to modification when
//! a new adapter is added (OCP).

use crate::{Adapter, Mode, context_policy, routing::UsageCoverage};

/// Added to a Claude turn that reaches a connector.
pub(crate) const CLAUDE_CONNECTOR_NOTE: &str = "\n\n(Ringo: this reaches a connector. Load only the tools it needs (ToolSearch with \
    max_results 5 or fewer: each loaded tool is re-read by every later call), and ask for only what answers it, filtered \
    on the service's side: the owner's own items unless the message says otherwise, only the dates and fields needed.)";

/// Added to a Codex turn that reaches a connector, whose connectors come as apps rather than tools to search for.
pub(crate) const CODEX_CONNECTOR_NOTE: &str = "\n\n(Ringo: this reaches a connector. Ask for only what answers it, filtered on the \
    service's side: the owner's own items unless the message says otherwise, only the dates and fields needed.)";

/// Declarative capability flags for an [`Adapter`].
///
/// Callers query capabilities instead of switching on concrete [`Adapter`] variants or hardcoding
/// agent names, preserving both Open/Closed and Liskov Substitution principles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdapterCapabilities {
    /// Whether the adapter supports a verified read-only mode (`"read": true` in `agents.json`).
    pub supports_read_only: bool,
    /// Whether the adapter accepts standing specialist instruction files (`"instructions"`).
    pub supports_instructions: bool,
    /// Whether the adapter supports Claude Code-style `"skills": true`.
    pub supports_skills: bool,
    /// Whether the adapter can interactively prompt for tool approval in [`Mode::Ask`].
    pub supports_ask_mode: bool,
    /// Whether Ringo's adaptive/idle compaction policy applies to this adapter.
    pub supports_adaptive_compaction: bool,
    /// Whether the adapter supports pre-warmed subprocess pooling.
    pub supports_warm_pool: bool,
    /// Whether the adapter supports inline image attachments in prompts.
    pub supports_images: bool,
    /// Whether the adapter reports plan/subscription usage limits.
    pub supports_plan_limits: bool,
    /// Whether first-run setup and `ringo doctor` probe built-in agents of this adapter by default.
    pub set_up_by_default: bool,
    /// Whether idle/recycled sessions support session-id reset recycling.
    pub supports_session_reset_recycle: bool,
    /// Whether the adapter emits its own per-round live trace spans (otherwise `Session` records a turn-level span).
    pub emits_live_trace_spans: bool,
    /// Whether epoch brief context is enabled by default for this adapter.
    pub default_epoch_brief: bool,
    /// Whether the adapter provides native local tools even without context MCP enabled.
    pub native_tools_without_mcp: bool,
    /// Whether the adapter supports peer handoff with verifiable subscription sign-in.
    pub supports_verifiable_subscription_handoff: bool,
}

/// Polymorphic behavioral contract implemented by every [`Adapter`] backend.
pub trait AdapterProtocol: Send + Sync {
    /// The canonical enum variant for this protocol.
    fn kind(&self) -> Adapter;

    /// Canonical lowercase identifier (`"codex"`, `"claude"`, `"agy"`, `"local"`, `"plain"`).
    fn id(&self) -> &'static str;

    /// Human-readable adapter label used in TUI info screens.
    fn display_kind(&self) -> &'static str {
        self.id()
    }

    /// Declarative capability matrix for this adapter.
    fn capabilities(&self) -> AdapterCapabilities;

    /// Prompt-cache lifetime in seconds used by adaptive compaction and cache-warmth calculations,
    /// or `None` when unknown/unsupported for this adapter.
    fn cache_ttl_s(&self) -> Option<u64> {
        None
    }

    /// Token pricing model used for cost-aware compaction decisions, or `None` when unknown.
    fn price_model(&self) -> Option<context_policy::Price> {
        None
    }

    /// Provider family identifier used for cross-family review guardrails (`"openai"`, `"anthropic"`, `"google"`, `"local"`).
    fn provider_family(&self) -> Option<&'static str> {
        None
    }

    /// Canonical review backend identifier for cross-family guardrail selection.
    fn review_backend_id(&self) -> Option<&'static str> {
        None
    }

    /// Telemetry `(surface, billing)` pair recorded on usage ledger rows.
    fn surface_and_billing(&self) -> (&'static str, &'static str);

    /// Observation mode reported by `turnrun` (`"live"`, `"post_turn"`, or `"none"`).
    fn observation_mode(&self) -> &'static str;

    /// Routing usage-coverage classification for this adapter.
    fn usage_coverage(&self) -> UsageCoverage {
        UsageCoverage::Partial
    }

    /// Maps a requested reasoning effort tier (`"low"`, `"xhigh"`, etc.) to the effort value this
    /// adapter accepts.
    fn map_effort(&self, effort: Option<&'static str>) -> Option<&'static str> {
        effort
    }

    /// Whether connectors can be attached for this adapter in `mode`.
    fn connectors_enabled(&self, _mode: Mode) -> bool {
        false
    }

    /// Connector guidance appended to the prompt when connectors are active in `mode`.
    fn connector_note(&self, _mode: Mode) -> Option<&'static str> {
        None
    }

    /// Short CLI login command hint (e.g. `"codex login"`), if applicable.
    fn login_hint(&self) -> Option<&'static str> {
        None
    }

    /// Doctor-formatted login hint (including `ringo setup` fallback), if applicable.
    fn doctor_login_hint(&self) -> Option<&'static str> {
        None
    }

    /// Routing-formatted login hint, if applicable.
    fn routing_login_hint(&self) -> Option<&'static str> {
        None
    }

    /// Subcommand arguments used to probe sign-in status, if the CLI supports one.
    fn sign_in_status_args(&self) -> Option<&'static [&'static str]> {
        None
    }

    /// Validates an `agents.json` specification against this adapter's declared capabilities.
    fn validate_spec(&self, name: &str, read: bool, has_instructions: bool, skills: bool) -> Result<(), String> {
        let caps = self.capabilities();
        if read && !caps.supports_read_only {
            return Err(format!(
                "{name}: Ringo cannot verify a read-only mode for such an agent, so \"read\" must be false"
            ));
        }
        if has_instructions && !caps.supports_instructions {
            return Err(format!(
                "{name}: \"instructions\" go to a claude or codex agent; Ringo has no place to give them to another"
            ));
        }
        if skills && !caps.supports_skills {
            return Err(format!(
                "{name}: \"skills\" are Claude Code's, so its adapter must be claude"
            ));
        }
        Ok(())
    }

    /// Returns a clear user-facing error if this adapter cannot run in [`Mode::Ask`].
    fn ask_mode_error(&self, agent_name: &str) -> Option<String> {
        if self.capabilities().supports_ask_mode {
            return None;
        }
        let mut chars = agent_name.chars();
        let display = match chars.next() {
            Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            None => agent_name.to_string(),
        };
        Some(format!(
            "{display} has no way to ask before it acts, so it does not run in ask mode. Switch to auto mode for @{agent_name}!, or choose another agent."
        ))
    }
}

/// Protocol implementation for OpenAI Codex CLI (`codex exec --json`).
pub struct CodexAdapter;

impl AdapterProtocol for CodexAdapter {
    fn kind(&self) -> Adapter {
        Adapter::Codex
    }

    fn id(&self) -> &'static str {
        "codex"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            supports_read_only: true,
            supports_instructions: true,
            supports_skills: false,
            supports_ask_mode: true,
            supports_adaptive_compaction: true,
            supports_warm_pool: true,
            supports_images: true,
            supports_plan_limits: true,
            set_up_by_default: true,
            supports_session_reset_recycle: false,
            emits_live_trace_spans: false,
            default_epoch_brief: false,
            native_tools_without_mcp: false,
            supports_verifiable_subscription_handoff: true,
        }
    }

    fn cache_ttl_s(&self) -> Option<u64> {
        Some(context_policy::CODEX_TTL_S)
    }

    fn price_model(&self) -> Option<context_policy::Price> {
        Some(context_policy::Price::CODEX)
    }

    fn provider_family(&self) -> Option<&'static str> {
        Some("openai")
    }

    fn review_backend_id(&self) -> Option<&'static str> {
        Some("codex-chatgpt")
    }

    fn surface_and_billing(&self) -> (&'static str, &'static str) {
        ("cli:codex", "subscription")
    }

    fn observation_mode(&self) -> &'static str {
        "post_turn"
    }

    fn connectors_enabled(&self, _mode: Mode) -> bool {
        true
    }

    fn connector_note(&self, _mode: Mode) -> Option<&'static str> {
        Some(CODEX_CONNECTOR_NOTE)
    }

    fn login_hint(&self) -> Option<&'static str> {
        Some("codex login")
    }

    fn doctor_login_hint(&self) -> Option<&'static str> {
        Some("codex login  (or run `ringo setup` / `/setup`)")
    }

    fn routing_login_hint(&self) -> Option<&'static str> {
        Some("run `codex login` with your ChatGPT account")
    }

    fn sign_in_status_args(&self) -> Option<&'static [&'static str]> {
        Some(&["login", "status"])
    }

    fn map_effort(&self, effort: Option<&'static str>) -> Option<&'static str> {
        match effort {
            Some("max") => Some("xhigh"), // Claude's own word
            other => other,
        }
    }
}

/// Protocol implementation for Anthropic Claude Code (`claude -p --output-format stream-json`).
pub struct ClaudeAdapter;

impl AdapterProtocol for ClaudeAdapter {
    fn kind(&self) -> Adapter {
        Adapter::Claude
    }

    fn map_effort(&self, effort: Option<&'static str>) -> Option<&'static str> {
        match effort {
            Some("ultra" | "persistent") => Some("max"), // Codex's own words
            other => other,
        }
    }

    fn id(&self) -> &'static str {
        "claude"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            supports_read_only: true,
            supports_instructions: true,
            supports_skills: true,
            supports_ask_mode: true,
            supports_adaptive_compaction: true,
            supports_warm_pool: true,
            supports_images: true,
            supports_plan_limits: true,
            set_up_by_default: true,
            supports_session_reset_recycle: true,
            emits_live_trace_spans: false,
            default_epoch_brief: false,
            native_tools_without_mcp: false,
            supports_verifiable_subscription_handoff: true,
        }
    }

    fn cache_ttl_s(&self) -> Option<u64> {
        let ttl = std::env::var("CLAUDE_CODE_PROMPT_CACHE_TTL").ok();
        let force_5m = std::env::var("FORCE_PROMPT_CACHING_5M").ok();
        Some(context_policy::claude_ttl_s(ttl.as_deref(), force_5m.as_deref()))
    }

    fn price_model(&self) -> Option<context_policy::Price> {
        Some(context_policy::Price::claude(
            self.cache_ttl_s().unwrap_or(context_policy::CLAUDE_TTL_S),
        ))
    }

    fn provider_family(&self) -> Option<&'static str> {
        Some("anthropic")
    }

    fn review_backend_id(&self) -> Option<&'static str> {
        Some("claude-code")
    }

    fn surface_and_billing(&self) -> (&'static str, &'static str) {
        ("cli:claude", "subscription")
    }

    fn observation_mode(&self) -> &'static str {
        "live"
    }

    fn connectors_enabled(&self, mode: Mode) -> bool {
        mode != Mode::Read
    }

    fn connector_note(&self, mode: Mode) -> Option<&'static str> {
        (mode != Mode::Read).then_some(CLAUDE_CONNECTOR_NOTE)
    }

    fn login_hint(&self) -> Option<&'static str> {
        Some("claude auth login")
    }

    fn doctor_login_hint(&self) -> Option<&'static str> {
        Some("claude auth login  (or run `ringo setup` / `/setup`)")
    }

    fn routing_login_hint(&self) -> Option<&'static str> {
        Some("run `claude auth login` with your claude.ai account")
    }

    fn sign_in_status_args(&self) -> Option<&'static [&'static str]> {
        Some(&["auth", "status", "--json"])
    }
}

/// Protocol implementation for Google Antigravity CLI (`agy`).
pub struct AgyAdapter;

impl AdapterProtocol for AgyAdapter {
    fn kind(&self) -> Adapter {
        Adapter::Agy
    }

    fn id(&self) -> &'static str {
        "agy"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            supports_read_only: true,
            supports_instructions: false,
            supports_skills: false,
            supports_ask_mode: true,
            supports_adaptive_compaction: false,
            supports_warm_pool: false,
            supports_images: false,
            supports_plan_limits: false,
            set_up_by_default: true,
            supports_session_reset_recycle: false,
            emits_live_trace_spans: false,
            default_epoch_brief: false,
            native_tools_without_mcp: false,
            supports_verifiable_subscription_handoff: false,
        }
    }

    fn provider_family(&self) -> Option<&'static str> {
        Some("google")
    }

    fn surface_and_billing(&self) -> (&'static str, &'static str) {
        ("cli:agy", "subscription")
    }

    fn observation_mode(&self) -> &'static str {
        "post_turn"
    }

    fn map_effort(&self, effort: Option<&'static str>) -> Option<&'static str> {
        match effort {
            Some("xhigh" | "max" | "ultra" | "persistent") => Some("high"),
            other => other,
        }
    }
}

/// Protocol implementation for Ringo's native local OpenAI-compatible worker (`ringo local-worker`).
pub struct LocalAdapter;

impl AdapterProtocol for LocalAdapter {
    fn kind(&self) -> Adapter {
        Adapter::Local
    }

    fn id(&self) -> &'static str {
        "local"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            supports_read_only: true,
            supports_instructions: false,
            supports_skills: false,
            supports_ask_mode: true,
            supports_adaptive_compaction: true,
            supports_warm_pool: false,
            supports_images: false,
            supports_plan_limits: false,
            set_up_by_default: false,
            supports_session_reset_recycle: false,
            emits_live_trace_spans: true,
            default_epoch_brief: true,
            native_tools_without_mcp: true,
            supports_verifiable_subscription_handoff: false,
        }
    }

    fn cache_ttl_s(&self) -> Option<u64> {
        Some(context_policy::LOCAL_TTL_S)
    }

    fn price_model(&self) -> Option<context_policy::Price> {
        Some(context_policy::Price::TOKENS)
    }

    fn provider_family(&self) -> Option<&'static str> {
        Some("local")
    }

    fn surface_and_billing(&self) -> (&'static str, &'static str) {
        ("local:openai", "local")
    }

    fn observation_mode(&self) -> &'static str {
        "post_turn"
    }
}

/// Protocol implementation for Agent Client Protocol agents.
pub struct AcpAdapter;

impl AdapterProtocol for AcpAdapter {
    fn kind(&self) -> Adapter {
        Adapter::Acp
    }

    fn id(&self) -> &'static str {
        "acp"
    }

    fn display_kind(&self) -> &'static str {
        "an ACP agent"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            supports_read_only: false,
            supports_instructions: false,
            supports_skills: false,
            supports_ask_mode: true,
            supports_adaptive_compaction: false,
            supports_warm_pool: false,
            supports_images: false,
            supports_plan_limits: false,
            set_up_by_default: false,
            supports_session_reset_recycle: false,
            emits_live_trace_spans: false,
            default_epoch_brief: false,
            native_tools_without_mcp: false,
            supports_verifiable_subscription_handoff: false,
        }
    }

    fn surface_and_billing(&self) -> (&'static str, &'static str) {
        ("acp", "unknown")
    }

    fn observation_mode(&self) -> &'static str {
        "live"
    }

    fn usage_coverage(&self) -> UsageCoverage {
        UsageCoverage::Unknown
    }

    fn map_effort(&self, _effort: Option<&'static str>) -> Option<&'static str> {
        None
    }
}

/// Protocol implementation for Grok Build (`grok agent stdio`), which speaks the Agent Client Protocol.
pub struct GrokAdapter;

impl AdapterProtocol for GrokAdapter {
    fn kind(&self) -> Adapter {
        Adapter::Grok
    }

    fn id(&self) -> &'static str {
        "grok"
    }

    fn display_kind(&self) -> &'static str {
        "Grok Build"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            set_up_by_default: true,
            ..AcpAdapter.capabilities()
        }
    }

    fn provider_family(&self) -> Option<&'static str> {
        Some("xai")
    }

    fn surface_and_billing(&self) -> (&'static str, &'static str) {
        ("cli:grok", "subscription")
    }

    fn observation_mode(&self) -> &'static str {
        "live"
    }

    /// The most it has is `max`, and few of its models take that: a turn steps down to what the model does take
    /// (`parse::Grok`).
    fn map_effort(&self, effort: Option<&'static str>) -> Option<&'static str> {
        match effort {
            Some("ultra" | "persistent") => Some("max"),
            other => other,
        }
    }

    fn login_hint(&self) -> Option<&'static str> {
        Some("grok login")
    }
}

/// Protocol implementation for plain subprocess agents: a program of the owner's with a command line of its own.
pub struct PlainAdapter;

impl AdapterProtocol for PlainAdapter {
    fn kind(&self) -> Adapter {
        Adapter::Plain
    }

    fn id(&self) -> &'static str {
        "plain"
    }

    fn display_kind(&self) -> &'static str {
        "a program of its own"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            supports_read_only: false,
            supports_instructions: false,
            supports_skills: false,
            supports_ask_mode: false,
            supports_adaptive_compaction: false,
            supports_warm_pool: false,
            supports_images: false,
            supports_plan_limits: false,
            set_up_by_default: true,
            supports_session_reset_recycle: false,
            emits_live_trace_spans: false,
            default_epoch_brief: false,
            native_tools_without_mcp: false,
            supports_verifiable_subscription_handoff: false,
        }
    }

    fn surface_and_billing(&self) -> (&'static str, &'static str) {
        ("plain", "unknown")
    }

    fn observation_mode(&self) -> &'static str {
        "none"
    }

    fn usage_coverage(&self) -> UsageCoverage {
        UsageCoverage::Unknown
    }

    fn map_effort(&self, _effort: Option<&'static str>) -> Option<&'static str> {
        None
    }
}

static CODEX_ADAPTER: CodexAdapter = CodexAdapter;
static CLAUDE_ADAPTER: ClaudeAdapter = ClaudeAdapter;
static AGY_ADAPTER: AgyAdapter = AgyAdapter;
static LOCAL_ADAPTER: LocalAdapter = LocalAdapter;
static PLAIN_ADAPTER: PlainAdapter = PlainAdapter;
static ACP_ADAPTER: AcpAdapter = AcpAdapter;
static GROK_ADAPTER: GrokAdapter = GrokAdapter;

impl Adapter {
    /// All built-in adapter variants in canonical order.
    pub const ALL: [Adapter; 7] = [
        Adapter::Codex,
        Adapter::Claude,
        Adapter::Agy,
        Adapter::Local,
        Adapter::Plain,
        Adapter::Acp,
        Adapter::Grok,
    ];

    /// Parses an adapter name from `agents.json`.
    pub fn from_name(name: &str) -> Option<Adapter> {
        match name {
            "codex" => Some(Adapter::Codex),
            "claude" => Some(Adapter::Claude),
            "agy" => Some(Adapter::Agy),
            "local" => Some(Adapter::Local),
            "plain" => Some(Adapter::Plain),
            "acp" => Some(Adapter::Acp),
            "grok" => Some(Adapter::Grok),
            _ => None,
        }
    }

    /// Returns the static [`AdapterProtocol`] implementation for this adapter.
    pub fn protocol(self) -> &'static dyn AdapterProtocol {
        match self {
            Adapter::Codex => &CODEX_ADAPTER,
            Adapter::Claude => &CLAUDE_ADAPTER,
            Adapter::Agy => &AGY_ADAPTER,
            Adapter::Local => &LOCAL_ADAPTER,
            Adapter::Plain => &PLAIN_ADAPTER,
            Adapter::Acp => &ACP_ADAPTER,
            Adapter::Grok => &GROK_ADAPTER,
        }
    }

    /// The variable that tells the adapter's program which folder its sign-in is in.
    pub fn account_variable(self) -> Option<&'static str> {
        match self {
            Adapter::Claude => Some("CLAUDE_CONFIG_DIR"),
            Adapter::Codex => Some("CODEX_HOME"),
            _ => None,
        }
    }

    /// Convenience accessor for this adapter's capability flags.
    pub fn capabilities(self) -> AdapterCapabilities {
        self.protocol().capabilities()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tier;

    /// Liskov Substitution Principle contract: every adapter variant must be substitutable through
    /// `&dyn AdapterProtocol` with consistent identity, valid metadata, non-zero cache TTL, and
    /// capability-consistent spec validation and Ask-mode handling.
    #[test]
    fn lsp_all_adapters_satisfy_protocol_invariants() {
        let mut seen_ids = std::collections::BTreeSet::new();
        for adapter in Adapter::ALL {
            let proto = adapter.protocol();
            assert_eq!(proto.kind(), adapter);
            assert!(!proto.id().is_empty());
            assert!(seen_ids.insert(proto.id()), "duplicate adapter id {}", proto.id());
            assert_eq!(Adapter::from_name(proto.id()), Some(adapter));
            assert!(!proto.display_kind().is_empty());
            if let Some(ttl) = proto.cache_ttl_s() {
                assert!(ttl > 0);
            }
            if proto.capabilities().supports_adaptive_compaction {
                assert!(
                    proto.cache_ttl_s().is_some(),
                    "{} supports adaptive compaction without cache_ttl_s",
                    proto.id()
                );
                assert!(
                    proto.price_model().is_some(),
                    "{} supports adaptive compaction without price_model",
                    proto.id()
                );
            }

            let (surface, billing) = proto.surface_and_billing();
            assert!(!surface.is_empty());
            assert!(!billing.is_empty());
            assert!(matches!(proto.observation_mode(), "live" | "post_turn" | "none"));

            let caps = proto.capabilities();
            // Capability-consistent spec validation (LSP: no hidden special cases).
            assert_eq!(
                proto.validate_spec("test", true, false, false).is_ok(),
                caps.supports_read_only
            );
            assert_eq!(
                proto.validate_spec("test", false, true, false).is_ok(),
                caps.supports_instructions
            );
            assert_eq!(
                proto.validate_spec("test", false, false, true).is_ok(),
                caps.supports_skills
            );
            assert!(proto.validate_spec("test", false, false, false).is_ok());

            // Capability-consistent Ask-mode gating.
            assert_eq!(proto.ask_mode_error("demo").is_none(), caps.supports_ask_mode);
            if !caps.supports_ask_mode {
                let err = proto.ask_mode_error("tool").unwrap();
                assert!(err.contains("Tool"));
                assert!(err.contains("ask mode"));
                assert!(err.contains("@tool!"));
            }

            // Connector note consistency: a note is present iff connectors are enabled for that mode.
            for mode in Mode::ALL {
                assert_eq!(proto.connector_note(mode).is_some(), proto.connectors_enabled(mode));
            }

            // Effort mapping must never panic across any Tier.
            for tier in Tier::ALL {
                let mapped = proto.map_effort(tier.effort());
                assert_eq!(tier.effort_for(adapter), mapped);
            }
        }
    }

    #[test]
    fn plain_adapter_refuses_ask_mode_by_capability_not_name() {
        let proto = Adapter::Plain.protocol();
        assert!(!proto.capabilities().supports_ask_mode);
        let err = proto.ask_mode_error("custom-plain").unwrap();
        assert!(err.contains("Custom-plain"));
        assert!(err.contains("ask mode"));
        assert!(err.contains("@custom-plain!"));
    }

    #[test]
    fn unmeasured_adapters_do_not_inherit_codex_ttl_or_price() {
        for adapter in [Adapter::Agy, Adapter::Acp, Adapter::Grok, Adapter::Plain] {
            let proto = adapter.protocol();
            assert_eq!(proto.cache_ttl_s(), None, "{} should not claim a cache TTL", proto.id());
            assert_eq!(
                proto.price_model(),
                None,
                "{} should not claim a price model",
                proto.id()
            );
        }
        for adapter in [Adapter::Codex, Adapter::Claude, Adapter::Local] {
            let proto = adapter.protocol();
            assert!(
                proto.cache_ttl_s().is_some(),
                "{} should report a cache TTL",
                proto.id()
            );
            assert!(
                proto.price_model().is_some(),
                "{} should report a price model",
                proto.id()
            );
        }
    }

    #[test]
    fn map_effort_translates_provider_specific_levels() {
        assert_eq!(Adapter::Codex.protocol().map_effort(Some("max")), Some("xhigh"));
        assert_eq!(Adapter::Codex.protocol().map_effort(Some("xhigh")), Some("xhigh"));
        assert_eq!(Adapter::Codex.protocol().map_effort(Some("ultra")), Some("ultra"));
        assert_eq!(
            Adapter::Codex.protocol().map_effort(Some("persistent")),
            Some("persistent")
        );
        assert_eq!(Adapter::Codex.protocol().map_effort(None), None);

        assert_eq!(Adapter::Claude.protocol().map_effort(Some("ultra")), Some("max"));
        assert_eq!(Adapter::Claude.protocol().map_effort(Some("persistent")), Some("max"));
        assert_eq!(Adapter::Claude.protocol().map_effort(Some("max")), Some("max"));

        assert_eq!(Adapter::Agy.protocol().map_effort(Some("max")), Some("high"));
        assert_eq!(Adapter::Agy.protocol().map_effort(Some("xhigh")), Some("high"));
        assert_eq!(Adapter::Agy.protocol().map_effort(Some("ultra")), Some("high"));

        assert_eq!(Adapter::Acp.protocol().map_effort(Some("max")), None);
        assert_eq!(Adapter::Plain.protocol().map_effort(Some("max")), None);
    }
}

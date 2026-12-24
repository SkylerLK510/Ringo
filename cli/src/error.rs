//! Typed error classification for turn failures and runtime orchestration.
//!
//! Replaces ad-hoc string matching in `Session::end_with` and gives callers a structured
//! way to distinguish recoverable failure classes (such as a poisoned resumed session or a
//! provider usage limit) from generic errors.

use crate::parse;
use std::fmt;

/// Structured classification of a failed agent turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnFailureKind {
    /// The provider reported that the saved native session/thread cannot be resumed.
    LostSession,
    /// The turn failed with `"no final reply"` after doing zero observed work (no calls,
    /// tokens, steps, or reply text).
    EmptyNoReply,
    /// The turn hit a provider rate or usage limit.
    RateOrUsageLimit,
    /// The turn was stopped by the owner or its parent turn.
    Cancelled,
    /// Any other provider or subprocess failure.
    ProviderError,
}

impl TurnFailureKind {
    /// Whether this failure indicates that resuming the same native session ID again
    /// cannot recover and the agent's native session should be reset to start fresh.
    pub fn poisons_resumed_session(self) -> bool {
        matches!(self, Self::LostSession | Self::EmptyNoReply)
    }

    /// Short, stable machine-readable label for logs and telemetry.
    pub fn label(self) -> &'static str {
        match self {
            Self::LostSession => "lost_session",
            Self::EmptyNoReply => "empty_no_reply",
            Self::RateOrUsageLimit => "rate_or_usage_limit",
            Self::Cancelled => "cancelled",
            Self::ProviderError => "provider_error",
        }
    }
}

impl fmt::Display for TurnFailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Classifies a failed turn's reason string and observed execution signals into a typed
/// [`TurnFailureKind`].
pub fn classify_turn_failure(reason: &str, unread: bool, has_limit: bool) -> TurnFailureKind {
    if has_limit {
        return TurnFailureKind::RateOrUsageLimit;
    }
    if parse::is_unresumable_session_error(reason) {
        return TurnFailureKind::LostSession;
    }
    if unread && reason.trim() == "no final reply" {
        return TurnFailureKind::EmptyNoReply;
    }
    TurnFailureKind::ProviderError
}

/// Structured runtime error for registry, configuration, and turn orchestration boundaries.
///
/// Implements `Into<String>` so callers migrating from `Result<T, String>` can adopt typed
/// errors incrementally without breaking public signatures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RingoError {
    /// An agent with the given name is already active in the registry.
    AgentAlreadyExists(String),
    /// The requested agent name is not registered or cannot be modified.
    AgentNotFound(String),
    /// A built-in agent cannot be unregistered at runtime.
    BuiltInAgentImmutable(String),
    /// A turn failed with a classified failure kind and detail message.
    TurnFailed { kind: TurnFailureKind, detail: String },
    /// A configuration or I/O failure with human-readable context.
    Config(String),
}

impl fmt::Display for RingoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AgentAlreadyExists(name) => write!(f, "Ringo already has an agent called {name}"),
            Self::AgentNotFound(name) => write!(f, "no custom agent called {name}"),
            Self::BuiltInAgentImmutable(name) => write!(f, "built-in agent {name} cannot be removed"),
            Self::TurnFailed { kind, detail } => write!(f, "{kind}: {detail}"),
            Self::Config(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RingoError {}

impl From<RingoError> for String {
    fn from(err: RingoError) -> Self {
        err.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_detects_limit_before_other_reasons() {
        let kind = classify_turn_failure("no final reply", true, true);
        assert_eq!(kind, TurnFailureKind::RateOrUsageLimit);
        assert!(!kind.poisons_resumed_session());
    }

    #[test]
    fn classify_detects_empty_no_reply_only_when_unread() {
        let poisoned = classify_turn_failure("no final reply", true, false);
        assert_eq!(poisoned, TurnFailureKind::EmptyNoReply);
        assert!(poisoned.poisons_resumed_session());

        let normal = classify_turn_failure("no final reply", false, false);
        assert_eq!(normal, TurnFailureKind::ProviderError);
        assert!(!normal.poisons_resumed_session());
    }

    #[test]
    fn classify_detects_unresumable_session_errors() {
        let kind = classify_turn_failure("No conversation found with session ID: abc-123", false, false);
        assert_eq!(kind, TurnFailureKind::LostSession);
        assert!(kind.poisons_resumed_session());
    }

    #[test]
    fn classify_defaults_to_provider_error() {
        let kind = classify_turn_failure("exited with status 1", true, false);
        assert_eq!(kind, TurnFailureKind::ProviderError);
        assert!(!kind.poisons_resumed_session());
    }

    #[test]
    fn ringo_error_formats_and_converts_to_string() {
        let err = RingoError::AgentAlreadyExists("critic".into());
        assert_eq!(String::from(err), "Ringo already has an agent called critic");
    }
}

//! Refinements for Ringo's ~10k base prompt layer:
//! - Smart connector & peer-agent detection that preserves natural prompts while avoiding
//!   false-positive cache/safe-mode busts on ordinary coding/math terms or file paths.
//! - Cross-provider parity for `rules.md` and `/env use` workspace context in the cached
//!   system/developer prefix (Claude `--append-system-prompt-file` and Codex `developerInstructions`).
//! - Transparent `/context` breakdown of what sits inside the measured fixed base.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// Unambiguous external service / MCP keywords that almost never collide with ordinary coding terms.
const UNAMBIGUOUS_CONNECTORS: [&str; 12] = [
    "jira",
    "confluence",
    "atlassian",
    "clickup",
    "gmail",
    "gdrive",
    "notion",
    "figma",
    "datadog",
    "intercom",
    "connector",
    "mcp",
];

/// Everyday English / CS words that can refer to either an external connector or ordinary code/math.
const AMBIGUOUS_CONNECTORS: [&str; 6] = ["email", "emails", "inbox", "calendar", "slack", "linear"];

const CONNECTOR_PHRASES: [&str; 4] = ["google drive", "my drive", "google doc", "google docs"];

/// Multi-word coding/math/UI phrases where an ambiguous connector word is clearly NOT an MCP call.
const CODE_PHRASE_EXCLUSIONS: [&str; 32] = [
    "linear regression",
    "linear interpolation",
    "linear search",
    "linear time",
    "linear algebra",
    "linear scan",
    "linear gradient",
    "linear equation",
    "linear model",
    "linear scale",
    "linear backoff",
    "linear probing",
    "email validation",
    "email validator",
    "email regex",
    "email field",
    "email address",
    "email addresses",
    "email column",
    "email template",
    "email format",
    "email parser",
    "email input",
    "calendar component",
    "calendar widget",
    "calendar picker",
    "calendar view",
    "calendar date",
    "calendar year",
    "calendar grid",
    "slack time",
    "slack variable",
];

/// File extensions that indicate a token is a source/config filename rather than a service or agent name.
const CODE_EXTENSIONS: [&str; 18] = [
    ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".java", ".kt", ".c", ".cc", ".cpp", ".h", ".hpp", ".rb",
    ".toml", ".json", ".yaml",
];

/// Exact byte breakdown of the instructions Ringo appended into an agent's cached base prefix.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BaseBreakdown {
    pub rules_bytes: usize,
    pub agent_bytes: usize,
    pub project_doc_name: Option<String>,
    pub project_doc_bytes: usize,
    pub project_imports: usize,
    pub workspace_bytes: usize,
}

impl BaseBreakdown {
    pub fn total_bytes(&self) -> usize {
        self.rules_bytes + self.agent_bytes + self.project_doc_bytes + self.workspace_bytes
    }

    pub fn est_tokens(&self) -> u64 {
        self.total_bytes() as u64 / 4
    }

    pub fn is_empty(&self) -> bool {
        self.total_bytes() == 0
    }

    /// Formats a compact parenthetical breakdown for `/context` (e.g.
    /// `(vendor ~7.8k · CLAUDE.md 1.1k · rules.md 0.3k)`). Returns `None` when nothing was appended.
    pub fn format_detail(&self, measured_base: Option<u64>) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(base) = measured_base {
            if let Some(vendor) = base.checked_sub(self.est_tokens()).filter(|&v| v > 0) {
                parts.push(format!("vendor ~{}", fmt_k(vendor)));
            } else {
                parts.push("vendor n/a (estimates overlap)".into());
            }
        }
        if self.project_doc_bytes > 0 {
            let name = self.project_doc_name.as_deref().unwrap_or("project.md");
            let imp = match self.project_imports {
                0 => String::new(),
                1 => "+1 import".into(),
                n => format!("+{n} imports"),
            };
            parts.push(format!("{name}{imp} ~{}", fmt_k(self.project_doc_bytes as u64 / 4)));
        }
        if self.rules_bytes > 0 {
            parts.push(format!("rules.md ~{}", fmt_k(self.rules_bytes as u64 / 4)));
        }
        if self.agent_bytes > 0 {
            parts.push(format!("agent.md ~{}", fmt_k(self.agent_bytes as u64 / 4)));
        }
        if self.workspace_bytes > 0 {
            parts.push(format!("env ~{}", fmt_k(self.workspace_bytes as u64 / 4)));
        }
        (!parts.is_empty()).then(|| format!("({})", parts.join(" · ")))
    }

    /// Gentle hint when a repo's `CLAUDE.md`/`AGENTS.md` (+ `@imports`) is unusually large (> 16 KiB / ~4k tokens).
    pub fn heavy_doc_hint(&self) -> Option<String> {
        const HEAVY_BYTES: usize = 16_000;
        if self.project_doc_bytes <= HEAVY_BYTES {
            return None;
        }
        let name = self.project_doc_name.as_deref().unwrap_or("project instructions");
        let imp = if self.project_imports > 0 { " (+@imports)" } else { "" };
        Some(format!(
            "tip: {name}{imp} is ~{} tokens and rides in every model call",
            fmt_k(self.project_doc_bytes as u64 / 4)
        ))
    }
}

fn fmt_k(n: u64) -> String {
    format!("{:.1}k", n as f64 / 1e3)
}

/// Returns true if a raw whitespace-delimited token looks like a code path, CLI flag, scoped symbol,
/// or backticked code literal (e.g. `cli/src/codex.rs`, `--codex`, `Adapter::Codex`, `` `linear` ``).
fn is_code_token(raw: &str) -> bool {
    let trimmed = raw.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\''));
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('`') && trimmed.ends_with('`') && trimmed.len() >= 2 {
        return true;
    }
    if trimmed.starts_with("--")
        || (trimmed.starts_with('-')
            && trimmed.len() > 1
            && trimmed.chars().nth(1).is_some_and(|c| c.is_ascii_alphabetic()))
    {
        return true;
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("::") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    CODE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

/// Extracts lowercase natural-language words from `text`, skipping code-like tokens (paths, flags,
/// scoped identifiers, backticked literals). Keeps `@name` by stripping a leading `@`.
fn natural_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        if is_code_token(raw) {
            continue;
        }
        let cleaned = raw.trim_start_matches('@');
        for piece in cleaned.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if !piece.is_empty() {
                out.push(piece.to_ascii_lowercase());
            }
        }
    }
    out
}

/// Best-effort discovery of locally configured MCP server names from Claude and Codex configs. Not from a project's
/// `.mcp.json`: a project does not choose which words load the owner's connectors.
/// Never fails or blocks; returns lowercase server names.
pub fn discover_configured_mcps(home: &Path, codex_home: &Path) -> Vec<String> {
    let mut names = BTreeSet::new();
    for path in [home.join(".claude.json"), home.join(".claude/settings.json")] {
        if let Ok(bytes) = fs::read(&path)
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(map) = val.get("mcpServers").and_then(|v| v.as_object())
        {
            for k in map.keys() {
                names.insert(k.to_ascii_lowercase());
            }
        }
    }
    if let Ok(text) = fs::read_to_string(codex_home.join("config.toml")) {
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("[mcp_servers.")
                && let Some(end) = rest.find(']')
            {
                let name = rest[..end].split('.').next().unwrap_or("").trim_matches(['"', '\'']);
                if !name.is_empty() {
                    names.insert(name.to_ascii_lowercase());
                }
            }
        }
    }
    names.into_iter().collect()
}

/// Smart connector detection that preserves natural prompts ("check my email", "what's in my Jira sprint?")
/// while avoiding false-positive cache/safe-mode busts on coding/math phrases ("linear interpolation",
/// "email validation regex", "calendar picker component", "slack time") or file paths (`email.rs`).
pub fn names_connector_smart(task: &str, paused: &[String], configured_mcps: &[String]) -> bool {
    let is_paused = |w: &str| paused.iter().any(|p| p.eq_ignore_ascii_case(w));
    let words = natural_words(task);
    if words.is_empty() {
        return false;
    }

    // 1. Unambiguous service/MCP names always match (unless paused).
    if words
        .iter()
        .any(|w| UNAMBIGUOUS_CONNECTORS.contains(&w.as_str()) && !is_paused(w))
    {
        return true;
    }

    // 2. Multi-word connector phrases ("google drive", "google docs", etc.).
    if CONNECTOR_PHRASES.iter().any(|p| {
        !is_paused("gdrive") && !is_paused("google") && words.windows(2).any(|w| format!("{} {}", w[0], w[1]) == *p)
    }) {
        return true;
    }

    // 3. Any explicitly configured local MCP server name mentioned naturally in the prompt.
    if !configured_mcps.is_empty()
        && words.iter().any(|w| {
            !is_paused(w)
                && !AMBIGUOUS_CONNECTORS.contains(&w.as_str())
                && configured_mcps.iter().any(|m| m.eq_ignore_ascii_case(w))
        })
    {
        return true;
    }

    // 4. Ambiguous everyday words ("email", "linear", "slack", "calendar", "inbox"):
    //    match unless every occurrence is part of an obvious coding/math/UI phrase.
    for (i, w) in words.iter().enumerate() {
        if !AMBIGUOUS_CONNECTORS.contains(&w.as_str()) || is_paused(w) {
            continue;
        }
        let next_pair = words.get(i + 1).map(|n| format!("{w} {n}"));
        let prev_pair = i.checked_sub(1).and_then(|p| words.get(p)).map(|p| format!("{p} {w}"));
        let excluded = next_pair
            .as_deref()
            .is_some_and(|pair| CODE_PHRASE_EXCLUSIONS.contains(&pair))
            || prev_pair
                .as_deref()
                .is_some_and(|pair| CODE_PHRASE_EXCLUSIONS.contains(&pair));
        if !excluded {
            return true;
        }
    }

    false
}

/// Smart peer-agent mention detection for mounting `ask-server`.
/// Matches natural mentions ("ask codex", "check with @codex", "Codex:", "have claude review")
/// while ignoring code paths (`cli/src/codex.rs`), scoped symbols (`Adapter::Codex`),
/// CLI flags (`--codex`), and backticked code literals (`` `codex` ``).
pub fn names_agent_smart(prompt: &str, agent_names: &[&str]) -> bool {
    if agent_names.is_empty() {
        return false;
    }
    for raw in prompt.split_whitespace() {
        if is_code_token(raw) {
            continue;
        }
        let cleaned = raw.trim_start_matches('@').to_ascii_lowercase();
        let mut words = cleaned
            .split(|c: char| !(c.is_alphanumeric() || "-_.".contains(c)))
            .map(|w| w.trim_matches('.'));
        if words.any(|w| agent_names.iter().any(|a| a.eq_ignore_ascii_case(w))) {
            return true;
        }
    }
    false
}

/// Composes Codex's `developerInstructions` with full parity for Ringo's `rules.md`,
/// specialist `agent.md`, active `/env use` workspace context, and `CODEX_IN_RINGO`.
pub fn compose_codex_developer_instructions(
    rules: Option<&[u8]>,
    own: Option<&[u8]>,
    workspace_ctx: Option<&str>,
    in_ringo: Option<&str>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(r) = rules {
        let s = String::from_utf8_lossy(r).trim().to_string();
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if let Some(o) = own {
        let s = String::from_utf8_lossy(o).trim().to_string();
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if let Some(ws) = workspace_ctx.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(ws.to_string());
    }
    if let Some(told) = in_ringo.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(told.to_string());
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_detection_keeps_natural_prompts_and_avoids_code_false_positives() {
        // Natural connector prompts still trigger effortlessly with zero extra syntax
        assert!(names_connector_smart("what is in my Jira sprint?", &[], &[]));
        assert!(names_connector_smart("check the ClickUp board", &[], &[]));
        assert!(names_connector_smart("open my Google Drive", &[], &[]));
        assert!(names_connector_smart("check my unread emails", &[], &[]));
        assert!(names_connector_smart("what's on my calendar today?", &[], &[]));
        assert!(names_connector_smart("search slack for the deploy thread", &[], &[]));
        assert!(names_connector_smart("check my linear issues", &[], &[]));
        assert!(names_connector_smart("check my inbox", &[], &[]));

        // Ordinary coding/math/UI phrases do NOT falsely bust safe mode & cache
        assert!(!names_connector_smart(
            "use linear interpolation for the chart",
            &[],
            &[]
        ));
        assert!(!names_connector_smart(
            "implement linear regression in python",
            &[],
            &[]
        ));
        assert!(!names_connector_smart(
            "fix the email validation regex in auth.rs",
            &[],
            &[]
        ));
        assert!(!names_connector_smart("build a calendar picker component", &[], &[]));
        assert!(!names_connector_smart("compute slack time in the scheduler", &[], &[]));
        assert!(!names_connector_smart("refactor the email_parser module", &[], &[]));
        assert!(!names_connector_smart("edit cli/src/linear.rs and email.ts", &[], &[]));
        assert!(!names_connector_smart("fix `linear` and `slack` constants", &[], &[]));

        // Paused connectors stay suppressed
        assert!(!names_connector_smart(
            "what is in my Jira sprint?",
            &["jira".into()],
            &[]
        ));

        // Custom configured MCP server triggers naturally
        assert!(names_connector_smart(
            "query supabase for active users",
            &[],
            &["supabase".into()]
        ));
    }

    #[test]
    fn agent_detection_keeps_natural_delegation_and_skips_code_tokens() {
        let peers = ["codex", "claude"];
        assert!(names_agent_smart("ask codex to verify this patch", &peers));
        assert!(names_agent_smart("check with @codex on the edge cases", &peers));
        assert!(names_agent_smart("Codex: does this look right?", &peers));
        assert!(names_agent_smart("have claude double-check the math", &peers));

        // Code paths, flags, scoped symbols, and backticked literals do not trigger ask-server
        assert!(!names_agent_smart("update cli/src/codex.rs", &peers));
        assert!(!names_agent_smart("fix Adapter::Codex in lib.rs", &peers));
        assert!(!names_agent_smart("pass --codex to the test runner", &peers));
        assert!(!names_agent_smart("rename `codex` field in config", &peers));
    }

    #[test]
    fn base_breakdown_formats_details_and_heavy_doc_hint() {
        let bd = BaseBreakdown {
            rules_bytes: 1_200,
            agent_bytes: 0,
            project_doc_name: Some("CLAUDE.md".into()),
            project_doc_bytes: 4_400,
            project_imports: 1,
            workspace_bytes: 400,
        };
        let detail = bd.format_detail(Some(9_200)).unwrap();
        assert!(detail.contains("vendor ~7.7k"), "{detail}");
        assert!(detail.contains("CLAUDE.md+1 import ~1.1k"), "{detail}");
        assert!(detail.contains("rules.md ~0.3k"), "{detail}");
        assert!(detail.contains("env ~0.1k"), "{detail}");
        assert!(bd.heavy_doc_hint().is_none());

        // When local instruction estimates meet or exceed the measured base, do not display a misleading `vendor ~0.0k`.
        let at_base = bd.format_detail(Some(bd.est_tokens())).unwrap();
        assert!(
            at_base.contains("vendor n/a (estimates overlap)") && !at_base.contains("vendor ~0.0k"),
            "{at_base}"
        );
        let below_base = bd.format_detail(Some(bd.est_tokens().saturating_sub(200))).unwrap();
        assert!(
            below_base.contains("vendor n/a (estimates overlap)") && !below_base.contains("vendor ~0.0k"),
            "{below_base}"
        );

        let heavy = BaseBreakdown {
            project_doc_name: Some("AGENTS.md".into()),
            project_doc_bytes: 20_000,
            project_imports: 2,
            ..Default::default()
        };
        let hint = heavy.heavy_doc_hint().unwrap();
        assert!(
            hint.contains("AGENTS.md (+@imports)") && hint.contains("5.0k"),
            "{hint}"
        );
    }

    #[test]
    fn codex_developer_instructions_combines_rules_own_workspace_and_ringo_note() {
        let out = compose_codex_developer_instructions(
            Some(b"Always run cargo test.\n"),
            Some(b"You are a Rust specialist."),
            Some("\n\n[Workspace context: staging (ssh://host:/srv)]"),
            Some("Ringo launched this conversation."),
        )
        .unwrap();
        assert!(out.contains("Always run cargo test."));
        assert!(out.contains("You are a Rust specialist."));
        assert!(out.contains("[Workspace context: staging (ssh://host:/srv)]"));
        assert!(out.contains("Ringo launched this conversation."));
    }
}

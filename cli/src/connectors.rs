//! The outside services Ringo knows by name, for `/connect` and for a front end of its own.

/// Built-in catalog of services users commonly connect to coding agents.
#[derive(Clone, Copy, Debug)]
pub struct ConnectorSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub keywords: &'static [&'static str],
    pub summary: &'static str,
    pub setup_hint: &'static str,
}

pub const CONNECTORS: &[ConnectorSpec] = &[
    ConnectorSpec {
        id: "github",
        label: "GitHub",
        keywords: &["github", "gh"],
        summary: "PRs, issues, CI checks, and repo API via GitHub CLI / MCP",
        setup_hint: "run `ringo connect github` (launches browser device login via `gh auth login`)",
    },
    ConnectorSpec {
        id: "git",
        label: "Git",
        keywords: &["git"],
        summary: "local commits, branches, diffs, and remote push/pull",
        setup_hint: "install git (`brew install git`) and configure a remote in your repo",
    },
    ConnectorSpec {
        id: "clickup",
        label: "ClickUp",
        keywords: &["clickup"],
        summary: "tasks, lists, docs, and sprints via ClickUp MCP",
        setup_hint: "add the ClickUp MCP server in Claude Code (`claude mcp add clickup ...`) or Codex Apps",
    },
    ConnectorSpec {
        id: "linear",
        label: "Linear",
        keywords: &["linear"],
        summary: "issues, cycles, and projects via Linear MCP",
        setup_hint: "add the Linear MCP server in Claude Code (`claude mcp add linear ...`) or Codex Apps",
    },
    ConnectorSpec {
        id: "jira",
        label: "Jira / Confluence",
        keywords: &["jira", "confluence", "atlassian"],
        summary: "Atlassian issues and wiki pages via Atlassian MCP",
        setup_hint: "add the Atlassian MCP server in Claude Code or Codex Apps",
    },
    ConnectorSpec {
        id: "slack",
        label: "Slack",
        keywords: &["slack"],
        summary: "channels, threads, and messages via Slack MCP",
        setup_hint: "add the Slack MCP server in Claude Code or Codex Apps",
    },
    ConnectorSpec {
        id: "notion",
        label: "Notion",
        keywords: &["notion"],
        summary: "pages and databases via Notion MCP",
        setup_hint: "add the Notion MCP server in Claude Code or Codex Apps",
    },
    ConnectorSpec {
        id: "gdrive",
        label: "Google Workspace",
        keywords: &["gdrive", "gmail", "email", "emails", "inbox", "calendar", "google"],
        summary: "Drive, Docs, Gmail, and Calendar via Google MCP",
        setup_hint: "add a Google Workspace MCP server in Claude Code or Codex Apps",
    },
    ConnectorSpec {
        id: "figma",
        label: "Figma",
        keywords: &["figma"],
        summary: "design frames, tokens, and specs via Figma MCP",
        setup_hint: "add the Figma MCP server in Claude Code or Codex Apps",
    },
    ConnectorSpec {
        id: "datadog",
        label: "Datadog",
        keywords: &["datadog"],
        summary: "logs, metrics, and monitors via Datadog MCP",
        setup_hint: "add the Datadog MCP server in Claude Code or Codex Apps",
    },
];

pub fn find_connector(name: &str) -> Option<&'static ConnectorSpec> {
    let key = name.trim().to_ascii_lowercase();
    CONNECTORS
        .iter()
        .find(|c| c.id == key || c.keywords.contains(&key.as_str()))
}

/// Paused connector ids with every word that names one of them, for `Session::paused_connectors`.
pub fn paused_words<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let words = find_connector(id).map_or(&[][..], |spec| spec.keywords);
        for word in std::iter::once(id).chain(words.iter().copied()) {
            if !out.iter().any(|known| known == word) {
                out.push(word.to_string());
            }
        }
    }
    out
}

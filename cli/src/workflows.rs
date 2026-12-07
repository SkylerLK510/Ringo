//! Auto-discovery and cross-subscription execution of existing user/project workflows from Claude Code and Codex
//! (`.claude/skills/*/SKILL.md`, `.claude/commands/*.md`, `.claude/agents/*.md`, `.codex/skills/*/SKILL.md`).
//! Users keep their own workflows without rewriting them for Ringo, and can invoke any discovered workflow on any
//! connected subscription via `/use NAME [TASK]`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Hard cap on a workflow file read into a prompt so an accidentally huge file cannot blow out context.
const MAX_WORKFLOW_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    ClaudeSkill,
    ClaudeCommand,
    CodexSkill,
    ClaudeAgent,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::ClaudeSkill => "claude skill",
            Source::ClaudeCommand => "claude command",
            Source::CodexSkill => "codex skill",
            Source::ClaudeAgent => "claude agent",
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Source::ClaudeSkill => "Claude Code skills",
            Source::ClaudeCommand => "Claude Code commands",
            Source::CodexSkill => "Codex skills",
            Source::ClaudeAgent => "Claude Code agents",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Project,
    User,
}

impl Scope {
    pub fn label(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::User => "user",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workflow {
    pub name: String,
    pub source: Source,
    pub scope: Scope,
    pub description: String,
    pub path: PathBuf,
}

/// Parses optional YAML frontmatter (`--- ... ---`) at the top of a Markdown workflow file, returning
/// `(name, description, body_without_frontmatter)`.
fn parse_frontmatter(raw: &str) -> (Option<String>, Option<String>, &str) {
    let trimmed = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return (None, None, trimmed);
    };
    let mut offset = 0usize;
    let mut name = None;
    let mut desc = None;
    for line in rest.split_inclusive('\n') {
        let clean = line.trim_end_matches(['\r', '\n']);
        offset += line.len();
        if clean.trim() == "---" {
            return (name, desc, &rest[offset..]);
        }
        if let Some((k, v)) = clean.split_once(':') {
            let val = v.trim().trim_matches(['"', '\'']).trim();
            if val.is_empty() {
                continue;
            }
            match k.trim() {
                "name" => name = Some(val.to_string()),
                "description" => desc = Some(val.to_string()),
                _ => {}
            }
        }
    }
    (None, None, trimmed)
}

fn first_summary_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("```"))
        .map(|l| ringo_cli::parse::short(l, 72))
        .unwrap_or_default()
}

fn load_entry(path: PathBuf, fallback_name: String, source: Source, scope: Scope) -> Option<Workflow> {
    let bytes = fs::read(&path).ok()?;
    let preview_len = bytes.len().min(8 * 1024);
    let text = String::from_utf8_lossy(&bytes[..preview_len]);
    let (fm_name, fm_desc, body) = parse_frontmatter(&text);
    let name = fm_name.filter(|s| !s.is_empty()).unwrap_or(fallback_name);
    let description = fm_desc
        .map(|d| ringo_cli::parse::short(&d, 72))
        .unwrap_or_else(|| first_summary_line(body));
    Some(Workflow {
        name,
        source,
        scope,
        description,
        path,
    })
}

fn scan_skill_dirs(dir: &Path, source: Source, scope: Scope, out: &mut Vec<Workflow>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    for subdir in dirs {
        let skill_md = subdir.join("SKILL.md");
        if skill_md.is_file() {
            let fallback = subdir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !fallback.is_empty()
                && let Some(wf) = load_entry(skill_md, fallback, source, scope)
            {
                out.push(wf);
            }
        }
    }
}

fn scan_md_files(dir: &Path, source: Source, scope: Scope, out: &mut Vec<Workflow>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("md")))
        .collect();
    files.sort();
    for file in files {
        let fallback = file
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !fallback.is_empty()
            && let Some(wf) = load_entry(file, fallback, source, scope)
        {
            out.push(wf);
        }
    }
}

/// Discovers Claude Code and Codex workflows from `repo` (project scope, higher precedence) and `home` (user scope).
pub fn discover(repo: &Path, home: &Path) -> Vec<Workflow> {
    let mut raw = Vec::new();
    // Project scope first so project-local workflows take precedence over user-home ones of the same name.
    scan_skill_dirs(
        &repo.join(".claude/skills"),
        Source::ClaudeSkill,
        Scope::Project,
        &mut raw,
    );
    scan_md_files(
        &repo.join(".claude/commands"),
        Source::ClaudeCommand,
        Scope::Project,
        &mut raw,
    );
    scan_skill_dirs(
        &repo.join(".codex/skills"),
        Source::CodexSkill,
        Scope::Project,
        &mut raw,
    );
    scan_md_files(
        &repo.join(".claude/agents"),
        Source::ClaudeAgent,
        Scope::Project,
        &mut raw,
    );

    if home != repo {
        scan_skill_dirs(&home.join(".claude/skills"), Source::ClaudeSkill, Scope::User, &mut raw);
        scan_md_files(
            &home.join(".claude/commands"),
            Source::ClaudeCommand,
            Scope::User,
            &mut raw,
        );
        scan_skill_dirs(&home.join(".codex/skills"), Source::CodexSkill, Scope::User, &mut raw);
        scan_md_files(&home.join(".claude/agents"), Source::ClaudeAgent, Scope::User, &mut raw);
    }

    // Dedupe same source+name across scopes (project already listed first). Keep cross-source
    // collisions so `/use` can list both and `find` can disambiguate.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for wf in raw {
        let key = format!("{:?}:{}", wf.source, wf.name.to_ascii_lowercase());
        if seen.insert(key) {
            out.push(wf);
        }
    }
    out.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    out
}

fn source_alias(raw: &str) -> Option<Source> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude-skill" | "claude_skill" | "skill" => Some(Source::ClaudeSkill),
        "claude-command" | "claude_command" | "command" | "commands" => Some(Source::ClaudeCommand),
        "codex-skill" | "codex_skill" | "codex" => Some(Source::CodexSkill),
        "claude-agent" | "claude_agent" | "agent" | "agents" => Some(Source::ClaudeAgent),
        _ => None,
    }
}

/// Finds a discovered workflow by exact case-insensitive name.
///
/// Optional source prefix disambiguates collisions: `codex:sql-audit`, `claude-skill:deploy-check`.
/// A bare name that matches more than one source returns an error listing the candidates.
pub fn find(repo: &Path, home: &Path, name: &str) -> Result<Workflow, String> {
    let raw = name.trim().trim_start_matches('/');
    if raw.is_empty() {
        return Err("workflow name is empty; run /use to list discovered Claude and Codex workflows".into());
    }
    let (wanted_source, needle) = if let Some((prefix, rest)) = raw.split_once(':') {
        match source_alias(prefix) {
            Some(source) if !rest.trim().is_empty() => (Some(source), rest.trim()),
            Some(_) => {
                return Err(format!(
                    "missing workflow name after '{prefix}:'; try /use or /use {prefix}:NAME"
                ));
            }
            None => (None, raw),
        }
    } else {
        (None, raw)
    };
    let matches: Vec<Workflow> = discover(repo, home)
        .into_iter()
        .filter(|w| w.name.eq_ignore_ascii_case(needle))
        .filter(|w| wanted_source.map_or(true, |s| w.source == s))
        .collect();
    match matches.as_slice() {
        [] => Err(format!(
            "no workflow '{raw}' found; run /use to list discovered Claude and Codex workflows"
        )),
        [one] => Ok(one.clone()),
        many => {
            let options = many
                .iter()
                .map(|w| {
                    format!(
                        "{}:{} ({})",
                        w.source.label().replace(' ', "-"),
                        w.name,
                        w.scope.label()
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "workflow '{needle}' matches more than one source ({options}); use /use SOURCE:NAME"
            ))
        }
    }
}

/// Renders a workflow file + optional user task into a self-contained prompt that any connected subscription
/// (Claude, Codex, Agy, Grok) can execute without needing provider-specific skill plumbing.
pub fn render_prompt(wf: &Workflow, task: &str) -> Result<String, String> {
    let bytes = fs::read(&wf.path).map_err(|e| format!("could not read {}: {e}", wf.path.display()))?;
    if bytes.len() > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "workflow '{}' ({}) is {} bytes, over the {} byte cap",
            wf.name,
            wf.path.display(),
            bytes.len(),
            MAX_WORKFLOW_BYTES
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| format!("workflow '{}' is not valid UTF-8", wf.name))?;
    let (_, _, body) = parse_frontmatter(&text);
    let body = body.trim();
    let task = task.trim();
    let header = format!("[Workflow: {} ({}, {})]", wf.name, wf.source.label(), wf.scope.label());
    let prompt = if body.contains("$ARGUMENTS") {
        format!("{header}\n\n{}", body.replace("$ARGUMENTS", task))
    } else if task.is_empty() {
        format!("{header}\n\n{body}")
    } else {
        format!("{header}\n\n{body}\n\nTask:\n{task}")
    };
    Ok(prompt)
}

/// Formats discovered workflows cleanly for `/use` (or `/workflows` / `/skills`).
pub fn format_list(workflows: &[Workflow]) -> String {
    if workflows.is_empty() {
        return "  no Claude or Codex workflows found (.claude/skills, .claude/commands, .claude/agents, .codex/skills)\n  \
                add a skill or command in any of those folders and Ringo picks it up automatically for all subscriptions".into();
    }
    let mut lines = vec![format!(
        "  discovered {} workflow{} · run `/use NAME [TASK]` on any active subscription \
         (use SOURCE:NAME only when the same name exists in more than one source):",
        workflows.len(),
        if workflows.len() == 1 { "" } else { "s" }
    )];
    // Bare `/use NAME` is fine when unique; collisions keep both rows and show SOURCE:NAME.
    let mut name_counts: BTreeMap<String, usize> = BTreeMap::new();
    for wf in workflows {
        *name_counts.entry(wf.name.to_ascii_lowercase()).or_insert(0) += 1;
    }
    for source in [
        Source::ClaudeSkill,
        Source::ClaudeCommand,
        Source::CodexSkill,
        Source::ClaudeAgent,
    ] {
        let group: Vec<&Workflow> = workflows.iter().filter(|w| w.source == source).collect();
        if group.is_empty() {
            continue;
        }
        lines.push(format!("  {}:", source.heading()));
        let pad = group.iter().map(|w| w.name.len()).max().unwrap_or(0).min(24);
        for wf in group {
            let desc = if wf.description.is_empty() {
                String::new()
            } else {
                format!(" — {}", wf.description)
            };
            let colliding = name_counts.get(&wf.name.to_ascii_lowercase()).copied().unwrap_or(0) > 1;
            if colliding {
                let alias = wf.source.label().replace(' ', "-");
                lines.push(format!(
                    "    {:<pad$}  ({}, /use {alias}:{}){desc}",
                    wf.name,
                    wf.scope.label(),
                    wf.name
                ));
            } else {
                lines.push(format!("    {:<pad$}  ({}){desc}", wf.name, wf.scope.label()));
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_claude_and_codex_workflows_with_project_precedence() {
        let root = std::env::temp_dir().join(format!("ringo-wf-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let home = root.join("home");

        fs::create_dir_all(repo.join(".claude/skills/deploy-check")).unwrap();
        fs::write(
            repo.join(".claude/skills/deploy-check/SKILL.md"),
            "---\nname: deploy-check\ndescription: Verify staging rollout\n---\nCheck health endpoints for $ARGUMENTS.\n",
        ).unwrap();

        fs::create_dir_all(repo.join(".claude/commands")).unwrap();
        fs::write(
            repo.join(".claude/commands/release-notes.md"),
            "Draft concise release notes from git log.\n",
        )
        .unwrap();

        fs::create_dir_all(home.join(".codex/skills/sql-audit")).unwrap();
        fs::write(
            home.join(".codex/skills/sql-audit/SKILL.md"),
            "---\ndescription: Audit SQL migrations for locks\n---\nInspect all migrations carefully.\n",
        )
        .unwrap();

        // Duplicate name in home should lose to project-local deploy-check.
        fs::create_dir_all(home.join(".claude/skills/deploy-check")).unwrap();
        fs::write(
            home.join(".claude/skills/deploy-check/SKILL.md"),
            "---\ndescription: Old global version\n---\nOld body.\n",
        )
        .unwrap();

        let all = discover(&repo, &home);
        assert_eq!(all.len(), 3, "{all:#?}");
        let deploy = find(&repo, &home, "deploy-check").expect("deploy-check found");
        assert_eq!(deploy.scope, Scope::Project);
        assert_eq!(deploy.description, "Verify staging rollout");

        let rendered = render_prompt(&deploy, "prod-us-east").unwrap();
        assert!(
            rendered.contains("[Workflow: deploy-check (claude skill, project)]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Check health endpoints for prod-us-east."),
            "{rendered}"
        );
        assert!(!rendered.contains("description:"), "frontmatter stripped: {rendered}");

        let sql = find(&repo, &home, "sql-audit").expect("codex skill found");
        assert_eq!(sql.source, Source::CodexSkill);
        let sql_prompt = render_prompt(&sql, "check migrations/004.sql").unwrap();
        assert!(
            sql_prompt.contains("Inspect all migrations carefully.")
                && sql_prompt.contains("Task:\ncheck migrations/004.sql"),
            "{sql_prompt}"
        );

        let listing = format_list(&all);
        assert!(
            listing.contains("Claude Code skills:")
                && listing.contains("Codex skills:")
                && listing.contains("release-notes"),
            "{listing}"
        );
        // Unique names stay short — no SOURCE: prefix until a collision exists.
        assert!(!listing.contains("/use claude-skill:deploy-check"), "{listing}");
        assert!(!listing.contains("/use codex:sql-audit"), "{listing}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cross_source_name_collisions_stay_visible_and_need_a_prefix() {
        let root = std::env::temp_dir().join(format!("ringo-wf-collision-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let home = root.join("home");
        fs::create_dir_all(repo.join(".claude/skills/shared-name")).unwrap();
        fs::write(
            repo.join(".claude/skills/shared-name/SKILL.md"),
            "Claude body for $ARGUMENTS\n",
        )
        .unwrap();
        fs::create_dir_all(repo.join(".codex/skills/shared-name")).unwrap();
        fs::write(repo.join(".codex/skills/shared-name/SKILL.md"), "Codex body\n").unwrap();

        let all = discover(&repo, &home);
        assert_eq!(all.len(), 2, "{all:#?}");
        let err = find(&repo, &home, "shared-name").expect_err("bare name should collide");
        assert!(
            err.contains("more than one source") && err.contains("claude-skill:shared-name"),
            "{err}"
        );
        let claude = find(&repo, &home, "claude-skill:shared-name").expect("prefixed claude");
        assert_eq!(claude.source, Source::ClaudeSkill);
        let codex = find(&repo, &home, "codex:shared-name").expect("prefixed codex");
        assert_eq!(codex.source, Source::CodexSkill);
        let listing = format_list(&all);
        assert!(
            listing.contains("/use claude-skill:shared-name")
                && listing.contains("/use codex-skill:shared-name"),
            "{listing}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

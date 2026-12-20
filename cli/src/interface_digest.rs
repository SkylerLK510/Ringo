//! Deterministic, zero-model-call interface digest extracted from a unified diff.
//!
//! Only public signatures are kept. Raw comments, control characters, and XML/Ringo delimiters are stripped.
//! Each digest is capped at 4 KiB and 64 lines so a sibling worktree cannot be flooded or delimiter-injected.

use serde::{Deserialize, Serialize};

pub const MAX_DIGEST_BYTES: usize = 4 * 1024;
pub const MAX_DIGEST_LINES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolChange {
    pub file: String,
    pub change_kind: ChangeKind,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceDigest {
    pub symbols: Vec<SymbolChange>,
    pub text: String,
}

/// Extracts public symbol changes from a unified `git diff`.
pub fn extract_digest(diff: &str) -> InterfaceDigest {
    let sanitized = sanitize(diff);
    let mut files: Vec<FileDiff> = Vec::new();
    let mut current: Option<FileDiff> = None;
    for line in sanitized.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            if let Some(done) = current.take() {
                files.push(done);
            }
            current = Some(FileDiff {
                path: path.trim().to_string(),
                removed: Vec::new(),
                added: Vec::new(),
            });
            continue;
        }
        if line.starts_with("+++ ")
            || line.starts_with("--- ")
            || line.starts_with("diff ")
            || line.starts_with("index ")
        {
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix('+') {
            if let Some(sig) = public_signature(&file.path, rest) {
                file.added.push(sig);
            }
        } else if let Some(rest) = line.strip_prefix('-')
            && let Some(sig) = public_signature(&file.path, rest)
        {
            file.removed.push(sig);
        }
    }
    if let Some(done) = current.take() {
        files.push(done);
    }

    let mut symbols = Vec::new();
    for file in files {
        symbols.extend(pair_symbols(&file));
    }
    symbols.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| symbol_name(a).cmp(&symbol_name(b)))
            .then_with(|| format!("{:?}", a.change_kind).cmp(&format!("{:?}", b.change_kind)))
    });

    let mut text = String::new();
    for (i, symbol) in symbols.iter().enumerate() {
        if i >= MAX_DIGEST_LINES {
            break;
        }
        let line = render_symbol(symbol);
        if text.len() + line.len() + 1 > MAX_DIGEST_BYTES {
            break;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
    }
    InterfaceDigest { symbols, text }
}

struct FileDiff {
    path: String,
    removed: Vec<String>,
    added: Vec<String>,
}

fn pair_symbols(file: &FileDiff) -> Vec<SymbolChange> {
    let mut used_added = vec![false; file.added.len()];
    let mut out = Vec::new();
    for before in &file.removed {
        let name = signature_name(before);
        if let Some((idx, after)) = file
            .added
            .iter()
            .enumerate()
            .find(|(i, after)| !used_added[*i] && signature_name(after) == name)
        {
            used_added[idx] = true;
            let kind = if before == after {
                continue;
            } else {
                ChangeKind::Modified
            };
            out.push(SymbolChange {
                file: file.path.clone(),
                change_kind: kind,
                before: Some(before.clone()),
                after: Some(after.clone()),
            });
        } else {
            out.push(SymbolChange {
                file: file.path.clone(),
                change_kind: ChangeKind::Removed,
                before: Some(before.clone()),
                after: None,
            });
        }
    }
    for (idx, after) in file.added.iter().enumerate() {
        if !used_added[idx] {
            out.push(SymbolChange {
                file: file.path.clone(),
                change_kind: ChangeKind::Added,
                before: None,
                after: Some(after.clone()),
            });
        }
    }
    out
}

fn public_signature(path: &str, line: &str) -> Option<String> {
    let trimmed = strip_comment(line).trim();
    if trimmed.is_empty() {
        return None;
    }
    let lang = language(path);
    let ok = match lang {
        Lang::Rust => {
            trimmed.starts_with("pub fn ")
                || trimmed.starts_with("pub struct ")
                || trimmed.starts_with("pub enum ")
                || trimmed.starts_with("pub trait ")
                || trimmed.starts_with("pub async fn ")
        }
        Lang::Python => {
            trimmed.starts_with("def ") || trimmed.starts_with("class ") || trimmed.starts_with("async def ")
        }
        Lang::TsJs => {
            trimmed.starts_with("export function ")
                || trimmed.starts_with("export interface ")
                || trimmed.starts_with("export type ")
                || trimmed.starts_with("export class ")
                || trimmed.starts_with("export async function ")
        }
        Lang::Other => false,
    };
    if !ok {
        return None;
    }
    Some(truncate_sig(trimmed))
}

fn signature_name(sig: &str) -> String {
    let tokens: Vec<&str> = sig
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .collect();
    for (i, tok) in tokens.iter().enumerate() {
        if matches!(
            *tok,
            "fn" | "struct" | "enum" | "trait" | "def" | "class" | "function" | "interface" | "type"
        ) && let Some(name) = tokens.get(i + 1)
        {
            return (*name).to_string();
        }
    }
    tokens.last().copied().unwrap_or(sig).to_string()
}

fn symbol_name(change: &SymbolChange) -> String {
    change
        .after
        .as_deref()
        .or(change.before.as_deref())
        .map(signature_name)
        .unwrap_or_default()
}

fn render_symbol(symbol: &SymbolChange) -> String {
    match symbol.change_kind {
        ChangeKind::Added => format!("{} added {}", symbol.file, symbol.after.as_deref().unwrap_or("")),
        ChangeKind::Removed => format!("{} removed {}", symbol.file, symbol.before.as_deref().unwrap_or("")),
        ChangeKind::Modified => format!(
            "{} modified {} -> {}",
            symbol.file,
            symbol.before.as_deref().unwrap_or(""),
            symbol.after.as_deref().unwrap_or("")
        ),
    }
}

#[derive(Clone, Copy)]
enum Lang {
    Rust,
    Python,
    TsJs,
    Other,
}

fn language(path: &str) -> Lang {
    if path.ends_with(".rs") {
        Lang::Rust
    } else if path.ends_with(".py") {
        Lang::Python
    } else if path.ends_with(".ts") || path.ends_with(".tsx") || path.ends_with(".js") || path.ends_with(".jsx") {
        Lang::TsJs
    } else {
        Lang::Other
    }
}

fn strip_comment(line: &str) -> &str {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return "";
    }
    if let Some(idx) = line.find("//") {
        return &line[..idx];
    }
    line
}

fn truncate_sig(sig: &str) -> String {
    sig.chars().take(240).collect()
}

/// Strips control characters and XML/Ringo delimiter tags from untrusted diff text.
pub fn sanitize(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::from("<");
            while let Some(&n) = chars.peek() {
                tag.push(n);
                chars.next();
                if n == '>' || tag.len() > 80 {
                    break;
                }
            }
            let lower = tag.to_ascii_lowercase();
            if lower.starts_with("<ringo_")
                || lower.starts_with("</ringo_")
                || lower.contains("ringo_epoch")
                || lower.starts_with("</")
                || lower.starts_with("<!")
            {
                continue;
            }
            out.push_str(
                &tag.chars()
                    .filter(|ch| !ch.is_control() || *ch == '\n' || *ch == '\t')
                    .collect::<String>(),
            );
            continue;
        }
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        out.push(c);
    }
    cap_digest_text(&out)
}

fn cap_digest_text(text: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if i >= MAX_DIGEST_LINES * 4 {
            break;
        }
        if out.len() + line.len() + 1 > MAX_DIGEST_BYTES * 4 {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

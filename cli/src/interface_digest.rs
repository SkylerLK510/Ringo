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
    // A deleted file is `--- a/<path>` then `+++ /dev/null`, so remember the old path.
    let mut old_path = String::new();
    for line in sanitized.lines() {
        if line.starts_with("diff ") {
            if let Some(done) = current.take() {
                files.push(done);
            }
            old_path.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            old_path = rest.trim().strip_prefix("a/").unwrap_or_default().to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            if let Some(done) = current.take() {
                files.push(done);
            }
            let path = match rest.trim().strip_prefix("b/") {
                Some(new) => new.to_string(),
                None => old_path.clone(),
            };
            current = (!path.is_empty()).then(|| FileDiff {
                path,
                removed: Vec::new(),
                added: Vec::new(),
            });
            continue;
        }
        if line.starts_with("index ") {
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix('+') {
            declaration(&file.path, &mut file.added, rest);
        } else if let Some(rest) = line.strip_prefix('-') {
            declaration(&file.path, &mut file.removed, rest);
        } else if let Some(rest) = line.strip_prefix(' ') {
            declaration(&file.path, &mut file.added, rest);
            declaration(&file.path, &mut file.removed, rest);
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
            .then_with(|| change_kind_label(a.change_kind).cmp(change_kind_label(b.change_kind)))
    });

    let mut text = String::new();
    for (i, symbol) in symbols.iter().enumerate() {
        const MORE: &str = "[additional symbols omitted]";
        let line = render_symbol(symbol);
        if (i + 1 == MAX_DIGEST_LINES && i + 1 < symbols.len())
            || text.len() + line.len() + 2 + MORE.len() > MAX_DIGEST_BYTES
        {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(MORE);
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

fn change_kind_label(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "Added",
        ChangeKind::Removed => "Removed",
        ChangeKind::Modified => "Modified",
    }
}

fn pair_symbols(file: &FileDiff) -> Vec<SymbolChange> {
    use std::collections::{HashMap, VecDeque};
    if file.removed.is_empty() {
        return file
            .added
            .iter()
            .map(|after| SymbolChange {
                file: file.path.clone(),
                change_kind: ChangeKind::Added,
                before: None,
                after: Some(after.clone()),
            })
            .collect();
    }
    if file.added.is_empty() {
        return file
            .removed
            .iter()
            .map(|before| SymbolChange {
                file: file.path.clone(),
                change_kind: ChangeKind::Removed,
                before: Some(before.clone()),
                after: None,
            })
            .collect();
    }
    let mut added_by_name: HashMap<String, VecDeque<usize>> = HashMap::with_capacity(file.added.len());
    for (idx, after) in file.added.iter().enumerate() {
        added_by_name.entry(signature_name(after)).or_default().push_back(idx);
    }
    let mut used_added = vec![false; file.added.len()];
    let mut out = Vec::new();
    for before in &file.removed {
        let name = signature_name(before);
        if let Some(idx) = added_by_name.get_mut(&name).and_then(VecDeque::pop_front) {
            used_added[idx] = true;
            let after = &file.added[idx];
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

// Reconstruct wrapped parameter lists on each side of a hunk, including unchanged context.
fn declaration(path: &str, side: &mut Vec<String>, line: &str) {
    if let Some(sig) = public_signature(path, line) {
        side.push(sig);
    } else if let Some(last) = side.last_mut()
        && last.matches('(').count() > last.matches(')').count()
    {
        let part = strip_comment(line).trim();
        if !part.is_empty() {
            *last = truncate_sig(function_header(&format!("{last} {part}")));
        }
    }
}

// Object types in TypeScript parameters and return annotations are part of the interface.
fn function_header(line: &str) -> &str {
    let mut depth = 0usize;
    for (i, c) in line.char_indices() {
        match c {
            '{' if depth == 0 && !line[..i].trim_end().ends_with([':', '|', '&', '=']) => return line[..i].trim_end(),
            '(' | '{' | '[' | '<' => depth += 1,
            ')' | '}' | ']' | '>' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    line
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
            (trimmed.starts_with("def ") || trimmed.starts_with("class ") || trimmed.starts_with("async def "))
                && !trimmed
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .nth(1)
                    .is_some_and(|name| name.starts_with('_'))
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
    let owned;
    let signature = if trimmed.contains("fn ") || trimmed.contains("function ") {
        function_header(trimmed)
    } else if lang == Lang::Python {
        owned = trimmed
            .split_once(':')
            .map(|(head, _)| format!("{head}:"))
            .unwrap_or_else(|| trimmed.to_string());
        owned.as_str()
    } else {
        trimmed
    };
    Some(truncate_sig(signature))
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

#[derive(Clone, Copy, PartialEq, Eq)]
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
    ["//", "/*", "#"]
        .iter()
        .filter_map(|marker| line.find(marker))
        .min()
        .map_or(line, |i| &line[..i])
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
    out
}

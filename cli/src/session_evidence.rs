//! Session-scoped, content-addressed Evidence Store, Tier-0 deterministic ingress folding,
//! and the `ringo context-server <session_dir>` stdio JSON-RPC MCP server.
//!
//! Large tool outputs (>80 lines or >4 KiB) are persisted verbatim under `<session_dir>/evidence/`
//! keyed by SHA-256 (`ev:<12-hex>`) and replaced in-stream with a compact head/tail preview and a
//! deterministic pointer stub (`ringo://ev/<id>#L1-L<N>`). Agents can then hydrate exact line
//! ranges or regex matches on demand via `ringo_hydrate`, bounded by Guardrail G4 (120 lines/call).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Tier-0 deterministic ingress folding thresholds.
pub const FOLD_LINE_THRESHOLD: usize = 80;
pub const FOLD_BYTE_THRESHOLD: usize = 4_096;
/// Lines kept in head and tail preview when folding an oversized output.
pub const FOLD_HEAD_LINES: usize = 12;
pub const FOLD_TAIL_LINES: usize = 12;
/// Guardrail G4: maximum number of lines returned by a single `ringo_hydrate` call.
pub const MAX_HYDRATE_LINES: usize = 120;
/// Guardrail G4: duplicate hydration count threshold before warning/de-duplication hint.
pub const DUPLICATE_HYDRATE_WARN: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvidenceEntry {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub lines: usize,
    pub bytes: usize,
    pub created_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldedOutput {
    /// Small enough to stay inline in the prompt/tool result without folding.
    Inline(String),
    /// Persisted verbatim to the session evidence store and replaced with a compact pointer stub.
    Folded { entry: EvidenceEntry, stub: String },
}

impl FoldedOutput {
    pub fn text(&self) -> &str {
        match self {
            FoldedOutput::Inline(s) => s,
            FoldedOutput::Folded { stub, .. } => stub,
        }
    }

    pub fn evidence_id(&self) -> Option<&str> {
        match self {
            FoldedOutput::Inline(_) => None,
            FoldedOutput::Folded { entry, .. } => Some(&entry.id),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HydrationSlice {
    pub id: String,
    pub start_line: usize,
    pub end_line: usize,
    pub total_lines: usize,
    pub truncated: bool,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchHit {
    pub id: String,
    pub source: String,
    pub line: usize,
    pub snippet: String,
}

/// Content-addressed evidence store rooted at `<session_dir>/evidence/`.
#[derive(Debug, Clone)]
pub struct SessionEvidenceStore {
    session_dir: PathBuf,
    root: PathBuf,
    blobs_dir: PathBuf,
    index_path: PathBuf,
    lock_dir: Option<PathBuf>,
}

impl SessionEvidenceStore {
    pub fn open(session_dir: &Path) -> Self {
        let root = session_dir.join("evidence");
        let blobs_dir = root.join("blobs");
        let index_path = root.join("index.jsonl");
        Self {
            session_dir: session_dir.to_path_buf(),
            root,
            blobs_dir,
            index_path,
            lock_dir: None,
        }
    }

    /// Task-scoped evidence rooted at `<task_dir>/blackboard/evidence/`, with ingest serialized by `blackboard.lock`.
    pub fn open_task(task_dir: &Path) -> Self {
        let session_dir = task_dir.join("blackboard");
        let root = session_dir.join("evidence");
        let blobs_dir = root.join("blobs");
        let index_path = root.join("index.jsonl");
        Self {
            session_dir,
            root,
            blobs_dir,
            index_path,
            lock_dir: Some(task_dir.to_path_buf()),
        }
    }

    /// True if at least one evidence blob has been recorded for this session.
    pub fn has_entries(&self) -> bool {
        self.index_path.metadata().map(|m| m.len() > 0).unwrap_or(false)
    }

    /// Computes the deterministic content-addressed evidence ID (`ev:<12-hex>`).
    pub fn content_id(content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        let digest = hasher.finalize();
        let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
        format!("ev:{hex}")
    }

    fn blob_path(&self, id: &str) -> Result<PathBuf, String> {
        let bare = id.strip_prefix("ev:").unwrap_or(id);
        if bare.is_empty() || bare.len() > 64 || !bare.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid evidence id '{id}'"));
        }
        Ok(self.blobs_dir.join(format!("{bare}.txt")))
    }

    /// Persists `content` verbatim (deduplicated by SHA-256) and returns its `EvidenceEntry`.
    pub fn ingest(&self, kind: &str, source: &str, content: &str) -> io::Result<EvidenceEntry> {
        let _guard = match &self.lock_dir {
            Some(dir) => {
                fs::create_dir_all(dir)?;
                Some(crate::blackboard_lock::acquire_blackboard_lock(dir)?)
            }
            None => None,
        };
        fs::create_dir_all(&self.blobs_dir)?;
        let id = Self::content_id(content);
        let bare = id.strip_prefix("ev:").unwrap_or(&id);
        let blob = self.blobs_dir.join(format!("{bare}.txt"));
        let lines = count_lines(content);
        let bytes = content.len();
        let created_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = EvidenceEntry {
            id: id.clone(),
            kind: kind.to_string(),
            source: source.to_string(),
            lines,
            bytes,
            created_unix,
        };
        if !blob.exists() {
            let tmp = self.blobs_dir.join(format!("{bare}.tmp.{}", std::process::id()));
            fs::write(&tmp, content)?;
            fs::rename(&tmp, &blob)?;
            let mut f = OpenOptions::new().create(true).append(true).open(&self.index_path)?;
            let line = serde_json::to_string(&entry).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            writeln!(f, "{line}")?;
        }
        Ok(entry)
    }

    /// Tier-0 deterministic ingress folding:
    /// Outputs exceeding `FOLD_LINE_THRESHOLD` lines or `FOLD_BYTE_THRESHOLD` bytes are stored
    /// verbatim in the evidence store and replaced with a compact head/tail preview + pointer stub.
    pub fn fold_tool_output(&self, kind: &str, source: &str, output: &str) -> io::Result<FoldedOutput> {
        let total_lines = count_lines(output);
        if total_lines <= FOLD_LINE_THRESHOLD && output.len() <= FOLD_BYTE_THRESHOLD {
            return Ok(FoldedOutput::Inline(output.to_string()));
        }
        let entry = self.ingest(kind, source, output)?;
        let stub = format_folded_stub(&entry, output);
        Ok(FoldedOutput::Folded { entry, stub })
    }

    /// Lists all indexed evidence entries in insertion order (deduplicated by ID).
    pub fn list_entries(&self) -> Vec<EvidenceEntry> {
        let Ok(file) = fs::File::open(&self.index_path) else {
            return Vec::new();
        };
        let mut reader = io::BufReader::new(file);
        let mut buf = Vec::new();
        let mut seen = HashMap::new();
        let mut out = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.strip_suffix('\n').unwrap_or(&line);
                    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
                    if let Ok(entry) = serde_json::from_str::<EvidenceEntry>(trimmed)
                        && seen.insert(entry.id.clone(), ()).is_none()
                    {
                        out.push(entry);
                    }
                }
            }
        }
        out
    }

    /// Counts unique indexed evidence entries while streaming line-by-line (matching `list_entries` schema validation).
    pub fn count_entries(&self) -> usize {
        let Ok(file) = fs::File::open(&self.index_path) else {
            return 0;
        };
        let mut reader = io::BufReader::new(file);
        let mut buf = Vec::new();
        let mut seen = std::collections::HashSet::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.strip_suffix('\n').unwrap_or(&line);
                    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
                    if let Ok(entry) = serde_json::from_str::<EvidenceEntry>(trimmed) {
                        seen.insert(entry.id);
                    }
                }
            }
        }
        seen.len()
    }

    fn resolve_path(&self, id: &str) -> Result<(PathBuf, bool), String> {
        if id == "record" || id == "record.md" {
            Ok((self.session_dir.join("record.md"), true))
        } else {
            Ok((self.blob_path(id)?, false))
        }
    }

    /// Reads the raw text of an evidence handle (or `"record.md"` for the session's conversation record).
    pub fn read_raw(&self, id: &str) -> Result<String, String> {
        let (path, is_record) = self.resolve_path(id)?;
        fs::read_to_string(&path).map_err(|e| {
            if is_record {
                format!("session record.md not available: {e}")
            } else {
                format!("evidence '{id}' not found in {}", self.root.display())
            }
        })
    }

    /// Hydrates a 1-indexed inclusive line slice from an evidence handle, enforcing Guardrail G4
    /// (`MAX_HYDRATE_LINES` cap per call).
    pub fn hydrate_lines(&self, id: &str, start_line: usize, end_line: usize) -> Result<HydrationSlice, String> {
        use std::fmt::Write as FmtWrite;
        let (path, is_record) = self.resolve_path(id)?;
        let file = fs::File::open(&path).map_err(|e| {
            if is_record {
                format!("session record.md not available: {e}")
            } else {
                format!("evidence '{id}' not found in {}", self.root.display())
            }
        })?;
        let mut reader = io::BufReader::new(file);
        let req_start = start_line.max(1);
        let req_end = if end_line == 0 {
            req_start.saturating_add(MAX_HYDRATE_LINES - 1)
        } else {
            end_line.max(req_start)
        };
        let cap_end = req_start.saturating_add(MAX_HYDRATE_LINES - 1);
        let collect_end = req_end.min(cap_end);

        let mut buf = String::new();
        let mut content = String::new();
        let mut last_line = String::new();
        let mut total_lines = 0usize;
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).map_err(|e| {
                if is_record {
                    format!("session record.md not available: {e}")
                } else {
                    format!("evidence '{id}' not found in {}", self.root.display())
                }
            })?;
            if n == 0 {
                break;
            }
            total_lines += 1;
            let trimmed = buf.lines().next().unwrap_or(""); // a `\r` is dropped only before a newline
            if total_lines >= req_start && total_lines <= collect_end {
                if !content.is_empty() {
                    content.push('\n');
                }
                let _ = write!(content, "{total_lines:>5} | {trimmed}");
            }
            if req_start > total_lines {
                last_line.clear();
                last_line.push_str(trimmed);
            }
        }
        if total_lines == 0 {
            return Ok(HydrationSlice {
                id: id.to_string(),
                start_line: 0,
                end_line: 0,
                total_lines: 0,
                truncated: false,
                content: String::new(),
                warning: None,
            });
        }
        let start = start_line.max(1).min(total_lines);
        let requested_end = if end_line == 0 {
            start.saturating_add(MAX_HYDRATE_LINES - 1)
        } else {
            end_line.max(start)
        };
        let max_end = start.saturating_add(MAX_HYDRATE_LINES - 1);
        let truncated = requested_end > max_end && max_end < total_lines;
        let actual_end = requested_end.min(max_end).min(total_lines);
        if req_start > total_lines {
            content.clear();
            let _ = write!(content, "{total_lines:>5} | {last_line}");
        }
        let warning = truncated.then(|| {
            format!(
                "Slice capped at {MAX_HYDRATE_LINES} lines (Guardrail G4). Request lines {}..={} to continue.",
                actual_end + 1,
                requested_end.min(total_lines)
            )
        });
        Ok(HydrationSlice {
            id: id.to_string(),
            start_line: start,
            end_line: actual_end,
            total_lines,
            truncated,
            content,
            warning,
        })
    }

    /// Hydrates lines matching a regex pattern inside a single evidence handle.
    pub fn hydrate_regex(&self, id: &str, pattern: &str, max_matches: usize) -> Result<Vec<SearchHit>, String> {
        const MAX_REGEX_PATTERN_BYTES: usize = 512;
        const MAX_REGEX_COMPILED_BYTES: usize = 256 * 1024;
        if pattern.len() > MAX_REGEX_PATTERN_BYTES {
            return Err(format!(
                "regex pattern too long ({} bytes, max {MAX_REGEX_PATTERN_BYTES})",
                pattern.len()
            ));
        }
        let re = regex::RegexBuilder::new(pattern)
            .size_limit(MAX_REGEX_COMPILED_BYTES)
            .dfa_size_limit(MAX_REGEX_COMPILED_BYTES)
            .build()
            .map_err(|e| format!("invalid or oversized regex '{pattern}': {e}"))?;
        let raw = self.read_raw(id)?;
        let cap = max_matches.clamp(1, MAX_HYDRATE_LINES);
        let mut hits = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            if re.is_match(line) {
                hits.push(SearchHit {
                    id: id.to_string(),
                    source: id.to_string(),
                    line: idx + 1,
                    snippet: truncate_chars(line, 200),
                });
                if hits.len() >= cap {
                    break;
                }
            }
        }
        Ok(hits)
    }

    /// Case-insensitive lexical search across all stored evidence blobs and `record.md`.
    pub fn search(&self, query: &str, max_results: usize) -> Vec<SearchHit> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let cap = max_results.clamp(1, 50);
        let mut hits = Vec::new();
        for entry in self.list_entries() {
            if let Ok(raw) = self.read_raw(&entry.id) {
                for (idx, line) in raw.lines().enumerate() {
                    if line.to_ascii_lowercase().contains(&needle) {
                        hits.push(SearchHit {
                            id: entry.id.clone(),
                            source: entry.source.clone(),
                            line: idx + 1,
                            snippet: truncate_chars(line, 200),
                        });
                        if hits.len() >= cap {
                            return hits;
                        }
                    }
                }
            }
        }
        if let Ok(record) = self.read_raw("record.md") {
            for (idx, line) in record.lines().enumerate() {
                if line.to_ascii_lowercase().contains(&needle) {
                    hits.push(SearchHit {
                        id: "record.md".into(),
                        source: "session conversation record".into(),
                        line: idx + 1,
                        snippet: truncate_chars(line, 200),
                    });
                    if hits.len() >= cap {
                        break;
                    }
                }
            }
        }
        hits
    }
}

fn count_lines(s: &str) -> usize {
    if s.is_empty() { 0 } else { s.lines().count() }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn format_folded_stub(entry: &EvidenceEntry, raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let total = lines.len();
    let mut out = String::new();
    out.push_str(&format!(
        "[folded output | {} | {} | {} | {}L | {}B | ringo://{}/#L1-L{}]\n",
        entry.id, entry.kind, entry.source, entry.lines, entry.bytes, entry.id, entry.lines
    ));
    if total <= FOLD_HEAD_LINES + FOLD_TAIL_LINES {
        // Triggered by byte size (long lines): show bounded prefix of first/last lines.
        for (i, line) in lines.iter().take(FOLD_HEAD_LINES).enumerate() {
            out.push_str(&format!("{:>5} | {}\n", i + 1, truncate_chars(line, 160)));
        }
        if total > FOLD_HEAD_LINES {
            out.push_str(&format!(
                "... ({} lines omitted; use ringo_hydrate with id=\"{}\") ...\n",
                total - FOLD_HEAD_LINES,
                entry.id
            ));
        }
    } else {
        for (i, line) in lines.iter().take(FOLD_HEAD_LINES).enumerate() {
            out.push_str(&format!("{:>5} | {}\n", i + 1, truncate_chars(line, 160)));
        }
        let omitted = total.saturating_sub(FOLD_HEAD_LINES + FOLD_TAIL_LINES);
        out.push_str(&format!(
            "... ({omitted} lines omitted; call ringo_hydrate(id=\"{}\", start_line={}, end_line={}) to inspect) ...\n",
            entry.id,
            FOLD_HEAD_LINES + 1,
            (FOLD_HEAD_LINES + 1 + 80).min(total)
        ));
        let tail_start = total - FOLD_TAIL_LINES;
        for (offset, line) in lines[tail_start..].iter().enumerate() {
            out.push_str(&format!(
                "{:>5} | {}\n",
                tail_start + offset + 1,
                truncate_chars(line, 160)
            ));
        }
    }
    out
}

/// `ringo context-server <session_dir>`: stdio JSON-RPC 2.0 MCP server mounted on Claude and Codex
/// sessions so models can deterministically hydrate folded evidence, search session records, and
/// inspect the Proof-Carrying State Ledger without breaking warm process pooling.
pub fn serve_context_mcp(session_dir: &Path, mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    const MAX_MCP_LINE_BYTES: usize = 1024 * 1024;
    let store = SessionEvidenceStore::open(session_dir);
    let mut hydration_counts: HashMap<(String, usize, usize), usize> = HashMap::new();
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let mut oversized = false;
        let mut eof = false;
        loop {
            let avail = input.fill_buf()?;
            if avail.is_empty() {
                eof = true;
                break;
            }
            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                if !oversized && buf.len() + pos <= MAX_MCP_LINE_BYTES {
                    buf.extend_from_slice(&avail[..pos]);
                } else {
                    oversized = true;
                }
                input.consume(pos + 1);
                break;
            }
            let len = avail.len();
            if !oversized && buf.len() + len <= MAX_MCP_LINE_BYTES {
                buf.extend_from_slice(avail);
            } else {
                oversized = true;
            }
            input.consume(len);
        }
        if eof && buf.is_empty() && !oversized {
            break;
        }
        if oversized || buf.is_empty() {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue; // notification
        };
        let result = match msg["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "ringo_ctx", "version": env!("CARGO_PKG_VERSION")}
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": [
                    {
                        "name": "ringo_hydrate",
                        "description": "Retrieve exact verbatim lines or regex matches from a folded evidence handle (e.g. 'ev:a1b2c3d4e5f6' or 'record.md'). Capped at 120 lines per call.",
                        "inputSchema": {
                            "type": "object",
                            "required": ["id"],
                            "properties": {
                                "id": {"type": "string", "description": "Evidence handle (e.g. 'ev:a1b2c3d4e5f6') or 'record.md'"},
                                "start_line": {"type": "integer", "description": "1-indexed starting line (default 1)"},
                                "end_line": {"type": "integer", "description": "1-indexed inclusive ending line (max 120 lines per call)"},
                                "regex": {"type": "string", "description": "Optional regex pattern to filter matching lines instead of slicing"}
                            }
                        }
                    },
                    {
                        "name": "ringo_evidence_search",
                        "description": "Search across all folded evidence blobs and the archived session record.md, or omit 'query' to list available evidence handles.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "query": {"type": "string", "description": "Case-insensitive substring to search for"},
                                "max_results": {"type": "integer", "description": "Maximum matches to return (default 20, max 50)"}
                            }
                        }
                    },
                    {
                        "name": "ringo_ledger_read",
                        "description": "Read the session's Proof-Carrying State Ledger (active constraints, superseded rules, refuted hypotheses, and recent compaction receipts).",
                        "inputSchema": {
                            "type": "object",
                            "properties": {}
                        }
                    }
                ]
            })),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or("");
                let args = &msg["params"]["arguments"];
                let outcome = match name {
                    "ringo_hydrate" => handle_hydrate(&store, args, &mut hydration_counts),
                    "ringo_evidence_search" => handle_search(&store, args),
                    "ringo_ledger_read" => handle_ledger_read(session_dir),
                    other => Err(format!("unknown context-server tool '{other}'")),
                };
                let is_err = outcome.is_err();
                Ok(json!({
                    "content": [{"type": "text", "text": outcome.unwrap_or_else(|e| e)}],
                    "isError": is_err
                }))
            }
            other => Err(json!({"code": -32601, "message": format!("no method {other}")})),
        };
        let reply = match result {
            Ok(res) => json!({"jsonrpc": "2.0", "id": id, "result": res}),
            Err(err) => json!({"jsonrpc": "2.0", "id": id, "error": err}),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}

fn handle_hydrate(
    store: &SessionEvidenceStore,
    args: &Value,
    counts: &mut HashMap<(String, usize, usize), usize>,
) -> Result<String, String> {
    let id = args["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ringo_hydrate requires a non-empty 'id'".to_string())?;
    if let Some(pattern) = args["regex"].as_str().filter(|s| !s.is_empty()) {
        let hits = store.hydrate_regex(id, pattern, 40)?;
        if hits.is_empty() {
            return Ok(format!("No matches for /{pattern}/ in {id}."));
        }
        let mut out = format!("Matches for /{pattern}/ in {id} ({} hits):\n", hits.len());
        for hit in hits {
            out.push_str(&format!("{:>5} | {}\n", hit.line, hit.snippet));
        }
        return Ok(out);
    }
    let start = args["start_line"].as_u64().unwrap_or(1) as usize;
    let end = args["end_line"].as_u64().unwrap_or(0) as usize;
    let slice = store.hydrate_lines(id, start, end)?;
    let key = (slice.id.clone(), slice.start_line, slice.end_line);
    let seen = counts.entry(key).or_insert(0);
    *seen += 1;

    let mut out = format!(
        "[{} | lines {}..={} of {}]\n{}",
        slice.id, slice.start_line, slice.end_line, slice.total_lines, slice.content
    );
    if let Some(warn) = slice.warning {
        out.push_str(&format!("\n[note: {warn}]"));
    }
    if *seen >= DUPLICATE_HYDRATE_WARN {
        out.push_str(&format!(
            "\n[guardrail G4: this exact slice was hydrated {} times; prefer reusing prior findings or narrowing with regex]",
            *seen
        ));
    }
    Ok(out)
}

fn handle_search(store: &SessionEvidenceStore, args: &Value) -> Result<String, String> {
    let query = args["query"].as_str().unwrap_or("").trim();
    if query.is_empty() {
        let entries = store.list_entries();
        if entries.is_empty() {
            return Ok("No folded evidence blobs stored in this session yet.".into());
        }
        let mut out = format!("Session evidence handles ({}):\n", entries.len());
        for e in entries {
            out.push_str(&format!(
                "- {} | {} | {} | {}L | {}B\n",
                e.id, e.kind, e.source, e.lines, e.bytes
            ));
        }
        return Ok(out);
    }
    let max_results = args["max_results"].as_u64().unwrap_or(20) as usize;
    let hits = store.search(query, max_results);
    if hits.is_empty() {
        return Ok(format!("No evidence matches for '{query}'."));
    }
    let mut out = format!("Search hits for '{query}' ({}):\n", hits.len());
    for hit in hits {
        out.push_str(&format!(
            "- {}#L{} ({}): {}\n",
            hit.id, hit.line, hit.source, hit.snippet
        ));
    }
    Ok(out)
}

fn handle_ledger_read(session_dir: &Path) -> Result<String, String> {
    let ledger = crate::state_ledger::StateLedger::load(session_dir);
    let brief = ledger.render_epoch_brief(0, SessionEvidenceStore::open(session_dir).count_entries(), None, true);
    Ok(brief.xml)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ringo-ev-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn small_output_stays_inline_and_large_output_folds_deterministically() {
        let dir = temp_dir("fold");
        let store = SessionEvidenceStore::open(&dir);

        let small = "ok\nline 2\n";
        let res = store.fold_tool_output("bash", "cargo check", small).unwrap();
        assert_eq!(res, FoldedOutput::Inline(small.to_string()));
        assert!(!store.has_entries());

        let big: String = (1..=150).map(|i| format!("log line {i}: payload\n")).collect();
        let res = store.fold_tool_output("bash", "cargo test", &big).unwrap();
        let FoldedOutput::Folded { entry, stub } = res else {
            panic!("expected folded output");
        };
        assert_eq!(entry.lines, 150);
        assert!(entry.id.starts_with("ev:"));
        assert!(stub.contains(&entry.id));
        assert!(stub.contains("log line 1: payload"));
        assert!(stub.contains("log line 150: payload"));
        assert!(stub.contains("ringo_hydrate"));
        assert!(store.has_entries());

        // Deduplication: folding identical content yields the exact same ID and single index entry.
        let res2 = store.fold_tool_output("bash", "cargo test", &big).unwrap();
        assert_eq!(res2.evidence_id(), Some(entry.id.as_str()));
        assert_eq!(store.list_entries().len(), 1);

        // Hydration enforces Guardrail G4 120-line cap.
        let slice = store.hydrate_lines(&entry.id, 1, 150).unwrap();
        assert_eq!(slice.start_line, 1);
        assert_eq!(slice.end_line, MAX_HYDRATE_LINES);
        assert!(slice.truncated);
        assert!(slice.warning.is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_context_server_lists_and_hydrates_and_flags_duplicate_slices() {
        let dir = temp_dir("mcp");
        let store = SessionEvidenceStore::open(&dir);
        let big: String = (1..=100).map(|i| format!("row {i} alpha={}\n", i * 2)).collect();
        let entry = store.ingest("bash", "test", &big).unwrap();

        let requests = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ringo_hydrate","arguments":{"id":entry.id,"start_line":10,"end_line":12}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ringo_hydrate","arguments":{"id":entry.id,"start_line":10,"end_line":12}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"ringo_hydrate","arguments":{"id":entry.id,"start_line":10,"end_line":12}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"ringo_evidence_search","arguments":{"query":"alpha=42"}}}),
        ];
        let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut out = Vec::new();
        serve_context_mcp(&dir, Cursor::new(input), &mut out).unwrap();

        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 6);
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "ringo_ctx");
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 3);
        let text3 = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text3.contains("row 10 alpha=20"));
        assert!(!text3.contains("guardrail G4"));
        let text5 = replies[4]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text5.contains("guardrail G4"));
        let text6 = replies[5]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text6.contains("alpha=42"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hydrate_regex_and_mcp_server_enforce_size_bounds() {
        let dir = temp_dir("bounds");
        let store = SessionEvidenceStore::open(&dir);
        let entry = store.ingest("bash", "test", "line 1\nline 2\n").unwrap();

        let long_pattern = "a".repeat(600);
        assert!(store.hydrate_regex(&entry.id, &long_pattern, 10).is_err());

        let oversized_line = format!("{}\n", "x".repeat(1024 * 1024 + 64));
        let ping = json!({"jsonrpc":"2.0","id":7,"method":"ping","params":{}});
        // a blank line is skipped, not taken as the end of input
        let input = format!("{oversized_line}\n\r\n{ping}\n");
        let mut out = Vec::new();
        serve_context_mcp(&dir, Cursor::new(input), &mut out).unwrap();
        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], 7);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn count_entries_matches_list_entries_on_malformed_lines_and_hydrate_clamps() {
        let dir = temp_dir("count-parity");
        let store = SessionEvidenceStore::open(&dir);
        let entry = store.ingest("bash", "test", "first\nsecond\nthird\n").unwrap();
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("evidence").join("index.jsonl"))
            .unwrap();
        use std::io::Write;
        f.write_all(b"{\"id\":\"partial-only\"}\n").unwrap();
        f.write_all(b"\xff\xfeinvalid-utf8\n").unwrap();
        drop(f);

        assert_eq!(store.count_entries(), 1);
        assert_eq!(store.list_entries().len(), 1);

        let clamped = store.hydrate_lines(&entry.id, 999, 1005).unwrap();
        assert_eq!(clamped.start_line, 3);
        assert_eq!(clamped.end_line, 3);
        assert_eq!(clamped.total_lines, 3);
        assert!(clamped.content.contains("third"), "{:?}", clamped.content);

        // a carriage return that ends no line is part of the evidence
        let bare = store.ingest("bash", "test", "first\r\nsecond\r").unwrap();
        let slice = store.hydrate_lines(&bare.id, 1, 2).unwrap();
        assert_eq!(slice.content, "    1 | first\n    2 | second\r");

        let _ = fs::remove_dir_all(&dir);
    }
}

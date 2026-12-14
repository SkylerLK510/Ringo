//! Native `Adapter::Local` worker (`ringo local-worker`): pure-Rust OpenAI-compatible HTTP/1.1
//! client + deterministic tool-calling loop with Tier-0 ingress folding (`SessionEvidenceStore`).
//!
//! Designed with zero extra Cargo dependencies so Ringo can run and benchmark deterministic
//! streaming compaction directly against local small models (Ollama, llama.cpp, MLX, vLLM).

use crate::session_evidence::SessionEvidenceStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_LOCAL_HOST: &str = "127.0.0.1";
pub const DEFAULT_LOCAL_PORT: u16 = 11434;
pub const DEFAULT_LOCAL_PATH: &str = "/v1/chat/completions";
pub const DEFAULT_LOCAL_MODEL: &str = "qwen2.5-coder:7b";
pub const DEFAULT_LOCAL_WINDOW: u64 = 32_768;
const MAX_TOOL_ROUNDS: usize = 12;

#[derive(Debug, Clone)]
pub struct LocalEndpoint {
    pub host_port: String,
    pub path: String,
}

impl LocalEndpoint {
    pub fn default_ollama() -> Self {
        Self {
            host_port: format!("{DEFAULT_LOCAL_HOST}:{DEFAULT_LOCAL_PORT}"),
            path: DEFAULT_LOCAL_PATH.to_string(),
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("http://")
            .unwrap_or(trimmed);
        if rest.contains("://") {
            return Err(format!("local worker only supports plain HTTP endpoints (got '{raw}')"));
        }
        let (hp, path) = match rest.split_once('/') {
            Some((h, p)) => (h.to_string(), format!("/{p}")),
            None => (rest.to_string(), DEFAULT_LOCAL_PATH.to_string()),
        };
        if hp.is_empty() {
            return Err("empty local endpoint host".into());
        }
        let host_port = if hp.contains(':') { hp } else { format!("{hp}:80") };
        Ok(Self { host_port, path })
    }
}

#[derive(Debug, Clone)]
pub struct LocalWorkerConfig {
    pub session_dir: PathBuf,
    pub cwd: PathBuf,
    pub endpoint: LocalEndpoint,
    pub model: String,
    pub window: u64,
    pub resume: Option<String>,
    pub allow_writes: bool,
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ThreadState {
    id: String,
    model: String,
    messages: Vec<Value>,
}

/// Entry point for `ringo local-worker [OPTIONS]`.
pub fn run_cli(args: &[String]) -> i32 {
    match parse_args(args) {
        Ok(cfg) => match run_worker(&cfg, &mut io::stdout().lock()) {
            Ok(()) => 0,
            Err(e) => {
                let _ = emit(&mut io::stdout().lock(), &json!({"type": "error", "message": e}));
                1
            }
        },
        Err(e) => {
            eprintln!("ringo local-worker: {e}");
            2
        }
    }
}

fn parse_args(args: &[String]) -> Result<LocalWorkerConfig, String> {
    let mut session_dir: Option<PathBuf> = None;
    let mut cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut endpoint = match std::env::var("RINGO_LOCAL_URL") {
        Ok(v) if !v.trim().is_empty() => LocalEndpoint::parse(&v)?,
        _ => LocalEndpoint::default_ollama(),
    };
    let mut model = std::env::var("RINGO_LOCAL_MODEL").unwrap_or_else(|_| DEFAULT_LOCAL_MODEL.to_string());
    let mut window = std::env::var("RINGO_LOCAL_WINDOW")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_LOCAL_WINDOW);
    let mut resume: Option<String> = None;
    let mut allow_writes = false;
    let mut prompt: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                session_dir = Some(PathBuf::from(args.get(i).ok_or("--dir requires a path")?));
            }
            "--cwd" => {
                i += 1;
                cwd = PathBuf::from(args.get(i).ok_or("--cwd requires a path")?);
            }
            "--url" => {
                i += 1;
                let raw = args.get(i).ok_or("--url requires an endpoint")?;
                endpoint = LocalEndpoint::parse(raw)?;
            }
            "--model" => {
                i += 1;
                model = args.get(i).ok_or("--model requires a model name")?.clone();
            }
            "--window" => {
                i += 1;
                window = args
                    .get(i)
                    .ok_or("--window requires an integer")?
                    .parse::<u64>()
                    .map_err(|_| "--window must be a positive integer")?;
            }
            "--resume" => {
                i += 1;
                resume = Some(args.get(i).ok_or("--resume requires a thread id")?.clone());
            }
            "--mode" => {
                i += 1;
                let mode = args.get(i).ok_or("--mode requires read|ask|auto")?;
                allow_writes = mode != "read";
            }
            "--prompt" => {
                i += 1;
                prompt = Some(args.get(i).ok_or("--prompt requires text")?.clone());
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }

    let prompt = match prompt {
        Some(p) => p,
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed to read prompt from stdin: {e}"))?;
            buf
        }
    };
    if prompt.trim().is_empty() {
        return Err("empty prompt".into());
    }
    let session_dir = session_dir.unwrap_or_else(|| cwd.join(".ringo-local"));
    Ok(LocalWorkerConfig {
        session_dir,
        cwd,
        endpoint,
        model,
        window,
        resume,
        allow_writes,
        prompt,
    })
}

fn emit(out: &mut impl Write, v: &Value) -> io::Result<()> {
    writeln!(out, "{v}")?;
    out.flush()
}

pub fn run_worker(cfg: &LocalWorkerConfig, out: &mut impl Write) -> Result<(), String> {
    run_worker_with(cfg, out, |body| http_post_json(&cfg.endpoint, body))
}

pub fn run_worker_with(
    cfg: &LocalWorkerConfig,
    out: &mut impl Write,
    mut post_json: impl FnMut(&Value) -> Result<Value, String>,
) -> Result<(), String> {
    let store = SessionEvidenceStore::open(&cfg.session_dir);
    let threads_dir = cfg.session_dir.join("local_threads");
    fs::create_dir_all(&threads_dir).map_err(|e| format!("create local_threads: {e}"))?;

    let (thread_id, mut messages) = match &cfg.resume {
        Some(id) => {
            let path = threads_dir.join(format!("{id}.json"));
            match fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<ThreadState>(&s).ok())
            {
                Some(state) => (state.id, state.messages),
                None => (id.clone(), default_system_messages()),
            }
        }
        None => {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (format!("local-{}-{nanos}", std::process::id()), default_system_messages())
        }
    };

    let _ = emit(out, &json!({"type": "session", "id": thread_id}));
    let _ = emit(out, &json!({"type": "model", "model": cfg.model, "window": cfg.window}));

    messages.push(json!({"role": "user", "content": cfg.prompt}));

    let tools = build_tool_schemas(cfg.allow_writes);
    let mut total_in: u64 = 0;
    let mut total_cached: u64 = 0;
    let mut total_out: u64 = 0;
    let mut last_context: u64 = 0;
    let mut final_reply = String::new();

    for round in 0..MAX_TOOL_ROUNDS {
        let _ = emit(
            out,
            &json!({"type": "activity", "text": if round == 0 { "thinking" } else { "continuing after tools" }}),
        );

        let body = json!({
            "model": cfg.model,
            "messages": messages,
            "tools": tools,
            "stream": false,
            "temperature": 0.2
        });

        let resp = post_json(&body)?;
        let usage = &resp["usage"];
        let prompt_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
        let cached_tokens = usage["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
        let completion_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);

        let uncached_in = prompt_tokens.saturating_sub(cached_tokens);
        total_in = total_in.saturating_add(uncached_in);
        total_cached = total_cached.saturating_add(cached_tokens);
        total_out = total_out.saturating_add(completion_tokens);
        last_context = prompt_tokens;

        let _ = emit(
            out,
            &json!({
                "type": "call",
                "input_tokens": uncached_in,
                "cached_tokens": cached_tokens,
                "output_tokens": completion_tokens
            }),
        );

        let choice = resp["choices"]
            .as_array()
            .and_then(|c| c.first())
            .ok_or_else(|| format!("local endpoint returned no choices: {resp}"))?;
        let msg = &choice["message"];
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let tool_calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();

        messages.push(msg.clone());

        if tool_calls.is_empty() {
            final_reply = content;
            if !final_reply.is_empty() {
                let _ = emit(out, &json!({"type": "reply", "text": final_reply}));
            }
            break;
        }

        for call in tool_calls {
            let call_id = call["id"].as_str().unwrap_or("call_0").to_string();
            let fn_name = call["function"]["name"].as_str().unwrap_or("");
            let raw_args = &call["function"]["arguments"];
            let args: Value = match raw_args {
                Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                Value::Object(_) => raw_args.clone(),
                _ => json!({}),
            };

            let tool_output = execute_local_tool(fn_name, &args, cfg, &store, out);
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": tool_output
            }));
        }
    }

    if final_reply.trim().is_empty() {
        return Err("local model ended without producing a final reply".into());
    }

    let state = ThreadState {
        id: thread_id.clone(),
        model: cfg.model.clone(),
        messages,
    };
    let path = threads_dir.join(format!("{thread_id}.json"));
    let _ = fs::write(
        &path,
        serde_json::to_string(&state).unwrap_or_else(|_| "{}".into()),
    );

    let _ = emit(
        out,
        &json!({
            "type": "done",
            "input_tokens": total_in,
            "cache_write": 0,
            "cache_read": total_cached,
            "output_tokens": total_out,
            "context": last_context
        }),
    );
    Ok(())
}

fn default_system_messages() -> Vec<Value> {
    vec![json!({
        "role": "system",
        "content": "You are a concise, precise coding agent running inside Ringo. \
                    Large tool outputs are automatically folded into Ringo's content-addressed \
                    evidence store with an ID like `ev:<hash>`. Never guess omitted lines; call \
                    `ringo_hydrate` or `ringo_evidence_search` to inspect exact lines."
    })]
}

fn build_tool_schemas(allow_writes: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file relative to the workspace root (or absolute path). Large files are automatically folded into the evidence store.",
                "parameters": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "ringo_hydrate",
                "description": "Retrieve exact verbatim lines or regex matches from a folded evidence handle (e.g. 'ev:a1b2c3d4e5f6' or 'record.md').",
                "parameters": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"},
                        "regex": {"type": "string"}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "ringo_evidence_search",
                "description": "Search across folded evidence blobs and archived session record.md, or omit query to list handles.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"},
                        "max_results": {"type": "integer"}
                    }
                }
            }
        }),
    ];
    if allow_writes {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Write or overwrite a file in the workspace.",
                "parameters": {
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"}
                    }
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Run a shell command in the workspace directory. Large stdout/stderr is folded into the evidence store.",
                "parameters": {
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": {"type": "string"}
                    }
                }
            }
        }));
    }
    tools
}

fn execute_local_tool(
    name: &str,
    args: &Value,
    cfg: &LocalWorkerConfig,
    store: &SessionEvidenceStore,
    out: &mut impl Write,
) -> String {
    match name {
        "read_file" => {
            let Some(rel) = args["path"].as_str() else {
                return "error: read_file requires 'path'".into();
            };
            let full = resolve_path(&cfg.cwd, rel);
            let _ = emit(out, &json!({"type": "read", "path": full.to_string_lossy()}));
            match fs::read_to_string(&full) {
                Ok(raw) => {
                    let sliced = slice_if_requested(&raw, args["start_line"].as_u64(), args["end_line"].as_u64());
                    match store.fold_tool_output("read_file", rel, &sliced) {
                        Ok(folded) => folded.text().to_string(),
                        Err(_) => sliced,
                    }
                }
                Err(e) => format!("error reading {rel}: {e}"),
            }
        }
        "write_file" => {
            if !cfg.allow_writes {
                return "error: writes are disabled in read-only mode".into();
            }
            let (Some(rel), Some(content)) = (args["path"].as_str(), args["content"].as_str()) else {
                return "error: write_file requires 'path' and 'content'".into();
            };
            let full = resolve_path(&cfg.cwd, rel);
            if let Some(parent) = full.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match fs::write(&full, content) {
                Ok(()) => {
                    let _ = emit(out, &json!({"type": "touched", "path": full.to_string_lossy()}));
                    let _ = emit(out, &json!({"type": "step", "text": format!("Write {rel}")}));
                    format!("wrote {} bytes to {rel}", content.len())
                }
                Err(e) => format!("error writing {rel}: {e}"),
            }
        }
        "run_command" => {
            if !cfg.allow_writes {
                return "error: run_command is disabled in read-only mode".into();
            }
            let Some(cmd_str) = args["command"].as_str() else {
                return "error: run_command requires 'command'".into();
            };
            let _ = emit(out, &json!({"type": "ran"}));
            let res = Command::new("/bin/sh")
                .arg("-c")
                .arg(cmd_str)
                .current_dir(&cfg.cwd)
                .output();
            match res {
                Ok(output) => {
                    let ok = output.status.success();
                    let code = output.status.code().unwrap_or(-1);
                    let prefix = if ok { "" } else { "✗ " };
                    let _ = emit(
                        out,
                        &json!({"type": "step", "text": format!("{prefix}$ {cmd_str} · exit {code}")}),
                    );
                    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if !stderr.is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str("[stderr]\n");
                        combined.push_str(&stderr);
                    }
                    match store.fold_tool_output("bash", cmd_str, &combined) {
                        Ok(folded) => format!("exit_code={code}\n{}", folded.text()),
                        Err(_) => format!("exit_code={code}\n{combined}"),
                    }
                }
                Err(e) => format!("error running command: {e}"),
            }
        }
        "ringo_hydrate" => {
            let Some(id) = args["id"].as_str() else {
                return "error: ringo_hydrate requires 'id'".into();
            };
            if let Some(pat) = args["regex"].as_str().filter(|s| !s.is_empty()) {
                match store.hydrate_regex(id, pat, 40) {
                    Ok(hits) => hits
                        .iter()
                        .map(|h| format!("{:>5} | {}", h.line, h.snippet))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(e) => format!("error: {e}"),
                }
            } else {
                let start = args["start_line"].as_u64().unwrap_or(1) as usize;
                let end = args["end_line"].as_u64().unwrap_or(0) as usize;
                match store.hydrate_lines(id, start, end) {
                    Ok(slice) => slice.content,
                    Err(e) => format!("error: {e}"),
                }
            }
        }
        "ringo_evidence_search" => {
            let q = args["query"].as_str().unwrap_or("").trim();
            if q.is_empty() {
                store
                    .list_entries()
                    .iter()
                    .map(|e| format!("{} | {} | {} | {}L", e.id, e.kind, e.source, e.lines))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                let max = args["max_results"].as_u64().unwrap_or(20) as usize;
                store
                    .search(q, max)
                    .iter()
                    .map(|h| format!("{}#L{}: {}", h.id, h.line, h.snippet))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        other => format!("error: unknown tool '{other}'"),
    }
}

fn resolve_path(cwd: &Path, rel: &str) -> PathBuf {
    let p = Path::new(rel);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn slice_if_requested(raw: &str, start: Option<u64>, end: Option<u64>) -> String {
    if start.is_none() && end.is_none() {
        return raw.to_string();
    }
    let lines: Vec<&str> = raw.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let s = start.unwrap_or(1).max(1) as usize;
    let e = end.unwrap_or(lines.len() as u64).max(s as u64) as usize;
    lines[(s.min(lines.len()) - 1)..e.min(lines.len())].join("\n")
}

/// Minimal, zero-dependency HTTP/1.1 JSON POST client over `std::net::TcpStream` for local
/// OpenAI-compatible inference servers (Ollama, llama.cpp, MLX, vLLM).
pub fn http_post_json(endpoint: &LocalEndpoint, body: &Value) -> Result<Value, String> {
    let payload = serde_json::to_string(body).map_err(|e| format!("serialize request: {e}"))?;

    let mut stream = TcpStream::connect(&endpoint.host_port)
        .map_err(|e| format!("could not connect to local model server at {}: {e}", endpoint.host_port))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        endpoint.path,
        endpoint.host_port,
        payload.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write HTTP request: {e}"))?;
    stream.flush().map_err(|e| format!("flush HTTP request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("read HTTP status: {e}"))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut chunked = false;
    loop {
        let mut header = String::new();
        let n = reader
            .read_line(&mut header)
            .map_err(|e| format!("read HTTP header: {e}"))?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            chunked = true;
        }
    }

    let raw_body = if chunked {
        read_chunked_body(&mut reader)?
    } else {
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .map_err(|e| format!("read HTTP body: {e}"))?;
        buf
    };

    let body_text = String::from_utf8_lossy(&raw_body);
    if !(200..300).contains(&status_code) {
        return Err(format!("local model HTTP {status_code}: {}", body_text.trim()));
    }
    serde_json::from_str(&body_text)
        .map_err(|e| format!("invalid JSON from local model server: {e} (body: {})", body_text.trim()))
}

fn read_chunked_body(reader: &mut impl BufRead) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .map_err(|e| format!("read chunk size: {e}"))?;
        if n == 0 {
            break;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("").trim();
        if hex.is_empty() {
            continue;
        }
        let size = usize::from_str_radix(hex, 16)
            .map_err(|e| format!("bad chunk size '{hex}': {e}"))?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        reader
            .read_exact(&mut chunk)
            .map_err(|e| format!("read chunk payload: {e}"))?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_worker_runs_tool_call_with_tier0_folding_and_parser_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "ringo-local-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let big_file = dir.join("big.log");
        let content: String = (1..=120).map(|i| format!("entry {i}: ok\n")).collect();
        fs::write(&big_file, &content).unwrap();

        let cfg = LocalWorkerConfig {
            session_dir: dir.join("session"),
            cwd: dir.clone(),
            endpoint: LocalEndpoint::default_ollama(),
            model: "qwen2.5-coder:7b".into(),
            window: 32_768,
            resume: None,
            allow_writes: false,
            prompt: "Inspect big.log".into(),
        };
        let mut round = 0usize;
        let mut out = Vec::new();
        run_worker_with(&cfg, &mut out, |req| {
            round += 1;
            if round == 1 {
                Ok(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_1",
                                "type": "function",
                                "function": {
                                    "name": "read_file",
                                    "arguments": "{\"path\":\"big.log\"}"
                                }
                            }]
                        }
                    }],
                    "usage": {"prompt_tokens": 120, "completion_tokens": 25}
                }))
            } else {
                let msgs = req["messages"].as_array().unwrap();
                let tool_msg = msgs.last().unwrap()["content"].as_str().unwrap();
                assert!(tool_msg.contains("[folded output | ev:"), "expected folded stub, got: {tool_msg}");
                assert!(tool_msg.contains("ringo_hydrate"));
                Ok(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "Read big.log cleanly with folded stub."
                        }
                    }],
                    "usage": {
                        "prompt_tokens": 240,
                        "completion_tokens": 12,
                        "prompt_tokens_details": {"cached_tokens": 100}
                    }
                }))
            }
        })
        .unwrap();

        let stream = String::from_utf8(out).unwrap();
        let mut parser = crate::parse::Parser::new(crate::parse::Style::Local);
        let mut saw_session = false;
        let mut saw_window = false;
        let mut saw_tokens = false;
        for line in stream.lines() {
            for note in parser.line(line) {
                match note {
                    crate::parse::Note::Session(_) => saw_session = true,
                    crate::parse::Note::Window(32_768) => saw_window = true,
                    crate::parse::Note::Tokens(t) => {
                        assert_eq!(t.cache_read, 100);
                        saw_tokens = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(parser.finish().is_ok());
        assert!(saw_session && saw_window && saw_tokens);
        assert_eq!(parser.reply(), "Read big.log cleanly with folded stub.");

        let store = SessionEvidenceStore::open(&cfg.session_dir);
        assert_eq!(store.list_entries().len(), 1);
        assert_eq!(store.list_entries()[0].lines, 120);

        let _ = fs::remove_dir_all(&dir);
    }
}

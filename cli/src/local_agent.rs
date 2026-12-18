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
pub const DEFAULT_LOCAL_MODEL: &str = "ringo-coder";
pub const DEFAULT_LOCAL_WINDOW: u64 = 32_768;
const MAX_TOOL_ROUNDS: usize = 12;
/// How long one `run_command` may run before it and everything it started are killed
/// (override with `RINGO_LOCAL_COMMAND_TIMEOUT_S`).
pub const DEFAULT_COMMAND_TIMEOUT_S: u64 = 120;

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
        let allow_remote = std::env::var("RINGO_LOCAL_ALLOW_REMOTE")
            .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
            .unwrap_or(false);
        Self::parse_with_policy(raw, allow_remote)
    }

    fn parse_with_policy(raw: &str, allow_remote: bool) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
            return Err("local endpoint must not contain control characters or whitespace".into());
        }
        let rest = trimmed.strip_prefix("http://").unwrap_or(trimmed);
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
        let host = if let Some(after_open) = hp.strip_prefix('[') {
            after_open
                .split_once(']')
                .map(|(h, _)| h)
                .ok_or_else(|| format!("invalid IPv6 host in '{raw}'"))?
        } else {
            hp.split_once(':').map(|(h, _)| h).unwrap_or(&hp)
        };
        if !allow_remote && !is_loopback_host(host) {
            return Err(format!(
                "refusing plain HTTP to non-loopback host '{host}' (set RINGO_LOCAL_ALLOW_REMOTE=1 to override)"
            ));
        }
        let host_port = if hp.starts_with('[') {
            if hp.contains("]:") { hp } else { format!("{hp}:80") }
        } else if hp.contains(':') {
            hp
        } else {
            format!("{hp}:80")
        };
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
    /// `run_command` is offered only when this is set (`--allow-commands` or `RINGO_LOCAL_COMMANDS=1`) and the mode is
    /// `auto`. Unlike Codex and Claude Code, the local worker has no OS sandbox and no way to ask the owner: a command
    /// it runs can do anything the owner's account can, so it is off unless the owner turns it on, and off in ask
    /// mode, where a command waits for the owner's yes.
    pub allow_commands: bool,
    pub command_timeout_s: u64,
    pub compact_handoff: bool,
    /// The shell's job id for this turn (`--turn`) and its restart epoch (`--epoch`), so the worker's trace spans and
    /// ledger entries carry the same turn as the shell's.
    pub turn_number: u32,
    pub epoch: u32,
    pub prompt: String,
    /// The owner's own always-ask rules (`--ask-rule`), checked with the shell's ALWAYS_ASK before any command: the
    /// worker cannot ask, so a command one of them names is not run.
    pub ask_rules: Vec<String>,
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
    let mut allow_commands = std::env::var("RINGO_LOCAL_COMMANDS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    let command_timeout_s = std::env::var("RINGO_LOCAL_COMMAND_TIMEOUT_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&t| t > 0)
        .unwrap_or(DEFAULT_COMMAND_TIMEOUT_S);
    let mut compact_handoff = false;
    let mut turn_number: u32 = 1;
    let mut epoch: u32 = 1;
    let mut prompt: Option<String> = None;
    let mut mode = "read";
    let mut ask_rules = Vec::new();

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
                mode = match args.get(i).map(String::as_str) {
                    Some(m @ ("read" | "ask" | "auto")) => m,
                    _ => return Err("--mode requires read|ask|auto".into()),
                };
                allow_writes = mode != "read";
            }
            "--ask-rule" => {
                i += 1;
                ask_rules.push(args.get(i).ok_or("--ask-rule requires a rule")?.clone());
            }
            "--allow-commands" => allow_commands = true,
            "--compact" => {
                compact_handoff = true;
            }
            "--turn" => {
                i += 1;
                turn_number = args
                    .get(i)
                    .ok_or("--turn requires an integer")?
                    .parse::<u32>()
                    .map_err(|_| "--turn must be a positive integer")?;
            }
            "--epoch" => {
                i += 1;
                epoch = args
                    .get(i)
                    .ok_or("--epoch requires an integer")?
                    .parse::<u32>()
                    .map_err(|_| "--epoch must be a positive integer")?;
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
    // in ask mode a command waits for the owner's yes, which the worker cannot ask for: it runs none
    let allow_commands = allow_commands && mode == "auto";
    Ok(LocalWorkerConfig {
        session_dir,
        cwd,
        endpoint,
        model,
        window,
        resume,
        allow_writes,
        allow_commands,
        command_timeout_s,
        compact_handoff,
        turn_number,
        epoch,
        prompt,
        ask_rules,
    })
}

/// Whether a command waits for the owner in every mode: the shell's ALWAYS_ASK, the owner's own rules, and any push
/// that can overwrite or delete what is on the remote, matched as the shell matches them for Claude.
fn asks_owner(own_rules: &[String], command: &str) -> bool {
    let rules: Vec<String> = crate::ALWAYS_ASK
        .iter()
        .map(|r| r.to_string())
        .chain(own_rules.iter().cloned())
        .collect();
    let p = crate::parse::Permission {
        id: String::new(),
        tool: "Bash".into(),
        input: json!({ "command": command }),
        what: command.to_string(),
        rule: String::new(),
    };
    crate::always_asks(&rules, &p)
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
    use crate::trace::{RuntimeProvenance, SpanExtras, SpanKind, SpanTokens, TraceChain, sha256_hex};
    let turn_started = std::time::Instant::now();
    let store = SessionEvidenceStore::open(&cfg.session_dir);
    let mut chain = TraceChain::open(&cfg.session_dir);
    let turn_uid = format!("e{}-#{}", cfg.epoch.max(1), cfg.turn_number.max(1));
    let threads_dir = cfg.session_dir.join("local_threads");
    fs::create_dir_all(&threads_dir).map_err(|e| format!("create local_threads: {e}"))?;

    // The owner's words go into the state ledger in the shell (`Session::handoff`), never here: what reaches the
    // worker on stdin also carries Ringo's brief and record, other agents' replies among them, and none of that may
    // become an owner rule. The worker only adds the files it reads.
    let mut ledger = crate::state_ledger::StateLedger::load(&cfg.session_dir);

    let turn_span = chain
        .record(
            None,
            &turn_uid,
            0,
            SpanKind::TurnStart,
            "local",
            Some(&cfg.model),
            &format!(
                "prompt ({} bytes): {}",
                cfg.prompt.len(),
                crate::parse::short(&cfg.prompt, 160)
            ),
            Vec::new(),
            None,
            None,
            None,
            None,
        )
        .ok();
    let turn_span_id = turn_span.as_ref().map(|s| s.span_id.clone());

    let (thread_id, mut messages) = match (&cfg.resume, cfg.compact_handoff) {
        (Some(id), false) => {
            let path = threads_dir.join(format!("{id}.json"));
            match fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<ThreadState>(&s).ok())
            {
                Some(state) => (state.id, state.messages),
                None => (id.clone(), default_system_messages()),
            }
        }
        _ => {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (
                format!("local-{}-{nanos}", std::process::id()),
                default_system_messages(),
            )
        }
    };

    // Pin runtime provenance (system prompt hash, model tag, endpoint, decoding config, active flags).
    let sys_prompt = messages.first().and_then(|m| m["content"].as_str()).unwrap_or("");
    let mut active_flags = std::collections::BTreeMap::new();
    active_flags.insert("compact_handoff".to_string(), cfg.compact_handoff.to_string());
    active_flags.insert("allow_writes".to_string(), cfg.allow_writes.to_string());
    active_flags.insert("allow_commands".to_string(), cfg.allow_commands.to_string());
    let _ = chain.record_with_extras(
        turn_span_id.clone(),
        &turn_uid,
        0,
        SpanKind::SessionManifest,
        "local",
        Some(&cfg.model),
        &format!("provenance manifest ({})", cfg.model),
        Vec::new(),
        None,
        None,
        None,
        None,
        SpanExtras {
            provenance: Some(RuntimeProvenance {
                model_tag: cfg.model.clone(),
                model_digest: std::env::var("RINGO_MODEL_DIGEST").ok().filter(|s| !s.is_empty()),
                adapter_sha256: std::env::var("RINGO_ADAPTER_SHA256").ok().filter(|s| !s.is_empty()),
                system_prompt_sha256: sha256_hex(sys_prompt.as_bytes()),
                endpoint: Some(format!("{}{}", cfg.endpoint.host_port, cfg.endpoint.path)),
                temperature: Some("0.2".to_string()),
                seed: None,
                num_ctx: Some(cfg.window),
                max_tokens: None,
                active_flags,
            }),
            ..Default::default()
        },
    );

    let user_content = if cfg.compact_handoff {
        let ev_count = store.list_entries().len();
        let mut brief = ledger.render_epoch_brief(cfg.turn_number.max(1), ev_count, Some(&cfg.cwd), true);
        let receipt = ledger.verify_and_sign(&mut brief, ev_count, Some(&cfg.cwd));
        let mut brief_feats = vec!["epoch_brief_injected".to_string()];
        if receipt.superseded_listed > 0 {
            brief_feats.push("superseded_constraints_listed".to_string());
        }
        let _ = chain.record_with_extras(
            turn_span_id.clone(),
            &turn_uid,
            0,
            SpanKind::EpochBriefFingerprinted,
            "local",
            Some(&cfg.model),
            &format!(
                "fingerprinted <ringo_epoch_brief> constraints={} superseded={} ev={}",
                receipt.active_constraints, receipt.superseded_listed, receipt.evidence_handles
            ),
            store.list_entries().into_iter().map(|e| e.id).collect(),
            Some(receipt.brief_sha256),
            None,
            Some(brief.xml.len()),
            None,
            SpanExtras {
                features_activated: brief_feats,
                ..Default::default()
            },
        );
        format!("{}\n\n{}", brief.xml, cfg.prompt)
    } else {
        cfg.prompt.clone()
    };

    let _ = emit(out, &json!({"type": "session", "id": thread_id}));
    let _ = emit(out, &json!({"type": "model", "model": cfg.model, "window": cfg.window}));

    messages.push(json!({"role": "user", "content": user_content}));

    let tools = build_tool_schemas(cfg.allow_writes, cfg.allow_writes && cfg.allow_commands);
    let mut total_in: u64 = 0;
    let mut total_cached: u64 = 0;
    let mut total_out: u64 = 0;
    let mut last_context: u64 = 0;
    let mut final_reply = String::new();
    let mut nudged_unknown_tool = false;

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

        let call_t0 = std::time::Instant::now();
        let resp = post_json(&body)?;
        let call_ms = call_t0.elapsed().as_millis() as u64;
        let usage = &resp["usage"];
        let has_usage = usage["prompt_tokens"].is_u64() || usage["completion_tokens"].is_u64();
        let prompt_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
        let cached_tokens = usage["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
        let completion_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
        let reasoning_tokens = usage["completion_tokens_details"]["reasoning_tokens"].as_u64();

        let uncached_in = prompt_tokens.saturating_sub(cached_tokens);
        total_in = total_in.saturating_add(uncached_in);
        total_cached = total_cached.saturating_add(cached_tokens);
        total_out = total_out.saturating_add(completion_tokens);
        last_context = prompt_tokens;

        let model_span = chain
            .record(
                turn_span_id.clone(),
                &turn_uid,
                call_ms,
                SpanKind::ModelCall,
                "local",
                Some(&cfg.model),
                &format!("round {} ({})", round + 1, cfg.model),
                Vec::new(),
                None,
                None,
                None,
                Some(SpanTokens {
                    input: uncached_in,
                    cache_read: cached_tokens,
                    output: completion_tokens,
                    context: prompt_tokens,
                    reasoning: reasoning_tokens,
                    is_rollup: false,
                    usage_known: Some(has_usage),
                }),
            )
            .ok();
        let model_span_id = model_span
            .as_ref()
            .map(|s| s.span_id.clone())
            .or_else(|| turn_span_id.clone());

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
        let mut tool_calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();

        if tool_calls.is_empty() {
            tool_calls = extract_content_tool_calls(&content, round);
            if !tool_calls.is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": tool_calls
                }));
            } else {
                messages.push(msg.clone());
            }
        } else {
            messages.push(msg.clone());
        }

        if tool_calls.is_empty() {
            // Small models often "call" a function they just read (`{"name": "merge", ...}`) or give the
            // answer in that shape. That is not an answer: say once that it is not a tool and ask again.
            if !nudged_unknown_tool
                && round + 1 < MAX_TOOL_ROUNDS
                && let Some(name) = unknown_tool_call_name(&content)
            {
                nudged_unknown_tool = true;
                messages.push(json!({
                    "role": "user",
                    "content": format!(
                        "`{name}` is not a tool you can call. Work out the answer yourself from what you have \
                         read, and reply with the answer in the format the question asked for."
                    )
                }));
                continue;
            }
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

            let tool_t0 = std::time::Instant::now();
            let tool_output = execute_local_tool(
                fn_name,
                &args,
                cfg,
                &store,
                &mut ledger,
                &mut chain,
                model_span_id.clone(),
                &turn_uid,
                out,
            );
            let _ = chain.record(
                model_span_id.clone(),
                &turn_uid,
                tool_t0.elapsed().as_millis() as u64,
                SpanKind::ToolCall,
                "local",
                Some(&cfg.model),
                &tool_label(fn_name, &args),
                Vec::new(),
                None,
                None,
                Some(tool_output.len()),
                None,
            );
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": tool_output
            }));
        }
    }
    let _ = chain.record(
        turn_span_id,
        &turn_uid,
        turn_started.elapsed().as_millis() as u64,
        SpanKind::TurnEnd,
        "local",
        Some(&cfg.model),
        &format!("completed ({} chars reply)", final_reply.len()),
        Vec::new(),
        None,
        None,
        None,
        Some(SpanTokens {
            input: total_in,
            cache_read: total_cached,
            output: total_out,
            context: last_context,
            reasoning: None,
            is_rollup: true,
            usage_known: Some(true),
        }),
    );

    if final_reply.trim().is_empty() {
        return Err("local model ended without producing a final reply".into());
    }

    let state = ThreadState {
        id: thread_id.clone(),
        model: cfg.model.clone(),
        messages,
    };
    let path = threads_dir.join(format!("{thread_id}.json"));
    let _ = fs::write(&path, serde_json::to_string(&state).unwrap_or_else(|_| "{}".into()));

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

fn build_tool_schemas(allow_writes: bool, allow_commands: bool) -> Vec<Value> {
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
    }
    if allow_commands {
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

/// A tool call as the trace shows it: the tool and what it named, never a written file's content.
fn tool_label(name: &str, args: &Value) -> String {
    let target = ["path", "command", "id", "query"]
        .iter()
        .find_map(|k| args[*k].as_str())
        .unwrap_or("");
    format!("{name}({})", crate::parse::short(target, 120))
}

const LOCAL_TOOL_NAMES: &[&str] = &[
    "read_file",
    "write_file",
    "run_command",
    "ringo_hydrate",
    "ringo_evidence_search",
];

/// Fallback parser for local models (e.g. Qwen2.5-Coder on Ollama) that emit JSON tool calls
/// directly inside `message.content` (optionally wrapped in markdown fences or `<tool_call>` tags)
/// instead of populating the structured `message.tool_calls` array.
///
/// Qwen2.5-Coder 7B often writes a whole plan as several JSON objects on separate lines, e.g. a
/// `read_file` followed by a `ringo_hydrate` on a placeholder handle it has not seen yet. Only the
/// first known call is kept: the later ones depend on results the model has not read, and it gets
/// another round to ask again once it has.
fn extract_content_tool_calls(content: &str, round: usize) -> Vec<Value> {
    let mut s = content.trim();
    if s.is_empty() {
        return Vec::new();
    }
    if let Some(rest) = s.strip_prefix("<tool_call>") {
        s = rest.trim();
        if let Some((inner, _)) = s.split_once("</tool_call>") {
            s = inner.trim();
        }
    }
    if s.starts_with("```")
        && let Some(after_open) = s.split_once('\n').map(|(_, r)| r)
    {
        s = after_open.trim();
        if let Some(inner) = s.strip_suffix("```") {
            s = inner.trim();
        }
    }
    // A stream of one or more JSON values (one object, an array, or objects on separate lines).
    // Stop at the first value that does not parse; if none parse, this is not a tool call.
    let mut values = Vec::new();
    for value in serde_json::Deserializer::from_str(s).into_iter::<Value>() {
        match value {
            Ok(v) => values.push(v),
            Err(_) => break,
        }
    }
    let candidates: Vec<&Value> = values
        .iter()
        .flat_map(|v| match v {
            Value::Object(_) => vec![v],
            Value::Array(arr) => arr.iter().collect(),
            _ => Vec::new(),
        })
        .collect();
    let mut out = Vec::new();
    for (idx, obj) in candidates.into_iter().enumerate() {
        let Some(name) = obj.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if !LOCAL_TOOL_NAMES.contains(&name) {
            continue;
        }
        let args_val = obj
            .get("arguments")
            .or_else(|| obj.get("parameters"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let args_str = match args_val {
            Value::String(s) => s,
            other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
        };
        out.push(json!({
            "id": format!("call_text_{round}_{idx}"),
            "type": "function",
            "function": {
                "name": name,
                "arguments": args_str
            }
        }));
        break;
    }
    out
}

/// The name in a reply that is only a call-shaped JSON object (`{"name": ..}` with at most `arguments` or
/// `parameters` beside it) naming something that is not one of the worker's tools.
fn unknown_tool_call_name(content: &str) -> Option<String> {
    let mut s = content.trim();
    if s.starts_with("```") {
        s = s.split_once('\n').map(|(_, rest)| rest).unwrap_or("").trim();
        s = s.strip_suffix("```").unwrap_or(s).trim();
    }
    let Value::Object(obj) = serde_json::from_str::<Value>(s).ok()? else {
        return None;
    };
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "name" | "arguments" | "parameters"))
    {
        return None;
    }
    let name = obj.get("name")?.as_str()?;
    (!LOCAL_TOOL_NAMES.contains(&name)).then(|| name.to_string())
}

/// Bytes of a `read_file` result shown to the model as-is: a quarter of the context window at about three
/// bytes a token. A file the model asked to read that fits is worth more whole than as a folded stub that a
/// small model will not hydrate; larger files still fold.
fn read_inline_budget(window_tokens: u64) -> usize {
    usize::try_from(window_tokens.saturating_mul(3) / 4).unwrap_or(usize::MAX)
}

#[allow(clippy::too_many_arguments)]
fn execute_local_tool(
    name: &str,
    args: &Value,
    cfg: &LocalWorkerConfig,
    store: &SessionEvidenceStore,
    ledger: &mut crate::state_ledger::StateLedger,
    chain: &mut crate::trace::TraceChain,
    parent_span_id: Option<String>,
    turn_uid: &str,
    out: &mut impl Write,
) -> String {
    use crate::session_evidence::FoldedOutput;
    use crate::trace::SpanKind;
    match name {
        "read_file" => {
            let Some(rel) = args["path"].as_str() else {
                return "error: read_file requires 'path'".into();
            };
            let full = match confine_path(&cfg.cwd, rel) {
                Ok(p) => p,
                Err(e) => return format!("error: {e}"),
            };
            let _ = emit(out, &json!({"type": "read", "path": full.to_string_lossy()}));
            match fs::read_to_string(&full) {
                Ok(raw) => {
                    let _ = ledger.track_file(cfg.turn_number.max(1), rel, Some(&cfg.cwd));
                    let sliced = slice_if_requested(&raw, args["start_line"].as_u64(), args["end_line"].as_u64());
                    if sliced.len() <= read_inline_budget(cfg.window) {
                        return sliced;
                    }
                    match store.fold_tool_output("read_file", rel, &sliced) {
                        Ok(FoldedOutput::Folded { entry, stub }) => {
                            let _ = chain.record(
                                parent_span_id,
                                turn_uid,
                                0,
                                SpanKind::IngressFold,
                                "local",
                                Some(&cfg.model),
                                &format!("folded read_file {rel} ({}L)", entry.lines),
                                vec![entry.id],
                                None,
                                Some(sliced.len()),
                                Some(stub.len()),
                                None,
                            );
                            stub
                        }
                        Ok(FoldedOutput::Inline(text)) => text,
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
            let full = match confine_path(&cfg.cwd, rel) {
                Ok(p) => p,
                Err(e) => return format!("error: {e}"),
            };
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
            if !cfg.allow_commands {
                return "error: run_command is off (the owner can turn it on with RINGO_LOCAL_COMMANDS=1)".into();
            }
            let Some(cmd_str) = args["command"].as_str() else {
                return "error: run_command requires 'command'".into();
            };
            if asks_owner(&cfg.ask_rules, cmd_str) {
                let _ = emit(
                    out,
                    &json!({"type": "step", "text": format!("✗ $ {cmd_str} · not run: an always-ask rule names it")}),
                );
                return "error: not run: an always-ask rule names this command, so it needs the owner's yes, which this \
                        worker cannot ask for. Leave it to the owner and say what you would run."
                    .into();
            }
            let _ = emit(out, &json!({"type": "ran"}));
            let res = run_with_timeout(cmd_str, &cfg.cwd, Duration::from_secs(cfg.command_timeout_s));
            match res {
                Ok((output, timed_out)) => {
                    let ok = output.status.success();
                    let code = output.status.code().unwrap_or(-1);
                    if timed_out {
                        let _ = emit(
                            out,
                            &json!({"type": "step", "text": format!("✗ $ {cmd_str} · killed after {}s", cfg.command_timeout_s)}),
                        );
                        return format!(
                            "error: command killed after {}s without finishing (RINGO_LOCAL_COMMAND_TIMEOUT_S)",
                            cfg.command_timeout_s
                        );
                    }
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
                        Ok(FoldedOutput::Folded { entry, stub }) => {
                            let _ = chain.record(
                                parent_span_id,
                                turn_uid,
                                0,
                                SpanKind::IngressFold,
                                "local",
                                Some(&cfg.model),
                                &format!("folded bash {cmd_str} ({}L)", entry.lines),
                                vec![entry.id],
                                None,
                                Some(combined.len()),
                                Some(stub.len()),
                                None,
                            );
                            format!("exit_code={code}\n{stub}")
                        }
                        Ok(FoldedOutput::Inline(text)) => format!("exit_code={code}\n{text}"),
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
            let mut hyd_feats = vec!["evidence_hydrated".to_string()];
            let mut hyd_coords: Option<crate::trace::EvidenceCoords> = None;
            let result = if let Some(pat) = args["regex"].as_str().filter(|s| !s.is_empty()) {
                hyd_feats.push("hydrate_regex".to_string());
                match store.hydrate_regex(id, pat, 40) {
                    Ok(hits) => {
                        let rendered = hits
                            .iter()
                            .map(|h| format!("{:>5} | {}", h.line, h.snippet))
                            .collect::<Vec<_>>()
                            .join("\n");
                        hyd_coords = Some(crate::trace::EvidenceCoords {
                            path: None,
                            byte_start: None,
                            byte_len: Some(rendered.len()),
                            line_start: hits.first().map(|h| h.line),
                            line_end: hits.last().map(|h| h.line),
                            slice_sha256: crate::trace::sha256_hex(rendered.as_bytes()),
                            clamped: false,
                        });
                        rendered
                    }
                    Err(e) => format!("error: {e}"),
                }
            } else {
                let start = args["start_line"].as_u64().unwrap_or(1) as usize;
                let end = args["end_line"].as_u64().unwrap_or(0) as usize;
                match store.hydrate_lines(id, start, end) {
                    Ok(slice) => {
                        let clamped = slice.warning.is_some();
                        if clamped {
                            hyd_feats.push("g4_slice_clamped".to_string());
                        }
                        hyd_coords = Some(crate::trace::EvidenceCoords {
                            path: None,
                            byte_start: None,
                            byte_len: Some(slice.content.len()),
                            line_start: Some(slice.start_line),
                            line_end: Some(slice.end_line),
                            slice_sha256: crate::trace::sha256_hex(slice.content.as_bytes()),
                            clamped,
                        });
                        let mut text = format!(
                            "[{} | lines {}..={} of {}]\n{}",
                            slice.id, slice.start_line, slice.end_line, slice.total_lines, slice.content
                        );
                        if let Some(warn) = slice.warning {
                            text.push_str(&format!("\n[note: {warn}]"));
                        }
                        text
                    }
                    Err(e) => format!("error: {e}"),
                }
            };
            let _ = chain.record_with_extras(
                parent_span_id,
                turn_uid,
                0,
                SpanKind::EvidenceHydrate,
                "local",
                Some(&cfg.model),
                &format!("hydrate {id}"),
                vec![id.to_string()],
                None,
                None,
                Some(result.len()),
                None,
                crate::trace::SpanExtras {
                    evidence_coords: hyd_coords,
                    features_activated: hyd_feats,
                    ..Default::default()
                },
            );
            result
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

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Resolves a tool-supplied path inside the workspace. Absolute paths, `..`, symlinks pointing outside `cwd`,
/// and dangling symlinks (whose `Path::exists()` would be false) are refused.
fn confine_path(cwd: &Path, rel: &str) -> Result<PathBuf, String> {
    use std::path::Component;
    let p = Path::new(rel.trim());
    if p.as_os_str().is_empty() {
        return Err("empty path".into());
    }
    if !p
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(format!(
            "'{rel}' is outside the workspace (use a relative path without '..')"
        ));
    }
    let root = fs::canonicalize(cwd).map_err(|e| format!("workspace {}: {e}", cwd.display()))?;
    let mut cur = cwd.to_path_buf();
    for comp in p.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    // Check symlinks (including dangling ones) and existing directories/files against `root`.
                    let real = fs::canonicalize(&cur).map_err(|_| {
                        if meta.file_type().is_symlink() {
                            format!("'{rel}' traverses a dangling symlink")
                        } else {
                            format!("'{rel}' could not be resolved inside the workspace")
                        }
                    })?;
                    if !real.starts_with(&root) {
                        return Err(format!("'{rel}' leads outside the workspace"));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    // Remaining segments do not exist yet; their parent has already been verified inside `root`.
                }
                Err(e) => return Err(format!("{rel}: {e}")),
            }
        }
    }
    Ok(cur)
}

/// Runs `sh -c cmd` in `cwd`, killing it and every process it started once `limit` passes.
/// Returns the output and whether it was killed.
fn run_with_timeout(cmd: &str, cwd: &Path, limit: Duration) -> io::Result<(std::process::Output, bool)> {
    use std::process::Stdio;
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + limit;
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            timed_out = true;
            #[cfg(unix)]
            // SAFETY: `kill` with a negative pid signals the process group `process_group(0)` created above.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok((std::process::Output { status, stdout, stderr }, timed_out))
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
        let size = usize::from_str_radix(hex, 16).map_err(|e| format!("bad chunk size '{hex}': {e}"))?;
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
        // Larger than read_inline_budget(16_384), so the read folds.
        let content: String = (1..=1500).map(|i| format!("entry {i}: ok\n")).collect();
        fs::write(&big_file, &content).unwrap();

        let cfg = LocalWorkerConfig {
            session_dir: dir.join("session"),
            cwd: dir.clone(),
            endpoint: LocalEndpoint::default_ollama(),
            model: "ringo-coder".into(),
            window: 16_384,
            resume: None,
            allow_writes: false,
            allow_commands: false,
            command_timeout_s: DEFAULT_COMMAND_TIMEOUT_S,
            compact_handoff: false,
            turn_number: 1,
            epoch: 1,
            prompt: "Inspect big.log".into(),
            ask_rules: Vec::new(),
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
                assert!(
                    tool_msg.contains("[folded output | ev:"),
                    "expected folded stub, got: {tool_msg}"
                );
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
                    crate::parse::Note::Window(16_384) => saw_window = true,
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
        let (audit, _) = crate::trace::TraceChain::audit(&cfg.session_dir);
        assert!(audit.chain_intact);
        assert_eq!(audit.ingress_folds, 1);
        assert!(audit.bytes_saved() > 0);
        assert_eq!(parser.reply(), "Read big.log cleanly with folded stub.");

        let store = SessionEvidenceStore::open(&cfg.session_dir);
        assert_eq!(store.list_entries().len(), 1);
        assert_eq!(store.list_entries()[0].lines, 1500);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_tools_stay_inside_the_workspace() {
        let dir = std::env::temp_dir().join(format!("ringo-local-confine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        assert!(confine_path(&dir, "src/new.rs").is_ok());
        assert!(confine_path(&dir, "./README.md").is_ok());
        assert!(confine_path(&dir, "/etc/passwd").is_err());
        assert!(confine_path(&dir, "../outside.txt").is_err());
        assert!(confine_path(&dir, "src/../../outside.txt").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("escape")).unwrap();
            assert!(confine_path(&dir, "escape/x.txt").is_err());
            // Dangling symlink pointing outside the workspace must also be refused.
            let outside_missing = std::env::temp_dir().join(format!("ringo-dangling-target-{}", std::process::id()));
            let _ = fs::remove_file(&outside_missing);
            std::os::unix::fs::symlink(&outside_missing, dir.join("dangling_leaf")).unwrap();
            assert!(confine_path(&dir, "dangling_leaf").is_err());
            assert!(confine_path(&dir, "dangling_leaf/child.txt").is_err());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_endpoint_rejects_crlf_and_non_loopback_by_default() {
        assert!(LocalEndpoint::parse_with_policy("127.0.0.1:11434/v1/chat/completions", false).is_ok());
        assert!(LocalEndpoint::parse_with_policy("localhost:11434/v1/chat/completions", false).is_ok());
        assert!(LocalEndpoint::parse_with_policy("[::1]:11434/v1/chat/completions", false).is_ok());
        assert!(LocalEndpoint::parse_with_policy("127.0.0.1:11434/v1\r\nX-Test: 1", false).is_err());
        assert!(LocalEndpoint::parse_with_policy("127.0.0.1:11434/v1 bad", false).is_err());
        assert!(LocalEndpoint::parse_with_policy("remote.invalid:11434/v1/chat/completions", false).is_err());
        assert!(LocalEndpoint::parse_with_policy("remote.invalid:11434/v1/chat/completions", true).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_command_past_its_time_limit_is_killed() {
        let dir = std::env::temp_dir();
        let started = std::time::Instant::now();
        let (_, timed_out) = run_with_timeout("sleep 30", &dir, Duration::from_millis(300)).unwrap();
        assert!(timed_out);
        assert!(started.elapsed() < Duration::from_secs(10));
        let (output, timed_out) = run_with_timeout("echo hi", &dir, Duration::from_secs(10)).unwrap();
        assert!(!timed_out);
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi");
    }

    #[test]
    fn run_command_is_offered_only_when_turned_on() {
        let names = |tools: Vec<Value>| -> Vec<String> {
            tools
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap_or("").to_string())
                .collect()
        };
        assert!(!names(build_tool_schemas(true, false)).contains(&"run_command".to_string()));
        assert!(names(build_tool_schemas(true, true)).contains(&"run_command".to_string()));
        assert!(!names(build_tool_schemas(false, false)).contains(&"write_file".to_string()));
    }

    #[test]
    fn ask_mode_runs_no_command_whatever_the_switch_says() {
        let parsed = |args: &[&str]| {
            let mut all: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            all.extend(["--prompt".to_string(), "x".to_string()]);
            parse_args(&all).map(|c| (c.allow_writes, c.allow_commands))
        };
        assert_eq!(parsed(&["--mode", "ask", "--allow-commands"]), Ok((true, false)));
        assert_eq!(parsed(&["--mode", "auto", "--allow-commands"]), Ok((true, true)));
        assert_eq!(parsed(&["--mode", "read", "--allow-commands"]), Ok((false, false)));
        assert_eq!(
            parsed(&["--allow-commands"]),
            Ok((false, false)),
            "read unless told otherwise"
        );
        assert!(parsed(&["--mode", "yolo"]).is_err());
        let cfg = parse_args(&["--ask-rule", "Bash(make deploy:*)", "--prompt", "x"].map(String::from)).unwrap();
        assert_eq!(cfg.ask_rules, ["Bash(make deploy:*)"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_an_always_ask_rule_names_is_not_run() {
        let dir = std::env::temp_dir().join(format!("ringo-local-always-ask-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = LocalWorkerConfig {
            session_dir: dir.join("session"),
            cwd: dir.clone(),
            endpoint: LocalEndpoint::default_ollama(),
            model: "ringo-coder".into(),
            window: 16_384,
            resume: None,
            allow_writes: true,
            allow_commands: true,
            command_timeout_s: DEFAULT_COMMAND_TIMEOUT_S,
            compact_handoff: false,
            turn_number: 1,
            epoch: 1,
            prompt: "x".into(),
            ask_rules: vec!["Bash(make deploy:*)".into()],
        };
        let store = SessionEvidenceStore::open(&cfg.session_dir);
        let mut ledger = crate::state_ledger::StateLedger::load(&cfg.session_dir);
        let mut chain = crate::trace::TraceChain::open(&cfg.session_dir);
        let mut run = |command: &str| {
            let mut out = Vec::new();
            let args = json!({ "command": command });
            let said = execute_local_tool(
                "run_command",
                &args,
                &cfg,
                &store,
                &mut ledger,
                &mut chain,
                None,
                "e1-#1",
                &mut out,
            );
            (said, String::from_utf8(out).unwrap())
        };
        // the shell's ALWAYS_ASK (sudo, by its path too), a push that rewrites the remote, and the owner's own rule
        for command in [
            "touch held-1 && sudo -n true",
            "touch held-2; /usr/bin/sudo -n true",
            "touch held-3 && git push origin main --force-with-lease",
            "touch held-4 && make deploy",
        ] {
            let (said, events) = run(command);
            assert!(
                said.starts_with("error: not run: an always-ask rule"),
                "{command}: {said}"
            );
            assert!(!events.contains(r#""type":"ran""#), "{events}");
        }
        assert!(
            (1..=4).all(|n| !dir.join(format!("held-{n}")).exists()),
            "none of them ran"
        );
        // any other command runs as before
        let (said, _) = run("touch ran");
        assert!(said.starts_with("exit_code=0"), "{said}");
        assert!(dir.join("ran").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_content_tool_calls_handles_raw_fenced_and_xml_json() {
        let raw = r#"{"name": "read_file", "arguments": {"path": "cli/src/context_policy.rs"}}"#;
        let parsed = extract_content_tool_calls(raw, 0);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["function"]["name"], "read_file");
        let args_str = parsed[0]["function"]["arguments"].as_str().unwrap();
        let args_json: Value = serde_json::from_str(args_str).unwrap();
        assert_eq!(args_json["path"], "cli/src/context_policy.rs");

        let fenced = "```json\n{\"name\": \"ringo_hydrate\", \"arguments\": {\"id\": \"ev:abc123\", \"start_line\": 1, \"end_line\": 20}}\n```";
        let parsed_fenced = extract_content_tool_calls(fenced, 1);
        assert_eq!(parsed_fenced.len(), 1);
        assert_eq!(parsed_fenced[0]["function"]["name"], "ringo_hydrate");

        let tagged = "<tool_call>\n{\"name\": \"ringo_evidence_search\", \"arguments\": {\"query\": \"LOCAL_TTL_S\"}}\n</tool_call>";
        let parsed_tagged = extract_content_tool_calls(tagged, 2);
        assert_eq!(parsed_tagged.len(), 1);
        assert_eq!(parsed_tagged[0]["function"]["name"], "ringo_evidence_search");

        // Qwen2.5-Coder 7B writing its whole plan as JSON lines: keep only the first known call.
        let plan = "{\"name\": \"read_file\", \"arguments\": {\"path\": \"duplex_log.py\"}}\n{\"name\": \"ringo_hydrate\", \"arguments\": {\"id\": \"ev:<hash>\"}}\n{\"name\": \"eval\", \"arguments\": {\"code\": \"f()\"}}";
        let parsed_plan = extract_content_tool_calls(plan, 3);
        assert_eq!(parsed_plan.len(), 1);
        assert_eq!(parsed_plan[0]["function"]["name"], "read_file");
        let unknown_first =
            "{\"name\": \"eval\", \"arguments\": {}}\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.py\"}}";
        let parsed_unknown_first = extract_content_tool_calls(unknown_first, 4);
        assert_eq!(parsed_unknown_first.len(), 1);
        assert_eq!(parsed_unknown_first[0]["function"]["name"], "read_file");

        // A JSON answer that is not a tool call stays an answer.
        assert!(extract_content_tool_calls("```json\n[[\"a\", 1, 2]]\n```", 0).is_empty());

        // Regular prose or unknown tool names must not be treated as tool calls.
        assert_eq!(
            unknown_tool_call_name(r#"{"name": "merge", "arguments": {"base": {}}}"#).as_deref(),
            Some("merge")
        );
        assert_eq!(
            unknown_tool_call_name("```json\n{\"name\": \"mean\"}\n```").as_deref(),
            Some("mean")
        );
        assert_eq!(
            unknown_tool_call_name(r#"{"name": "read_file", "arguments": {}}"#),
            None
        );
        assert_eq!(unknown_tool_call_name(r#"{"name": "Ada", "age": 36}"#), None);
        assert_eq!(unknown_tool_call_name("[1, 2]"), None);
        assert_eq!(read_inline_budget(16_384), 12_288);
        assert!(extract_content_tool_calls("Here is the answer.", 0).is_empty());
        assert!(extract_content_tool_calls(r#"{"name": "unknown_tool", "arguments": {}}"#, 0).is_empty());
    }
}

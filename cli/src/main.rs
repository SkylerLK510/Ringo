//! `ringo`: with no arguments on a terminal, the shell; `review`, `design` and `work` run in this binary's native
//! runtime unless a release decides otherwise (then, and for the other commands, Ringo's Python harness `ringo.py`
//! runs).

mod connect;
mod doctor;
mod highlight;
mod setup;
mod theme;
mod tui;
mod updates;
mod workflows;

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "\
ringo — your coding agents, together in one terminal.

Interactive shell:
  ringo                     open the shell (on a terminal); type /help there
  ringo --resume | -r       resume a previous conversation in this folder
  ringo --resume WORDS      search saved conversations in every project

Subscriptions, access & updates:
  ringo setup               connect, re-sign in, or remove coding agents (claude, codex, agy, grok)
  ringo login openai        sign in with ChatGPT (OAuth PKCE) for the `openai-plan` review backend
  ringo connect             manage connected services (GitHub, Git, ClickUp...) and web access (yes/no)
  ringo mcp                 the MCP servers a line can name, one list for every agent (add, remove, on, off, --json)
  ringo billing             which agents bill an API key in place of your plan (none, until you say so; --json)
  ringo env                 manage workspace targets for prompt context (--json, add, probe)
  ringo analytics           token usage, prompt-cache intelligence, 5h blocks & API-equivalent cost (--json)
  ringo quota               multi-provider 5h/7d quota, P90 burn-rate forecast & headroom ranking (--json)
  ringo sessions            session attention inbox, search, pin/archive & trace/diff inspection (--json)
  ringo hub                 unified GUI control-plane snapshot (git worktrees, schedules, MCP, quota, sessions; --json)
  ringo doctor | status     check connected subscriptions, billing hygiene, Python/git & limits (--json, --limits, --compliance)
  ringo schedule ...        list, drop, run, or manage closed-Ringo schedules (refused under RINGO_CHILD)
  ringo update              check and apply updates for Ringo, connected agents & pipelines (--check, --json, --auto on|off)

Pipelines:
  ringo review|design|work  run a Ringo pipeline natively (with release state, ringo.py selects the runtime)
  ringo check [--test CMD]  is the change done? run the project's checks, get another vendor's review, print one
                            JSON receipt (verdict, evidence, cost); --last prints the newest receipt
  ringo research ...        run Ringo's source-verified research pipeline (Python runtime)
  ringo log [last|ID]       read what Claude Code and Codex saved of earlier conversations, in whichever program they
                            ran (--find TEXT, --outputs, --usage; no model call)
  ringo wait|release ...    wait on a traced run, or stage/activate/rollback local releases
  ringo tools [--repo PATH] [--state DIR]
                            one read-only task/evidence JSON request on stdin (no model call or mutation)
  ringo do [--edit] [--run] [STEP...]
                            look, change and check code in one go with plain steps (no model call; --help lists them)
  ringo orchestrate --task-dir DIR COMMAND
                            MO-3 graph load, dispatch, verify, merge and undo (zero model calls)

Options:
  -h, --help                show this help message
  -V, --version             show Ringo's version and commit

Examples:
  ringo                     start an interactive session in the current project
  ringo doctor --limits     verify Claude/Codex subscription logins and live quota windows
  ringo update --check      check for Ringo and agent CLI updates without modifying anything

Prompts and plans come from RINGO_HOME (default: the checkout ringo was built from).
";

/// Known top-level subcommands, used for fuzzy "did you mean" suggestions on typos.
const KNOWN_COMMANDS: &[&str] = &[
    "setup",
    "login",
    "connect",
    "mcp",
    "billing",
    "env",
    "workspace",
    "analytics",
    "quota",
    "sessions",
    "hub",
    "doctor",
    "status",
    "schedule",
    "update",
    "review",
    "design",
    "work",
    "check",
    "report",
    "research",
    "wait",
    "release",
    "tools",
    "do",
    "orchestrate",
    "version",
];

/// Levenshtein edit distance between two ASCII/UTF-8 strings (case-insensitive).
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.to_lowercase().chars().collect();
    let b: Vec<char> = b.to_lowercase().chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Closest candidate within `max_dist` edits, if one exists.
pub(crate) fn closest_match<'a>(typed: &str, candidates: &[&'a str], max_dist: usize) -> Option<&'a str> {
    if typed.is_empty() {
        return None;
    }
    candidates
        .iter()
        .copied()
        .map(|c| (c, edit_distance(typed, c)))
        .filter(|(_, d)| *d > 0 && *d <= max_dist)
        .min_by_key(|(_, d)| *d)
        .map(|(c, _)| c)
}

/// Runs a program in this one's place, on its stdin and stdout.
fn become_program(mut cmd: std::process::Command) -> std::io::Result<ExitCode> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec())
    }
    #[cfg(not(unix))]
    {
        let code = cmd.status()?.code().unwrap_or(1);
        Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Shell agents can request bounded reviews/designs; pipeline models cannot launch more pipelines.
    let command = args.first().and_then(|a| a.to_str());
    let info = args.len() == 1 && matches!(command, Some("-h" | "--help" | "help" | "-V" | "--version" | "version"));
    let allowed = info
        || command == Some("ask-server")
        || command == Some("compaction-hook")
        || command == Some("context-server")
        || command == Some("local-worker")
        || command == Some("tools")
        || command == Some("do")
        || (std::env::var_os("RINGO_PIPELINE_CHILD").is_none()
            && matches!(command, Some("review" | "design" | "check" | "wait" | "mcp-start")));
    if std::env::var_os("RINGO_CHILD").is_some() && !allowed {
        eprintln!(
            "ringo: refusing recursive execution (RINGO_CHILD); shell agents may use review, design, check or wait"
        );
        return ExitCode::from(2);
    }
    // a first word that is not UTF-8 is a word Ringo does not know, not the absence of one (which opens the shell)
    if let Some(first) = args.first().filter(|a| a.to_str().is_none()) {
        eprintln!("ringo: unknown command {first:?}.\nRun `ringo --help` for usage.");
        return ExitCode::from(2);
    }
    let terminal = || std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    match command {
        None if terminal() => tui::run(tui::Start::New),
        Some("--resume" | "-r") if args.len() == 1 && terminal() => tui::run(tui::Start::Pick),
        // Keep accepting the handoff from shells built before --restart-from existed.
        Some("--restart-from") if args.len() == 2 && terminal() => {
            tui::run(tui::Start::Restarted(args[1].clone().into()))
        }
        Some("--resume" | "-r") if args.len() == 2 && terminal() => {
            let path = PathBuf::from(&args[1]);
            if path.file_name().is_some_and(|n| n == "resume.json") && path.is_file() {
                tui::run(tui::Start::Restarted(path))
            } else {
                tui::run(tui::Start::Search(args[1].to_string_lossy().into_owned()))
            }
        }
        Some("--resume" | "-r") if args.len() > 2 && terminal() => {
            let words = args[1..]
                .iter()
                .map(|w| w.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            tui::run(tui::Start::Search(words))
        }
        None => {
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("--resume" | "-r") if args.len() <= 2 => {
            eprintln!(
                "ringo: {} opens the shell, which needs a terminal: run it in one",
                args[0].to_string_lossy()
            );
            ExitCode::from(2)
        }
        Some("--restart-from") => {
            eprintln!("ringo: an internal restart needs a saved session path and a terminal");
            ExitCode::from(2)
        }
        Some(flag @ ("--resume" | "-r")) => {
            eprintln!("ringo: {flag} opens the shell, which needs a terminal: run it in one");
            ExitCode::from(2)
        }
        Some("setup") => setup::run_cli(&args[1..]),
        Some("connect") => connect::run_cli(&args[1..]),
        Some(name @ ("mcp" | "billing")) => {
            let words: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let state = ringo_cli::state_root();
            if words.len() == 1 && words[0] == "--json" {
                let json = if name == "mcp" {
                    let paused = connect::AccessConfig::load().paused_keywords();
                    let (repo, _) = task_binding(&std::env::current_dir().unwrap_or_default());
                    ringo_cli::mcp_list::snapshot(&state, &repo, &paused, &[])
                        .and_then(|s| serde_json::to_string_pretty(&s).map_err(|e| e.to_string()))
                } else {
                    ringo_cli::billing::snapshot(&state)
                        .and_then(|s| serde_json::to_string_pretty(&s).map_err(|e| e.to_string()))
                };
                return match json {
                    Ok(text) => {
                        println!("{text}");
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("ringo {name}: {e}");
                        ExitCode::from(2)
                    }
                };
            }
            let said = if name == "mcp" {
                let paused = connect::AccessConfig::load().paused_keywords();
                let (repo, _) = task_binding(&std::env::current_dir().unwrap_or_default());
                ringo_cli::mcp_list::handle(&state, &repo, &paused, &[], &words)
            } else {
                ringo_cli::billing::handle(&state, std::path::Path::new("claude"), &words)
            };
            match said {
                Ok(text) => {
                    println!("{text}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("ringo {name}: {e}");
                    ExitCode::from(2)
                }
            }
        }
        Some("env" | "workspace") => run_env_cli(&args[1..]),
        Some("analytics") => run_analytics_cli(&args[1..]),
        Some("quota") => run_quota_cli(&args[1..]),
        Some("sessions") => run_sessions_cli(&args[1..]),
        Some("hub") => run_hub_cli(&args[1..]),
        Some("doctor" | "status") => doctor::run_cli(&args[1..]),
        Some("schedule") => {
            let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let access = connect::AccessConfig::load();
            ExitCode::from(ringo_cli::schedules::run_cli(&rest, access.web_access, access.paused_keywords()) as u8)
        }
        Some("update") => updates::run_cli(&args[1..]),
        Some("-V" | "--version" | "version") => {
            match &ringo_cli::COMMIT[..ringo_cli::COMMIT.len().min(7)] {
                "" => println!("ringo {}", env!("CARGO_PKG_VERSION")),
                commit => println!("ringo {} ({commit})", env!("CARGO_PKG_VERSION")),
            }
            ExitCode::SUCCESS
        }
        Some("log") => {
            let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            match ringo_cli::saved_logs::run(&rest) {
                Ok(text) => {
                    // a reader that stops early (`| head`) is no error
                    let _ = std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes());
                    ExitCode::SUCCESS
                }
                Err(why) => {
                    eprintln!("ringo log: {why}");
                    ExitCode::from(2)
                }
            }
        }
        Some("wait") => {
            let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            ExitCode::from(ringo_cli::rt::wait::main(&rest) as u8)
        }
        // `ringo compaction-hook <mode> --dir DIR`: a Claude Code hook; Claude Code runs it, not a person
        Some("compaction-hook") => {
            let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            match ringo_cli::compaction_hooks::run_cli(&rest, std::io::stdin().lock(), std::io::stdout().lock()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(why) => {
                    eprintln!("compaction-hook: {why}");
                    ExitCode::FAILURE // not 2, which would block the agent
                }
            }
        }
        // `ringo mcp-start STATE NAME`: becomes one of the owner's MCP servers, once it has the secrets of it; an agent's
        // program runs it, not a person
        Some("mcp-start") => {
            let [_, state, name] = args.as_slice() else {
                eprintln!("usage: ringo mcp-start STATE NAME");
                return ExitCode::from(2);
            };
            let paused = connect::AccessConfig::load().paused_keywords();
            let started = ringo_cli::mcp_list::start(std::path::Path::new(state), &paused, &name.to_string_lossy())
                .and_then(|cmd| become_program(cmd).map_err(|e| format!("it did not start: {e}")));
            match started {
                Ok(code) => code,
                Err(why) => {
                    eprintln!("ringo mcp-start: {why}");
                    ExitCode::FAILURE
                }
            }
        }
        // `ringo ask-server DIR PEER...`: serves one turn's asks of other agents; an agent's program runs it, not a person
        Some("ask-server") => {
            let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let Some((dir, peers)) = rest.split_first() else {
                eprintln!("usage: ringo ask-server DIR PEER...");
                return ExitCode::from(2);
            };
            match ringo_cli::serve_asks(
                std::path::Path::new(dir),
                peers,
                std::io::stdin().lock(),
                std::io::stdout().lock(),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            }
        }
        // `ringo context-server SESSION_DIR`: session-scoped MCP server for deterministic evidence hydration & state ledger.
        Some("context-server") => {
            let Some(dir) = args.get(1).and_then(|a| a.to_str()) else {
                eprintln!("usage: ringo context-server SESSION_DIR");
                return ExitCode::from(2);
            };
            match ringo_cli::session_evidence::serve_context_mcp(
                std::path::Path::new(dir),
                std::io::stdin().lock(),
                std::io::stdout().lock(),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            }
        }
        // `ringo local-worker ...`: native OpenAI-compatible local model worker with Tier-0 ingress folding.
        Some("local-worker") => {
            let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            ExitCode::from(ringo_cli::local_agent::run_cli(&rest) as u8)
        }
        // `ringo canary-parse claude|codex|agy < STDOUT`: the vendor canary's check that a live probe's stream still
        // parses as a finished turn with no event type Ringo does not know (scripts/vendor_canary_local.py).
        Some("canary-parse") => {
            let style = args.get(1).and_then(|a| a.to_str()).unwrap_or_default();
            match ringo_cli::parse::canary_report(style, std::io::stdin().lock()) {
                Some(report) => {
                    println!("{report}");
                    ExitCode::SUCCESS
                }
                None => {
                    eprintln!("usage: ringo canary-parse claude|codex|agy < vendor-stdout.jsonl");
                    ExitCode::from(2)
                }
            }
        }
        // `ringo trace-audit SESSION_DIR [--json | --why SPAN_ID | --prove SPAN_ID]`:
        // verify SHA-256 hash chain, Merkle root, causal DAG, provenance drift, and token reconciliation.
        Some("trace-audit") => {
            let Some(dir) = args.get(1).and_then(|a| a.to_str()) else {
                eprintln!("usage: ringo trace-audit SESSION_DIR [--json | --why SPAN_ID | --prove SPAN_ID]");
                return ExitCode::from(2);
            };
            let path = std::path::Path::new(dir);
            if !path.join(ringo_cli::trace::SPANS_FILE).is_file() {
                eprintln!(
                    "ringo trace-audit: no {} in {dir} (is it a session folder?)",
                    ringo_cli::trace::SPANS_FILE
                );
                return ExitCode::from(2);
            }
            let flag = args.get(2).and_then(|a| a.to_str());
            match flag {
                Some("--json") => {
                    let (summary, _) = ringo_cli::trace::TraceChain::audit(path);
                    match serde_json::to_string_pretty(&summary) {
                        Ok(json) => println!("{json}"),
                        Err(e) => {
                            eprintln!("error serializing audit summary: {e}");
                            return ExitCode::FAILURE;
                        }
                    }
                    if summary.chain_intact && summary.causal_dag_valid && !summary.provenance_drift_detected {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Some("--why") => {
                    let Some(span_id) = args.get(3).and_then(|a| a.to_str()) else {
                        eprintln!("usage: ringo trace-audit SESSION_DIR --why SPAN_ID");
                        return ExitCode::from(2);
                    };
                    print!("{}", ringo_cli::trace::TraceChain::format_why_report(path, span_id));
                    ExitCode::SUCCESS
                }
                Some("--prove") => {
                    let Some(span_id) = args.get(3).and_then(|a| a.to_str()) else {
                        eprintln!("usage: ringo trace-audit SESSION_DIR --prove SPAN_ID");
                        return ExitCode::from(2);
                    };
                    let spans = ringo_cli::trace::TraceChain::read_spans(&path.join(ringo_cli::trace::SPANS_FILE));
                    match ringo_cli::trace::TraceChain::merkle_proof(&spans, span_id) {
                        Some(proof) => {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&proof).unwrap_or_else(|_| "{}".into())
                            );
                            if proof.verified {
                                ExitCode::SUCCESS
                            } else {
                                ExitCode::FAILURE
                            }
                        }
                        None => {
                            eprintln!("span '{span_id}' not found in {}", path.display());
                            ExitCode::FAILURE
                        }
                    }
                }
                _ => {
                    let (summary, _) = ringo_cli::trace::TraceChain::audit(path);
                    print!("{}", ringo_cli::trace::TraceChain::format_audit_report(path));
                    if summary.chain_intact && summary.causal_dag_valid && !summary.provenance_drift_detected {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
            }
        }
        Some("review" | "design" | "work") => pipeline(args),
        Some("tools") => tools(&args[1..]),
        Some("do") => ExitCode::from(ringo_cli::workbench::cli::run(&args[1..]) as u8),
        Some("orchestrate") => {
            let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            ExitCode::from(ringo_cli::orchestrate::run_cli(&rest) as u8)
        }
        Some("research" | "release" | "check" | "login" | "report") => harness(args),
        // A word Ringo does not know is answered here, not by ringo.py's parser, which names a file the owner never
        // ran and lists two of the commands.
        Some(other) => {
            let what = if other.starts_with('-') { "option" } else { "command" };
            match closest_match(other.trim_start_matches('-'), KNOWN_COMMANDS, 2) {
                Some(hint) => {
                    eprintln!("ringo: unknown {what} '{other}'. Did you mean '{hint}'?\nRun `ringo --help` for usage.")
                }
                None => eprintln!("ringo: unknown {what} '{other}'.\nRun `ringo --help` for usage."),
            }
            ExitCode::from(2)
        }
    }
}

const TOOLS_USAGE: &str = "\
usage: ringo tools [--mcp] [--repo PATH] [--state DIR] [--task ID] [--assignment ID] [--usage-log PATH]

Read one task or evidence request as JSON from stdin and write one JSON response.
With --mcp, run a read-only stdio JSON-RPC 2.0 MCP server exposing select_read and batch_read.
Protocol refusals return JSON with ok=false and exit 0.

  --mcp             Serve read-only MCP JSON-RPC 2.0 requests over stdio
  --repo PATH       Bind requests to this repository (default: current folder)
  --state DIR       Read from this state directory (default: Ringo's state directory)
  --task ID         Bind MCP calls strictly to this authorized task ID
  --assignment ID   Bind MCP calls strictly to this authorized assignment ID
  --usage-log PATH  Append per-call MCP usage JSONL telemetry to this path
  -h, --help        Show this help message
";

/// `ringo tools [--mcp] [--repo PATH] [--state DIR] [--task ID] [--assignment ID] [--usage-log PATH]`:
/// read-only gateway transport for agents. Starts no model, shell or nested Ringo run and mutates no task.
fn tools(args: &[OsString]) -> ExitCode {
    use ringo_cli::gateway::{Gateway, GatewayScope, MAX_REQUEST_BYTES, mcp};
    use std::io::Read;

    let (mut repo, mut state, mut serve_mcp) = (None, None, false);
    let mut mcp_binding = mcp::McpBinding::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.to_str() {
            Some("--mcp") => serve_mcp = true,
            Some("--repo") => match rest.next() {
                Some(value) => repo = Some(PathBuf::from(value)),
                None => return tools_usage("--repo needs a path"),
            },
            Some("--state") => match rest.next() {
                Some(value) => state = Some(PathBuf::from(value)),
                None => return tools_usage("--state needs a path"),
            },
            Some("--task") => match rest.next() {
                Some(value) => mcp_binding.task_id = Some(value.to_string_lossy().into_owned()),
                None => return tools_usage("--task needs an id"),
            },
            Some("--assignment") => match rest.next() {
                Some(value) => mcp_binding.assignment_id = Some(value.to_string_lossy().into_owned()),
                None => return tools_usage("--assignment needs an id"),
            },
            Some("--usage-log") => match rest.next() {
                Some(value) => mcp_binding.usage_log = Some(PathBuf::from(value)),
                None => return tools_usage("--usage-log needs a path"),
            },
            Some("-h" | "--help") => {
                print!("{TOOLS_USAGE}");
                return ExitCode::SUCCESS;
            }
            other => return tools_usage(&format!("unknown argument {other:?}")),
        }
    }
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => return tools_usage(&format!("the current folder cannot be read: {e}")),
    };
    let (path, git) = task_binding(repo.as_deref().unwrap_or(&cwd));
    let state = state.unwrap_or_else(ringo_cli::state_root);
    let binding = ringo_cli::task::RepositoryBinding { path, git };
    let scope = GatewayScope {
        task_id: mcp_binding.task_id.clone(),
        assignment_id: mcp_binding.assignment_id.clone(),
    };
    let gateway = match Gateway::new_scoped(&state, &binding, scope) {
        Ok(gateway) => gateway,
        Err(why) => {
            eprintln!("ringo tools: {why}");
            return ExitCode::from(2);
        }
    };
    mcp_binding.task_id = gateway.scope().task_id.clone();
    mcp_binding.assignment_id = gateway.scope().assignment_id.clone();
    if serve_mcp {
        return match mcp::serve_mcp_bound(
            &gateway,
            &mcp_binding,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("ringo tools --mcp: {e}");
                ExitCode::from(2)
            }
        };
    }
    let mut bytes = Vec::new();
    // Bound the read itself: an oversized request is refused by the gateway, never buffered without limit.
    if let Err(e) = std::io::stdin()
        .lock()
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
    {
        eprintln!("ringo tools: the request could not be read: {e}");
        return ExitCode::from(2);
    }
    match serde_json::to_string(&gateway.dispatch_bytes(&bytes)) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ringo tools: the response could not be written: {e}");
            ExitCode::from(2)
        }
    }
}

fn tools_usage(why: &str) -> ExitCode {
    eprintln!("ringo tools: {why}\n");
    eprint!("{TOOLS_USAGE}");
    ExitCode::from(2)
}

/// The repository a shell session in `cwd` would bind tasks to: the enclosing git project, unless that project holds
/// the owner's home folder (a dotfiles checkout), else the folder itself.
fn task_binding(cwd: &Path) -> (PathBuf, bool) {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    let top = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        .filter(|top| home.as_os_str().is_empty() || !home.starts_with(top))
        .map(|top| std::fs::canonicalize(&top).unwrap_or(top));
    match top {
        Some(top) => (top, true),
        None => (std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()), false),
    }
}

fn is_openai_plan_spec(spec: &str) -> bool {
    spec == "openai-plan" || spec.starts_with("openai-plan:") || spec.starts_with("openai-plan@")
}

/// True when a pipeline invocation selects a Python-only backend (`openai-plan`, `openai-plan:*`, or
/// `openai-plan@MODEL/EFFORT`) that the native Rust harness does not execute directly yet. A repeated flag
/// counts only by its last value (argparse semantics), and `work` also checks the backends its `--spec` file names.
fn uses_python_only_backend(args: &[OsString]) -> bool {
    const BACKEND_FLAGS: &[&str] = &["--backend", "--checker-backend", "--builder", "--reviewer", "--planner"];
    let mut last: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    let mut spec: Option<String> = None;
    let mut i = 1; // skip subcommand (`review`, `design`, `work`)
    while i < args.len() {
        if let Some(arg) = args[i].to_str() {
            if arg == "--" {
                break;
            }
            if let Some(flag) = BACKEND_FLAGS.iter().find(|f| **f == arg) {
                if let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) {
                    last.insert(flag, val.to_string());
                }
                i += 2;
                continue;
            }
            if arg == "--spec" {
                spec = args.get(i + 1).and_then(|v| v.to_str()).map(str::to_string);
                i += 2;
                continue;
            }
            if let Some((flag, val)) = arg.split_once('=') {
                if let Some(flag) = BACKEND_FLAGS.iter().find(|f| **f == flag) {
                    last.insert(flag, val.to_string());
                } else if flag == "--spec" {
                    spec = Some(val.to_string());
                }
            }
        }
        i += 1;
    }
    if last.values().any(|v| is_openai_plan_spec(v)) {
        return true;
    }
    let is_work = args.first().and_then(|a| a.to_str()) == Some("work");
    is_work && spec.is_some_and(|path| spec_uses_openai_plan(std::path::Path::new(&path)))
}

/// True when a `work` spec file selects openai-plan for its writer, judge or planner.
/// An unreadable or invalid spec returns false; the workflow reports that error itself.
fn spec_uses_openai_plan(path: &std::path::Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else { return false };
    let Ok(spec) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    ["writer", "judge", "planner"]
        .iter()
        .filter_map(|k| spec.get(*k).and_then(|v| v.as_str()))
        .any(is_openai_plan_spec)
}

/// `ringo review|design|work ...`: the native runtime when the release gate selects it, else ringo.py.
fn pipeline(args: Vec<OsString>) -> ExitCode {
    use ringo_cli::rt::Selection;
    if uses_python_only_backend(&args) {
        return harness(args);
    }
    match ringo_cli::rt::select(&ringo_cli::ringo_home()) {
        Ok(Selection::Native(identity)) => {
            let argv: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let code = if argv[0] == "work" {
                // ringo.py work runs workflow.main(argv[1:])
                ringo_cli::rt::workflow::main(&argv[1..], &identity)
            } else {
                ringo_cli::rt::harness::main(&argv, identity, "ringo")
            };
            ExitCode::from(code.clamp(0, 255) as u8)
        }
        Ok(Selection::Python) => harness(args),
        Err(e) => {
            // what ringo.py prints for a release state it cannot use
            eprintln!("ringo release: {}", e.msg);
            ExitCode::from(2)
        }
    }
}

/// Runs `python3 RINGO_HOME/ringo.py ARGS` in place of this process (Unix), or waits for it (Windows).
fn harness(args: Vec<OsString>) -> ExitCode {
    let script = ringo_cli::ringo_home().join("ringo.py");
    if !script.is_file() {
        if std::env::var_os("RINGO_HOME").is_none() && ringo_cli::is_release_build() {
            eprintln!(
                "ringo: this Ringo's runtime files are missing ({} not found): run install.sh again, or set \
                       RINGO_HOME to a Ringo checkout",
                script.display()
            );
        } else {
            eprintln!(
                "ringo: {} not found; set RINGO_HOME to your Ringo checkout",
                script.display()
            );
        }
        return ExitCode::from(2);
    }
    let mut cmd = Command::new(ringo_cli::python());
    cmd.arg(&script).args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!("ringo: {}: {err}", ringo_cli::python().to_string_lossy());
        ExitCode::from(2)
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(2) as u8),
        Err(err) => {
            eprintln!("ringo: {}: {err}", ringo_cli::python().to_string_lossy());
            ExitCode::from(2)
        }
    }
}

/// Standalone `ringo env [...]` entry point (also serves machine-readable `--json` for ADE/IDE pickers).
fn run_env_cli(args: &[OsString]) -> ExitCode {
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if strs.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "ringo env — manage workspace targets for prompt context\n\n\
             Usage:\n  \
             ringo env                              list active, saved, and auto-discovered workspaces\n  \
             ringo env --json                       print machine-readable JSON for ADE/IDE target pickers\n  \
             ringo env add NAME ssh USER@HOST[:DIR] [--port N] [--url URL] [--local-url URL]\n  \
             ringo env add NAME docker CTR[:DIR]    [--user U] [--url URL] [--local-url URL]\n  \
             ringo env add NAME cloud PROV ENDPOINT [--path DIR] [--url URL] [--local-url URL]\n  \
             ringo env remove NAME                  remove a saved workspace target\n  \
             ringo env probe [NAME]                 check workspace availability"
        );
        return ExitCode::SUCCESS;
    }
    if strs
        .first()
        .is_some_and(|arg| matches!(arg.to_ascii_lowercase().as_str(), "use" | "open" | "connect" | "local"))
    {
        eprintln!("ringo env: select prompt context inside the shell with /env use NAME or /env local");
        return ExitCode::from(2);
    }
    let repo = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let state = ringo_cli::state_root();
    if strs.iter().any(|a| a == "--json") {
        return match ringo_cli::workspace::json_snapshot(None, &repo, &state) {
            Ok(val) => {
                println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ringo env: {e}");
                ExitCode::from(2)
            }
        };
    }
    let joined = strs.join(" ");
    let mut active = None;
    match ringo_cli::workspace::handle_command(&joined, &state, &repo, &mut active) {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ringo env: {e}");
            ExitCode::from(2)
        }
    }
}

/// `ringo analytics [summary|hourly|daily|weekly|monthly|blocks|models|agents|projects|cache|heatmap]`
/// `[--json] [--days N] [--since UNIX] [--until UNIX] [--agent NAME] [--model SUBSTR] [--billing plan|api] [--project SUBSTR]`
fn run_analytics_cli(args: &[OsString]) -> ExitCode {
    use ringo_cli::analytics::{AnalyticsQuery, Granularity, build_report, format_summary};
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if strs.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "ringo analytics — token usage, prompt-cache intelligence, 5h blocks & API-equivalent cost\n\n\
             Usage:\n  \
             ringo analytics [VIEW] [OPTIONS]\n\n\
             Views:\n  \
             summary (default), hourly, daily, weekly, monthly, blocks, models, agents, projects, cache, heatmap\n\n\
             Options:\n  \
             --json              output machine-readable JSON\n  \
             --days N            restrict to the last N days\n  \
             --since UNIX        lower bound unix timestamp (seconds)\n  \
             --until UNIX        upper bound unix timestamp (seconds)\n  \
             --agent NAME        filter by agent (e.g. claude, codex)\n  \
             --model SUBSTR      filter by model substring\n  \
             --billing MODE      filter by billing mode (plan, api, unknown)\n  \
             --project SUBSTR    filter by project path substring\n  \
             --state DIR         override Ringo state directory"
        );
        return ExitCode::SUCCESS;
    }

    let mut view = "summary".to_string();
    let mut json_out = false;
    let mut state_override: Option<PathBuf> = None;
    let mut query = AnalyticsQuery::default();
    let mut i = 0;
    while i < strs.len() {
        match strs[i].as_str() {
            "--json" => json_out = true,
            "--days" => {
                let Some(n) = strs.get(i + 1).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("ringo analytics: --days requires a positive integer");
                    return ExitCode::from(2);
                };
                query.since_unix = Some(ringo_cli::limits::unix_now().saturating_sub(n * 86_400));
                i += 1;
            }
            "--since" => {
                let Some(n) = strs.get(i + 1).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("ringo analytics: --since requires a unix timestamp");
                    return ExitCode::from(2);
                };
                query.since_unix = Some(n);
                i += 1;
            }
            "--until" => {
                let Some(n) = strs.get(i + 1).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("ringo analytics: --until requires a unix timestamp");
                    return ExitCode::from(2);
                };
                query.until_unix = Some(n);
                i += 1;
            }
            "--agent" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo analytics: --agent requires a value");
                    return ExitCode::from(2);
                };
                query.agent = Some(v.clone());
                i += 1;
            }
            "--model" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo analytics: --model requires a value");
                    return ExitCode::from(2);
                };
                query.model = Some(v.clone());
                i += 1;
            }
            "--billing" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo analytics: --billing requires plan|api|unknown");
                    return ExitCode::from(2);
                };
                query.billing = Some(v.clone());
                i += 1;
            }
            "--project" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo analytics: --project requires a value");
                    return ExitCode::from(2);
                };
                query.project = Some(v.clone());
                i += 1;
            }
            "--state" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo analytics: --state requires a directory");
                    return ExitCode::from(2);
                };
                state_override = Some(PathBuf::from(v));
                i += 1;
            }
            other if !other.starts_with('-') => {
                view = other.to_ascii_lowercase();
                if let Some(g) = Granularity::parse(&view) {
                    query.granularity = g;
                }
            }
            other => {
                eprintln!("ringo analytics: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let state = state_override.unwrap_or_else(ringo_cli::state_root);
    let report = build_report(&state, &query);
    if json_out {
        let out = match view.as_str() {
            "blocks" => serde_json::to_string_pretty(&report.billing_blocks),
            "models" => serde_json::to_string_pretty(&report.by_model),
            "agents" => serde_json::to_string_pretty(&report.by_agent),
            "projects" => serde_json::to_string_pretty(&report.by_project),
            "cache" => serde_json::to_string_pretty(&report.cache_intelligence),
            "heatmap" => serde_json::to_string_pretty(&report.activity_heatmap),
            "hourly" | "daily" | "weekly" | "monthly" => serde_json::to_string_pretty(&report.time_series),
            _ => serde_json::to_string_pretty(&report),
        };
        match out {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ringo analytics: {e}");
                ExitCode::FAILURE
            }
        }
    } else {
        println!("{}", format_summary(&report));
        ExitCode::SUCCESS
    }
}

/// `ringo quota [--json] [--state DIR]`
fn run_quota_cli(args: &[OsString]) -> ExitCode {
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if strs.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "ringo quota — multi-provider 5h/7d quota, P90 burn-rate forecast & headroom ranking\n\n\
             Usage:\n  \
             ringo quota [--json] [--state DIR]"
        );
        return ExitCode::SUCCESS;
    }
    let mut json_out = false;
    let mut state_override: Option<PathBuf> = None;
    let mut i = 0;
    while i < strs.len() {
        match strs[i].as_str() {
            "--json" => json_out = true,
            "--state" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo quota: --state requires a directory");
                    return ExitCode::from(2);
                };
                state_override = Some(PathBuf::from(v));
                i += 1;
            }
            other => {
                eprintln!("ringo quota: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }
    let state = state_override.unwrap_or_else(ringo_cli::state_root);
    let snap = ringo_cli::quota_monitor::snapshot(&state);
    if json_out {
        println!("{}", serde_json::to_string_pretty(&snap).unwrap_or_default());
    } else {
        println!("{}", ringo_cli::quota_monitor::format_summary(&snap));
    }
    ExitCode::SUCCESS
}

/// `ringo sessions [list|search QUERY|pin ID|unpin ID|archive ID|unarchive ID|detail ID] [--json] [--all] [--state DIR]`
fn run_sessions_cli(args: &[OsString]) -> ExitCode {
    use ringo_cli::session_index::{
        SessionQuery, format_summary, inspect_session, list_sessions, set_archived, set_pinned,
    };
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if strs.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "ringo sessions — session attention inbox, full-text search, pin/archive & trace/diff inspection\n\n\
             Usage:\n  \
             ringo sessions [list] [--json] [--all] [--pinned] [--limit N]\n  \
             ringo sessions search QUERY [--json] [--all]\n  \
             ringo sessions detail SESSION_ID [--json]\n  \
             ringo sessions pin|unpin|archive|unarchive SESSION_ID [--json]"
        );
        return ExitCode::SUCCESS;
    }

    let mut json_out = false;
    let mut include_archived = false;
    let mut pinned_only = false;
    let mut limit: Option<usize> = None;
    let mut state_override: Option<PathBuf> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < strs.len() {
        match strs[i].as_str() {
            "--json" => json_out = true,
            "--all" => include_archived = true,
            "--pinned" => pinned_only = true,
            "--limit" => {
                let Some(n) = strs.get(i + 1).and_then(|s| s.parse::<usize>().ok()) else {
                    eprintln!("ringo sessions: --limit requires an integer");
                    return ExitCode::from(2);
                };
                limit = Some(n);
                i += 1;
            }
            "--state" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo sessions: --state requires a directory");
                    return ExitCode::from(2);
                };
                state_override = Some(PathBuf::from(v));
                i += 1;
            }
            other if other.starts_with('-') => {
                eprintln!("ringo sessions: unknown option '{other}'");
                return ExitCode::from(2);
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }
    let state = state_override.unwrap_or_else(ringo_cli::state_root);

    let sub: Vec<&str> = positional.iter().map(String::as_str).collect();
    match sub.as_slice() {
        [] | ["list"] => {
            let snap = list_sessions(
                &state,
                &SessionQuery {
                    include_archived,
                    include_snoozed: include_archived,
                    pinned_only,
                    limit,
                    ..Default::default()
                },
            );
            if json_out {
                println!("{}", serde_json::to_string_pretty(&snap).unwrap_or_default());
            } else {
                println!("{}", format_summary(&snap));
            }
            ExitCode::SUCCESS
        }
        ["search", rest @ ..] if !rest.is_empty() => {
            let snap = list_sessions(
                &state,
                &SessionQuery {
                    search: Some(rest.join(" ")),
                    include_archived,
                    include_snoozed: include_archived,
                    pinned_only,
                    limit,
                    ..Default::default()
                },
            );
            if json_out {
                println!("{}", serde_json::to_string_pretty(&snap).unwrap_or_default());
            } else {
                println!("{}", format_summary(&snap));
            }
            ExitCode::SUCCESS
        }
        ["detail", id] => match inspect_session(&state, id) {
            Ok(detail) => {
                println!("{}", serde_json::to_string_pretty(&detail).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ringo sessions: {e}");
                ExitCode::from(2)
            }
        },
        ["pin", id] => match set_pinned(&state, id, true) {
            Ok(meta) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&meta).unwrap_or_default());
                } else {
                    println!("pinned {id}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ringo sessions: {e}");
                ExitCode::from(2)
            }
        },
        ["unpin", id] => match set_pinned(&state, id, false) {
            Ok(meta) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&meta).unwrap_or_default());
                } else {
                    println!("unpinned {id}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ringo sessions: {e}");
                ExitCode::from(2)
            }
        },
        ["archive", id] => match set_archived(&state, id, true) {
            Ok(meta) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&meta).unwrap_or_default());
                } else {
                    println!("archived {id}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ringo sessions: {e}");
                ExitCode::from(2)
            }
        },
        ["unarchive", id] => match set_archived(&state, id, false) {
            Ok(meta) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&meta).unwrap_or_default());
                } else {
                    println!("unarchived {id}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ringo sessions: {e}");
                ExitCode::from(2)
            }
        },
        _ => {
            eprintln!("usage: ringo sessions [list|search QUERY|detail ID|pin|unpin|archive|unarchive ID] [--json]");
            ExitCode::from(2)
        }
    }
}

/// `ringo hub [--json] [--repo PATH] [--state DIR]`
fn run_hub_cli(args: &[OsString]) -> ExitCode {
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if strs.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "ringo hub — unified GUI control-plane snapshot (git worktrees, schedules, MCP, billing, quota, sessions)\n\n\
             Usage:\n  \
             ringo hub [--json] [--repo PATH] [--state DIR]"
        );
        return ExitCode::SUCCESS;
    }
    let mut json_out = false;
    let mut repo_override: Option<PathBuf> = None;
    let mut state_override: Option<PathBuf> = None;
    let mut i = 0;
    while i < strs.len() {
        match strs[i].as_str() {
            "--json" => json_out = true,
            "--repo" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo hub: --repo requires a path");
                    return ExitCode::from(2);
                };
                repo_override = Some(PathBuf::from(v));
                i += 1;
            }
            "--state" => {
                let Some(v) = strs.get(i + 1) else {
                    eprintln!("ringo hub: --state requires a directory");
                    return ExitCode::from(2);
                };
                state_override = Some(PathBuf::from(v));
                i += 1;
            }
            other => {
                eprintln!("ringo hub: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (repo, _) = task_binding(repo_override.as_deref().unwrap_or(&cwd));
    let state = state_override.unwrap_or_else(ringo_cli::state_root);
    let paused = connect::AccessConfig::load().paused_keywords();
    let snap = ringo_cli::gui_hub::snapshot(&state, &repo, &paused, &[]);
    if json_out {
        println!("{}", serde_json::to_string_pretty(&snap).unwrap_or_default());
    } else {
        println!("{}", ringo_cli::gui_hub::format_summary(&snap));
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_command_matching_finds_close_typos_and_rejects_unrelated_words() {
        assert_eq!(edit_distance("update", "updtae"), 2);
        assert_eq!(edit_distance("doctor", "doctr"), 1);
        let cmds = ["doctor", "status", "update", "setup", "resume", "version"];
        assert_eq!(closest_match("updtae", &cmds, 2), Some("update"));
        assert_eq!(closest_match("doctr", &cmds, 2), Some("doctor"));
        assert_eq!(closest_match("frobnicate", &cmds, 2), None);
    }

    #[test]
    fn uses_python_only_backend_uses_last_value_planner_and_spec() {
        let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(!uses_python_only_backend(&os(&[
            "review",
            "--backend",
            "openai-plan",
            "--backend=claude"
        ])));
        assert!(uses_python_only_backend(&os(&[
            "review",
            "--backend=claude",
            "--backend",
            "openai-plan:gpt-5"
        ])));
        assert!(uses_python_only_backend(&os(&["work", "--planner", "openai-plan"])));
        let dir = std::env::temp_dir().join(format!("ringo-spec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plan = dir.join("plan.json");
        std::fs::write(&plan, r#"{"writer":"claude","judge":"openai-plan"}"#).unwrap();
        let plain = dir.join("plain.json");
        std::fs::write(&plain, r#"{"writer":"claude","judge":"codex"}"#).unwrap();
        let p = plan.to_str().unwrap();
        assert!(uses_python_only_backend(&os(&["work", "--spec", p, "--out", "o"])));
        assert!(uses_python_only_backend(&os(&["work", &format!("--spec={p}")])));
        assert!(!uses_python_only_backend(&os(&[
            "work",
            "--spec",
            plain.to_str().unwrap()
        ])));
        assert!(!uses_python_only_backend(&os(&["review", "--spec", p])));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn uses_python_only_backend_detects_openai_plan_flags() {
        let os = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
        assert!(uses_python_only_backend(&os(&["review", "--backend", "openai-plan"])));
        assert!(uses_python_only_backend(&os(&[
            "review",
            "--backend=openai-plan:gpt-5"
        ])));
        assert!(uses_python_only_backend(&os(&[
            "design",
            "--checker-backend",
            "openai-plan:gpt-5.4"
        ])));
        assert!(!uses_python_only_backend(&os(&["review", "--backend", "claude"])));
        assert!(!uses_python_only_backend(&os(&[
            "review",
            "--backend",
            "codex-chatgpt"
        ])));
        assert!(!uses_python_only_backend(&os(&[
            "review",
            "--",
            "--backend",
            "openai-plan"
        ])));
    }
}

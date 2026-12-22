//! Build each adapter's invocation. Session orchestration owns worktrees and process lifetimes.
use super::*;
use serde_json::Value;

pub(super) struct CommandRequest<'a> {
    pub agent: Agent,
    pub id: usize,
    pub write: bool,
    pub edits: bool,
    pub connectors: bool,
    pub prompt: &'a str,
    pub cwd: &'a Path,
    pub dir: &'a Path,
    pub resume: Option<&'a str>,
    pub chosen_model: Option<&'a str>,
    pub sent: String,
    pub content: Value,
    pub own: Option<Vec<u8>>,
    pub own_model: Option<String>,
    pub own_tools: Option<Vec<String>>,
    /// Active `/env use` workspace context for this turn, when there is any.
    pub ws_ctx: Option<&'a str>,
    /// Whether that context goes in the agent's cached system/developer prefix rather than the message.
    pub ws_in_prefix: bool,
    /// `sent` is the owner's message exactly as they typed it, with nothing of Ringo's around it: the local worker
    /// may then read the files it names (`--raw-user-prompt`), which it must not do for records or other agents' text.
    pub raw_owner_turn: bool,
}

pub(super) struct PreparedCommand {
    pub cmd: Command,
    pub style: Style,
    pub input: Option<String>,
    pub turn: Option<Value>,
    pub warm_payload: Option<String>,
}

impl Session {
    pub(super) fn prepare_agent_command(&mut self, request: CommandRequest<'_>) -> Result<PreparedCommand, String> {
        let native_tools = self.native_tools_args(&request);
        let CommandRequest {
            agent,
            id,
            write,
            edits,
            connectors,
            prompt,
            cwd,
            dir,
            resume,
            chosen_model,
            sent,
            content,
            own,
            own_model,
            own_tools,
            ws_ctx,
            ws_in_prefix,
            raw_owner_turn,
        } = request;
        let spec = agent.spec();
        let mut cmd = Command::new(self.program(agent));
        let sandbox = if edits { "workspace-write" } else { "read-only" };
        // Track B, opt-in (`RINGO_TOOLS_MCP=1`, `Session::tools_mcp`): off, no turn mounts `ringo_tools`, so its
        // arguments, tools and safe mode stay as they were. On, only a turn whose assignment grant is known mounts it.
        let tools_mcp_enabled = self.tools_mcp;
        let mount_tools_mcp = tools_mcp_enabled
            && !write
            && prompt.trim() != "/compact"
            && self
                .jobs
                .get(id.wrapping_sub(1))
                .and_then(|job| job.optimization_telemetry.as_ref())
                .is_some_and(|telemetry| telemetry.assignment_id.is_some());
        let (mut input, mut turn, mut warm_payload) = (Some(sent.clone()), None, None::<String>);
        let style = match spec.adapter {
            #[cfg(feature = "turnrun")]
            Adapter::Codex if self.trial_broker.is_some() => {
                cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
                cmd.arg("--codex-broker-client")
                    .arg(self.trial_broker.as_ref().unwrap());
                input = Some(format!("{}\n", serde_json::json!({"prompt": sent, "resume": resume})));
                Style::Codex
            }
            #[cfg(feature = "turnrun")]
            Adapter::Claude if self.trial_broker.is_some() => {
                // Session still owns policy, handoff, continuation and event accounting. The
                // client has no provider credentials or task filesystem access: it relays one
                // request to the trusted controller, which owns all execution authority.
                cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
                cmd.arg("--broker-client").arg(self.trial_broker.as_ref().unwrap());
                if let Some(session) = resume {
                    cmd.args(["--resume", session]);
                }
                input = Some(format!(
                    "{}\n",
                    serde_json::json!({"type": "user", "message": {"role": "user", "content": content}})
                ));
                Style::Claude
            }
            Adapter::Codex => {
                // One `codex app-server` per turn, so the reply streams as it is written: the same agent and settings
                // as `codex exec`, and the same model input, compared request for request against a local stand-in
                // for the API (codex-cli 0.165.0: a new turn in each mode, and a resumed one). The thread's settings
                // go in thread/start or thread/resume; turn/start follows once the thread's id is known.
                cmd.arg("app-server");
                // The means to ask another agent here in the middle of the turn, as Claude's turn is given them
                // (`serve_asks`): one MCP server in Codex's settings, for this run only. The values are TOML, and a
                // JSON string or list of strings reads as the same TOML.
                // Only mount `ask-server` on Codex turns that actually name another peer agent (matching Claude),
                // avoiding MCP tool-schema tokens and subprocess startup on solo Codex turns.
                let others = if write || prompt.trim() == "/compact" {
                    Vec::new()
                } else {
                    self.askable(agent)
                };
                let others: Vec<Agent> = others
                    .into_iter()
                    .filter(|_| names_agent(prompt, &self.askable(agent)))
                    .collect();
                if !others.is_empty() {
                    let mut args = vec!["ask-server".to_string(), dir.to_string_lossy().into_owned()];
                    args.extend(others.iter().map(|a| a.name().to_string()));
                    cmd.args([
                        "-c",
                        &format!("mcp_servers.ringo.command={}", serde_json::json!(self.asker)),
                    ]);
                    cmd.args(["-c", &format!("mcp_servers.ringo.args={}", serde_json::json!(args))]);
                    // Its one tool is approved ahead: a turn that may not ask for approvals (read and ask mode) was
                    // otherwise refused it ("ask_agent required approval, but this session's policy disallows
                    // approvals", codex-cli 0.167.0). The turn it starts looks and does not touch.
                    cmd.args(["-c", "mcp_servers.ringo.default_tools_approval_mode=\"approve\""]);
                    self.jobs[id - 1].can_ask = true;
                }
                // Mount session-scoped `context-server` (bound to `self.dir`, not job `dir`, so warm pooling stays intact)
                // on every read turn when RINGO_CONTEXT_MCP=1, so the tool list stays the same for the whole conversation.
                if !write && prompt.trim() != "/compact" && self.context_mcp_enabled() {
                    let ctx_args = vec!["context-server".to_string(), self.dir.to_string_lossy().into_owned()];
                    cmd.args([
                        "-c",
                        &format!("mcp_servers.ringo_ctx.command={}", serde_json::json!(self.asker)),
                    ]);
                    cmd.args([
                        "-c",
                        &format!("mcp_servers.ringo_ctx.args={}", serde_json::json!(ctx_args)),
                    ]);
                    cmd.args(["-c", "mcp_servers.ringo_ctx.default_tools_approval_mode=\"approve\""]);
                }
                if mount_tools_mcp {
                    let bound_task = self.jobs[id - 1]
                        .optimization_telemetry
                        .as_ref()
                        .and_then(|t| t.task_id.clone());
                    let bound_asgn = self.jobs[id - 1]
                        .optimization_telemetry
                        .as_ref()
                        .and_then(|t| t.assignment_id.clone());
                    let mut tools_args = vec![
                        "tools".to_string(),
                        "--mcp".to_string(),
                        "--repo".to_string(),
                        self.repo.to_string_lossy().into_owned(),
                        "--state".to_string(),
                        self.root.to_string_lossy().into_owned(),
                        "--usage-log".to_string(),
                        dir.join("mcp-usage.jsonl").to_string_lossy().into_owned(),
                    ];
                    if let Some(ref tid) = bound_task {
                        tools_args.push("--task".to_string());
                        tools_args.push(tid.clone());
                    }
                    if let Some(ref aid) = bound_asgn {
                        tools_args.push("--assignment".to_string());
                        tools_args.push(aid.clone());
                    }
                    cmd.args([
                        "-c",
                        &format!("mcp_servers.ringo_tools.command={}", serde_json::json!(self.asker)),
                    ]);
                    cmd.args([
                        "-c",
                        &format!("mcp_servers.ringo_tools.args={}", serde_json::json!(tools_args)),
                    ]);
                    cmd.args(["-c", "mcp_servers.ringo_tools.default_tools_approval_mode=\"approve\""]);
                    if let Some(t) = self.jobs[id - 1].optimization_telemetry.as_mut() {
                        t.set_mcp_status(true, "staged_task_turn");
                    }
                } else if let Some(t) = self.jobs[id - 1].optimization_telemetry.as_mut() {
                    t.set_mcp_status(
                        false,
                        if !tools_mcp_enabled {
                            "disabled_by_env"
                        } else {
                            "not_eligible"
                        },
                    );
                }
                if let Some(args) = &native_tools {
                    let server = format!("mcp_servers.{}", workbench::mcp::SERVER);
                    cmd.args(["-c", &format!("{server}.command={}", serde_json::json!(self.asker))]);
                    cmd.args(["-c", &format!("{server}.args={}", serde_json::json!(args))]);
                    cmd.args(["-c", &format!("{server}.default_tools_approval_mode=\"approve\"")]);
                }
                let auto = edits && self.mode == Mode::Auto;
                let net = auto && self.web_access;
                if edits {
                    // Auto + web_access: sandbox has network; otherwise strictly off, overriding user Codex config.
                    cmd.args(["-c", &format!("sandbox_workspace_write.network_access={net}")]);
                }
                // Harness-level override: block Codex web_search when `/connect web no` is active.
                if !self.web_access {
                    cmd.args(["-c", "web_search=\"disabled\""]);
                }
                cmd.args([
                    "-c",
                    "forced_login_method=\"chatgpt\"",
                    "-c",
                    "model_provider=\"openai\"",
                ]);
                // Codex cannot stop to ask here, so the ask tool and its mode instructions go, and analytics (its
                // upload delays the exit by about 0.33 s). Plugins and apps (documents, browser and computer-use
                // skills, a computer-use tool that acts outside the sandbox) load only for a task that names a
                // connector, as Claude's do. A trivial read turn: 17,133 tokens a call before, 14,350 after
                // (codex-cli 0.165.0).
                cmd.args([
                    "-c",
                    "features.default_mode_request_user_input=false",
                    "-c",
                    "include_collaboration_mode_instructions=false",
                    "-c",
                    "analytics.enabled=false",
                ]);
                if !connectors {
                    cmd.args(["-c", "features.plugins=false", "-c", "features.apps=false"]);
                }
                // Image generation, and goals (an aim Codex pursues by itself over many turns), are tools no turn here
                // uses: 14,733 tokens a trivial turn with them, 13,564 without (codex-cli 0.166.0).
                cmd.args(["-c", "features.image_generation=false", "-c", "features.goals=false"]);
                // Two more instruction blocks no turn here can use (Ringo's own turn runner already turns both off,
                // `turnrun_codex_bridge.py`). Codex's skills list is in every call, and the question tool cannot
                // be answered, as `features.default_mode_request_user_input` above already says. A trivial turn
                // (`codex exec`, "Reply with just: ok", codex-cli 0.170.0, input tokens): 13,793 with the shell's
                // flags before; 13,318 without the skills list (-475); 13,368 without the question tool (-425);
                // 12,893 with both (-900). Skills stay for an agent whose spec has them (Claude's specialists only,
                // today). `tools.update_plan.enabled=false` changed nothing (13,793), so it is not set, and
                // subagents stay: 4 of 47 Codex shell jobs in the owner's logs made a subagent call, none a plan update.
                if !spec.skills {
                    cmd.args(["-c", "skills.include_instructions=false"]);
                }
                cmd.args(["-c", "tools.experimental_request_user_input.enabled=false"]);
                if let Some(effort) = self.tier.effort() {
                    cmd.args(["-c", &format!("model_reasoning_effort=\"{effort}\"")]);
                }
                // Ringo manages compaction via its own ground-truth handoff + adaptive/idle policy: raise Codex's
                // native auto-compact ceiling so Codex does not compact natively on top of Ringo's handoff (unless
                // the owner set model_auto_compact_token_limit in config.toml or disabled Ringo compaction).
                // A window the owner chose with /compaction is Codex's limit instead, at nine tenths of it: past Ringo's
                // between-turn start at four fifths, so Codex compacts only a turn that outgrows the window mid-way.
                if self.context_mode != context_policy::Mode::Off && !self.codex_sets("model_auto_compact_token_limit")
                {
                    let limit = self.compaction_window.map_or(1_000_000, |w| w - w.div_ceil(10));
                    cmd.args(["-c", &format!("model_auto_compact_token_limit={limit}")]);
                }
                let mut thread = serde_json::json!({"cwd": cwd, "sandbox": sandbox,
                                                    "approvalPolicy": if auto { "on-request" } else { "never" }});
                if auto {
                    thread["approvalsReviewer"] = "auto_review".into();
                }
                // the owner's choice of model (/model, or a task assignment's explicit model); given on resuming too,
                // so a conversation goes on with it
                if let Some(model) = chosen_model {
                    thread["model"] = model.into();
                }
                // Kept by the thread once it is given; given on resuming too, for a thread started without it.
                // Parity with Claude: Ringo's `rules.md` and active `/env use` workspace context go into Codex's
                // cached `developerInstructions` unless the user set custom `developer_instructions` in config.toml.
                let codex_can_set_dev = own.is_some() || !self.codex_sets("developer_instructions");
                let rules_for_codex = if codex_can_set_dev {
                    match fs::read(self.rules_path()) {
                        Ok(bytes) => Some(bytes).filter(|b| !b.trim_ascii().is_empty()),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => {
                            self.jobs[id - 1].push_log(format!("your rules.md is left out of this turn: {e}"));
                            None
                        }
                    }
                } else {
                    None
                };
                let ws_for_codex = ws_in_prefix.then_some(ws_ctx).flatten();
                let told = self.codex_told_to_use_ringo().then_some(CODEX_IN_RINGO);
                if let Some(dev) = base_prompt::compose_codex_developer_instructions(
                    rules_for_codex.as_deref(),
                    own.as_deref(),
                    ws_for_codex,
                    told,
                ) {
                    thread["developerInstructions"] = dev.into();
                }
                self.last_base_parts.insert(
                    agent,
                    base_prompt::BaseBreakdown {
                        rules_bytes: rules_for_codex.as_ref().map_or(0, Vec::len),
                        agent_bytes: own.as_ref().map_or(0, Vec::len),
                        workspace_bytes: ws_for_codex.map_or(0, |s| s.trim().len()),
                        ..Default::default()
                    },
                );
                let method = match resume {
                    Some(id) => {
                        thread["threadId"] = id.into();
                        thread["excludeTurns"] = true.into(); // the answer leaves out the conversation so far
                        "thread/resume"
                    }
                    None => "thread/start",
                };
                let thread_req = serde_json::json!({"id": 2, "method": method, "params": thread});
                let hello = serde_json::json!({"id": 1, "method": "initialize",
                                               "params": {"clientInfo": {"name": "ringo", "version": env!("CARGO_PKG_VERSION")}}});
                input = Some(format!(
                    "{hello}\n{}\n{thread_req}\n",
                    serde_json::json!({"method": "initialized"})
                ));
                warm_payload = Some(format!("{thread_req}\n"));
                // The effort goes with every turn, as well as in `-c` above. turn/start takes `effort` ("Override the
                // reasoning effort for this turn and subsequent turns", codex-cli 0.170.0's schema), and it sticks:
                // checked live, after a turn with effort `high` a new app-server process that resumed the thread
                // reported `reasoningEffort: high`, launched with `-c model_reasoning_effort="low"`. So the launch's
                // `-c` never applied to a resumed thread, and a turn that sent none left the thread on whatever an
                // earlier turn (a deeper tier's) had set. The tier's effort goes here when it has one; the standard
                // tier sends the owner's own (config.toml), else the model's default (models_cache.json), once the
                // thread's model is known (`Parser::with_effort_default`), else none, and says so in the job's log.
                let mut params = serde_json::json!({"input": content});
                if let Some(effort) = self.tier.effort() {
                    params["effort"] = effort.into();
                }
                turn = Some(serde_json::json!({"id": 3, "method": "turn/start", "params": params}));
                Style::Codex
            }
            Adapter::Claude => {
                // The prompt goes in on stdin as one stream-json message, and stdin stays open until the result: a
                // permission request comes out as a control_request and Ringo writes the owner's answer back, and a
                // line the owner sends while it works goes in as another message (`steer`), echoed back when Claude
                // takes it in (--replay-user-messages), so stdin closes only after it is answered.
                // The reply streams as it is written (--include-partial-messages); neither changes any tokens.
                cmd.args([
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--include-partial-messages",
                    "--replay-user-messages",
                ]);
                // whom this turn may ask in the middle of its work (see below); a turn in its own copy hears no one
                // Only when the owner's message names one of them: the tool takes the turn out of safe mode (below),
                // and every other turn of Claude's stays as it was, to the argument.
                let others = if write || prompt.trim() == "/compact" {
                    Vec::new()
                } else {
                    self.askable(agent)
                };
                let others: Vec<Agent> = others
                    .into_iter()
                    .filter(|_| names_agent(prompt, &self.askable(agent)))
                    .collect();
                let can_ask = !others.is_empty();
                let mount_ctx = !write && prompt.trim() != "/compact" && self.context_mcp_enabled();
                let any_mcp = can_ask || mount_ctx || mount_tools_mcp || native_tools.is_some();
                // a turn that would have run in safe mode, and has Ringo's read-only MCP tool(s) instead
                let lean_asks = any_mcp && !(self.mode != Mode::Read && (spec.skills || connectors));
                if self.mode != Mode::Read && (spec.skills || connectors) {
                    // The owner's connectors (MCP servers, plugins) load, but not their CLAUDE.md, memory, skills or
                    // main agent: 27.5k tokens a trivial turn instead of 57.8k with all of it (Claude Code 2.1.316).
                    // Without CLAUDE.md the owner's instruction to use Ringo cannot start Ringo again either.
                    // A specialist the owner set up with skills keeps those too: its instructions name them, and the
                    // owner chose their cost for this agent's turns alone. Not in read mode, where no turn loads the
                    // owner's customizations: a connector's tool their own settings allow could write, and read
                    // mode's promise is that nothing can.
                    cmd.env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
                        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");
                    cmd.args(["--agent", "claude"]);
                    if !spec.skills {
                        cmd.arg("--disable-slash-commands");
                    }
                } else {
                    // --safe-mode drops the owner's CLAUDE.md, skills, plugins, hooks and MCP servers: one trivial
                    // turn measured 16.6k tokens instead of 50.2k, with the subscription login and built-in subagents
                    // kept. The repository's own instructions are appended instead. Skills go too: safe mode still lists
                    // 20 of Claude Code's own (scheduling, loops, sending to other projects, plugin authoring...) in
                    // every call, 12,432 tokens a trivial turn with them and 9,320 without (Claude Code 2.1.316), and
                    // no turn in Ringo's record had called one. /compact is one of the commands, so its turn keeps them.
                    if prompt.trim() != "/compact" {
                        cmd.arg("--disable-slash-commands");
                    }
                    match any_mcp {
                        false => cmd.arg("--safe-mode"),
                        // Safe mode would drop the one tool this turn is given with the rest (checked live, Claude
                        // Code 2.1.322: the tool was not there). So what it drops is turned off piece by piece: no
                        // CLAUDE.md or memory, no commands or skills (above), no main agent of the owner's, no hooks
                        // (in the settings below), and no MCP server but the one given below. The owner's settings
                        // files still load, as they do in safe mode: their deny rules, model and effort are theirs
                        // to keep. Skipping those files (--setting-sources "") was 361 tokens leaner and dropped the
                        // owner's own deny rules, so it was not taken. What is left over safe mode: the owner's
                        // plugins and agent files load (one trivial turn: 10,655 tokens against 10,069).
                        true => cmd
                            .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
                            .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
                            .args(["--agent", "claude", "--strict-mcp-config"]),
                    };
                }
                // Ask: Claude's default permission checks, every prompt sent to Ringo (`--permission-prompt-tool
                // stdio`, the Agent SDK's own channel; `--permission-prompts host` alone denies). Auto: Claude's
                // auto mode, whose review sends what it blocks repeatedly to Ringo too. Read: nothing may prompt.
                match self.mode {
                    Mode::Read => cmd.args(["--permission-prompts", "none", "--permission-mode", "default"]),
                    Mode::Ask => cmd.args(["--permission-prompt-tool", "stdio", "--permission-mode", "acceptEdits"]),
                    Mode::Auto => cmd.args(["--permission-prompt-tool", "stdio", "--permission-mode", "auto"]),
                };
                // A turn in read mode runs in the owner's own tree with no sandbox, so it never edits and never runs
                // commands (a command could write files); deny rules win in every mode. Otherwise edits in its folder
                // go through (/undo puts them back) and a command asks first, as Claude Code's accept-edits mode does.
                // Tools that act outside the turn go in every mode: scheduling, notifications, remote triggers, other
                // projects, entering a worktree of the owner's repository, design sync, review reports and
                // multi-agent workflows. With a permission host Claude Code also offers AskUserQuestion,
                // EnterPlanMode and ExitPlanMode, which Ringo does not serve. A trivial turn (Claude Code 2.1.316):
                // read 16,547 tokens before, 11,984 after; write 17,133 before, 12,570 after.
                let mut deny: Vec<&str> = Vec::new();
                if !edits {
                    deny.extend(["Bash", "Edit", "Write", "NotebookEdit"]);
                }
                if !self.web_access {
                    // Harness-level override: blocks Claude web search & fetch regardless of user Claude settings.
                    deny.extend(["WebSearch", "WebFetch"]);
                }
                if native_tools.is_some() {
                    // the ones Ringo's own tool takes the place of: two ways to do one thing cost tokens in every call
                    deny.extend(
                        ["Edit", "Write", "Grep", "Glob"]
                            .into_iter()
                            .filter(|t| edits || !matches!(*t, "Edit" | "Write")),
                    );
                }
                deny.extend(OUT_OF_TURN_TOOLS);
                if self.mode != Mode::Read {
                    deny.extend(["AskUserQuestion", "EnterPlanMode", "ExitPlanMode"]);
                }
                cmd.arg("--disallowed-tools").args(deny);
                if self.mode != Mode::Read {
                    // A commit or a PR is the owner's, as one made by hand is: no co-author trailer and no "Generated
                    // with" line (an empty string turns each off, Claude Code 2.1.316). Safe mode drops the owner's
                    // CLAUDE.md, where such a rule would otherwise live. It also drops Claude Code's attribution reminder
                    // from every turn: 626 bytes less a request (measured against a local capture server).
                    // Codex 0.165.0 adds none (codex_git_commit is removed and off) and agy has no such line.
                    let mut settings = serde_json::json!({"permissions": {"ask": self.always_ask},
                                                          "attribution": {"commit": "", "pr": ""}});
                    if lean_asks {
                        settings["disableAllHooks"] = true.into();
                    }
                    cmd.arg("--settings").arg(settings.to_string());
                } else if lean_asks {
                    cmd.arg("--settings").arg(r#"{"disableAllHooks":true}"#);
                }
                // The means to ask another agent here in the middle of the turn (`serve_asks`): one tool, served by
                // this program from the turn's own folder, allowed without asking in every mode, because the turn
                // it starts looks and does not touch. Not for a turn in its own copy, which hears no one.
                let mut allowed: Vec<String> = if self.mode != Mode::Read {
                    self.allowed.iter().cloned().collect()
                } else {
                    Vec::new()
                };
                let mut mcp_servers = serde_json::Map::new();
                if can_ask {
                    let mut args = vec!["ask-server".to_string(), dir.to_string_lossy().into_owned()];
                    args.extend(others.iter().map(|a| a.name().to_string()));
                    mcp_servers.insert("ringo".into(), serde_json::json!({"command": self.asker, "args": args}));
                    allowed.push("mcp__ringo__ask_agent".into());
                    self.jobs[id - 1].can_ask = true;
                }
                if mount_ctx {
                    let ctx_args = vec!["context-server".to_string(), self.dir.to_string_lossy().into_owned()];
                    mcp_servers.insert(
                        "ringo_ctx".into(),
                        serde_json::json!({"command": self.asker, "args": ctx_args}),
                    );
                    allowed.push("mcp__ringo_ctx__ringo_hydrate".into());
                    allowed.push("mcp__ringo_ctx__ringo_evidence_search".into());
                    allowed.push("mcp__ringo_ctx__ringo_ledger_read".into());
                }
                if mount_tools_mcp {
                    let bound_task = self.jobs[id - 1]
                        .optimization_telemetry
                        .as_ref()
                        .and_then(|t| t.task_id.clone());
                    let bound_asgn = self.jobs[id - 1]
                        .optimization_telemetry
                        .as_ref()
                        .and_then(|t| t.assignment_id.clone());
                    let mut tools_args = vec![
                        "tools".to_string(),
                        "--mcp".to_string(),
                        "--repo".to_string(),
                        self.repo.to_string_lossy().into_owned(),
                        "--state".to_string(),
                        self.root.to_string_lossy().into_owned(),
                        "--usage-log".to_string(),
                        dir.join("mcp-usage.jsonl").to_string_lossy().into_owned(),
                    ];
                    if let Some(ref tid) = bound_task {
                        tools_args.push("--task".to_string());
                        tools_args.push(tid.clone());
                    }
                    if let Some(ref aid) = bound_asgn {
                        tools_args.push("--assignment".to_string());
                        tools_args.push(aid.clone());
                    }
                    mcp_servers.insert(
                        "ringo_tools".into(),
                        serde_json::json!({"command": self.asker, "args": tools_args}),
                    );
                    allowed.push("mcp__ringo_tools__select_read".into());
                    allowed.push("mcp__ringo_tools__batch_read".into());
                    if let Some(t) = self.jobs[id - 1].optimization_telemetry.as_mut() {
                        t.set_mcp_status(true, "staged_task_turn");
                    }
                } else if let Some(t) = self.jobs[id - 1].optimization_telemetry.as_mut() {
                    t.set_mcp_status(
                        false,
                        if !tools_mcp_enabled {
                            "disabled_by_env"
                        } else {
                            "not_eligible"
                        },
                    );
                }
                if let Some(args) = &native_tools {
                    use workbench::mcp::{SERVER, TOOL};
                    // `alwaysLoad`: in every request, not behind Claude Code's search for tools
                    mcp_servers.insert(
                        SERVER.into(),
                        serde_json::json!({"command": self.asker, "args": args, "alwaysLoad": true}),
                    );
                    allowed.push(format!("mcp__{SERVER}__{TOOL}"));
                }
                if !mcp_servers.is_empty() {
                    cmd.arg("--mcp-config")
                        .arg(serde_json::json!({"mcpServers": mcp_servers}).to_string());
                    if resume.is_some() {
                        cmd.env("MCP_CONNECTION_NONBLOCKING", "0");
                    }
                }
                if !allowed.is_empty() {
                    cmd.arg("--allowedTools").args(&allowed);
                }
                // the owner's choice of model (/model, or a task assignment's explicit model): an alias or a full
                // name, as Claude Code's --model takes it. With none, a specialist runs on the model its file names,
                // as it does in Claude Code.
                if let Some(model) = chosen_model.or(own_model.as_deref()) {
                    cmd.args(["--model", model]);
                }
                // A specialist's file may list the tools it uses: Claude Code then offers it those of its own and no
                // others. It can only narrow: what this mode denies above stays denied.
                if let Some(tools) = &own_tools {
                    cmd.arg("--tools").arg(tools.join(",")); // an empty list is Claude Code's "" for no tools
                }
                if let Some(effort) = self.tier.effort() {
                    cmd.args(["--effort", effort]);
                }
                // Ringo manages compaction via its own ground-truth handoff + adaptive/idle policy rather than
                // letting Claude Code auto-compact natively on top of Ringo's handoff (unless the owner opted in
                // via env or disabled Ringo compaction with RINGO_CONTEXT=off).
                // A window the owner chose with /compaction is told to Claude Code as its own (autoCompactWindow),
                // which it caps at what the model allows: Ringo starts the conversation fresh between turns at four
                // fifths of it, and Claude compacts only a turn that outgrows the window mid-way.
                if self.context_mode != context_policy::Mode::Off
                    && std::env::var_os("CLAUDE_CODE_AUTO_COMPACT_WINDOW").is_none()
                    && std::env::var_os("DISABLE_AUTO_COMPACT").is_none()
                {
                    match self.compaction_window {
                        Some(window) => cmd.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", window.to_string()),
                        None => cmd.env("DISABLE_AUTO_COMPACT", "1"),
                    };
                }
                if let Some(session) = resume {
                    cmd.args(["--resume", session]);
                    // Claude Code keeps the system prompt it recorded on a conversation's first turn, so a resumed one
                    // would not see an edit to the instructions appended below (Claude Code 2.1.332: the old text was
                    // sent; with this flag the new, and with nothing edited the whole prompt was read from cache). An
                    // older CLI refuses the flag, so the program about to run is asked its version, not a saved one.
                    if rebuilds_prompt(cmd.get_program()) {
                        cmd.args(["--system-prompt-snapshot", "off"]);
                    }
                }
                // The owner's own rules (`rules_path`), which safe mode would otherwise drop with their CLAUDE.md, go
                // first; with the repository's file as well, the two go in one file of the job's, as bytes, so neither
                // needs to be UTF-8. Nothing here stops the turn: a file that cannot be read or written is said in its log.
                let mut breakdown = base_prompt::BaseBreakdown {
                    agent_bytes: own.as_ref().map_or(0, Vec::len),
                    ..Default::default()
                };
                let doc = ["CLAUDE.md", "AGENTS.md"]
                    .iter()
                    .map(|d| cwd.join(d))
                    .find(|p| p.is_file());
                // Claude's own loading of that file is off, so its `@path` imports are expanded here (see `imports`): a
                // CLAUDE.md that is only `@AGENTS.md` otherwise reaches Claude as that literal line (Claude Code
                // 2.1.330: asked for a codeword in AGENTS.md, Claude answered NONE).
                let doc = doc.map(|file| match imports::expand(&file, cwd) {
                    Ok(done) => {
                        for note in &done.notes {
                            self.jobs[id - 1].push_log(note.clone());
                        }
                        // Always the checked bytes, in a copy of the job's own: handing Claude the repository's path would
                        // let it open whatever that path is by then (a link swapped in after the containment check). A copy
                        // that cannot be written leaves the document out, never the original path.
                        let copy = dir.join("project.md");
                        match fs::write(&copy, &done.text) {
                            Ok(()) => {
                                breakdown.project_doc_name = file.file_name().map(|n| n.to_string_lossy().into_owned());
                                breakdown.project_doc_bytes = done.text.len();
                                breakdown.project_imports = done.imported.len();
                                if !done.imported.is_empty() {
                                    let names: Vec<String> = done
                                        .imported
                                        .iter()
                                        .map(|f| {
                                            f.file_name()
                                                .map(|n| n.to_string_lossy().into_owned())
                                                .unwrap_or_default()
                                        })
                                        .collect();
                                    self.jobs[id - 1].push_log(format!(
                                        "{}'s @imports are expanded for this turn: {}",
                                        file.file_name().unwrap_or_default().to_string_lossy(),
                                        names.join(", ")
                                    ));
                                }
                                Some(copy)
                            }
                            Err(e) => {
                                self.jobs[id - 1].push_log(format!(
                                    "the project's {} is left out of this turn: its copy could not be written: {e}",
                                    file.file_name().unwrap_or_default().to_string_lossy()
                                ));
                                None
                            }
                        }
                    }
                    // never the raw path: a document that resolves outside the repository (or cannot be read) adds nothing
                    Err(e) => {
                        self.jobs[id - 1].push_log(format!(
                            "the project's {} is left out of this turn: {e}",
                            file.file_name().unwrap_or_default().to_string_lossy()
                        ));
                        None
                    }
                });
                let doc = doc.flatten();
                let rules = match fs::read(self.rules_path()) {
                    Ok(bytes) => Some(bytes).filter(|b| !b.trim_ascii().is_empty()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => {
                        self.jobs[id - 1].push_log(format!("your rules.md is left out of this turn: {e}"));
                        None
                    }
                };
                breakdown.rules_bytes = rules.as_ref().map_or(0, Vec::len);
                let ws_bytes = ws_in_prefix.then(|| ws_ctx.map(|s| s.trim().as_bytes())).flatten();
                breakdown.workspace_bytes = ws_bytes.map_or(0, |b| b.len());
                self.last_base_parts.insert(agent, breakdown);
                let append = match (rules, &own, doc, ws_bytes) {
                    (None, None, doc, None) => doc,
                    (Some(_), None, None, None) => Some(self.rules_path()),
                    (None, Some(_), None, None) => Some(dir.join("agent.md")),
                    // the owner's rules, then what makes this agent a specialist, then the project's own file, then active /env
                    (rules, own, doc, ws_bytes) => {
                        let both = dir.join("instructions.md");
                        let joined = doc.as_ref().map(fs::read).transpose().map(|text| {
                            [
                                rules.as_deref().map(<[u8]>::trim_ascii_end),
                                own.as_deref(),
                                text.as_deref(),
                                ws_bytes,
                            ]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(&b"\n\n"[..])
                        });
                        match joined.and_then(|bytes| fs::write(&both, bytes)) {
                            Ok(()) => Some(both),
                            // a specialist's turn still carries what makes it one
                            Err(e) if own.is_some() => {
                                self.jobs[id - 1].push_log(format!(
                                    "your rules.md and the project's instructions are left out of this turn: {e}"
                                ));
                                Some(dir.join("agent.md"))
                            }
                            Err(e) => {
                                self.jobs[id - 1].push_log(format!("your rules.md is left out of this turn: {e}"));
                                doc
                            }
                        }
                    }
                };
                if let Some(file) = append {
                    cmd.arg("--append-system-prompt-file").arg(file);
                }
                input = Some(format!(
                    "{}\n",
                    serde_json::json!({"type": "user", "message": {"role": "user", "content": content}})
                ));
                Style::Claude
            }
            Adapter::Agy => {
                if let Some(t) = self.jobs[id - 1].optimization_telemetry.as_mut() {
                    t.set_mcp_status(
                        false,
                        if !edits {
                            "read_only_agy_host_orchestrated"
                        } else {
                            "agy_host_orchestrated"
                        },
                    );
                }
                // Measured with agy 1.5.8 (2026-11-14): headless cannot prompt, and a tool without an allow rule is
                // auto-denied — write_file included, so the 1.4-era `--mode accept-edits` authorized nothing here and
                // an edits turn could not edit at all. The rules live in the settings now, and deny wins over allow
                // (measured): an edits turn allows file edits and sandboxed commands; in auto mode it allows the
                // owner's MCP servers too (aggressive connector actions are that mode's own promise; ask mode holds
                // them back, since agy has no prompt channel to bring a connector action to the owner). Measured on
                // the floor: only the bare `write_file(*)` wildcard matches (every scoped variant — exact path, `/*`,
                // `**`, `./*`, bare name — denied even a write inside the working folder), and `command(*)` writes
                // outside the folder too, so agy's sandbox is a network one; the real floor is the deny rules plus
                // this shell's undo trees. `unsandboxed(*)` and the browser's fetch stay denied everywhere, and a
                // read turn denies everything it always did. A denied tool returns an error the model sees and works
                // around.
                // The prompt goes in on stdin as one stream-json message (verified with agy 1.4.12, which drops a
                // flag's prompt in this mode): no argument-length limit, and the process table never shows it.
                let (allow, deny): (&[&str], &[&str]) = if !edits {
                    (
                        &[],
                        &[
                            "write_file(*)",
                            "command(*)",
                            "unsandboxed(*)",
                            "mcp(*)",
                            "execute_url(*)",
                        ],
                    )
                } else if self.mode == Mode::Auto {
                    (
                        &["write_file(*)", "command(*)", "mcp(*)"],
                        &["unsandboxed(*)", "execute_url(*)"],
                    )
                } else {
                    (
                        &["write_file(*)", "command(*)"],
                        &["unsandboxed(*)", "execute_url(*)", "mcp(*)"],
                    )
                };
                let permissions = if allow.is_empty() {
                    format!(r#"{{"permissions":{{"deny":{}}}}}"#, serde_json::json!(deny))
                } else {
                    format!(
                        r#"{{"permissions":{{"allow":{},"deny":{}}}}}"#,
                        serde_json::json!(allow),
                        serde_json::json!(deny)
                    )
                };
                cmd.args([
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--settings",
                ])
                .arg(permissions);
                // A read turn's workspace gains this job's folder (--add-dir, measured 1.5.8), so the pointer to the
                // whole record is one it can follow. An edits turn gains none: it does not need it (its allow rules
                // are not path-scoped — measured), and the record it is handed carries its context.
                if !edits {
                    cmd.arg("--add-dir").arg(dir);
                }
                // agy's default model has low, medium and high only: given xhigh, every turn failed at once (agy
                // 1.4.12, gemini-3.8-flash; still true on 1.5.8). ceiling: a model of agy's that has xhigh still gets high.
                if let Some(effort) = self.tier.effort_for(Adapter::Agy) {
                    cmd.args(["--effort", effort]);
                }
                if let Some(conversation) = resume {
                    cmd.args(["--conversation", conversation]);
                }
                input = Some(format!(
                    "{}\n",
                    serde_json::json!({"event": "user", "message": {"content": sent}})
                ));
                Style::Agy
            }
            Adapter::Local => {
                // Native local small-model worker (`ringo local-worker`) with Tier-0 ingress folding. It has no way to
                // ask the owner, so it gets the session's real mode: in ask mode a command waits for the owner's yes,
                // which the worker cannot get, so it runs none (`local_agent::parse_args`).
                let mode = match (edits, self.mode) {
                    (false, _) => "read",
                    (true, Mode::Auto) => "auto",
                    (true, _) => "ask",
                };
                cmd = Command::new(&self.asker);
                cmd.args([
                    "local-worker",
                    "--dir",
                    &self.dir.to_string_lossy(),
                    "--cwd",
                    &cwd.to_string_lossy(),
                    "--mode",
                    mode,
                    "--turn",
                    &id.to_string(),
                    "--epoch",
                    &self.trace.epoch.max(1).to_string(),
                ]);
                // the owner's own always-ask rules (ALWAYS_ASK the worker knows): a command one names is not run
                for rule in self.always_ask.iter().filter(|r| !ALWAYS_ASK.contains(&r.as_str())) {
                    cmd.args(["--ask-rule", rule]);
                }
                if let Some(model) = chosen_model {
                    cmd.args(["--model", model]);
                }
                if let Some(sid) = resume {
                    cmd.args(["--resume", sid]);
                }
                if raw_owner_turn {
                    cmd.arg("--raw-user-prompt");
                }
                if self.native_tools {
                    cmd.arg("--native-tools");
                }
                input = Some(sent.clone());
                Style::Local
            }
            Adapter::Plain => {
                // The entry's own command line, e.g. grok's documented headless flags (docs.x.ai/build/cli/
                // headless-scripting; unverified here). Grok's --always-approve runs every tool call unsandboxed
                // inside its worktree.
                for arg in &spec.args {
                    // the prompt goes in last, so its own text is never filled in
                    cmd.arg(arg.replace("{cwd}", &cwd.to_string_lossy()).replace("{prompt}", &sent));
                }
                if spec.args.iter().any(|a| a.contains("{prompt}")) {
                    input = None;
                }
                Style::Plain
            }
        };
        cmd.current_dir(cwd);
        agent_env(&mut cmd);
        Ok(PreparedCommand {
            cmd,
            style,
            input,
            turn,
            warm_payload,
        })
    }

    /// What starts Ringo's own file tool for one turn (`ringo do --mcp`), or nothing when it is off. It may do what the
    /// turn may: in a turn that edits, change files under `cwd`; commands only for Claude, and only those the owner has
    /// allowed for the session, since the server cannot ask and is outside Codex's sandbox.
    fn native_tools_args(&self, request: &CommandRequest) -> Option<Vec<String>> {
        if !self.native_tools || request.prompt.trim() == "/compact" || request.own_tools.is_some() {
            return None;
        }
        // Claude's file-tool rules and hooks do not apply to a pre-approved MCP tool.
        if request.agent.spec().adapter == Adapter::Claude {
            let user = std::env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| self.home.join(".claude"));
            let settings = [
                user.join("settings.json"),
                request.cwd.join(".claude/settings.json"),
                request.cwd.join(".claude/settings.local.json"),
            ];
            for path in settings {
                let bytes = match std::fs::read(path) {
                    Ok(bytes) => bytes,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return None,
                };
                let config = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
                if config.get("hooks").is_some() || config.get("permissions").is_some() {
                    return None;
                }
            }
        }
        // a turn in its own copy is a conversation of its own; the others go on with the agent's
        let state = match request.write {
            true => request.dir.join("native"),
            false => self.dir.join("native").join(request.agent.name()),
        };
        if request.resume.is_none() {
            workbench::forget(&state);
        }
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let mut args = vec![
            "do".into(),
            "--mcp".into(),
            "--repo".into(),
            text(request.cwd),
            "--state".into(),
            text(&state),
        ];
        if request.edits {
            args.push("--edit".into());
            // said here too, because an agent need not pass its environment on, and with it where the owner's rules are
            for rule in self.always_ask.iter().filter(|r| !ALWAYS_ASK.contains(&r.as_str())) {
                args.extend(["--ask-rule".into(), rule.clone()]);
            }
            if request.agent.spec().adapter == Adapter::Claude && self.mode != Mode::Read {
                for rule in self.allowed.iter().filter(|r| r.starts_with("Bash(")) {
                    args.extend(["--allow".into(), rule.clone()]);
                }
            }
        }
        Some(args)
    }
}

//! Headless task orchestration and ultra-tier reviewer selection for the TUI shell.
//!
//! Extracted from `cli/src/tui.rs` so `/task` workflow management, durable progress rendering,
//! and subscription-aware ultra reviewer fallback live in a focused submodule.

use super::bg::Pick;
use super::{App, TaskCmd, fmt_until, status_label, usage_line};
use ringo_cli::routing::Role;
use ringo_cli::task::{Task, TaskUpdate};
use ringo_cli::{Agent, Mode, routing};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The backend ultra's review runs on, and why it is not the session's `backend` when it is not: that backend, unless
/// its plan has a limit used up or its agent is not set up; then the other subscription's (codex-chatgpt and claude
/// stand in for each other) when that one can take it. `read` gives an agent's plan, or None when it is not set up,
/// and is asked only as far as needed. A plan that could not be read counts as having room: the review then says
/// itself whether it ran. Err: why neither can review now.
pub(super) fn reviewer(
    backend: &str,
    read: impl Fn(ringo_cli::Adapter) -> Option<Result<ringo_cli::Plan, String>>,
    now: u64,
) -> Pick {
    use ringo_cli::Adapter::{Claude, Codex};
    let first = match backend {
        "codex-chatgpt" | "codex" => Codex,
        "claude" => Claude,
        _ => return Ok((backend.to_string(), String::new())), // the owner's own command: which plan it bills is unknown
    };
    let (other, preset) = if first == Codex {
        (Claude, "claude")
    } else {
        (Codex, "codex-chatgpt")
    };
    let cannot = |adapter| -> Option<String> {
        let name = if adapter == Codex { "Codex" } else { "Claude" };
        let Some(plan) = read(adapter) else {
            return Some(format!("{name} is not set up"));
        };
        let full = plan
            .ok()?
            .windows
            .into_iter()
            .find(|w| w.percent >= 100.0 && w.resets.is_none_or(|r| r > now))?;
        let reset = full
            .resets
            .map(|r| format!(", starts over in {}", fmt_until(r - now)))
            .unwrap_or_default();
        Some(format!(
            "{name} is out ({} {:.0}% used{reset})",
            full.name, full.percent
        ))
    };
    let Some(why) = cannot(first) else {
        return Ok((backend.to_string(), String::new()));
    };
    match cannot(other) {
        None => Ok((preset.to_string(), why)),
        Some(also) => Err(format!("{why} and {also}")),
    }
}

impl App {
    /// Persistent owner tasks. Resume prepares a draft; start explicitly launches one assigned worker turn.
    pub(super) fn task(&mut self, command: TaskCmd) -> Result<Option<String>, String> {
        let store = self.s.task_store()?;
        let selected = || {
            self.s
                .selected_task
                .clone()
                .ok_or("no task selected: /task select ID, or /task create OBJECTIVE".to_string())
        };
        let load_selected = || store.load(&selected()?).map_err(|e| e.to_string());
        let text = match command {
            TaskCmd::List => {
                let tasks = store.list().map_err(|e| e.to_string())?;
                if tasks.is_empty() {
                    "  no persistent tasks in this repository; /task create OBJECTIVE makes one (ordinary chat stays unchanged)".into()
                } else {
                    tasks
                        .into_iter()
                        .map(|task| {
                            format!(
                                "  {} · r{} · {}{}",
                                task.id,
                                task.revision,
                                task.objective.text,
                                if self.s.selected_task.as_deref() == Some(task.id.as_str()) {
                                    " · selected"
                                } else {
                                    ""
                                }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            TaskCmd::Create(objective) => {
                let task = store
                    .create(&ringo_cli::task::request_id(), &objective)
                    .map_err(|e| e.to_string())?;
                self.s.select_task(&task.id)?;
                format!("  created and selected {}\n{}", task.id, task.concise_view())
            }
            TaskCmd::Inspect(id) => {
                let id = id.map_or_else(selected, Ok)?;
                store.load(&id).map_err(|e| e.to_string())?.concise_view()
            }
            TaskCmd::Select(id) => {
                let task = self.s.select_task(&id)?;
                format!("  selected {}\n{}", task.id, task.concise_view())
            }
            TaskCmd::Resume(id) => {
                if !self.input.is_empty() {
                    return Err("the input already holds a draft; send or clear it before /task resume".into());
                }
                let task = match id {
                    Some(id) => self.s.select_task(&id)?,
                    None => load_selected()?,
                };
                let next = task.next_action.as_ref().unwrap_or(&task.objective).text.clone();
                self.input = next.chars().collect();
                self.cursor = self.input.len();
                format!(
                    "  selected {} at revision {}; its next action (or objective) is in the input. Enter sends it through \
                         the existing agent conversation; no agent was started. Worker: {}",
                    task.id,
                    task.revision,
                    self.worker_line(&task)
                )
            }
            TaskCmd::Start => {
                if !self.input.is_empty() {
                    return Err("the input already holds a draft; send or clear it before /task start".into());
                }
                let task = load_selected()?;
                let effective = self
                    .effective_assignment(&task, Role::Worker)?
                    .ok_or("no worker assignment: /task assign worker AGENT [MODEL]")?;
                if self.must_wait(effective.agent) {
                    return Err(
                        "worker must wait for queued work or the current review; retry /task start when it finishes"
                            .into(),
                    );
                }
                let capability = self.capability(effective.agent);
                if let Some(problem) = capability.readiness.problem() {
                    return Err(format!(
                        "worker {} is unavailable: {problem}. No model call was started",
                        effective.agent.name()
                    ));
                }
                let prompt = task.next_action.as_ref().unwrap_or(&task.objective).text.clone();
                let head = format!(
                    "  starting worker {} · {} · one turn; no checks or review were started",
                    effective.summary(),
                    capability.summary()
                );
                let expanded = self.s.expand(&prompt)?;
                self.s.peers.clear();
                // the task's stored text, not a line the owner typed now: no owner words, so no ledger rule
                self.s.owner_words = None;
                let id = self.s.launch_agent_with_model(
                    effective.agent,
                    !effective.agent.spec().read,
                    &expanded,
                    effective.model.as_deref(),
                )?;
                self.task_turns.insert(id);
                let note: Option<String> = (expanded != prompt).then(|| format!("  expanded task:\n{expanded}"));
                format!("{head}{}", note.map(|n| format!("\n{n}")).unwrap_or_default())
            }
            TaskCmd::Assign { role, agent, model } => {
                let before = load_selected()?;
                let agent = self.set_up_agent(&agent)?;
                if role != Role::Worker && !agent.spec().read {
                    return Err(format!("{} does not support the {role} role", agent.name()));
                }
                if let Some(model) = &model
                    && let Some(problem) = routing::model_problem(agent, model)
                {
                    return Err(problem);
                }
                let task = store
                    .update(
                        &before.id,
                        before.revision,
                        &ringo_cli::task::request_id(),
                        TaskUpdate::Assign {
                            role,
                            agent: agent.name().into(),
                            model,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                let capability = self.capability(agent);
                format!(
                    "  assigned {role} to {}{} at revision {} · {}\n  /task progress shows the effective assignment",
                    agent.name(),
                    task.assignment(role)
                        .and_then(|a| a.model.as_ref())
                        .map(|m| format!("/{m}"))
                        .unwrap_or_default(),
                    task.revision,
                    capability.summary()
                )
            }
            TaskCmd::Unassign(role) => {
                let before = load_selected()?;
                let task = store
                    .update(
                        &before.id,
                        before.revision,
                        &ringo_cli::task::request_id(),
                        TaskUpdate::Unassign(role),
                    )
                    .map_err(|e| e.to_string())?;
                format!(
                    "  {role} is unassigned at revision {}; no other role changes",
                    task.revision
                )
            }
            TaskCmd::Capabilities(agent) => {
                let agents: Vec<Agent> = match agent {
                    Some(name) => vec![self.set_up_agent(&name)?],
                    None => self.agents.clone(),
                };
                let mut lines = Vec::new();
                for agent in agents {
                    lines.push(format!("  {}", self.capability(agent).summary()));
                }
                lines.push(format!(
                    "  {}",
                    routing::local_worker_capability(&self.s.ringo_home).summary()
                ));
                lines.join("\n")
            }
            TaskCmd::Progress => self.task_progress(&load_selected()?)?,
            TaskCmd::CheckRun {
                request,
                seconds,
                command,
            } => {
                let check = self
                    .s
                    .check_store()?
                    .run(&load_selected()?, &request, seconds, &command)?;
                format!(
                    "  check {}: {} · zero model calls; /task progress shows results. Passing does not accept the task",
                    check.id,
                    self.s.check_store()?.status(&load_selected()?, &check)
                )
            }
            TaskCmd::CheckCancel(id) => {
                self.s.check_store()?.cancel(&load_selected()?, &id)?;
                format!("  cancellation requested for {id}; /task progress shows the recorded outcome")
            }
            TaskCmd::Attach(job_id) => {
                let before = load_selected()?;
                let job = ringo_cli::task::JobRef::from_job(self.s.job(job_id)?).map_err(|e| e.to_string())?;
                let task = store
                    .attach(&before.id, before.revision, &ringo_cli::task::request_id(), job)
                    .map_err(|e| e.to_string())?;
                format!(
                    "  attached agent job #{job_id} to {} at revision {}; its durable evidence references are stored",
                    task.id, task.revision
                )
            }
            TaskCmd::Graph { verb, arg } => {
                let id = selected()?;
                let task = store.load(&id).map_err(|e| e.to_string())?;
                let task_dir = store.task_dir(&id).map_err(|e| e.to_string())?;
                let orch = ringo_cli::orchestrate::Orchestrator::open(&self.s.repo, &task_dir)?;
                match verb.as_str() {
                    "load" => {
                        let path = arg.ok_or("/task graph load PATH")?;
                        let graph = orch.load_graph_file(std::path::Path::new(&path))?;
                        store
                            .bind_orchestration(
                                &id,
                                task.revision,
                                &ringo_cli::task::request_id(),
                                Some(ringo_cli::htn::graph_path(&task_dir).display().to_string()),
                                task.active_worktrees.clone(),
                                task.last_merge_receipt.clone(),
                            )
                            .map_err(|e| e.to_string())?;
                        format!("  loaded {} graph nodes", graph.nodes.len())
                    }
                    "plan" | "status" => format!(
                        "  {}",
                        serde_json::to_string_pretty(&orch.status()?).map_err(|e| e.to_string())?
                    ),
                    "dispatch" => {
                        let created = orch.dispatch()?;
                        store
                            .bind_orchestration(
                                &id,
                                task.revision,
                                &ringo_cli::task::request_id(),
                                task.htn_graph_path.clone(),
                                orch.active_worktrees()?,
                                task.last_merge_receipt.clone(),
                            )
                            .map_err(|e| e.to_string())?;
                        let mut out = format!("  dispatched {} workers (no model call)", created.len());
                        for record in created {
                            out.push_str(&format!("\n  {} {}", record.node_id, record.path.display()));
                        }
                        out
                    }
                    "complete" => {
                        let node = arg.ok_or("/task graph complete NODE")?;
                        let report = orch.complete(&node, false)?;
                        format!(
                            "  {} {:?}{}",
                            report.node_id,
                            report.verdict,
                            if report.hollow.is_empty() {
                                String::new()
                            } else {
                                format!(" · {}", report.hollow.join(", "))
                            }
                        )
                    }
                    "merge" => {
                        let receipt = orch.merge()?;
                        store
                            .bind_orchestration(
                                &id,
                                task.revision,
                                &ringo_cli::task::request_id(),
                                task.htn_graph_path.clone(),
                                task.active_worktrees.clone(),
                                Some(receipt.clone()),
                            )
                            .map_err(|e| e.to_string())?;
                        format!(
                            "  merged {} -> {}",
                            receipt.pre_merge_head_sha, receipt.merge_commit_sha
                        )
                    }
                    "undo" => {
                        let receipt = task.last_merge_receipt.clone().ok_or("no merge receipt on this task")?;
                        orch.undo(&receipt)?;
                        format!("  undid merge {}", receipt.merge_commit_sha)
                    }
                    "prune" => format!("  pruned {}", orch.prune()?),
                    other => return Err(format!("unknown graph command {other}")),
                }
            }
            TaskCmd::Update(update) => {
                let before = load_selected()?;
                let task = store
                    .update(&before.id, before.revision, &ringo_cli::task::request_id(), update)
                    .map_err(|e| e.to_string())?;
                format!(
                    "  updated {} to revision {}\n{}",
                    task.id,
                    task.revision,
                    task.concise_view()
                )
            }
        };
        Ok(Some(text))
    }

    /// An agent named by this shell, set up here. Unknown or not set up is refused before anything is stored or run.
    fn set_up_agent(&self, name: &str) -> Result<Agent, String> {
        let agent = Agent::from_name(name).ok_or_else(|| {
            format!(
                "no agent {name}: the agents here are {}",
                self.agents.iter().map(|a| a.name()).collect::<Vec<_>>().join(", ")
            )
        })?;
        if !self.agents.contains(&agent) {
            return Err(format!("{} is not set up here; /setup adds it", agent.name()));
        }
        Ok(agent)
    }

    /// One agent's capability, from probes that make no model call (installed program, the agent's own sign-in
    /// status). Called only by explicit commands, so a status command never holds up an ordinary turn.
    pub(super) fn capability(&self, agent: Agent) -> routing::Capability {
        let program = self.s.program(agent);
        let mut probes = self.capability_probes.borrow_mut();
        let entry = probes
            .entry(agent)
            .or_insert_with(|| (PathBuf::new(), Instant::now(), std::sync::mpsc::channel().1, None));
        if entry.0 != program || entry.1.elapsed() > Duration::from_secs(10) {
            let (tx, rx) = std::sync::mpsc::channel();
            let path = program.clone();
            std::thread::spawn(move || {
                let _ = tx.send(ringo_cli::sign_in(agent, &path));
            });
            *entry = (program.clone(), Instant::now(), rx, None);
        }
        match entry.2.try_recv() {
            Ok(answer) => entry.3 = Some(answer),
            Err(std::sync::mpsc::TryRecvError::Disconnected) if entry.3.is_none() => {
                entry.3 = Some(ringo_cli::SignIn::No(
                    "sign-in check failed unexpectedly (background worker disconnected)".into(),
                ));
            }
            Err(_) => {}
        }
        let sign_in = entry.3.clone().unwrap_or_else(|| {
            ringo_cli::SignIn::No("checking sign-in in background; retry this command shortly".into())
        });
        routing::agent_capability(
            agent,
            &program,
            self.s.installed(agent),
            &sign_in,
            self.s.git,
            self.s.mode == Mode::Read,
        )
    }

    /// The assignment a role resolves to in this task, or None when the role is unassigned. An assigned agent that is
    /// not set up here is an error, never a silent substitution.
    fn effective_assignment(&self, task: &Task, role: Role) -> Result<Option<routing::Effective>, String> {
        let Some(item) = task.assignment(role) else {
            return Ok(None);
        };
        let agent = Agent::from_name(&item.agent)
            .ok_or_else(|| format!("{role} names agent {:?}, which Ringo does not know", item.agent))?;
        if !self.agents.contains(&agent) {
            return Err(format!(
                "{role} names {}, which is not set up here; /setup adds it",
                agent.name()
            ));
        }
        if role != Role::Worker && !agent.spec().read {
            return Err(format!(
                "{role}: {} is unavailable: adapter does not support this role",
                agent.name()
            ));
        }
        Ok(Some(routing::effective(
            role,
            agent,
            item.model.as_deref(),
            self.s.models.get(&agent).map(String::as_str),
        )))
    }

    fn worker_line(&self, task: &Task) -> String {
        match self.effective_assignment(task, Role::Worker) {
            Ok(Some(effective)) => {
                let capability = self.capability(effective.agent);
                match capability.readiness.problem() {
                    None => effective.summary(),
                    Some(problem) => format!("{} (unavailable: {problem})", effective.summary()),
                }
            }
            Ok(None) => "unassigned (/task assign worker AGENT [MODEL])".into(),
            Err(why) => why,
        }
    }

    /// One concise view of the task's real state. Checks and review are reported as not recorded rather than guessed:
    /// this change stores assignments and reads durable job usage, and the check/review workflow is the next one.
    fn task_progress(&self, task: &Task) -> Result<String, String> {
        let mut out = vec![
            format!(
                "  task {} · revision {} · {}",
                task.id,
                task.revision,
                task.repository.path.display()
            ),
            format!("  Objective: {}", task.objective.text),
            "  Effective assignments:".into(),
        ];
        for role in Role::ALL {
            out.push(match self.effective_assignment(task, role) {
                Ok(Some(effective)) => {
                    let capability = self.capability(effective.agent);
                    match capability.readiness.problem() {
                        None => format!(
                            "    {role}: {} · available · usage {} · edit {}",
                            effective.summary(),
                            capability.usage.name(),
                            capability.edit
                        ),
                        Some(problem) => format!("    {role}: {} · unavailable: {problem}", effective.summary()),
                    }
                }
                Ok(None) => format!("    {role}: unassigned"),
                Err(why) => format!("    {role}: {why}"),
            });
        }
        out.push(format!(
            "  Next action: {}",
            task.next_action.as_ref().map_or("not set", |next| next.text.as_str())
        ));
        out.push("  Operations:".into());
        if task.jobs.is_empty() {
            out.push("    none attached (/task attach #N records an agent job's durable answer and evidence)".into());
        }
        for job in &task.jobs {
            let state = match self.s.job_by_dir(&job.directory) {
                Some(live) => status_label(&live.status),
                None if job.status_at_attach == "running" => {
                    "unknown (attached while running; no process evidence after restart)".into()
                }
                None => format!("{} (at attach)", job.status_at_attach),
            };
            let evidence = job
                .evidence
                .iter()
                .map(|item| {
                    let path = Path::new(&item.reference);
                    let name = path
                        .file_name()
                        .map_or_else(|| item.reference.clone(), |n| n.to_string_lossy().into_owned());
                    format!("{name} {}", if path.exists() { "present" } else { "missing" })
                })
                .collect::<Vec<_>>()
                .join(", ");
            out.push(format!(
                "    #{} {} · {state} · {evidence} · {}",
                job.shell_id,
                job.agent,
                usage_line(&self.s.job_usage(&job.directory))
            ));
        }
        out.push("  Checks (passing does not accept the task):".into());
        out.extend(self.s.check_store()?.progress(task));
        out.push("  Review: none recorded (reviews stay /review until the next change)".into());
        let mut actions: Vec<String> = Role::ALL
            .iter()
            .filter(|role| task.assignment(**role).is_none())
            .map(|role| format!("choose a {role} assignment (/task assign {role} AGENT)"))
            .collect();
        if let Some((id, _)) = self.s.pending() {
            actions.push(format!("answer #{id}'s waiting permission"));
        }
        if actions.is_empty() {
            actions.push("none: /task start runs the worker's next action as one turn".into());
        }
        out.push(format!("  Owner action: {}", actions.join("; ")));
        Ok(out.join("\n"))
    }
}

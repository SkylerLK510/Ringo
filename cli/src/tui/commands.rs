//! Slash-command definitions, completion menu, and input parser for the Ringo TUI.

use ringo_cli::routing::Role;
use ringo_cli::task::{ArtifactRef, DecisionStatus, TaskUpdate};
use ringo_cli::{Agent, Mode, Tier};

/// What the menu offers as a line starts with `/`: each command as it reads, and what it does.
pub(super) struct CommandHelp {
    pub(super) name: &'static str,
    pub(super) usage: &'static str,
    pub(super) description: &'static str,
    pub(super) aliases: &'static [&'static str],
    pub(super) takes_args: bool,
}

impl CommandHelp {
    pub(super) fn head(&self) -> &str {
        self.usage
            .split_whitespace()
            .next()
            .expect("command syntax")
            .trim_start_matches('/')
    }
}

pub(super) const COMMANDS: &[CommandHelp] = &[
    CommandHelp {
        name: "help",
        usage: "/help",
        description: "the guide (also /usrman)",
        aliases: &["usrman", "instructions", "manual", "?"],
        takes_args: false,
    },
    CommandHelp {
        name: "undo",
        usage: "/undo [all]",
        description: "take back the last edits an agent made here; all: whatever changed while it worked",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "copy",
        usage: "/copy",
        description: "copy the last answer",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "export",
        usage: "/export [PATH]",
        description: "save this conversation as Markdown (zero model calls)",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "attach",
        usage: "/attach PATH",
        description: "attach an image; /attach clipboard or Ctrl-V pastes a screenshot",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "clear",
        usage: "/clear",
        description: "start a new conversation",
        aliases: &["new"],
        takes_args: false,
    },
    CommandHelp {
        name: "compact",
        usage: "/compact",
        description: "shrink a long conversation so later turns cost less (zero model calls; /compact llm for Claude)",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "handoff",
        usage: "/handoff @AGENT",
        description: "hand this conversation over to another agent with full context (0 tokens)",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "context",
        usage: "/context",
        description: "show live context fill, cache warmth, and compaction policy",
        aliases: &["ctx"],
        takes_args: false,
    },
    CommandHelp {
        name: "trace",
        usage: "/trace",
        description: "show thread lineage, compaction splits, and per-agent conversation coverage",
        aliases: &["coverage"],
        takes_args: false,
    },
    CommandHelp {
        name: "compaction",
        usage: "/compaction adaptive|200k|400k|600k|800k|1m|off",
        description: "when a long conversation starts fresh: Ringo's adaptive rule (the default), a window as Claude offers, or off",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "separate",
        usage: "/separate",
        description: "a conversation of its own for each agent, so none is told what the others do",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "together",
        usage: "/together",
        description: "the agents back in one conversation, still working side by side",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "discuss",
        usage: "/discuss TOPIC",
        description: "the agents talk it over among themselves, in turn, while you read (alone: the last turn or resume; stop: end)",
        aliases: &["talk"],
        takes_args: true,
    },
    CommandHelp {
        name: "plan",
        usage: "/plan [TEXT|edit|build [@AGENT]|drop]",
        description: "write, view, edit, approve and build, or drop a saved plan",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "fork",
        usage: "/fork N [edit]",
        description: "fork the conversation at turn N (edit: stop before N and put its message in the input)",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "ask",
        usage: "/ask TEXT",
        description: "a quick answer from one cheap call, without your files",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "mode",
        usage: "/mode ask|auto|read|full",
        description: "what agents may do without asking",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "tier",
        usage: "/tier quick|standard|deep|ultra",
        description: "how hard agents think; ultra also reviews each change and fixes what it finds",
        aliases: &["effort"],
        takes_args: true,
    },
    CommandHelp {
        name: "model",
        usage: "/model",
        description: "which model each agent runs on; with a space after it, a list to pick from",
        aliases: &["models"],
        takes_args: true,
    },
    CommandHelp {
        name: "model",
        usage: "/model NAME",
        description: "that model, for the agent it belongs to (/model opus); /model AGENT NAME says whose",
        aliases: &["models"],
        takes_args: true,
    },
    CommandHelp {
        name: "use",
        usage: "/use [NAME] [TASK]",
        description: "list or run your Claude/Codex skills, commands, and agents on any subscription",
        aliases: &["skill", "skills", "workflow", "workflows"],
        takes_args: true,
    },
    CommandHelp {
        name: "agent",
        usage: "/agent",
        description: "your own agents: a specialist made from a file of instructions",
        aliases: &["agents"],
        takes_args: true,
    },
    CommandHelp {
        name: "agent",
        usage: "/agent add NAME FILE",
        description: "make one, on claude (or: codex after FILE; skills: your Claude Code skills too)",
        aliases: &["agents"],
        takes_args: true,
    },
    CommandHelp {
        name: "agent",
        usage: "/agent remove NAME",
        description: "take one of your own agents away",
        aliases: &["agents"],
        takes_args: true,
    },
    CommandHelp {
        name: "usage",
        usage: "/usage",
        description: "what you have used, and how much of your plans is left",
        aliases: &["cost"],
        takes_args: false,
    },
    CommandHelp {
        name: "stats",
        usage: "/stats",
        description: "verified pass rate and priced cost per agent from past `ringo check` receipts",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "auto",
        usage: "/auto",
        description: "auto mode on",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "review",
        usage: "/review #N",
        description: "review job N's change",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "review",
        usage: "/review BASE [HEAD]",
        description: "review BASE...HEAD of this repository",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "design",
        usage: "/design TEXT",
        description: "the one-call design pipeline",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "research",
        usage: "/research TOPIC",
        description: "live web search, every quoted source checked",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "work",
        usage: "/work SPEC.json",
        description: "the checked work loop on a task spec",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "task",
        usage: "/task ...",
        description: "persistent tasks: create, inspect, select, resume, update and attach agent jobs",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "show",
        usage: "/show N",
        description: "print job N's log; /show claude@3 prints what a command in the background says",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "diff",
        usage: "/diff N [PATH|--all]",
        description: "job N's files (+added -removed), one file's numbered hunks, or the full patch",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "apply",
        usage: "/apply N [PATH|PATH:1,3 ...] [--allow-protected]",
        description: "put job N's remaining change, named files, or selected hunks in your tree",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "note",
        usage: "/note N [PATH:LINE TEXT|send]",
        description: "keep line comments on job N's copy, list them, or send them back in the same copy",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "commit",
        usage: "/commit N [NAME]",
        description: "commit job N's change to a new branch ringo/NAME without running hooks",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "push",
        usage: "/push N",
        description: "show remote, branch and commits, ask, then push job N's branch without force",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "pr",
        usage: "/pr N [logs|fix|rerun|watch]",
        description: "open/check job N's pull request, read failed logs, fix, rerun failed jobs, or watch",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "drop",
        usage: "/drop N [--force]",
        description: "remove job N's worktree (refuses unapplied changes without --force)",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "kill",
        usage: "/kill N",
        description: "stop job N; /kill claude@3 stops a command in the background",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "setup",
        usage: "/setup",
        description: "add an agent and sign in to it",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "mcp",
        usage: "/mcp [add|remove|on|off ...]",
        description: "the MCP servers a line can name, one list for every agent",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "billing",
        usage: "/billing [AGENT api LIMIT|AGENT plan]",
        description: "what each agent bills: your plan, or an API key you chose for it",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "connect",
        usage: "/connect [NAME|web yes|no]",
        description: "manage connected services (GitHub, Git, ClickUp...) and web access yes/no",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "check",
        usage: "/check [auto on|review|off|last]",
        description: "run `ringo check` after each turn that edits: on (checks only), review (adds a paid review), off; last",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "doctor",
        usage: "/doctor",
        description: "check connected subscriptions, billing hygiene, versions and environment",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "doctor",
        usage: "/status",
        description: "alias for /doctor",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "env",
        usage: "/env [COMMAND]",
        description: "manage workspace targets and select prompt context",
        aliases: &["workspace", "ws"],
        takes_args: true,
    },
    CommandHelp {
        name: "dev",
        usage: "/dev [log|clear]",
        description: "toggle live diagnostics and inspect recorded internal/background failures",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "update",
        usage: "/update",
        description: "update the agents found out of date, and check the pipelines' release",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "update",
        usage: "/update check",
        description: "re-check Ringo and agent updates right now",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "update",
        usage: "/update status",
        description: "show installed vs. latest versions for Ringo and connected agents",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "update",
        usage: "/update approve",
        description: "move the pipelines to the release /update checked",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "schedule",
        usage: "/schedule [in|at|every|drop|closed|check ...]",
        description: "schedule work for later (and with Ringo closed via system timer)",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "restart",
        usage: "/restart",
        description: "start Ringo again (an update applies), the conversations going on",
        aliases: &[],
        takes_args: false,
    },
    CommandHelp {
        name: "theme",
        usage: "/theme NAME",
        description: "colours",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "alerts",
        usage: "/alerts off|bell|notify",
        description: "a bell or a notification when a turn ends or waits, while you are away",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "find",
        usage: "/find WORDS",
        description: "search saved conversations in every project",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "name",
        usage: "/name TEXT",
        description: "give this conversation a name",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "backend",
        usage: "/backend SPEC",
        description: "backend for the pipelines",
        aliases: &[],
        takes_args: true,
    },
    CommandHelp {
        name: "quit",
        usage: "/quit",
        description: "leave (names waiting copies; /quit --force confirms stopping active work)",
        aliases: &["exit", "q"],
        takes_args: true,
    },
];

/// The menu under the input for the word before the cursor: commands while the line's first word starts with `/`,
/// agents for a word that starts with `@` (`agents`: each set-up agent's name, and whether it has a read-only mode).
/// Each entry: what it completes to, how it reads, what it does.
pub(super) fn menu(before: &str, agents: &[(&str, bool)]) -> Vec<(String, String, String)> {
    let word = before.rsplit([' ', '\n']).next().unwrap_or("");
    if word.starts_with('/') && word.len() == before.len() {
        return COMMANDS
            .iter()
            .filter(|command| command.head().starts_with(&word[1..]))
            .map(|command| {
                let space = if command.usage.contains(' ') { " " } else { "" };
                (
                    format!("/{}{space}", command.head()),
                    command.usage.to_string(),
                    command.description.to_string(),
                )
            })
            .collect();
    }
    if !word.starts_with('@') {
        return Vec::new();
    }
    let mut entries = Vec::new();
    for &(name, here) in agents {
        let tags = [
            (format!("@{name}"), format!("talk to {name}: it works in this folder")),
            (
                format!("@{name}!"),
                format!("{name} works in its own copy; /apply keeps its change"),
            ),
        ];
        for (tag, what) in tags {
            if tag.starts_with(word) && (here || tag.ends_with('!')) {
                entries.push((format!("{tag} "), tag, what));
            }
        }
    }
    if "@auto".starts_with(word) {
        entries.push((
            "@auto ".into(),
            "@auto".into(),
            "pick the best agent from verified `ringo check` receipts".into(),
        ));
    }
    if "@all".starts_with(word) {
        entries.push((
            "@all ".into(),
            "@all".into(),
            "every agent, each in its own copy, to compare".into(),
        ));
    }
    entries
}

/// `/agent add NAME [FILE] [BASE] [skills]` and `/agent remove NAME`.
#[derive(Debug, PartialEq)]
pub enum OwnAgent {
    /// `file`: its instructions, or the name of an agent made for Claude Code (none: one called `name`); `base`: the
    /// agent it runs on (none: claude when it is set up); `skills`: the owner's Claude Code skills load in its turns.
    Add {
        name: String,
        file: Option<String>,
        base: Option<String>,
        skills: bool,
    },
    Remove(String),
}

const AGENT_USAGE: &str = "/agent lists your own agents; /agent add NAME FILE makes one from a file of instructions (add \
                           codex to run it there, skills to load your Claude Code skills in its turns); /agent remove NAME";

#[derive(Debug, PartialEq)]
pub enum TaskCmd {
    List,
    Create(String),
    Inspect(Option<String>),
    Select(String),
    Resume(Option<String>),
    /// One explicit worker turn from the task's next action, with the assigned agent and model. Never a silent start.
    Start,
    Assign {
        role: Role,
        agent: String,
        model: Option<String>,
    },
    Unassign(Role),
    Capabilities(Option<String>),
    Progress,
    CheckRun {
        request: String,
        seconds: u64,
        command: String,
    },
    CheckCancel(String),
    Attach(usize),
    Update(TaskUpdate),
    /// Zero-model-call MO-3 graph commands on the selected task.
    Graph {
        verb: String,
        arg: Option<String>,
    },
}

const TASK_USAGE: &str = "/task lists tasks; /task create OBJECTIVE; /task inspect [ID]; /task progress; /task select ID; \
                          /task resume [ID]; /task start; /task assign ROLE AGENT [MODEL]; /task unassign ROLE; \
                          /task capabilities [AGENT]; /task check run REQUEST_ID SECONDS COMMAND; /task check cancel ID; /task attach #N; /task update objective|next TEXT; \
                          /task update constraint|issue add|remove ...; /task update constraint replace N TEXT; /task update decision accept|propose|reject TEXT; /task update decision retract N [REASON]; \
                          /task update decision remove N; \
                          /task update artifact add|remove ...; \
                          /task graph load PATH|plan|dispatch|complete NODE|merge|undo|prune|status";

#[derive(Debug, PartialEq)]
pub enum CheckCmd {
    Status,
    Auto { on: bool, review: bool },
    Last,
}

#[derive(Debug, PartialEq)]
pub enum DevCmd {
    Toggle,
    Log,
    Clear,
}

#[derive(Debug, PartialEq)]
pub enum PlanCmd {
    Show,
    Write(String),
    Edit,
    Build(Option<Agent>),
    Drop,
}

#[derive(Debug, PartialEq)]
pub enum DiffTarget {
    Summary,
    All,
    File(String),
}

#[derive(Debug, PartialEq)]
pub enum PrAction {
    ShowOrOpen,
    Logs,
    Fix,
    Rerun,
    Watch,
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    /// A plain line: for the agent the owner is talking to.
    Talk(String),
    /// `@auto TEXT`: pick the agent from verified `ringo check` receipts (or default below 20).
    AutoRoute(String),
    Agents(Vec<(Agent, bool)>, String),
    /// `@codex` alone: plain lines go to that agent.
    Switch(Agent),
    /// `/ask TEXT`: one tool-free call.
    Ask(String),
    /// `/undo`: what the last turn said it edited; `/undo all`, everything that changed while it ran.
    Undo {
        all: bool,
    },
    Copy,
    /// `/export [PATH]`: write the conversation transcript to a Markdown file (zero model calls).
    Export(Option<String>),
    Attach(String),
    Clear,
    /// `/compact` (false: zero-token ground-truth handoff for any agent) or `/compact llm` (true: Claude native summary).
    Compact(bool),
    /// `/handoff @AGENT`: zero-token cross-provider handoff to another agent in the shared conversation.
    Handoff(Agent),
    Context,
    Trace,
    /// `/compaction` alone shows the rule; with a choice, it sets and saves it.
    Compaction(Option<ringo_cli::context_policy::Compaction>),
    /// `/separate` (true): each agent a conversation of its own, at the same time; `/together` (false): one again.
    Separate(bool),
    /// `?`: the keys.
    Keys,
    Backend(String),
    Show(usize),
    Kill(usize),
    /// A command in the background, `claude@3`: its output, or its end.
    Behind {
        stop: bool,
        agent: Option<String>,
        n: u32,
    },
    Diff {
        id: usize,
        target: DiffTarget,
    },
    Apply {
        id: usize,
        specs: Vec<String>,
        allow_protected: bool,
    },
    Drop(usize, bool),
    NoteList(usize),
    NoteAdd {
        id: usize,
        path: String,
        line: usize,
        text: String,
    },
    NoteSend(usize),
    Commit {
        id: usize,
        name: Option<String>,
    },
    Push(usize),
    Pr {
        id: usize,
        action: PrAction,
    },
    ReviewJob(usize),
    ReviewRepo(String, String),
    Design(String),
    Research(String),
    Work(String),
    Task(TaskCmd),
    Help,
    Setup,
    Connect(String),
    Mcp(String),
    Billing(String),
    Env(String),
    Check(CheckCmd),
    Dev(DevCmd),
    Doctor,
    Theme(Option<String>),
    /// `/update` (None) or `/update auto on|off`.
    Update(Option<bool>),
    /// `/update check`: force a fresh update check for Ringo and connected agents.
    UpdateCheck,
    /// `/update status`: show installed vs. latest versions for Ringo and connected agents.
    UpdateStatus,
    /// `/update approve`: the pipelines move to the release `/update` checked.
    Approve,
    /// `/mode` (None: show it) or `/mode ask|auto|read|full`.
    Mode(Option<Mode>),
    /// `/auto`: auto mode on, or back to ask mode.
    Auto,
    /// `/tier` (None: show it) or `/tier quick|standard|deep|ultra`.
    Tier(Option<Tier>),
    /// `/model` (None: show who runs on what), `/model AGENT NAME`, or `/model NAME` (no agent named: the one the
    /// model belongs to).
    Model(Option<(String, String)>),
    /// `/use` (None: list discovered Claude/Codex skills, commands, and agents) or run one on an agent.
    Workflow(Option<(Option<Agent>, String, String)>),
    /// `/agent` (None: the owner's own agents, and the Claude Code agent files found) or one made or taken away.
    Agent(Option<OwnAgent>),
    /// `/discuss [@AGENT ...] [TOPIC]`: those agents (none named: every one that works in this folder) talk the
    /// topic over (none: the last turn).
    Discuss(Vec<Agent>, String),
    /// `/plan [TEXT|edit|build [@AGENT]|drop]`.
    Plan(PlanCmd),
    /// `/fork N [edit]`: fork the conversation at turn `turn`.
    Fork {
        turn: usize,
        edit: bool,
    },
    Usage,
    /// `/stats`: verified pass rate and priced cost per agent from past `ringo check` receipts.
    Stats,
    /// `/schedule ...`: list, add, drop, toggle closed-Ringo timer, or check.
    Schedule(String),
    /// `/restart`: this shell ends and the installed `ringo` takes over the conversations.
    Restart,
    Quit(bool),
    /// `/alerts` (None: show it) or `/alerts off|bell|notify`.
    Alerts(Option<ringo_cli::alerts::Mode>),
    /// `/find WORDS`: search saved conversations.
    Find(String),
    /// `/name TEXT`: name this conversation.
    Name(String),
}

fn job_number(word: Option<&str>) -> Result<usize, String> {
    word.map(|w| w.trim_start_matches('#'))
        .and_then(|w| w.parse().ok())
        .ok_or("give a job number, e.g. 3".into())
}

/// Parses `/note N`, `/note N send`, or `/note N PATH:LINE TEXT`, keeping `TEXT` verbatim.
fn parse_note_cmd(tail: &str) -> Result<Cmd, String> {
    fn take_one(input: &str) -> Result<(String, &str), String> {
        let s = input.trim_start();
        if s.is_empty() {
            return Err("/note N [PATH:LINE TEXT | send]".into());
        }
        let mut out = String::new();
        let mut chars = s.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            match ch {
                c if c.is_whitespace() => return Ok((out, s[idx..].trim_start())),
                '\'' => {
                    let mut closed = false;
                    for (_, sc) in chars.by_ref() {
                        if sc == '\'' {
                            closed = true;
                            break;
                        }
                        out.push(sc);
                    }
                    if !closed {
                        return Err("unclosed single quote".into());
                    }
                }
                '"' => {
                    let mut closed = false;
                    while let Some((_, dc)) = chars.next() {
                        if dc == '"' {
                            closed = true;
                            break;
                        }
                        if dc == '\\' {
                            match chars.next() {
                                Some((_, esc @ ('"' | '\\'))) => out.push(esc),
                                Some((_, other)) => {
                                    out.push('\\');
                                    out.push(other);
                                }
                                None => return Err("unclosed escape inside double quote".into()),
                            }
                        } else {
                            out.push(dc);
                        }
                    }
                    if !closed {
                        return Err("unclosed double quote".into());
                    }
                }
                '\\' => match chars.next() {
                    Some((_, esc)) => out.push(esc),
                    None => return Err("trailing backslash".into()),
                },
                other => out.push(other),
            }
        }
        Ok((out, ""))
    }

    let (id_s, rest) = take_one(tail)?;
    let id = job_number(Some(&id_s))?;
    if rest.is_empty() {
        return Ok(Cmd::NoteList(id));
    }
    let (second, text_rest) = take_one(rest)?;
    if second == "send" && text_rest.is_empty() {
        return Ok(Cmd::NoteSend(id));
    }
    let (path, line) = ringo_cli::copy_patch::parse_note_spec(&second)?;
    let text = text_rest.trim();
    if text.is_empty() {
        return Err("give a comment after PATH:LINE".into());
    }
    Ok(Cmd::NoteAdd {
        id,
        path,
        line,
        text: text.to_string(),
    })
}

fn task_command(tail: &str) -> Result<Cmd, String> {
    let (verb, rest) = tail
        .split_once(char::is_whitespace)
        .map_or((tail, ""), |(verb, rest)| (verb, rest.trim()));
    let one = || (!rest.is_empty() && !rest.contains(char::is_whitespace)).then_some(rest);
    match verb {
        "" | "list" if rest.is_empty() => Ok(Cmd::Task(TaskCmd::List)),
        "create" if !rest.is_empty() => Ok(Cmd::Task(TaskCmd::Create(rest.into()))),
        "inspect" if rest.is_empty() || one().is_some() => Ok(Cmd::Task(TaskCmd::Inspect(one().map(str::to_string)))),
        "select" => one()
            .map(|id| Cmd::Task(TaskCmd::Select(id.into())))
            .ok_or_else(|| TASK_USAGE.into()),
        "resume" if rest.is_empty() || one().is_some() => Ok(Cmd::Task(TaskCmd::Resume(one().map(str::to_string)))),
        "start" if rest.is_empty() => Ok(Cmd::Task(TaskCmd::Start)),
        "progress" if rest.is_empty() => Ok(Cmd::Task(TaskCmd::Progress)),
        "capabilities" if rest.is_empty() || one().is_some() => {
            Ok(Cmd::Task(TaskCmd::Capabilities(one().map(str::to_string))))
        }
        "assign" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            let (role, agent, model) = match parts.as_slice() {
                [role, agent] => (role, agent, None),
                [role, agent, model] => (role, agent, Some((*model).to_string())),
                _ => return Err(TASK_USAGE.into()),
            };
            Role::parse(role)
                .map(|role| {
                    Cmd::Task(TaskCmd::Assign {
                        role,
                        agent: (*agent).into(),
                        model,
                    })
                })
                .ok_or_else(|| TASK_USAGE.into())
        }
        "unassign" => one()
            .and_then(Role::parse)
            .map(|role| Cmd::Task(TaskCmd::Unassign(role)))
            .ok_or_else(|| TASK_USAGE.into()),
        "attach" => one()
            .map(|id| job_number(Some(id)).map(|id| Cmd::Task(TaskCmd::Attach(id))))
            .transpose()?
            .ok_or_else(|| TASK_USAGE.into()),
        "check" => {
            let mut tail = rest.trim();
            let mut parts = Vec::new();
            for _ in 0..3 {
                let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
                parts.push(&tail[..end]);
                tail = tail[end..].trim_start();
                if tail.is_empty() {
                    break;
                }
            }
            if !tail.is_empty() {
                parts.push(tail);
            }
            match parts.as_slice() {
                ["run", request, seconds, command] if !command.trim().is_empty() => {
                    let seconds = seconds.parse::<u64>().map_err(|_| TASK_USAGE.to_string())?;
                    Ok(Cmd::Task(TaskCmd::CheckRun {
                        request: (*request).into(),
                        seconds,
                        command: command.trim().into(),
                    }))
                }
                ["cancel", id] if ringo_cli::task_check::valid_id(id) => {
                    Ok(Cmd::Task(TaskCmd::CheckCancel((*id).into())))
                }
                _ => Err(TASK_USAGE.into()),
            }
        }
        "update" => parse_task_update(rest).map(|update| Cmd::Task(TaskCmd::Update(update))),
        "graph" => {
            let (verb, arg) = rest
                .split_once(char::is_whitespace)
                .map_or((rest, None), |(verb, arg)| (verb, Some(arg.trim().to_string())));
            match verb {
                "plan" | "dispatch" | "merge" | "undo" | "prune" | "status"
                    if arg.as_deref().is_none_or(str::is_empty) =>
                {
                    Ok(Cmd::Task(TaskCmd::Graph {
                        verb: verb.into(),
                        arg: None,
                    }))
                }
                // A path may contain spaces (optionally quoted); a node id is one word.
                "load" => arg
                    .map(|value| {
                        let quoted = value.len() >= 2
                            && (value.starts_with('"') && value.ends_with('"')
                                || value.starts_with('\'') && value.ends_with('\''));
                        if quoted {
                            value[1..value.len() - 1].to_string()
                        } else {
                            value
                        }
                    })
                    .filter(|value| !value.is_empty())
                    .map(|value| {
                        Cmd::Task(TaskCmd::Graph {
                            verb: verb.into(),
                            arg: Some(value),
                        })
                    })
                    .ok_or_else(|| TASK_USAGE.into()),
                "complete" => arg
                    .filter(|value| !value.is_empty() && !value.contains(char::is_whitespace))
                    .map(|value| {
                        Cmd::Task(TaskCmd::Graph {
                            verb: verb.into(),
                            arg: Some(value),
                        })
                    })
                    .ok_or_else(|| TASK_USAGE.into()),
                _ => Err(TASK_USAGE.into()),
            }
        }
        _ => Err(TASK_USAGE.into()),
    }
}

fn task_index(value: &str) -> Result<usize, String> {
    value.parse::<usize>().map_err(|_| TASK_USAGE.into())
}

fn parse_task_update(tail: &str) -> Result<TaskUpdate, String> {
    let (field, rest) = tail
        .split_once(char::is_whitespace)
        .map_or((tail, ""), |(field, rest)| (field, rest.trim()));
    let parts: Vec<&str> = rest.split_whitespace().collect();
    let text_value = rest
        .split_once(char::is_whitespace)
        .map_or("", |(_, text)| text.trim_start());
    match (field, parts.as_slice()) {
        ("objective", _) if !rest.is_empty() => Ok(TaskUpdate::Objective(rest.into())),
        ("next", _) if !rest.is_empty() => Ok(TaskUpdate::NextAction(rest.into())),
        ("constraint", ["add", text @ ..]) if !text.is_empty() => Ok(TaskUpdate::AddConstraint(text_value.into())),
        ("constraint", ["remove", index]) => Ok(TaskUpdate::RemoveConstraint(task_index(index)?)),
        ("constraint", ["replace", index, text @ ..]) if !text.is_empty() => {
            // `replace N TEXT`: the owner's exact words after the number
            let text = text_value
                .split_once(char::is_whitespace)
                .map_or("", |(_, text)| text.trim_start());
            Ok(TaskUpdate::ReplaceConstraint {
                index: task_index(index)?,
                text: text.into(),
            })
        }
        ("issue", ["add", text @ ..]) if !text.is_empty() => Ok(TaskUpdate::AddIssue(text_value.into())),
        ("issue", ["remove", index]) => Ok(TaskUpdate::RemoveIssue(task_index(index)?)),
        ("decision", ["accept", text @ ..]) if !text.is_empty() => Ok(TaskUpdate::AddDecision {
            text: text_value.into(),
            status: DecisionStatus::Accepted,
        }),
        ("decision", ["propose", text @ ..]) if !text.is_empty() => Ok(TaskUpdate::AddDecision {
            text: text_value.into(),
            status: DecisionStatus::Proposed,
        }),
        ("decision", ["reject", text @ ..]) if !text.is_empty() => Ok(TaskUpdate::AddDecision {
            text: text_value.into(),
            status: DecisionStatus::Rejected,
        }),
        ("decision", ["retract", index, ..]) => {
            // `retract N [REASON]`: the reason is the owner's exact words after the number, when given
            let reason = text_value
                .split_once(char::is_whitespace)
                .map_or("", |(_, reason)| reason.trim());
            Ok(TaskUpdate::RetractDecision {
                index: task_index(index)?,
                reason: (!reason.is_empty()).then(|| reason.to_string()),
            })
        }
        ("decision", ["remove", index]) => Ok(TaskUpdate::RemoveDecision(task_index(index)?)),
        ("artifact", ["add", reference]) => Ok(TaskUpdate::AddArtifact(ArtifactRef {
            reference: (*reference).into(),
            identity: None,
        })),
        ("artifact", ["add", reference, identity]) => Ok(TaskUpdate::AddArtifact(ArtifactRef {
            reference: (*reference).into(),
            identity: Some((*identity).into()),
        })),
        ("artifact", ["remove", index]) => Ok(TaskUpdate::RemoveArtifact(task_index(index)?)),
        _ => Err(TASK_USAGE.into()),
    }
}

/// One input line as a command. A line without `/` or `@` is for the agent the owner is talking to; @all means every
/// set-up agent.
#[cfg(test)]
pub fn parse(line: &str, all: &[Agent]) -> Result<Cmd, String> {
    parse_in(line, all, &std::env::current_dir().unwrap_or_default())
}

/// `parse`, with the project whose files a line may start by mentioning.
pub fn parse_in(line: &str, all: &[Agent], repo: &std::path::Path) -> Result<Cmd, String> {
    let line = line.trim();
    if line == "?" {
        return Ok(Cmd::Keys);
    }
    if let Some(rest) = line.strip_prefix('/') {
        let mut words = rest.split_whitespace();
        let typed = words.next().unwrap_or("");
        let tail = rest[typed.len()..].trim();
        let command = COMMANDS
            .iter()
            .find(|cmd| cmd.head() == typed || cmd.aliases.contains(&typed));
        if command.is_some_and(|cmd| !cmd.takes_args) && !tail.is_empty() {
            return Err(format!(
                "/{typed} takes nothing after it: send the rest on a line of its own"
            ));
        }
        let name = command.map_or(typed, |cmd| cmd.name);
        return match name {
            "help" => Ok(Cmd::Help),
            "quit" => match tail {
                "" => Ok(Cmd::Quit(false)),
                "--force" => Ok(Cmd::Quit(true)),
                _ => Err("/quit [--force]".into()),
            },
            "restart" => Ok(Cmd::Restart),
            "setup" => Ok(Cmd::Setup),
            "connect" => Ok(Cmd::Connect(tail.into())),
            "env" => Ok(Cmd::Env(tail.into())),
            "schedule" => Ok(Cmd::Schedule(tail.into())),
            "dev" => match tail {
                "" => Ok(Cmd::Dev(DevCmd::Toggle)),
                "log" | "errors" | "status" => Ok(Cmd::Dev(DevCmd::Log)),
                "clear" => Ok(Cmd::Dev(DevCmd::Clear)),
                _ => Err("/dev toggles live diagnostics; /dev log shows recorded failures; /dev clear resets them".into()),
            },
            "check" => match (words.next(), words.next(), words.next()) {
                (None, _, _) => Ok(Cmd::Check(CheckCmd::Status)),
                (Some("last"), None, _) => Ok(Cmd::Check(CheckCmd::Last)),
                (Some("auto"), Some("on"), None) => Ok(Cmd::Check(CheckCmd::Auto { on: true, review: false })),
                (Some("auto"), Some("review"), None) => Ok(Cmd::Check(CheckCmd::Auto { on: true, review: true })),
                (Some("auto"), Some("off"), None) => Ok(Cmd::Check(CheckCmd::Auto { on: false, review: false })),
                _ => Err("/check, /check auto on|review|off, or /check last".into()),
            },
            "doctor" => Ok(Cmd::Doctor),
            "undo" => match (words.next(), words.next()) {
                (None, _) => Ok(Cmd::Undo { all: false }),
                (Some("all"), None) => Ok(Cmd::Undo { all: true }),
                _ => Err("/undo takes back what the last turn said it edited; /undo all, whatever changed while it ran".into()),
            },
            "copy" => Ok(Cmd::Copy),
            "export" => Ok(Cmd::Export((!tail.is_empty()).then(|| tail.to_string()))),
            "attach" => Ok(Cmd::Attach(tail.into())),
            "clear" => Ok(Cmd::Clear),
            "context" => Ok(Cmd::Context),
            "trace" => Ok(Cmd::Trace),
            "compaction" => match (words.next(), words.next()) {
                (None, _) => Ok(Cmd::Compaction(None)),
                (Some(choice), None) => ringo_cli::context_policy::Compaction::parse(choice).map(|c| Cmd::Compaction(Some(c))),
                _ => Err(ringo_cli::context_policy::Compaction::parse("").unwrap_err()),
            },
            "compact" => match (words.next(), words.next()) {
                (None, _) => Ok(Cmd::Compact(false)),
                (Some("llm"), None) => Ok(Cmd::Compact(true)),
                _ => Err("/compact takes nothing after it (except `llm` for Claude's native summary): send the rest on a line of its own".into()),
            },
            "handoff" => match (words.next(), words.next()) {
                (Some(target), None) => {
                    let name = target.trim_start_matches('@');
                    Agent::from_name(name).map(Cmd::Handoff)
                        .ok_or_else(|| format!("no agent {name}: use /handoff @claude or /handoff @codex"))
                }
                _ => Err("/handoff @AGENT switches to another agent with full context (0 tokens)".into()),
            },
            "separate" => Ok(Cmd::Separate(true)),
            "together" => Ok(Cmd::Separate(false)),
            "ask" if !tail.is_empty() => Ok(Cmd::Ask(tail.into())),
            "auto" => Ok(Cmd::Auto),
            "alerts" => match tail {
                "" => Ok(Cmd::Alerts(None)),
                choice => ringo_cli::alerts::Mode::parse(choice)
                    .map(|m| Cmd::Alerts(Some(m)))
                    .ok_or_else(|| "/alerts off|bell|notify".into()),
            },
            "find" if !tail.is_empty() => Ok(Cmd::Find(tail.into())),
            "name" if !tail.is_empty() => Ok(Cmd::Name(tail.into())),
            "usage" => Ok(Cmd::Usage),
            "stats" => Ok(Cmd::Stats),
            "tier" => match words.next() {
                None => Ok(Cmd::Tier(None)),
                Some(t) => Tier::from_name(t).map(|t| Cmd::Tier(Some(t)))
                    .ok_or("/tier quick, /tier standard, /tier deep or /tier ultra".into()),
            },
            "model" => match (words.next(), words.next(), words.next()) {
                (None, ..) => Ok(Cmd::Model(None)),
                (Some(model), None, _) => Ok(Cmd::Model(Some((String::new(), model.into())))),
                (Some(agent), Some(model), None) => Ok(Cmd::Model(Some((agent.trim_start_matches('@').into(), model.into())))),
                _ => Err("/model shows who runs on what; /model NAME sets one (/model opus), /model AGENT NAME says whose, and \
                          /model AGENT default goes back".into()),
            },
            "discuss" => {
                let (mut agents, mut topic) = (Vec::new(), tail);
                while let Some(word) = topic.split_whitespace().next().filter(|w| w.starts_with('@')) {
                    agents.push(Agent::from_name(&word[1..]).ok_or(format!("no agent {}", &word[1..]))?);
                    topic = topic[word.len()..].trim_start();
                }
                Ok(Cmd::Discuss(agents, topic.to_string()))
            }
            "plan" => match tail {
                "" => Ok(Cmd::Plan(PlanCmd::Show)),
                "edit" => Ok(Cmd::Plan(PlanCmd::Edit)),
                "drop" => Ok(Cmd::Plan(PlanCmd::Drop)),
                "build" => Ok(Cmd::Plan(PlanCmd::Build(None))),
                _ => {
                    if let Some(rest) = tail.strip_prefix("build").filter(|r| r.starts_with(char::is_whitespace)) {
                        let rest = rest.trim();
                        if rest.contains(char::is_whitespace) {
                            return Err("/plan build [@AGENT]".into());
                        }
                        let name = rest.trim_start_matches('@');
                        let agent = Agent::from_name(name).ok_or_else(|| format!("no agent {name}"))?;
                        Ok(Cmd::Plan(PlanCmd::Build(Some(agent))))
                    } else {
                        Ok(Cmd::Plan(PlanCmd::Write(tail.to_string())))
                    }
                }
            },
            "fork" => match (words.next(), words.next(), words.next()) {
                (Some(n), None, _) => Ok(Cmd::Fork {
                    turn: job_number(Some(n))?,
                    edit: false,
                }),
                (Some(n), Some("edit"), None) => Ok(Cmd::Fork {
                    turn: job_number(Some(n))?,
                    edit: true,
                }),
                _ => Err("/fork N [edit]".into()),
            },
            "use" => {
                if tail.is_empty() {
                    Ok(Cmd::Workflow(None))
                } else {
                    let mut rest = tail;
                    let target = if let Some(word) = rest.split_whitespace().next().filter(|w| w.starts_with('@')) {
                        let a = Agent::from_name(&word[1..]).ok_or(format!("no agent {}", &word[1..]))?;
                        rest = rest[word.len()..].trim_start();
                        Some(a)
                    } else {
                        None
                    };
                    let mut parts = rest.split_whitespace();
                    let Some(wf_name) = parts.next() else {
                        return Err("/use [@AGENT] NAME [TASK] runs a discovered Claude/Codex skill, command, or agent".into());
                    };
                    let task = rest[wf_name.len()..].trim().to_string();
                    Ok(Cmd::Workflow(Some((target, wf_name.to_string(), task))))
                }
            }
            "agent" => match (words.next(), words.next()) {
                (None, _) => Ok(Cmd::Agent(None)),
                (Some("add"), Some(name)) => {
                    let (mut file, mut base, mut skills) = (None, None, false);
                    for w in words {
                        match w {
                            "skills" => skills = true,
                            w if base.is_none() && Agent::from_name(w).is_some() => base = Some(w.to_string()),
                            w if file.is_none() => file = Some(w.to_string()),
                            _ => return Err(AGENT_USAGE.into()),
                        }
                    }
                    Ok(Cmd::Agent(Some(OwnAgent::Add { name: name.trim_start_matches('@').into(), file, base, skills })))
                }
                (Some("remove" | "rm"), Some(name)) if words.next().is_none() =>
                    Ok(Cmd::Agent(Some(OwnAgent::Remove(name.trim_start_matches('@').into())))),
                _ => Err(AGENT_USAGE.into()),
            },
            "mode" => match words.next() {
                None => Ok(Cmd::Mode(None)),
                Some("full") => Ok(Cmd::Mode(Some(Mode::Full))),
                Some(m) => Mode::from_name(m).map(|m| Cmd::Mode(Some(m))).ok_or("/mode ask, /mode auto, /mode read or /mode full".into()),
            },
            "theme" => Ok(Cmd::Theme(words.next().map(str::to_string))),
            "update" => match (words.next(), words.next()) {
                (None, _) => Ok(Cmd::Update(None)),
                (Some("check"), None) => Ok(Cmd::UpdateCheck),
                (Some("status"), None) => Ok(Cmd::UpdateStatus),
                (Some("auto"), Some("on")) => Ok(Cmd::Update(Some(true))),
                (Some("auto"), Some("off")) => Ok(Cmd::Update(Some(false))),
                (Some("approve"), None) => Ok(Cmd::Approve),
                _ => Err("/update, /update check, /update status, /update approve, or /update auto on|off".into()),
            },
            "backend" if !tail.is_empty() => Ok(Cmd::Backend(tail.into())),
            "show" | "kill" if tail.contains('@') => {
                let (agent, n) = tail.split_once('@').unwrap_or_default();
                let n = n.parse().map_err(|_| format!("/{name} claude@3: the agent, and the number of its command"))?;
                let agent = (!agent.is_empty()).then(|| agent.to_lowercase());
                Ok(Cmd::Behind { stop: name == "kill", agent, n })
            }
            "show" | "kill" => {
                let id = job_number(words.next())?;
                if words.next().is_some() {
                    return Err(format!("/{name} expects exactly one job number"));
                }
                Ok(match name {
                    "show" => Cmd::Show(id),
                    _ => Cmd::Kill(id),
                })
            }
            "diff" => {
                let args = ringo_cli::copy_patch::split_words(tail)?;
                match args.as_slice() {
                    [id_s] => Ok(Cmd::Diff {
                        id: job_number(Some(id_s))?,
                        target: DiffTarget::Summary,
                    }),
                    [id_s, flag] if flag == "--all" => Ok(Cmd::Diff {
                        id: job_number(Some(id_s))?,
                        target: DiffTarget::All,
                    }),
                    [id_s, path] => Ok(Cmd::Diff {
                        id: job_number(Some(id_s))?,
                        target: DiffTarget::File(path.clone()),
                    }),
                    _ => Err("/diff N [PATH | --all]".into()),
                }
            }
            "drop" => {
                let args = ringo_cli::copy_patch::split_words(tail)?;
                match args.as_slice() {
                    [id_s] => Ok(Cmd::Drop(job_number(Some(id_s))?, false)),
                    [id_s, flag] if flag == "--force" => Ok(Cmd::Drop(job_number(Some(id_s))?, true)),
                    _ => Err("/drop N [--force]".into()),
                }
            }
            "apply" => {
                let args = ringo_cli::copy_patch::split_words(tail)?;
                let Some((first, rest)) = args.split_first() else {
                    return Err("/apply N [PATH | PATH:1,3 ...] [--allow-protected]".into());
                };
                let id = job_number(Some(first))?;
                let mut allow_protected = false;
                let mut specs = Vec::new();
                for arg in rest {
                    if arg == "--allow-protected" {
                        allow_protected = true;
                    } else {
                        specs.push(arg.clone());
                    }
                }
                Ok(Cmd::Apply {
                    id,
                    specs,
                    allow_protected,
                })
            }
            "note" => parse_note_cmd(tail),
            "commit" => {
                let args = ringo_cli::copy_patch::split_words(tail)?;
                match args.as_slice() {
                    [id_s] => Ok(Cmd::Commit {
                        id: job_number(Some(id_s))?,
                        name: None,
                    }),
                    [id_s, name] => Ok(Cmd::Commit {
                        id: job_number(Some(id_s))?,
                        name: Some(name.clone()),
                    }),
                    _ => Err("/commit N [NAME]".into()),
                }
            }
            "push" => {
                let id = job_number(words.next())?;
                if words.next().is_some() {
                    return Err("/push N".into());
                }
                Ok(Cmd::Push(id))
            }
            "pr" => match (words.next(), words.next(), words.next()) {
                (Some(id_s), None, None) => Ok(Cmd::Pr {
                    id: job_number(Some(id_s))?,
                    action: PrAction::ShowOrOpen,
                }),
                (Some(id_s), Some("logs"), None) => Ok(Cmd::Pr {
                    id: job_number(Some(id_s))?,
                    action: PrAction::Logs,
                }),
                (Some(id_s), Some("fix"), None) => Ok(Cmd::Pr {
                    id: job_number(Some(id_s))?,
                    action: PrAction::Fix,
                }),
                (Some(id_s), Some("rerun"), None) => Ok(Cmd::Pr {
                    id: job_number(Some(id_s))?,
                    action: PrAction::Rerun,
                }),
                (Some(id_s), Some("watch"), None) => Ok(Cmd::Pr {
                    id: job_number(Some(id_s))?,
                    action: PrAction::Watch,
                }),
                (Some(_), Some("merge"), _) => {
                    Err("merging stays on GitHub; Ringo has no merge command".into())
                }
                _ => Err("/pr N [logs|fix|rerun|watch]".into()),
            },
            "review" => match (words.next(), words.next(), words.next()) {
                (Some(w), None, None) if w.starts_with('#') => job_number(Some(w)).map(Cmd::ReviewJob),
                (Some(base), head, None) if !base.starts_with('#') =>
                    Ok(Cmd::ReviewRepo(base.into(), head.unwrap_or("HEAD").into())),
                _ => Err("/review #N, or /review BASE [HEAD]".into()),
            },
            "mcp" => Ok(Cmd::Mcp(tail.into())),
            "billing" => Ok(Cmd::Billing(tail.into())),
            "design" if !tail.is_empty() => Ok(Cmd::Design(tail.into())),
            "research" if !tail.is_empty() => Ok(Cmd::Research(tail.into())),
            "work" if !tail.is_empty() => Ok(Cmd::Work(tail.into())),
            "task" => task_command(tail),
            _ => {
                let heads: Vec<&str> = COMMANDS.iter()
                    .map(CommandHelp::head)
                    .collect();
                let did_you_mean = crate::closest_match(name, &heads, 2)
                    .map(|m| format!(" — did you mean /{m}?"))
                    .unwrap_or_default();
                Err(format!("unknown or incomplete command /{name}{did_you_mean}; /help lists them"))
            },
        };
    }
    if let Some(after) = line.strip_prefix("@auto")
        && (after.is_empty() || after.starts_with(char::is_whitespace))
    {
        let prompt = after.trim();
        if prompt.is_empty() {
            return Err("@auto needs a task after it, e.g. @auto fix the flaky test".into());
        }
        return Ok(Cmd::AutoRoute(prompt.to_string()));
    }
    let mut agents = Vec::new();
    let mut rest = line;
    while let Some(word) = rest.split_whitespace().next().filter(|w| w.starts_with('@')) {
        let (name, write) = match word[1..].strip_suffix('!') {
            Some(name) => (name, true),
            None => (&word[1..], false),
        };
        match (name, Agent::from_name(name)) {
            ("all", _) => agents.extend(all.iter().map(|a| (*a, true))), // each in its own copy, to compare
            (_, Some(agent)) => agents.push((agent, write)),
            // An agent's name always wins. `@file` is a mention only when that path exists.
            _ if name != "auto" && ringo_cli::mentions::starts_with_one(rest, repo) => break,
            _ => {
                let known: Vec<&str> = Agent::all().into_iter().map(|a| a.name()).collect();
                return Err(format!(
                    "no agent {name}: {}, auto, or all (/setup adds one)",
                    known.join(", ")
                ));
            }
        }
        rest = rest.trim_start()[word.len()..].trim_start();
    }
    if agents.is_empty() {
        return if rest.is_empty() {
            Err("type what you want, or /help".into())
        } else {
            Ok(Cmd::Talk(rest.to_string()))
        };
    }
    if rest.is_empty() {
        return match agents[..] {
            [(agent, false)] if all.contains(&agent) => Ok(Cmd::Switch(agent)),
            [(agent, false)] => Err(format!("{} is not set up here; /setup adds it", agent.name())),
            _ => Err("say what the agent should do".into()),
        };
    }
    Ok(Cmd::Agents(agents, rest.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_graph_load_accepts_paths_with_spaces() {
        let agents = vec![Agent::from_name("claude").unwrap()];
        for (input, want) in [
            (
                "/task graph load C:\\Users\\Jane Doe\\graph.json",
                "C:\\Users\\Jane Doe\\graph.json",
            ),
            (
                "/task graph load \"/tmp/my plans/graph.json\"",
                "/tmp/my plans/graph.json",
            ),
        ] {
            match parse(input, &agents) {
                Ok(Cmd::Task(TaskCmd::Graph { verb, arg })) => {
                    assert_eq!(verb, "load");
                    assert_eq!(arg.as_deref(), Some(want));
                }
                other => panic!("{input}: {other:?}"),
            }
        }
        assert!(parse("/task graph complete two words", &agents).is_err());
    }

    #[test]
    fn a_command_in_the_background_is_named_by_its_agent_and_number() {
        let agents = vec![Agent::from_name("claude").unwrap()];
        let behind = |stop, agent: Option<&str>| Cmd::Behind {
            stop,
            agent: agent.map(str::to_string),
            n: 3,
        };
        assert_eq!(parse("/kill claude@3", &agents), Ok(behind(true, Some("claude"))));
        assert_eq!(parse("/show @3", &agents), Ok(behind(false, None)));
        assert!(parse("/kill claude@x", &agents).is_err() && parse("/kill @3 @4", &agents).is_err());
        assert_eq!(parse("/kill #3", &agents), Ok(Cmd::Kill(3)));
    }

    #[test]
    fn trace_and_coverage_aliases_parse_and_appear_in_menu() {
        let agents = vec![Agent::from_name("claude").unwrap(), Agent::from_name("codex").unwrap()];
        assert_eq!(parse("/trace", &agents), Ok(Cmd::Trace));
        assert_eq!(parse("/coverage", &agents), Ok(Cmd::Trace));
        assert!(parse("/trace extra", &agents).is_err());
        let items = menu("/tr", &[("claude", true)]);
        assert!(items.iter().any(|(to, usage, _)| to == "/trace" && usage == "/trace"));
    }

    #[test]
    fn check_commands_parse_cleanly() {
        let agents = vec![Agent::from_name("claude").unwrap()];
        assert_eq!(parse("/check", &agents), Ok(Cmd::Check(CheckCmd::Status)));
        assert_eq!(
            parse("/check auto on", &agents),
            Ok(Cmd::Check(CheckCmd::Auto {
                on: true,
                review: false
            }))
        );
        assert_eq!(
            parse("/check auto review", &agents),
            Ok(Cmd::Check(CheckCmd::Auto { on: true, review: true }))
        );
        assert_eq!(
            parse("/check auto off", &agents),
            Ok(Cmd::Check(CheckCmd::Auto {
                on: false,
                review: false
            }))
        );
        assert_eq!(parse("/check last", &agents), Ok(Cmd::Check(CheckCmd::Last)));
        assert!(parse("/check auto maybe", &agents).is_err());
    }

    /// Deterministic parser fuzz: odd bytes must return Ok or Err, never panic.
    #[test]
    fn parse_never_panics_on_adversarial_lines() {
        let agents = vec![Agent::from_name("claude").unwrap(), Agent::from_name("codex").unwrap()];
        let seeds = [
            "",
            "/",
            "/ask",
            "/ask ",
            "/diff",
            "/diff #1",
            "/show -1",
            "/show 999999999999999999999",
            "/note 1",
            "/note 1 \"unclosed",
            "/task graph load \"/tmp/my plans/graph.json\"",
            "/theme 猫",
            "/name 名前 🐱",
            "/find \u{1b}[31mred",
            "@",
            "@all",
            "@claude!",
            "@nobody do it",
            "plain 😀 line",
            "/mode ask extra",
            "/export \"out dir/session.md\"",
            "/attach ../../etc/passwd",
            "?\n/help",
            "/\0help",
        ];
        for line in seeds {
            let _ = parse(line, &agents);
        }
        let mut state = 0xC0FFEE_u64;
        let alphabet: &[char] = &[
            'a', '/', '@', ' ', '#', '"', '\'', '\\', '\n', '\t', '猫', '😀', '\u{1b}', '\0', '-', '1',
        ];
        let iters = std::env::var("RINGO_FUZZ_ITERS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(80)
            .clamp(1, 5_000);
        for _ in 0..iters {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (state as usize % 48) + 1;
            let mut line = String::new();
            for _ in 0..len {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                line.push(alphabet[state as usize % alphabet.len()]);
            }
            let _ = parse(&line, &agents);
        }
    }

    #[test]
    #[ignore = "GUI-FUZZ-2: /ask with no text is reported as an unknown command and suggests /task"]
    fn empty_ask_is_an_incomplete_ask_not_an_unknown_command() {
        let agents = vec![Agent::from_name("claude").unwrap()];
        let err = parse("/ask", &agents).expect_err("/ask with no text must be rejected");
        assert!(
            err.contains("/ask") && !err.contains("unknown") && !err.contains("/task"),
            "{err}"
        );
    }
}

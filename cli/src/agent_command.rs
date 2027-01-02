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
    /// The servers of `/mcp` this turn is given.
    pub servers: &'a [(String, mcp_list::Server)],
    /// The API key the turn bills, where the owner chose one (`/billing`).
    pub key: Option<&'a billing::Key>,
}

pub(super) struct PreparedCommand {
    pub cmd: Command,
    pub style: Style,
    pub input: Option<String>,
    pub turn: Option<Value>,
    pub warm_payload: Option<String>,
    /// How Antigravity is started where it asks Ringo.
    pub agy: Option<parse::Agy>,
    /// How Grok Build is started.
    pub grok: Option<parse::Grok>,
    /// Its stdin stays open for the owner's answers.
    pub asks: bool,
}

/// Whether an agent's commands wait for the owner where Ringo has no sandbox for them. Codex brings one of its own,
/// which is not relied on under Windows: nobody has seen it hold there with Ringo's tool.
fn waits(adapter: Adapter) -> bool {
    adapter == Adapter::Claude || cfg!(windows) && adapter == Adapter::Codex
}

/// The tools of Grok Build that change, run or fetch something, as a hook names them; `__` is in the name of each tool
/// of a connected service. What it only reads with is left out: a hook that says "ask" would have it ask there too.
const GROK_ACTS: &str = "^(Bash|PowerShell|Write|Edit|WebFetch|run_terminal_command|run_terminal_cmd|bash|shell|Shell|\
                         monitor|search_replace|write|edit|hashline_edit|apply_patch|StrReplace|Delete|web_fetch)$|__";

/// Grok Build as a program that speaks ACP, up to its own `stdio`. `--no-leader`: a process of its own, as one that
/// other windows share would not take the turn's own hook.
pub(super) fn grok_command(cmd: &mut Command, spec: &Spec, cwd: &Path) {
    for arg in &spec.args {
        cmd.arg(arg.replace("{cwd}", &cwd.to_string_lossy()));
    }
    cmd.args(["agent", "--no-leader"]);
}

/// What Claude Code asks Ringo about in ask mode with `firm_access`: files, commands, and what a connected service does.
const EACH_ACTION: [&str; 7] = [
    "Bash",
    "PowerShell",
    "Monitor",
    "Edit",
    "Write",
    "NotebookEdit",
    "mcp__*",
];

/// Each setting of a TOML text by its whole name, with its value as written; a table has none.
/// ceiling: read line by line, so a value that goes on over several lines is known by its first.
fn toml_settings(text: &str) -> Vec<(Vec<String>, String)> {
    let names = |s: &str| -> Vec<String> {
        let mut quote = None;
        let mut out = vec![String::new()];
        for c in s.trim().chars() {
            match (quote, c) {
                (Some(q), c) if q == c => quote = None,
                (None, '"' | '\'') => quote = Some(c),
                (None, '.') => out.push(String::new()),
                (None, c) if c.is_whitespace() => {}
                (_, c) => out.last_mut().expect("starts with one").push(c),
            }
        }
        out
    };
    let mut table = Vec::new();
    let mut all = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.split_once(']')) {
            table = names(name.0);
            all.push((table.clone(), String::new()));
        } else if let Some((key, value)) = line.split_once('=') {
            all.push(([table.clone(), names(key)].concat(), value.trim().into()));
        }
    }
    all
}

/// Settings that have Codex ask before it uses a connected service, whatever its owner saved there: for each server in
/// their own settings, and in the project's where they trust it (Codex reads it only then, and does not start on a
/// setting for a server it knows nothing else of), for each tool with an answer of its own, and for the ChatGPT apps.
/// ceiling: not for servers written as one `mcp_servers = { … }`.
fn codex_asks_first(home: &Path, repo: &Path) -> Vec<String> {
    let read = |dir: &Path| std::fs::read_to_string(dir.join("config.toml")).unwrap_or_default();
    let mut all = toml_settings(&read(home));
    // the project is the folder and what it is in, up to where git has it; the nearest word on trust counts
    let real = repo.canonicalize().unwrap_or_else(|_| repo.into());
    let top = real.ancestors().position(|d| d.join(".git").exists()).unwrap_or(0);
    let dirs: Vec<&Path> = real.ancestors().take(top + 1).collect();
    let word = |dir: &&Path| {
        all.iter().find_map(|(name, value)| match &name[..] {
            [a, path, b] if a == "projects" && b == "trust_level" && [*dir, repo].contains(&Path::new(path)) => {
                Some(value.trim_matches(|c: char| !c.is_alphanumeric()) == "trusted")
            }
            _ => None,
        })
    };
    if dirs.iter().find_map(word) == Some(true) {
        let own = dirs.iter().map(|d| d.join(".codex")).filter(|d| d != home);
        all.extend(own.flat_map(|d| toml_settings(&read(&d))));
    }
    let inner = regex::Regex::new(r#"(?:"([^"]+)"|'([^']+)'|([\w-]+))\s*=\s*\{"#).expect("a fixed pattern");
    let mut found: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::from([(("apps", "_default"), BTreeSet::new())]);
    for (name, value) in &all {
        let name: Vec<&str> = name.iter().map(String::as_str).collect();
        if let [kind @ ("mcp_servers" | "apps"), service, rest @ ..] = &name[..] {
            // Codex has no server by another kind of name
            if *kind == "mcp_servers" && !service.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
                continue;
            }
            let tools = found.entry((*kind, *service)).or_default();
            if let ["tools", tool, ..] = rest {
                tools.insert(*tool);
            } else if value.starts_with('{') {
                // one that is no tool's name does no harm
                let names = inner.captures_iter(value).filter_map(|c| (1..4).find_map(|i| c.get(i)));
                tools.extend(names.map(|m| m.as_str()));
            }
        }
    }
    let quoted = |name: &str| serde_json::json!(name).to_string();
    let one = |service: &str, tools: &BTreeSet<&str>| {
        let tools = tools
            .iter()
            .map(|t| format!("{}={{approval_mode=\"prompt\"}}", quoted(t)));
        let tools = match tools.collect::<Vec<_>>().join(",") {
            none if none.is_empty() => none,
            some => format!(",tools={{{some}}}"),
        };
        format!("{service}={{default_tools_approval_mode=\"prompt\"{tools}}}")
    };
    let mut out: Vec<String> = found
        .iter()
        .filter(|((kind, _), _)| *kind == "mcp_servers")
        .map(|((_, server), tools)| format!("mcp_servers.{}", one(server, tools)))
        .collect();
    let apps = found.iter().filter(|((kind, _), _)| *kind == "apps");
    let apps: Vec<String> = apps.map(|((_, app), tools)| one(&quoted(app), tools)).collect();
    out.push(format!("apps={{{}}}", apps.join(",")));
    out
}

/// What is said of the tool's reach in a turn that edits, beside the agent's own tools. The same in ask, auto and full
/// mode: a tool's description is at the front of what the provider caches, so with another text a conversation would be
/// paid for in full again after each change of the mode. What a mode holds back is said in the reply it held back.
const REACH: &str = "What commands reach is the owner's choice: in a sandbox this folder, temporary ones and build \
    caches, with full access the whole machine. One the owner approves may run without a sandbox. A reply says what \
    was held back. Name files outside this folder by \
    their full path.";

/// Dual-objective (~71-token) capability & shell-efficiency hint appended when `RINGO_NATIVE_TOOLS=cli` is active on edit turns.
const CLI_TOOLS_HINT: &str = "Batch independent reads/searches. \
    Trace callers and entrypoints with rg -n; check wc -l and read sed -n 'A,Bp' on large files (expand if needed) over cat. \
    Chain edit && quiet targeted fail-fast tests, then full suite and end-to-end check && git diff --stat. \
    Keep final replies brief.";

/// Read-only variant of `CLI_TOOLS_HINT` (used for Codex read-only turns; Claude read-only denies Bash).
const CLI_TOOLS_READ_HINT: &str = "Batch independent reads/searches. \
    Trace callers and entrypoints with rg -n; check wc -l and read sed -n 'A,Bp' on large files (expand if needed). \
    Keep answers concise.";

const ORIENT_MAX_SCAN_ENTRIES: usize = 200;
const ORIENT_MAX_TOP_ENTRIES: usize = 25;
const ORIENT_MAX_PEEK_ENTRIES: usize = 12;
const ORIENT_MAX_BYTES: usize = 500;
const ORIENT_MAX_MANIFEST_READ: u64 = 8 * 1024;

const ORIENT_IGNORED: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    "vendor",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
    ".next",
    ".cache",
    "coverage",
    ".idea",
    ".vscode",
    ".DS_Store",
];

const ORIENT_PEEK_DIRS: &[&str] = &["src", "lib", "pkg", "crates", "tests", "test"];

const ORIENT_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "go.mod",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "pytest.ini",
    "package.json",
    "Makefile",
    "CMakeLists.txt",
    "Gemfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "mix.exs",
    "composer.json",
];

fn sanitize_orient_token(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !c.is_control() && c != '[' && c != ']')
        .collect()
}

fn read_bounded_bytes(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn package_json_test_script(cwd: &Path) -> Option<String> {
    let bytes = read_bounded_bytes(&cwd.join("package.json"), ORIENT_MAX_MANIFEST_READ)?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    let script = parsed.get("scripts")?.get("test")?.as_str()?.trim();
    if script.is_empty() {
        return None;
    }
    let clean = sanitize_orient_token(script);
    if clean.is_empty() {
        return None;
    }
    let mut end = clean.len().min(60);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    if end < clean.len() {
        Some(format!("{}...", &clean[..end]))
    } else {
        Some(clean)
    }
}

fn truncate_orient(body: &str, max_bytes: usize) -> String {
    let wrapped = format!("[Repo layout: {body}]");
    if wrapped.len() <= max_bytes {
        return wrapped;
    }
    let prefix = "[Repo layout: ";
    let suffix = "...]";
    if max_bytes <= prefix.len() + suffix.len() {
        return String::new();
    }
    let mut end = max_bytes - prefix.len() - suffix.len();
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{prefix}{}{suffix}", body[..end].trim_end())
}

/// Pure `std::fs` (<5ms, zero subprocesses) bounded repository orientation header for Turn 1 of CLI mode.
/// Prepended to the first outbound user message (not the system prompt) so Anthropic's shared system-prompt
/// cache stays 100% intact across repos while eliminating Turn-1 blind path guesses.
pub(crate) fn repo_orientation(cwd: &Path) -> Option<String> {
    let rd = fs::read_dir(cwd).ok()?;
    let mut scanned = 0usize;
    let mut has_repo_marker = false;
    let mut top_dirs: Vec<String> = Vec::new();
    let mut top_files: Vec<String> = Vec::new();
    let mut manifest_names: Vec<String> = Vec::new();

    for entry in rd.flatten() {
        if scanned >= ORIENT_MAX_SCAN_ENTRIES {
            break;
        }
        scanned += 1;
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy();
        if name == ".git" {
            has_repo_marker = true;
            continue;
        }
        if name.starts_with('.') || ORIENT_IGNORED.contains(&name.as_ref()) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let clean = sanitize_orient_token(&name);
        if clean.is_empty() {
            continue;
        }
        if ft.is_dir() {
            top_dirs.push(clean);
        } else if ft.is_file() {
            if ORIENT_MANIFESTS.contains(&name.as_ref()) {
                has_repo_marker = true;
                manifest_names.push(clean.clone());
            }
            top_files.push(clean);
        }
    }

    if !has_repo_marker || (top_dirs.is_empty() && top_files.is_empty()) {
        return None;
    }

    top_dirs.sort();
    top_files.sort();
    manifest_names.sort();

    let mut top_items: Vec<String> = top_dirs.iter().map(|d| format!("{d}/")).collect();
    top_items.extend(top_files.iter().cloned());
    let top_total = top_items.len();
    top_items.truncate(ORIENT_MAX_TOP_ENTRIES);
    if top_total > ORIENT_MAX_TOP_ENTRIES {
        top_items.push(format!("+{}", top_total - ORIENT_MAX_TOP_ENTRIES));
    }

    let mut peeks: Vec<String> = Vec::new();
    for dir_name in &top_dirs {
        if !ORIENT_PEEK_DIRS.contains(&dir_name.as_str()) || scanned >= ORIENT_MAX_SCAN_ENTRIES {
            continue;
        }
        let Ok(sub_rd) = fs::read_dir(cwd.join(dir_name)) else {
            continue;
        };
        let mut sub_dirs: Vec<String> = Vec::new();
        let mut sub_files: Vec<String> = Vec::new();
        for entry in sub_rd.flatten() {
            if scanned >= ORIENT_MAX_SCAN_ENTRIES {
                break;
            }
            scanned += 1;
            let os_name = entry.file_name();
            let name = os_name.to_string_lossy();
            if name.starts_with('.') || ORIENT_IGNORED.contains(&name.as_ref()) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let clean = sanitize_orient_token(&name);
            if clean.is_empty() {
                continue;
            }
            if ft.is_dir() {
                sub_dirs.push(format!("{clean}/"));
            } else if ft.is_file() {
                sub_files.push(clean);
            }
        }
        if sub_dirs.is_empty() && sub_files.is_empty() {
            continue;
        }
        sub_dirs.sort();
        sub_files.sort();
        let mut sub_items = sub_dirs;
        sub_items.extend(sub_files);
        let sub_total = sub_items.len();
        sub_items.truncate(ORIENT_MAX_PEEK_ENTRIES);
        if sub_total > ORIENT_MAX_PEEK_ENTRIES {
            sub_items.push(format!("+{}", sub_total - ORIENT_MAX_PEEK_ENTRIES));
        }
        peeks.push(format!("{dir_name}/: {}", sub_items.join(", ")));
    }

    let test_hint = if manifest_names.iter().any(|m| m == "package.json") {
        package_json_test_script(cwd).map(|s| format!("npm test ({s})"))
    } else if manifest_names.iter().any(|m| m == "Cargo.toml") {
        Some("cargo test".to_string())
    } else if manifest_names.iter().any(|m| m == "go.mod") {
        Some("go test ./...".to_string())
    } else if manifest_names
        .iter()
        .any(|m| m == "pyproject.toml" || m == "pytest.ini" || m == "setup.py" || m == "setup.cfg")
    {
        Some("pytest".to_string())
    } else {
        None
    };

    let mut sections = vec![top_items.join(", ")];
    if !peeks.is_empty() {
        sections.push(peeks.join("; "));
    }
    if let Some(hint) = test_hint {
        sections.push(format!("test: {hint}"));
    }

    let out = truncate_orient(&sections.join(" | "), ORIENT_MAX_BYTES);
    (!out.is_empty()).then_some(out)
}

fn prepend_orientation(content: &mut Value, header: &str) {
    match content {
        Value::String(text) => {
            *text = format!("{header}\n\n{text}");
        }
        Value::Array(blocks) => {
            for block in blocks.iter_mut() {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                {
                    block["text"] = Value::String(format!("{header}\n\n{text}"));
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Puts `ringo` on the command's `PATH`, behind what is there: Ringo's folder may hold other programs, and those of the
/// owner's virtual environment come first.
fn add_to_path(cmd: &mut Command, dir: Option<&Path>) {
    let Some(dir) = dir.filter(|d| !d.as_os_str().is_empty()) else {
        return;
    };
    let mut paths: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if paths.iter().any(|p| p == dir) {
        return;
    }
    paths.push(dir.to_path_buf());
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
}

impl Session {
    /// Whether Ringo's tool has all its steps for this agent, commands and helpers too, under Ringo's own checks: in
    /// strict mode, where it is the only tool, and beside the agent's own ones. Codex keeps its shell there, so where
    /// Ringo has no sandbox to hold a command in, the tool leaves commands to that shell.
    fn has_whole_tool(&self, adapter: Adapter) -> bool {
        self.is_strict(adapter)
            || self.native_choice
                && (adapter == Adapter::Claude || adapter == Adapter::Codex && workbench::cage::available())
    }

    /// Whether Ringo's tool is all the agent has for files and commands. With `firm_access` it is for a Codex whose
    /// owner saved rules in it (`~/.codex/rules`): an "allow" there lets a command of its own shell out of every sandbox
    /// unasked, in read mode too, and `app-server` has no way to leave them out (codex-cli 0.180.0). With no such shell
    /// there is nothing for them to let through. Where each edit is asked about it is so for every Codex.
    pub(super) fn is_strict(&self, adapter: Adapter) -> bool {
        self.native_strict
            || adapter == Adapter::Codex && self.firm_access && (!self.folder_edits_go || self.codex_has_rules())
    }

    /// Whether a rules file that Codex may read says anything: a rule with no decision in it allows.
    fn codex_has_rules(&self) -> bool {
        let homes = Agent::all().into_iter().map(|agent| self.codex_home_of(agent));
        let homes = homes
            .chain([&*self.codex_home, Path::new("/etc/codex")])
            .map(Path::to_path_buf);
        let real = self.repo.canonicalize().unwrap_or_else(|_| self.repo.clone());
        // a project's count where the owner trusts it, which is not looked at here
        let folders: BTreeSet<PathBuf> = homes.chain(real.ancestors().map(|dir| dir.join(".codex"))).collect();
        let files = folders.iter().filter_map(|dir| fs::read_dir(dir.join("rules")).ok());
        let mut files = files.flatten().flatten().map(|file| file.path());
        files.any(|file| {
            let says = |line: &str| !line.trim().is_empty() && !line.trim_start().starts_with('#');
            file.extension().is_some_and(|e| e == "rules")
                && fs::read(file).map_or(true, |text| String::from_utf8_lossy(&text).lines().any(says))
        })
    }

    /// The same of the Codex on the remote target.
    fn remote_codex_has_rules(&self) -> bool {
        let look = r#"grep -hv '^[[:space:]]*\(#.*\)\{0,1\}$' "${CODEX_HOME:-$HOME/.codex}"/rules/*.rules \
            /etc/codex/rules/*.rules .codex/rules/*.rules 2>/dev/null | grep -q . && echo yes || echo no"#;
        let spec = crate::runner::CommandSpec::new("sh").args(["-c", look]);
        // a target that cannot be reached fails the turn by itself
        self.runner().run_ok(&spec).is_ok_and(|out| out.starts_with(b"yes"))
    }

    /// Whether each call of the tool is put to Ringo before it runs. Not Codex's in auto mode when it has its own shell
    /// too: Codex sends either all its questions to Ringo or, as here, its shell's to its own reviewer. The tool then
    /// does what Ringo's sandbox lets it, and what needs a yes is left to that shell.
    fn is_judged(&self, adapter: Adapter, edits: bool, caged: bool) -> bool {
        let own_reviewer = !self.is_strict(adapter) && adapter == Adapter::Codex && self.mode == Mode::Auto;
        edits
            && self.has_whole_tool(adapter)
            && !own_reviewer
            && (self.mode == Mode::Full || caged || self.waits(adapter))
    }

    /// Whether the tool's commands wait for the owner instead of running in a sandbox.
    fn waits(&self, adapter: Adapter) -> bool {
        waits(adapter) || self.firm_access && self.mode == Mode::Ask
    }

    // Team mode keeps the peer tools available without a mention. Solo turns stay lean by default.
    fn turn_peers(&self, agent: Agent, write: bool, prompt: &str) -> Vec<Agent> {
        if self.is_remote() || write || prompt.trim() == "/compact" {
            return Vec::new();
        }
        let peers = self.askable(agent);
        if env_flag("RINGO_TEAM") || names_agent(prompt, &peers) {
            peers
        } else {
            Vec::new()
        }
    }

    pub(super) fn prepare_agent_command(&mut self, request: CommandRequest<'_>) -> Result<PreparedCommand, String> {
        let is_remote = self.is_remote();
        let adapter = request.agent.spec().adapter;
        if is_remote {
            if adapter == Adapter::Codex && self.firm_access && self.folder_edits_go && self.remote_codex_has_rules() {
                return Err(
                    "@codex has saved rules on this target (`.codex/rules`), and what they allow would run whatever the \
                     mode here says; move them away there, or use @claude"
                        .into(),
                );
            }
            if self.asks_edits() && adapter == Adapter::Codex {
                return Err(
                    "@codex works through Ringo's own local tools here, which a remote target does not have; use \
                     @claude, or switch to `/env local`"
                        .into(),
                );
            }
            if self.native_strict {
                return Err(
                    "strict mode requires Ringo's local tool server, which is not available on remote targets; turn off strict mode or switch to `/env local`"
                        .into(),
                );
            }
            if !matches!(adapter, Adapter::Claude | Adapter::Codex) {
                return Err(format!(
                    "@{} is not supported on remote targets yet; use @claude or @codex, or switch to `/env local`",
                    request.agent.name()
                ));
            }
        }
        let native_tools = if is_remote {
            None
        } else {
            self.native_tools_args(&request)?
        };
        if !is_remote
            && native_tools.is_none()
            && self.may_have_tool(&request)
            && let Some(why) = self.claude_limits(&request)
        {
            self.jobs[request.id - 1].push_log(format!("Ringo's own tool is left out of this turn: {why}"));
        }
        self.jobs[request.id - 1].workbench_offered =
            native_tools.is_some() && matches!(adapter, Adapter::Claude | Adapter::Codex);
        // also in a turn that is not given the tool
        let no_shell = self.firm_access && adapter == Adapter::Codex && self.is_strict(adapter);
        let strict = !is_remote && (no_shell || self.native_strict && native_tools.is_some());
        let whole = native_tools.is_some() && self.has_whole_tool(adapter);
        let cli_tools = !is_remote
            && self.native_cli
            && native_tools.is_none()
            && request.prompt.trim() != "/compact"
            && request.own_tools.is_none()
            && matches!(adapter, Adapter::Claude | Adapter::Codex)
            && (request.edits || adapter == Adapter::Codex);
        let cli_hint = cli_tools.then_some(if request.edits {
            CLI_TOOLS_HINT
        } else {
            CLI_TOOLS_READ_HINT
        });
        if whole && self.jobs[request.id - 1].helper.is_none() {
            let state = self.tool_state(request.id, request.agent, request.write);
            let tasks = workbench::helper::folder(&state);
            self.drop_tasks(&tasks); // what a turn cut short left behind
            workbench::gate::forget_yes(&state);
            self.jobs[request.id - 1].tasks = Some(tasks);
        }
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
            mut content,
            own,
            own_model,
            own_tools,
            ws_ctx,
            ws_in_prefix,
            raw_owner_turn,
            servers,
            key,
        } = request;
        if cli_tools
            && resume.is_none()
            && !prompt.trim_start().starts_with('/')
            && let Some(layout) = repo_orientation(cwd)
        {
            prepend_orientation(&mut content, &layout);
        }
        let spec = agent.spec();
        // Full access is the tool's: an agent whose commands do not pass through Ringo runs as in auto mode.
        let through_ringo = whole && matches!(spec.adapter, Adapter::Codex | Adapter::Claude);
        let full = through_ringo && edits && self.mode == Mode::Full;
        if edits && self.mode == Mode::Full && !full && prompt.trim() != "/compact" {
            self.jobs[id - 1].push_log(format!(
                "full mode does not reach @{}: its commands do not pass through Ringo, so this turn runs as in auto mode",
                agent.name()
            ));
        }
        if edits && !through_ringo && self.jobs[id - 1].helper.is_some() {
            return Err(format!(
                "@{0} does not work through Ringo's tool, so it may only look: agent @{0} TASK",
                agent.name()
            ));
        }
        let caged = whole && self.caged(spec.adapter, edits);
        let judged = through_ringo && self.is_judged(spec.adapter, edits, caged);
        self.jobs[id - 1].judged = judged;
        if through_ringo && (edits || caged) {
            self.jobs[id - 1].leave = Some(crate::Leave {
                file: self.access_file(agent, write, id),
                edit: edits,
                boxed: caged,
                access: Default::default(),
            });
            self.put_access(id, self.access(id))?;
        }
        let mut cmd = Command::new(self.program(agent));
        let sandbox = if edits { "workspace-write" } else { "read-only" };
        // Track B, opt-in (`RINGO_TOOLS_MCP=1`, `Session::tools_mcp`): off, no turn mounts `ringo_tools`, so its
        // arguments, tools and safe mode stay as they were. On, only a turn whose assignment grant is known mounts it.
        let tools_mcp_enabled = !is_remote && self.tools_mcp;
        let mount_tools_mcp = tools_mcp_enabled
            && !write
            && prompt.trim() != "/compact"
            && self
                .jobs
                .get(id.wrapping_sub(1))
                .and_then(|job| job.optimization_telemetry.as_ref())
                .is_some_and(|telemetry| telemetry.assignment_id.is_some());
        let (mut input, mut turn, mut warm_payload) = (Some(sent.clone()), None, None::<String>);
        let (mut agy_asks, mut grok, mut asks) = (None, None, false);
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
                cmd.args(mcp_list::codex_args(servers));
                // The means to ask another agent here in the middle of the turn, as Claude's turn is given them
                // (`serve_asks`): one MCP server in Codex's settings, for this run only. The values are TOML, and a
                // JSON string or list of strings reads as the same TOML.
                let others = self.turn_peers(agent, write, prompt);
                if !others.is_empty() {
                    let mut args = vec!["ask-server".to_string(), dir.to_string_lossy().into_owned()];
                    args.extend(others.iter().map(|a| a.name().to_string()));
                    cmd.args([
                        "-c",
                        &format!("mcp_servers.ringo.command={}", serde_json::json!(self.asker)),
                    ]);
                    cmd.args(["-c", &format!("mcp_servers.ringo.args={}", serde_json::json!(args))]);
                    // Peer requests are approved ahead: a turn that may not ask for approvals (read and ask mode) was
                    // otherwise refused it ("ask_agent required approval, but this session's policy disallows
                    // approvals", codex-cli 0.167.0). The host enforces permissions on each peer launch.
                    cmd.args(["-c", "mcp_servers.ringo.default_tools_approval_mode=\"approve\""]);
                    self.jobs[id - 1].can_ask = true;
                }
                // Mount session-scoped `context-server` (bound to `self.dir`, not job `dir`, so warm pooling stays intact)
                // on every read turn when RINGO_CONTEXT_MCP=1, so the tool list stays the same for the whole conversation.
                if !is_remote && !write && prompt.trim() != "/compact" && self.context_mcp_enabled() {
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
                    // each call is put to Ringo first, which answers it (`Session::may`)
                    let approval = if judged { "prompt" } else { "approve" };
                    cmd.args(["-c", &format!("{server}.default_tools_approval_mode=\"{approval}\"")]);
                    if judged {
                        // An `approve` for this one tool in the owner's config.toml went before the line above: the
                        // call ran and Ringo was never asked (checked, codex-cli 0.179.0). This key replaces it.
                        let tool = workbench::mcp::TOOL;
                        cmd.args(["-c", &format!("{server}.tools.{tool}.approval_mode=\"prompt\"")]);
                    }
                    // Codex defers an MCP server's tools: the model is told the bare name `mcp__ringo_work` and has to
                    // search for what it is (checked against a stand-in for the API, codex-cli 0.179.0). Named here,
                    // the tool and its description are in every request, called directly and not from JavaScript.
                    cmd.args([
                        "-c",
                        &format!(
                            "features.code_mode.direct_only_tool_namespaces=[\"mcp__{}\"]",
                            workbench::mcp::SERVER
                        ),
                    ]);
                }
                if self.firm_access {
                    // The servers in the owner's Codex settings load too, and may be set there to act unasked.
                    for setting in codex_asks_first(self.codex_home_of(agent), &self.repo) {
                        cmd.args(["-c", &setting]);
                    }
                }
                if strict {
                    // One way to do each thing: no shell and no image viewer of Codex's own. Its apply_patch cannot be
                    // turned off, so the thread's sandbox is read-only below and a patch is refused; the tool's edits
                    // and its commands, which have a sandbox of their own (in full mode none), are outside that. A call
                    // may wait for a command for many minutes, and Codex gives it one unless told.
                    cmd.args(["-c", "features.shell_tool=false", "-c", "features.view_image=false"]);
                    // Its sleep is `wait` here.
                    cmd.args(["-c", "features.sleep_tool=false"]);
                    // Codex would tell the model that nothing here can be written, which is true of its own tools
                    // only. What holds for the tool is in the tool's description (`--note`).
                    cmd.args(["-c", "include_permissions_instructions=false"]);
                }
                if whole {
                    // Nor helpers of its own: those of Ringo's tool are turns the owner sees and can stop. This is the one
                    // setting that takes `spawn_agent` and what is said about it away, 7.9 KB of every request;
                    // `features.multi_agent` does not (codex-cli 0.179.0).
                    cmd.args(["-c", "agents.enabled=false"]);
                    let server = format!("mcp_servers.{}", workbench::mcp::SERVER);
                    cmd.args(["-c", &format!("{server}.tool_timeout_sec=1800")]);
                    let vars = std::env::vars_os()
                        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())));
                    let names = serde_json::json!(command_env(vars, full));
                    cmd.args(["-c", &format!("{server}.env_vars={names}")]);
                }
                if cli_tools {
                    // Drop spawn_agent schema (~7.9 KB) while keeping Codex's native shell.
                    cmd.args(["-c", "agents.enabled=false"]);
                }
                let auto = edits && self.mode.acts();
                let net = auto && self.web_access;
                if edits {
                    // Auto + web_access: sandbox has network; otherwise strictly off, overriding user Codex config.
                    cmd.args(["-c", &format!("sandbox_workspace_write.network_access={net}")]);
                }
                // Harness-level override: block Codex web_search when `/connect web no` is active.
                if !self.web_access {
                    cmd.args(["-c", "web_search=\"disabled\""]);
                }
                let login = if key.is_some() { "api" } else { "chatgpt" };
                cmd.args([
                    "-c",
                    &format!("forced_login_method=\"{login}\""),
                    "-c",
                    "model_provider=\"openai\"",
                ]);
                if key.is_some() {
                    // the key stays in this process: neither read from nor written to the login file of the plan
                    cmd.args(["-c", "cli_auth_credentials_store=\"ephemeral\""]);
                }
                // Codex cannot stop to ask here, so the ask tool and its mode instructions go, and analytics (its
                // upload delays the exit by about 0.33 s). Plugins and apps (documents, browser and computer-use
                // skills, a computer-use tool that acts outside the sandbox) load only for a task that names a
                // connector, as Claude's do. A trivial read turn: 17,133 tokens a call before, 14,350 after
                // (codex-cli 0.165.0).
                let can_ask_user = {
                    let job = &self.jobs[id - 1];
                    job.planning && !job.talk && job.helper.is_none() && job.asked_by.is_none()
                };
                let enable_codex_questions = can_ask_user && questions::codex_supports_questions(&self.program(agent));
                if can_ask_user && !enable_codex_questions {
                    self.jobs[id - 1]
                        .push_log("question tool kept off: Codex CLI version schema is not verified".into());
                }
                self.jobs[id - 1].questions_enabled = enable_codex_questions;
                cmd.args([
                    "-c",
                    if enable_codex_questions {
                        "features.default_mode_request_user_input=true"
                    } else {
                        "features.default_mode_request_user_input=false"
                    },
                    "-c",
                    "include_collaboration_mode_instructions=false",
                    "-c",
                    "analytics.enabled=false",
                ]);
                if !connectors {
                    cmd.args(["-c", "features.plugins=false", "-c", "features.apps=false"]);
                } else if self.firm_access
                    && match self.folder_edits_go {
                        true => self.mode == Mode::Ask,
                        false => self.mode != Mode::Full,
                    }
                {
                    // Their servers are named in no settings file, so there is no telling Codex to ask about them, and
                    // one of them uses the whole computer. The owner's own servers and the ChatGPT apps stay.
                    cmd.args(["-c", "features.plugins=false"]);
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
                cmd.args([
                    "-c",
                    if enable_codex_questions {
                        "tools.experimental_request_user_input.enabled=true"
                    } else {
                        "tools.experimental_request_user_input.enabled=false"
                    },
                ]);
                if let Some(effort) = self.effort_for(agent.spec().adapter) {
                    cmd.args(["-c", &format!("model_reasoning_effort=\"{effort}\"")]);
                }
                // Ringo manages compaction via its own ground-truth handoff + adaptive/idle policy: raise Codex's
                // native auto-compact ceiling so Codex does not compact natively on top of Ringo's handoff (unless
                // the owner set model_auto_compact_token_limit in config.toml or disabled Ringo compaction).
                // Codex clamps 1_000_000 to 90% of the model window (e.g. 450k on 500k), keeping a mid-turn safety backstop.
                // A window the owner chose with /compaction is Codex's limit instead, at nine tenths of it: past Ringo's
                // between-turn start at four fifths, so Codex compacts only a turn that outgrows the window mid-way.
                if self.context_mode != context_policy::Mode::Off
                    && !self.codex_sets(agent, "model_auto_compact_token_limit")
                {
                    let limit = self.compaction_window.map_or(1_000_000, |w| w - w.div_ceil(10));
                    cmd.args(["-c", &format!("model_auto_compact_token_limit={limit}")]);
                }
                // strict: nothing Codex does by itself may write, and no reviewer may let it. Where the tool's calls are
                // put to Ringo, no reviewer of Codex's may answer them instead.
                let auto = auto && !strict && !judged;
                let ask_codex = edits && !strict && self.mode == Mode::Ask && !self.jobs[id - 1].planning;
                self.jobs[id - 1].codex_asks = ask_codex && !judged;
                let sandbox = if strict { "read-only" } else { sandbox };
                let mut thread = serde_json::json!({});
                if resume.is_some() {
                    thread["cwd"] = cwd.to_string_lossy().into();
                }
                thread["sandbox"] = sandbox.into();
                thread["approvalPolicy"] = if auto || ask_codex { "on-request" } else { "never" }.into();
                if auto {
                    thread["approvalsReviewer"] = "auto_review".into();
                } else if ask_codex || judged {
                    // named, or Codex lets a model of its own answer where it sees fit, and a resumed thread keeps
                    // the one of an earlier turn in auto mode
                    thread["approvalsReviewer"] = "user".into();
                }
                if judged {
                    // Of all Codex may ask for, only a tool call reaches Ringo; the rest is refused as with "never".
                    // Read by app-server behind the `experimentalApi` capability below (codex-cli 0.179.0).
                    thread["approvalPolicy"] = serde_json::json!({"granular": {"mcp_elicitations": true,
                        "sandbox_approval": false, "rules": false, "skill_approval": false, "request_permissions": false}});
                }
                // the owner's choice of model (/model, or a task assignment's explicit model); given on resuming too,
                // so a conversation goes on with it
                if let Some(model) = chosen_model {
                    thread["model"] = model.into();
                }
                // Kept by the thread once it is given; given on resuming too, for a thread started without it.
                // Parity with Claude: Ringo's `rules.md` and active `/env use` workspace context go into Codex's
                // cached `developerInstructions` unless the user set custom `developer_instructions` in config.toml.
                let codex_can_set_dev = own.is_some() || !self.codex_sets(agent, "developer_instructions");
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
                let told = self.codex_told_to_use_ringo(agent).then_some(CODEX_IN_RINGO);
                let dev_hint = match (told, cli_hint) {
                    (Some(t), Some(h)) => Some(format!("{t}\n\n{h}")),
                    (Some(t), None) => Some(t.to_string()),
                    (None, Some(h)) => Some(h.to_string()),
                    (None, None) => None,
                };
                if let Some(dev) = base_prompt::compose_codex_developer_instructions(
                    rules_for_codex.as_deref(),
                    own.as_deref(),
                    ws_for_codex,
                    dev_hint.as_deref(),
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
                    // No `cwd`: whether Codex trusts a project is the owner's to say, in Codex. The thread works in the
                    // folder its process was started in (`current_dir` below), and a warm process is only used again
                    // for the folder it has.
                    None => "thread/start",
                };
                let thread_req = serde_json::json!({"id": 2, "method": method, "params": thread});
                let mut hello = serde_json::json!({"id": 1, "method": "initialize",
                                               "params": {"clientInfo": {"name": "ringo", "version": env!("CARGO_PKG_VERSION")}}});
                if judged {
                    hello["params"]["capabilities"] = serde_json::json!({"experimentalApi": true});
                }
                let mut start = format!("{hello}\n{}\n", serde_json::json!({"method": "initialized"}));
                if !is_remote && let Some(key) = key {
                    start.push_str(&format!("{}\n", key.codex_login()));
                }
                start.push_str(&format!("{thread_req}\n"));
                input = Some(start);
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
                if let Some(effort) = self.effort_for(agent.spec().adapter) {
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
                let others = self.turn_peers(agent, write, prompt);
                let can_ask = !others.is_empty();
                let mount_ctx = !is_remote && !write && prompt.trim() != "/compact" && self.context_mcp_enabled();
                let any_mcp = can_ask || mount_ctx || mount_tools_mcp || native_tools.is_some() || !servers.is_empty();
                // Never in read mode, whose turns run nothing but Claude Code itself.
                let may_hook = self.context_mode != context_policy::Mode::Off && self.mode != Mode::Read;
                let brief_hook = may_hook && self.epoch_brief_enabled(spec.adapter);
                let fold_hook = self.post_tool_fold.filter(|_| may_hook);
                let wants_hooks = brief_hook || fold_hook.is_some();
                // Nor the "allow" rules in those files, where only Ringo's access counts.
                let leaves_files = wants_hooks || self.firm_access && self.mode != Mode::Read;
                let full_env_turn = self.mode != Mode::Read && (spec.skills || connectors);
                // Safe mode and `disableAllHooks` would turn Ringo's hooks off with the owner's. So a lean turn that has
                // Ringo's hooks loads none of the owner's settings files (`--setting-sources ""`) and is given what they
                // limit and choose instead. Where that cannot be done faithfully, the turn goes without the hooks.
                let mut owner_settings = None;
                if leaves_files && !full_env_turn {
                    match compaction_hooks::owner_claude_settings(&self.claude_settings(agent, cwd)) {
                        Ok(kept) => owner_settings = Some(kept),
                        Err(why) if wants_hooks => {
                            self.jobs[id - 1].push_log(format!("Ringo's hooks are left out of this turn: {why}"));
                        }
                        // ask mode asks all the same (`EACH_ACTION`)
                        Err(_) if self.mode == Mode::Ask => {}
                        Err(why) => self.jobs[id - 1].push_log(format!(
                            "what your Claude Code settings allow is allowed in this turn too: {why}"
                        )),
                    }
                }
                let lean_hooked = owner_settings.is_some();
                // a turn that would have run in safe mode, and has Ringo's read-only MCP tool(s) instead
                let lean_asks = any_mcp && !full_env_turn && !lean_hooked;
                if full_env_turn {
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
                    if lean_hooked {
                        cmd.env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
                            .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
                            .args(["--setting-sources", "", "--agent", "claude", "--strict-mcp-config"]);
                    } else {
                        match any_mcp {
                            false => cmd.arg("--safe-mode"),
                            // Safe mode would drop the one tool this turn is given with the rest (checked live, Claude
                            // Code 2.1.322: the tool was not there). So what it drops is turned off piece by piece: no
                            // CLAUDE.md or memory, no commands or skills (above), no main agent of the owner's, no hooks
                            // (in the settings below), and no MCP server but the one given below. The owner's settings
                            // files still load, as they do in safe mode: their deny rules, model and effort are theirs
                            // to keep. Skipping those files (--setting-sources "") was 361 tokens leaner and dropped the
                            // owner's own deny rules, so it was not taken. The owner's plugins are turned off by name in
                            // the settings below; what is left over safe mode is their agent files.
                            true => cmd
                                .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
                                .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
                                .args(["--agent", "claude", "--strict-mcp-config"]),
                        };
                    }
                }
                // Ask: Claude's default permission checks, every prompt sent to Ringo (`--permission-prompt-tool
                // stdio`, the Agent SDK's own channel; `--permission-prompts host` alone denies). Auto: Claude's
                // auto mode, whose review sends what it blocks repeatedly to Ringo too. Read: nothing may prompt.
                let can_ask_user = {
                    let job = &self.jobs[id - 1];
                    job.planning && !job.talk && job.helper.is_none() && job.asked_by.is_none()
                };
                self.jobs[id - 1].questions_enabled = can_ask_user;
                match self.mode {
                    Mode::Read if can_ask_user => {
                        cmd.args(["--permission-prompt-tool", "stdio", "--permission-mode", "default"])
                    }
                    Mode::Read => cmd.args(["--permission-prompts", "none", "--permission-mode", "default"]),
                    Mode::Ask => {
                        let how = if self.firm_access { "default" } else { "acceptEdits" };
                        cmd.args(["--permission-prompt-tool", "stdio", "--permission-mode", how])
                    }
                    // full: the same, and Ringo answers for its own tool (`Session::may`)
                    Mode::Auto | Mode::Full => {
                        cmd.args(["--permission-prompt-tool", "stdio", "--permission-mode", "auto"])
                    }
                };
                // A turn in read mode runs in the owner's own tree with no sandbox, so it never edits and never runs
                // commands (a command could write files); deny rules win in every mode. Otherwise edits in its folder
                // go through (/undo puts them back) and a command asks first, as Claude Code's accept-edits mode does.
                // Tools that act outside the turn go in every mode: scheduling, notifications, remote triggers, other
                // projects, entering a worktree of the owner's repository, design sync, review reports and
                // multi-agent workflows. With a permission host Claude Code also offers AskUserQuestion,
                // EnterPlanMode and ExitPlanMode, which Ringo does not serve. A trivial turn (Claude Code 2.1.316):
                // read 16,547 tokens before, 11,984 after; write 17,133 before, 12,570 after.
                let sticky_mode = crate::sticky_tools::StickyMode::from_env();
                let planned_mcp_hash = {
                    let mut names: Vec<&str> = servers.iter().map(|(name, _)| name.as_str()).collect();
                    if can_ask {
                        names.push("ringo");
                    }
                    if mount_ctx {
                        names.push("ringo_ctx");
                    }
                    if mount_tools_mcp {
                        names.push("ringo_tools");
                    }
                    if native_tools.is_some() {
                        names.push(workbench::mcp::SERVER);
                    }
                    crate::sticky_tools::hash_mcp_set(names)
                };
                if sticky_mode.is_enabled() && resume.is_some() {
                    let last_job = self.jobs[..id - 1]
                        .iter()
                        .rev()
                        .find(|j| matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent));
                    let idle_meas = self.idle_measurement(agent, last_job);
                    let cold_idle = self
                        .effective_cache_ttl_s(agent)
                        .zip(idle_meas.wall_idle_s)
                        .is_some_and(|(ttl, idle)| idle > ttl);
                    let is_read_with_connectors = self.mode == Mode::Read && (connectors || !servers.is_empty());
                    let cli_ver = last_job.and_then(|j| j.cli_version.as_deref());
                    let connectors_paused = !self.paused_connectors.is_empty();
                    let st = self.sticky_tools.entry(agent).or_default();
                    st.check_invariants(
                        is_read_with_connectors,
                        connectors_paused,
                        self.web_access,
                        idle_meas.clock_jump,
                        cold_idle,
                        Some(planned_mcp_hash.as_str()),
                        chosen_model,
                        cli_ver,
                        None,
                    );
                }
                let mut deny: Vec<&str> = Vec::new();
                // never loosened for the cache: what a turn may do is not a matter of cost
                if !edits {
                    deny.extend(["Bash", "Edit", "Write", "NotebookEdit"]);
                    if self.firm_access {
                        deny.extend(["Monitor", "PowerShell"]); // they run commands too
                    }
                }
                if !self.web_access {
                    // Harness-level override: blocks Claude web search & fetch regardless of user Claude settings.
                    deny.extend(["WebSearch", "WebFetch"]);
                }
                // Opt in only the selected account's own work. Keep the read-only,
                // strict tool allowlist, planning and delegated paths unchanged.
                let job = &self.jobs[id - 1];
                let ultracode = self.ultracode == Some(agent)
                    && self.mode != Mode::Read
                    && !strict
                    && !job.planning
                    && job.helper.is_none()
                    && job.asked_by.is_none();
                if (whole && !strict) || cli_tools {
                    // Its helpers are turns the owner sees, and other agents too. The two ways to start one took 5.8 KB
                    // of a 26 KB request (Claude Code 2.1.357, measured against a local capture server).
                    if !ultracode {
                        deny.push("Agent");
                    }
                    if cli_tools {
                        // Dead schemas in coding turns (0 uses across 48 benchmark runs); keeps Bash/Read/Edit/Write intact.
                        deny.extend(["NotebookEdit", "Monitor", "McpTaskCheck"]);
                    }
                } else if native_tools.is_some() {
                    // the ones Ringo's own tool takes the place of: two ways to do one thing cost tokens in every call
                    deny.extend(
                        ["Edit", "Write", "Grep", "Glob"]
                            .into_iter()
                            .filter(|t| edits || !matches!(*t, "Edit" | "Write")),
                    );
                }
                deny.extend(
                    OUT_OF_TURN_TOOLS
                        .into_iter()
                        .filter(|tool| !ultracode || *tool != "Workflow"),
                );
                if can_ask_user {
                    deny.extend(["EnterPlanMode", "ExitPlanMode"]);
                } else if self.mode != Mode::Read {
                    deny.extend(["AskUserQuestion", "EnterPlanMode", "ExitPlanMode"]);
                }
                cmd.arg("--disallowed-tools").args(deny);
                if self.mode != Mode::Read {
                    // A commit or a PR is the owner's, as one made by hand is: no co-author trailer and no "Generated
                    // with" line (an empty string turns each off, Claude Code 2.1.316). Safe mode drops the owner's
                    // CLAUDE.md, where such a rule would otherwise live. It also drops Claude Code's attribution reminder
                    // from every turn: 626 bytes less a request (measured against a local capture server).
                    // Codex 0.165.0 adds none (codex_git_commit is removed and off) and agy has no such line.
                    let mut ask = self.always_ask.clone();
                    if judged {
                        // Every call comes to Ringo, in auto mode too: it answers at once unless a command needs the
                        // owner (`Session::may`). No model reviews it, so that costs no tokens.
                        ask.push(parse::WORK.into());
                    }
                    let each = self.firm_access && edits && self.mode == Mode::Ask;
                    if each {
                        // An "ask" goes before every "allow" the owner or the project saved for Claude Code, and before
                        // what a mode lets through (checked live, haiku). What was allowed here, Ringo answers itself.
                        ask.extend(EACH_ACTION.map(String::from));
                    }
                    let mut settings = serde_json::json!({"permissions": {"ask": ask},
                                                          "attribution": {"commit": "", "pr": ""}});
                    if each {
                        // or a plain "Bash" is not asked about where the owner's settings turn Claude's sandbox on
                        settings["sandbox"] = serde_json::json!({"autoAllowBashIfSandboxed": false});
                    }
                    if let Some(kept) = owner_settings {
                        compaction_hooks::merge_settings(&mut settings, kept);
                        settings["enabledPlugins"] = self.no_plugins(agent, cwd);
                    }
                    if !is_remote
                        && (full_env_turn || lean_hooked)
                        && wants_hooks
                        && let Err(e) = compaction_hooks::add_claude_hooks(
                            &mut settings,
                            &self.asker,
                            &self.dir,
                            &self.jobs[id - 1].dir,
                            &self.repo,
                            brief_hook,
                            fold_hook,
                        )
                    {
                        self.jobs[id - 1].push_log(format!("long output is not folded: {e}"));
                    }
                    if lean_asks {
                        settings["disableAllHooks"] = true.into();
                        settings["enabledPlugins"] = self.no_plugins(agent, cwd);
                    } else if full_env_turn {
                        // Without a terminal Claude Code starts the servers of a project's .mcp.json and asks nobody. Those
                        // start only with the owner's yes (`/mcp on`), and Ringo gives them to the turn itself.
                        match mcp_list::suggested_names(cwd) {
                            Ok(names) => settings["disabledMcpjsonServers"] = names.into(),
                            Err(why) => {
                                cmd.arg("--strict-mcp-config");
                                self.jobs[id - 1].push_log(format!(
                                    "this turn goes without your connectors, because Ringo cannot tell which servers the \
                                     project would start: {why}"
                                ));
                            }
                        }
                    }
                    if ultracode {
                        settings["ultracode"] = true.into();
                        // Without it a plan whose default is off has no Workflow tool at all, and says nothing of it
                        // (Claude Code 2.1.358).
                        settings["enableWorkflows"] = true.into();
                    }
                    cmd.arg("--settings").arg(settings.to_string());
                } else if lean_asks {
                    let settings =
                        serde_json::json!({"disableAllHooks": true, "enabledPlugins": self.no_plugins(agent, cwd)});
                    cmd.arg("--settings").arg(settings.to_string());
                }
                // The means to ask another agent here in the middle of the turn (`serve_asks`): tools served by
                // this program from the turn's own folder, with permissions enforced by the host on dispatch.
                // Not for a turn in its own copy, which hears no one.
                let mut allowed: Vec<String> = if self.mode != Mode::Read {
                    // the rules about files and commands are for tools a strict turn does not have; without them a new
                    // rule does not restart the process that is kept warm
                    let of_own = |r: &&String| ["Bash(", "Read(", "Edit(", "Type("].iter().any(|t| r.starts_with(t));
                    self.allowed
                        .iter()
                        .filter(|r| !(strict && of_own(r)))
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                if let Some(file) = self.jobs[id - 1].outputs.as_ref().filter(|_| !strict && !is_remote) {
                    allowed.extend(command_outputs::read_rules(file));
                }
                let mut mcp_servers = mcp_list::claude_config(servers);
                if can_ask {
                    let mut args = vec!["ask-server".to_string(), dir.to_string_lossy().into_owned()];
                    args.extend(others.iter().map(|a| a.name().to_string()));
                    mcp_servers.insert("ringo".into(), serde_json::json!({"command": self.asker, "args": args}));
                    allowed.push("mcp__ringo__ask_agent".into());
                    allowed.push("mcp__ringo__ask_agents".into());
                    allowed.push("mcp__ringo__handoff_agent".into());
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
                    if !judged {
                        allowed.push(format!("mcp__{SERVER}__{TOOL}"));
                    }
                }
                let mcp_hash = crate::sticky_tools::hash_mcp_set(mcp_servers.keys().map(String::as_str));
                let shape = if edits {
                    if cli_tools { "edit_cli" } else { "edit_full" }
                } else {
                    "read_lean"
                };
                self.jobs[id - 1].mcp_set_hash = Some(mcp_hash.clone());
                self.jobs[id - 1].tool_shape = Some(shape.to_string());
                let st = self.sticky_tools.entry(agent).or_default();
                st.active_tool_shape = Some(shape.to_string());
                st.mcp_set_hash = Some(mcp_hash);
                st.web_access = Some(self.web_access);
                if let Some(m) = chosen_model {
                    st.model = Some(m.to_string());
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
                if strict {
                    // No built-in tool but those Ringo's has no answer to: the web, the search that finds a
                    // connector's tools, and the skills of a specialist that has them.
                    let mut tools: Vec<&str> = Vec::new();
                    if self.web_access {
                        tools.extend(["WebSearch", "WebFetch"]);
                    }
                    if connectors || !servers.is_empty() {
                        tools.push("ToolSearch");
                    }
                    if spec.skills {
                        tools.push("Skill");
                    }
                    cmd.arg("--tools").arg(tools.join(","));
                }
                // A specialist's file may list the tools it uses: Claude Code then offers it those of its own and no
                // others. It can only narrow: what this mode denies above stays denied.
                if let Some(tools) = &own_tools {
                    cmd.arg("--tools").arg(tools.join(",")); // an empty list is Claude Code's "" for no tools
                }
                if let Some(effort) = self.effort_for(agent.spec().adapter) {
                    cmd.args(["--effort", effort]);
                }
                // Ringo manages compaction via its own ground-truth handoff + adaptive/idle policy rather than
                // letting Claude Code auto-compact early on top of Ringo's handoff (unless the owner opted in
                // via env or disabled Ringo compaction with RINGO_CONTEXT=off).
                // Always pass CLAUDE_CODE_AUTO_COMPACT_WINDOW (never DISABLE_AUTO_COMPACT=1) so a runaway single
                // turn still has a mid-turn safety backstop instead of hitting a hard prompt-too-long error.
                // Claude Code caps autoCompactWindow at what the model allows: with /compaction, Ringo starts fresh
                // between turns at four fifths of the chosen window; without one, it uses CLAUDE_ADAPTIVE_BACKSTOP_WINDOW.
                if self.context_mode != context_policy::Mode::Off
                    && std::env::var_os("CLAUDE_CODE_AUTO_COMPACT_WINDOW").is_none()
                    && std::env::var_os("DISABLE_AUTO_COMPACT").is_none()
                {
                    let window = self
                        .compaction_window
                        .unwrap_or(context_policy::CLAUDE_ADAPTIVE_BACKSTOP_WINDOW);
                    cmd.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", window.to_string());
                }
                if let Some(session) = resume {
                    cmd.args(["--resume", session]);
                    if !write && self.pending_fork.contains_key(&agent) {
                        cmd.arg("--fork-session");
                    }
                    // Claude Code keeps the system prompt it recorded on a conversation's first turn, so a resumed one
                    // would not see an edit to the instructions appended below (Claude Code 2.1.332: the old text was
                    // sent; with this flag the new, and with nothing edited the whole prompt was read from cache). An
                    // older CLI refuses the flag, so the program about to run is asked its version, not a saved one.
                    if !is_remote && rebuilds_prompt(cmd.get_program()) {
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
                    .find(|p| !is_remote && p.is_file());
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
                let doc = if is_remote {
                    let runner = self.runner();
                    ["CLAUDE.md", "AGENTS.md"].into_iter().find_map(|name| {
                        // Only regular files inside the target. Never resolve remote imports on the host.
                        let spec = crate::runner::CommandSpec::new("sh").args([
                            "-c",
                            "test -f \"$1\" && test ! -L \"$1\" && cat \"$1\"",
                            "sh",
                            name,
                        ]);
                        let bytes = runner.run_ok(&spec).ok()?;
                        let copy = dir.join("project.md");
                        fs::write(&copy, &bytes).ok()?;
                        breakdown.project_doc_name = Some(name.to_string());
                        Some(copy)
                    })
                } else {
                    doc.flatten()
                };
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
                self.jobs[id - 1].prefix_bytes = Some(breakdown.rules_bytes + breakdown.workspace_bytes);
                self.last_base_parts.insert(agent, breakdown);
                let cli_bytes = cli_hint.map(str::as_bytes);
                let append = match (rules, &own, doc, ws_bytes, cli_bytes) {
                    (None, None, doc, None, None) => doc,
                    (Some(_), None, None, None, None) => Some(self.rules_path()),
                    (None, Some(_), None, None, None) => Some(dir.join("agent.md")),
                    // the owner's rules, then what makes this agent a specialist, then the project's own file,
                    // then active /env, then the optional CLI hint
                    (rules, own, doc, ws_bytes, cli_bytes) => {
                        let both = dir.join("instructions.md");
                        let joined = doc.as_ref().map(fs::read).transpose().map(|text| {
                            [
                                rules.as_deref().map(<[u8]>::trim_ascii_end),
                                own.as_deref(),
                                text.as_deref(),
                                ws_bytes,
                                cli_bytes,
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
                    if is_remote {
                        // Host file paths do not exist on remote targets; inline the prompt text instead.
                        if let Ok(text) = fs::read_to_string(&file)
                            && !text.trim().is_empty()
                        {
                            cmd.arg("--append-system-prompt").arg(text);
                        }
                    } else {
                        cmd.arg("--append-system-prompt-file").arg(file);
                    }
                }
                input = Some(format!(
                    "{}\n",
                    serde_json::json!({"type": "user", "message": {"role": "user", "content": content}})
                ));
                Style::Claude
            }
            Adapter::Agy if self.firm_access && edits => {
                agy_asks = Some(self.agy_that_asks(&mut cmd, dir, chosen_model)?);
                self.jobs[id - 1].over_acp = true;
                input = Some(format!("{}\n", parse::acp_initialize()));
                Style::Acp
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
                } else if self.mode.acts() {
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
                // A model of the owner's choosing has its effort in its name (gemini-helium-high), and agy refuses another
                // beside it (agy 1.5.27: "conflicts with --effort").
                if let Some(model) = chosen_model {
                    cmd.args(["--model", model]);
                } else if let Some(effort) = self.effort_for(Adapter::Agy) {
                    cmd.args(["--effort", effort]);
                }
                if let Some(conversation) = resume {
                    cmd.args(["--conversation", conversation]);
                }
                if agy_disable_slash_commands_enabled()
                    && !agy_wants_slash_commands(&sent)
                    && agy_supports_disable_slash_commands(&self.program(agent).to_string_lossy())
                {
                    cmd.arg("--disable-slash-commands");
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
                    (true, Mode::Auto | Mode::Full) => "auto",
                    (true, _) => "ask",
                };
                cmd = Command::new(&self.asker);
                cmd.arg("local-worker");
                // The owner's own address, window and model come first, so nothing in them can change the mode below.
                cmd.args(&agent.spec().args);
                cmd.args([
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
                asks = self.firm_access && edits && !self.scheduled_closed;
                if asks {
                    cmd.arg("--ask-owner");
                }
                // the owner's own always-ask rules (ALWAYS_ASK the worker knows): a command one names is not run unasked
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
                if local_answer_only_enabled()
                    && !edits
                    && resume.is_none()
                    && raw_owner_turn
                    && !connectors
                    && servers.is_empty()
                    && !self.web_access
                {
                    cmd.arg("--answer-only");
                }
                if self.native_tools {
                    cmd.arg("--native-tools");
                }
                input = Some(match asks {
                    true => format!("{}\n", serde_json::json!({ "prompt": sent })),
                    false => sent.clone(),
                });
                Style::Local
            }
            Adapter::Acp => {
                for arg in &spec.args {
                    cmd.arg(arg.replace("{cwd}", &cwd.to_string_lossy()));
                }
                input = Some(format!("{}\n", parse::acp_initialize()));
                Style::Acp
            }
            Adapter::Grok => {
                grok = Some(self.start_grok(&mut cmd, spec, cwd, dir)?);
                input = Some(format!("{}\n", parse::acp_initialize()));
                Style::Acp
            }
            Adapter::Plain => {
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
        if self.scheduled_closed {
            // Preserve explicit per-turn overrides already set on `cmd` (e.g. compaction/CLAUDE_MD flags) before clearing host env.
            let preserved: Vec<(OsString, Option<OsString>)> = cmd
                .get_envs()
                .map(|(k, v)| (k.to_os_string(), v.map(OsString::from)))
                .collect();
            schedules::apply_bare_env(&mut cmd, self.scheduled_path.as_deref());
            for (k, v) in preserved {
                if let Some(val) = v {
                    cmd.env(k, val);
                } else {
                    cmd.env_remove(k);
                }
            }
        }
        agent_env(&mut cmd);
        // the owner's leave for a model server on another computer is for Ringo's own worker, which is who asks for it
        if spec.adapter == Adapter::Local
            && let Some(allowed) = std::env::var_os("RINGO_LOCAL_ALLOW_REMOTE")
        {
            cmd.env("RINGO_LOCAL_ALLOW_REMOTE", allowed);
        }
        spec.use_account(&mut cmd);
        // for the servers alone, and named in their entries: but the agent's own commands can read them too. An ACP agent
        // is sent them in the protocol, so it needs none of them itself.
        if style != Style::Acp {
            for (var, value) in mcp_list::variables(servers) {
                cmd.env(var, value);
            }
        }
        // Claude Code gives a server 30 s to start (2.1.357), and the owner may need them to unlock one's secret
        if spec.adapter == Adapter::Claude
            && servers.iter().any(|(_, s)| !s.secrets.is_empty())
            && std::env::var_os("MCP_TIMEOUT").is_none()
        {
            cmd.env("MCP_TIMEOUT", mcp_list::START.as_millis().to_string());
        }
        if !is_remote && let Some(key) = key.filter(|_| spec.adapter == Adapter::Claude) {
            key.give(&mut cmd);
            cmd.arg("--max-budget-usd").arg(format!("{:.2}", key.left.max(0.01)));
        }
        if cli_tools {
            let state = self.tool_state(id, agent, write);
            if resume.is_none() {
                workbench::forget(&state);
            }
            add_to_path(&mut cmd, self.asker.parent());
            cmd.env("RINGO_DO_REPO", cwd).env("RINGO_DO_STATE", &state);
            if edits {
                cmd.env("RINGO_DO_EDIT", "1");
            } else {
                cmd.env_remove("RINGO_DO_EDIT");
            }
        }
        Ok(PreparedCommand {
            cmd,
            style,
            input,
            turn,
            warm_payload,
            agy: agy_asks,
            grok,
            asks,
        })
    }

    /// Starts Antigravity so that it asks Ringo before each command, each edit and each use of a connected service,
    /// whatever its owner allowed in it. Its print mode has no way to ask, and goes by the owner's saved rules.
    fn agy_that_asks(&self, cmd: &mut Command, dir: &Path, chosen_model: Option<&str>) -> Result<parse::Agy, String> {
        let folder = dir.join("agy");
        fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let folder = folder.canonicalize().unwrap_or(folder);
        // it takes a folder by its way from its own
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        let own = home
            .map_or_else(|| self.home.clone(), PathBuf::from)
            .join(".gemini/antigravity-cli");
        // What the owner forbids there still holds, and what they allow does not: a "deny" goes before an "ask", and
        // that before an "allow" (measured, agy 1.6.7).
        let theirs = self.home.join(".gemini/antigravity-cli/settings.json");
        let theirs: serde_json::Value = match fs::read(&theirs) {
            Ok(text) => serde_json::from_slice(&text)
                .map_err(|e| format!("Ringo cannot read what {} forbids: {e}", theirs.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Value::Null,
            Err(e) => return Err(format!("Ringo cannot read what {} forbids: {e}", theirs.display())),
        };
        let list = |key: &str| theirs["permissions"][key].as_array().cloned().unwrap_or_default();
        let every = [
            "command(*)",
            "write_file(*)",
            "mcp(*)",
            "execute_url(*)",
            "unsandboxed(*)",
        ];
        let ask: Vec<_> = every.into_iter().map(Into::into).chain(list("ask")).collect();
        let mut ours = serde_json::json!({"permissions": {"ask": ask, "deny": list("deny")}});
        if theirs["model"].is_string() {
            ours["model"] = theirs["model"].clone();
        }
        let settings = folder.join("settings.json");
        fs::write(&settings, ours.to_string()).map_err(|e| format!("{}: {e}", settings.display()))?;
        let named = |c: &std::path::Component| matches!(c, std::path::Component::Normal(_));
        let mut way: PathBuf = own.components().filter(named).map(|_| "..").collect();
        way.extend(folder.components().filter(named));
        cmd.args(["acp", "--cli_dir_name"]).arg(way);
        let mut setup = std::collections::VecDeque::new();
        // a conversation keeps the mode it had, which may not ask
        setup.push_back(("session/set_mode", serde_json::json!({"modeId": "default"})));
        if chosen_model.is_none()
            && let Some(effort) = self.effort_for(Adapter::Agy)
        {
            let choice = serde_json::json!({"configId": "thought_level", "value": effort});
            setup.push_back(("session/set_config_option", choice));
        }
        Ok(parse::Agy { folder, setup })
    }

    /// Starts Grok Build so that it asks Ringo before each command, each edit and each use of a connected service,
    /// whatever its owner allowed in it. An owner's "always approve" is turned off for the session (`parse::Grok`), and
    /// the rules they saved are gone past by a hook that says "ask": Grok puts that to the owner before any "allow",
    /// and a "deny" of theirs still holds (xai-org/grok-build at 2bdd1d6, `permission/manager`; not seen live).
    fn start_grok(&self, cmd: &mut Command, spec: &Spec, cwd: &Path, dir: &Path) -> Result<parse::Grok, String> {
        grok_command(cmd, spec, cwd);
        // where the mode is not Ringo's to hold, an auto turn acts by itself, as it did
        let asks = self.firm_access || !self.mode.acts();
        if asks {
            // a folder of this one run, which Grok reads as a plugin and keeps nothing of
            let plugin = dir.join("ringo-asks");
            let failed = |e: std::io::Error| format!("{}: {e}", plugin.display());
            fs::create_dir_all(plugin.join("hooks")).map_err(failed)?;
            let hook = serde_json::json!({"type": "command", "command": r#"echo '{"decision":"ask"}'"#, "timeout": 30});
            let hooks = serde_json::json!({"hooks": {"PreToolUse": [{"matcher": GROK_ACTS, "hooks": [hook]}]}});
            let about = serde_json::json!({"name": "ringo-asks", "version": "1.0.0",
                                           "description": "Has Grok ask Ringo before it acts."});
            fs::write(plugin.join("plugin.json"), about.to_string()).map_err(failed)?;
            fs::write(plugin.join("hooks/hooks.json"), hooks.to_string()).map_err(failed)?;
            cmd.arg("--plugin-dir").arg(&plugin);
        }
        cmd.arg("stdio");
        let effort = self.effort_for(Adapter::Grok).map(String::from);
        Ok(parse::Grok { asks, effort })
    }

    /// The owner's plugins, each turned off for one turn. A turn with an MCP server cannot have `--safe-mode`, and
    /// without it every plugin's agents are described in each request: 1.8 KB for one plugin with three of them.
    fn no_plugins(&self, agent: Agent, cwd: &Path) -> serde_json::Value {
        let mut off = serde_json::Map::new();
        for path in self.claude_settings(agent, cwd) {
            let config = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
            let config: serde_json::Value = config.unwrap_or_default();
            let names = config.get("enabledPlugins").and_then(|p| p.as_object());
            off.extend(
                names
                    .into_iter()
                    .flatten()
                    .map(|(name, _)| (name.clone(), false.into())),
            );
        }
        off.into()
    }

    /// The settings files Claude Code reads for a turn in this folder, the owner's first.
    fn claude_settings(&self, agent: Agent, cwd: &Path) -> [PathBuf; 3] {
        let user = agent
            .spec()
            .account
            .clone()
            .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .unwrap_or_else(|| self.home.join(".claude"));
        [
            user.join("settings.json"),
            cwd.join(".claude/settings.json"),
            cwd.join(".claude/settings.local.json"),
        ]
    }

    /// Whether this is a turn that Ringo's own tool is for.
    fn may_have_tool(&self, request: &CommandRequest) -> bool {
        let adapter = request.agent.spec().adapter;
        (self.native_tools || self.native_choice || self.is_strict(adapter))
            && request.prompt.trim() != "/compact"
            && request.own_tools.is_none()
    }

    /// What holds Claude's own tools back in this turn and would not hold Ringo's: `ask` and `deny` rules of the
    /// owner's, and hooks where the turn loads them. A turn without the owner's connectors or skills runs with hooks
    /// off, whichever tools it has, and an `allow` rule holds nothing back.
    fn claude_limits(&self, request: &CommandRequest) -> Option<String> {
        let spec = request.agent.spec();
        if spec.adapter != Adapter::Claude {
            return None;
        }
        let hooked = self.mode != Mode::Read && (spec.skills || request.connectors);
        let filled = |v: Option<&serde_json::Value>| {
            v.is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
        };
        self.claude_settings(request.agent, request.cwd)
            .iter()
            .find_map(|path| {
                let why = match std::fs::read(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                    Err(_) => "cannot be read and may hold rules",
                    Ok(bytes) => {
                        let config = serde_json::from_slice::<serde_json::Value>(&bytes);
                        match config.ok().filter(|c| c.is_object()) {
                            None => "is not valid JSON and may hold rules",
                            Some(config) => {
                                let rules = config.get("permissions");
                                let rule = |kind: &str| filled(rules.and_then(|r| r.get(kind)));
                                let odd = rules.is_some_and(|r| !r.is_object() && !r.is_null());
                                if odd || rule("ask") || rule("deny") {
                                    "has permission rules"
                                } else if hooked && filled(config.get("hooks")) {
                                    "has hooks"
                                } else {
                                    return None;
                                }
                            }
                        }
                    }
                };
                Some(format!("{} {why}, which it would not follow", path.display()))
            })
    }

    /// What starts Ringo's own file tool for one turn (`ringo do --mcp`), or nothing when it is off. It may do what the
    /// turn may: in a turn that edits, change files under `cwd`; commands only for Claude, and only those the owner has
    /// allowed for the session, since the server cannot ask and is outside Codex's sandbox.
    ///
    /// Beside the agent's own tools (`--beside`) and in strict mode the tool has all its steps, commands too (but see
    /// `has_whole_tool` for Codex without a sandbox), and the calls of a turn that edits are put to Ringo first (`--asked`, `is_judged`). They run in Ringo's own sandbox
    /// (`--sandbox`), except where the owner sees each one (Claude in ask mode) or gave full access. Where Ringo has no sandbox (Windows, a Linux without a
    /// working `bwrap`), Claude's wait for the owner and Codex's run in Codex's own (`--wrap`), as its shell would; on
    /// Windows they wait as well ([`waits`]). The turn is refused where the tool cannot be given, rather than run on
    /// other tools unnoticed.
    pub(super) fn native_tools_args(&mut self, request: &CommandRequest) -> Result<Option<Vec<String>>, String> {
        if !self.may_have_tool(request) {
            return Ok(None);
        }
        let adapter = request.agent.spec().adapter;
        if let Some(why) = self.claude_limits(request) {
            return match self.native_strict {
                true => Err(format!(
                    "RINGO_NATIVE_TOOLS=strict: {why}. Remove them there, or set RINGO_NATIVE_TOOLS=1 to let Claude keep \
                     its own tools in this project"
                )),
                false => Ok(None),
            };
        }
        let state = self.tool_state(request.id, request.agent, request.write);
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
            "--uses".into(),
            request.agent.name().into(),
        ];
        let whole = self.has_whole_tool(adapter);
        // Codex keeps its own tools where the tool has no commands too, so the few words do there as well
        let beside =
            self.native_choice && !self.is_strict(adapter) && matches!(adapter, Adapter::Claude | Adapter::Codex);
        let full = whole && request.edits && self.mode == Mode::Full;
        let codex = self.is_strict(adapter) && adapter == Adapter::Codex;
        let caged = whole && self.caged(adapter, request.edits);
        // the calls Ringo's shell is asked about first
        let judged = self.is_judged(adapter, request.edits, caged);
        args.extend(["--owner".into(), std::process::id().to_string()]);
        if beside {
            args.push("--beside".into());
        }
        if whole {
            // what Claude Code's own shell waits at most; past it a command goes on in the background
            args.extend(["--timeout".into(), "600".into()]);
            // the agent's own way to start others is off, so these are its only ones; a helper has none
            if self.jobs[request.id - 1].helper.is_none() {
                let names: Vec<&str> = self.helpers_for(request.agent).iter().map(|a| a.name()).collect();
                args.extend(["--helpers".into(), names.join(",")]);
            }
        }
        if whole && (request.edits || caged) {
            let file = self.access_file(request.agent, request.write, request.id);
            let how = if caged { "--sandbox" } else { "--access" };
            args.extend([how.into(), text(&file)]);
        }
        let net = request.edits && self.mode.acts() && self.web_access;
        // what the agent would otherwise spend a turn finding out
        let mut note = String::new();
        if codex && request.edits {
            note.push_str("This is the one way to change files or run commands here; apply_patch is refused. ");
        }
        if full {
            note.push_str("Commands run with the owner's full access: no sandbox, the whole machine and the network. ");
        } else if caged {
            note.push_str(match (request.edits, net) {
                (true, true) => {
                    "Commands run in Ringo's sandbox: they write in this folder, temporary ones and build caches, with \
                     network. "
                }
                (true, false) => {
                    "Commands run in Ringo's sandbox: they write in this folder, temporary ones and build caches, \
                     without network. "
                }
                (false, _) => "Commands run in Ringo's sandbox, which writes nothing here and has no network. ",
            });
            for rule in self.free_rules.iter().filter(|r| judged && r.starts_with("Bash(")) {
                args.extend(["--free-rule".into(), rule.clone()]);
            }
        } else if codex && self.firm_access && request.edits && self.mode == Mode::Ask {
            note.push_str(match self.folder_edits_go {
                true => "The owner is asked first about each command. ",
                false => "The owner is asked first about each edit and each command. ",
            });
        } else if codex && waits(adapter) {
            note.push_str(match request.edits {
                true => "There is no sandbox here, so the owner is asked first about each command. ",
                false => "This turn only looks: there is no sandbox here to run commands in. ",
            });
        } else if codex {
            // Codex's own sandbox, as its shell would have had it, around each command
            let mode = if request.edits { "workspace-write" } else { "read-only" };
            note.push_str(match (request.edits, net) {
                (true, true) => {
                    "Commands run in a sandbox that writes only in this folder and the temporary one, with network."
                }
                (true, false) => {
                    "Commands run in a sandbox that writes only in this folder and the temporary one, without network."
                }
                (false, _) => {
                    "This is the one way to run commands here, in a sandbox that writes nothing and has no network."
                }
            });
            let wrap = [
                text(&self.program(request.agent)),
                "sandbox".into(),
                "-c".into(),
                format!("sandbox_mode=\"{mode}\""),
                "-c".into(),
                format!("sandbox_workspace_write.network_access={net}"),
                "--".into(),
            ];
            args.extend(["--wrap".into(), serde_json::json!(wrap).to_string()]);
        }
        if whole && !judged && !caged {
            // No permission channel and no sandbox. Offer only the named archive and output files.
            let job = &self.jobs[request.id - 1];
            for file in job.archive.iter().chain(&job.outputs) {
                args.extend(["--record".into(), text(file)]);
            }
        }
        if judged || caged {
            args.push("--outside".into());
            note.push_str(match (full, request.edits && judged) {
                (true, _) => "Name files outside this folder by their full path.",
                (false, true) => {
                    "Name files outside this folder by their full path; the owner is asked before they are changed."
                }
                (false, false) => "Name files outside this folder by their full path.",
            });
        }
        if beside && whole && request.edits {
            note = REACH.into();
        }
        if !note.is_empty() {
            args.extend(["--note".into(), note.trim_end().into()]);
        }
        if request.edits {
            args.push("--edit".into());
            // said here too, because an agent need not pass its environment on, and with it where the owner's rules are
            for rule in self.always_ask.iter().filter(|r| !ALWAYS_ASK.contains(&r.as_str())) {
                args.extend(["--ask-rule".into(), rule.clone()]);
            }
            if judged {
                args.push("--asked".into());
                let owners = self.is_owners_turn(request.id);
                if owners {
                    args.push("--schedules".into());
                }
                #[cfg(unix)]
                if owners && let Ok(broker) = secrets::SecretBroker::start(&state) {
                    let sock = broker.socket().to_path_buf();
                    args.extend(["--secret-socket".into(), text(&sock)]);
                    self.jobs[request.id - 1].secret_broker = Some(broker);
                }
            } else if adapter == Adapter::Claude && self.mode != Mode::Read {
                for rule in self.allowed.iter().filter(|r| r.starts_with("Bash(")) {
                    args.extend(["--allow".into(), rule.clone()]);
                }
            }
        }
        Ok(Some(args))
    }
}

fn local_answer_only_enabled() -> bool {
    std::env::var("RINGO_LOCAL_ANSWER_ONLY")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn agy_disable_slash_commands_enabled() -> bool {
    std::env::var("RINGO_AGY_DISABLE_SLASH_COMMANDS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// True when the prompt invokes an agy slash command (e.g. `/review`, `/skill`, `/help`) so
/// `--disable-slash-commands` must NOT be passed. Ignores filesystem paths like `/Users/...` or `/tmp/foo`.
fn agy_wants_slash_commands(sent: &str) -> bool {
    for line in sent.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('/') {
            let token = rest.split_whitespace().next().unwrap_or("");
            if !token.is_empty()
                && token.as_bytes()[0].is_ascii_alphabetic()
                && !token.contains('/')
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
            {
                return true;
            }
        }
        for tok in trimmed.split_whitespace() {
            if let Some(rest) = tok.strip_prefix('/')
                && !rest.is_empty()
                && rest.as_bytes()[0].is_ascii_alphabetic()
                && !rest.contains('/')
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
                && matches!(
                    rest,
                    "skill" | "skills" | "help" | "review" | "commit" | "compact" | "clear" | "plan"
                )
            {
                return true;
            }
        }
    }
    false
}

fn resolve_program_path(program: &str) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(program);
    if p.components().count() > 1 || p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
        // as Windows itself looks a bare name up
        if cfg!(windows) {
            let exe = dir.join(format!("{program}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn probe_agy_help_disable_slash(program: &str) -> bool {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let Ok(mut child) = Command::new(program)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return false;
    };
    // Both pipes are drained as the program runs, so a long help text cannot fill one, and read only until the
    // deadline: something the program left running may hold them open long after it ended.
    let (said, hear) = std::sync::mpsc::channel();
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
    ];
    for mut pipe in pipes.into_iter().flatten() {
        let said = said.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = said.send(String::from_utf8_lossy(&bytes).contains("--disable-slash-commands"));
        });
    }
    drop(said);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut supported = false;
    while let Ok(found) = hear.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        supported |= found;
    }
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    supported
}

/// Probes `agy --help` for literal `--disable-slash-commands`. Caches real binaries by
/// `(resolved_path, len, mtime)`, bypassing the cache for small (`<= 4096 B`) wrapper scripts / test shims
/// or when metadata is unavailable.
fn agy_supports_disable_slash_commands(program: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::SystemTime;

    type CacheKey = (PathBuf, u64, Option<SystemTime>);
    static AGY_HELP_PROBE: OnceLock<Mutex<HashMap<CacheKey, bool>>> = OnceLock::new();

    let Some(resolved) = resolve_program_path(program) else {
        return probe_agy_help_disable_slash(program);
    };
    let Ok(meta) = fs::metadata(&resolved) else {
        return probe_agy_help_disable_slash(program);
    };
    if meta.len() <= 4096 {
        return probe_agy_help_disable_slash(program);
    }
    let key: CacheKey = (resolved, meta.len(), meta.modified().ok());
    let cache = AGY_HELP_PROBE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&cached) = guard.get(&key)
    {
        return cached;
    }
    let supported = probe_agy_help_disable_slash(program);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, supported);
    }
    supported
}

#[cfg(test)]
mod orient_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn tempdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "ringo-orient-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn repo_orientation_returns_none_for_non_repo_folder() {
        let dir = tempdir("nonrepo");
        fs::write(dir.join("notes.txt"), "hello").unwrap();
        assert_eq!(repo_orientation(&dir), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_orientation_lists_top_peeks_skips_ignored_and_detects_package_json_test() {
        let dir = tempdir("node");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(dir.join("src/utils")).unwrap();
        fs::write(dir.join("src/index.ts"), "").unwrap();
        fs::write(dir.join("src/cli.ts"), "").unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{"name":"demo","scripts":{"test":"vitest run"}}"#,
        )
        .unwrap();
        let out = repo_orientation(&dir).expect("expected orientation");
        assert!(out.starts_with("[Repo layout: ") && out.ends_with(']'), "{out}");
        assert!(out.len() <= ORIENT_MAX_BYTES, "len={}: {out}", out.len());
        assert!(!out.contains("node_modules"), "should ignore node_modules: {out}");
        assert!(out.contains("src/"), "missing src/: {out}");
        assert!(
            out.contains("src/: utils/, cli.ts, index.ts"),
            "missing src peek: {out}"
        );
        assert!(out.contains("test: npm test (vitest run)"), "missing test hint: {out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_orientation_sanitizes_brackets_and_truncates_utf8_safely() {
        let dir = tempdir("utf8");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::write(dir.join("bad[name].rs"), "").unwrap();
        for i in 0..30 {
            fs::write(dir.join(format!("file_{i:02}_日本語_very_long_filename.rs")), "").unwrap();
        }
        let out = repo_orientation(&dir).expect("expected orientation");
        assert!(out.len() <= ORIENT_MAX_BYTES, "len={}: {out}", out.len());
        assert!(out.starts_with("[Repo layout: ") && out.ends_with(']'), "{out}");
        assert!(!out.contains("bad[name]"), "brackets should be stripped: {out}");
        assert!(out.contains("badname.rs"), "sanitized filename missing: {out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepend_orientation_handles_string_and_array_content() {
        let mut s = serde_json::json!("fix bug");
        prepend_orientation(&mut s, "[Repo layout: src/]");
        assert_eq!(s, serde_json::json!("[Repo layout: src/]\n\nfix bug"));

        let mut arr = serde_json::json!([
            {"type": "text", "text": "fix bug"},
            {"type": "localImage", "path": "/tmp/a.png"}
        ]);
        prepend_orientation(&mut arr, "[Repo layout: src/]");
        assert_eq!(arr[0]["text"], "[Repo layout: src/]\n\nfix bug");
        assert_eq!(arr[1]["type"], "localImage");
    }

    #[test]
    fn agy_slash_command_detection_and_small_wrapper_probe() {
        assert!(agy_wants_slash_commands("/review the diff"));
        assert!(agy_wants_slash_commands("please run /skill foo"));
        assert!(!agy_wants_slash_commands("check /Users/alice/repo/src/main.rs"));
        assert!(!agy_wants_slash_commands("GET /api/v1/health returns 200"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempdir("agy-help-probe");
            let shim_yes = dir.join("agy-yes");
            fs::write(&shim_yes, "#!/bin/sh\necho 'usage: agy --disable-slash-commands'\n").unwrap();
            fs::set_permissions(&shim_yes, fs::Permissions::from_mode(0o755)).unwrap();
            let shim_no = dir.join("agy-no");
            fs::write(&shim_no, "#!/bin/sh\necho 'usage: agy --help'\n").unwrap();
            fs::set_permissions(&shim_no, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(agy_supports_disable_slash_commands(&shim_yes.to_string_lossy()));
            assert!(!agy_supports_disable_slash_commands(&shim_no.to_string_lossy()));
            // one that leaves something running with its output open is not waited for past the deadline
            let lingering = dir.join("agy-lingering");
            fs::write(&lingering, "#!/bin/sh\nsleep 30 &\necho 'usage: agy'\n").unwrap();
            fs::set_permissions(&lingering, fs::Permissions::from_mode(0o755)).unwrap();
            let asked = std::time::Instant::now();
            assert!(!agy_supports_disable_slash_commands(&lingering.to_string_lossy()));
            assert!(asked.elapsed() < std::time::Duration::from_secs(15));
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

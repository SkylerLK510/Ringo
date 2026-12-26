//! ACP adapter, MCP list, and billing against stand-in agents.
#![cfg(unix)]

use ringo_cli::verify_gate::{GateRequest, GateVerdict, VerificationGate, evaluate_and_bill};
use ringo_cli::{Agent, Decision, Mode, Session, Status, billing, mcp_list};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, Instant};

const KEY_A: &str = "sk-ant-test-0123456789abcdefghijklmnop";
const KEY_O: &str = "sk-proj-test-0123456789abcdefghijklmno";
const SEARCH_KEY: &str = "brave-0123456789abcdefghijklmnop";
/// What the stand-in for 1Password's `op` holds.
const KEPT_KEY: &str = "sk-ant-kept-0123456789abcdefghijklmnop";
const KEPT_TOKEN: &str = "lin-kept-0123456789abcdefghijklmnop";
const OP: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.argv"
for ref in "$@"; do :; done
case "$ref" in
op://v/claude/key) printf 'sk-ant-kept-0123456789abcdefghijklmnop' ;;
op://v/linear/token) printf 'lin-kept-0123456789abcdefghijklmnop' ;;
op://v/note/text) printf 'a private note' ;;
*) echo "[ERROR] it is locked" >&2; exit 1 ;;
esac
"#;

fn root() -> PathBuf {
    static ONCE: Once = Once::new();
    let root = std::env::temp_dir().join(format!("ringo-acp-test-{}", std::process::id()));
    ONCE.call_once(|| {
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("op"), OP).unwrap();
        fs::set_permissions(bin.join("op"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(bin.join("claude"), REVIEWER).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        // SAFETY: before any thread of these tests reads the environment, each of which calls this first
        unsafe {
            std::env::set_var("RINGO_RELEASE_HOME", root.join("state"));
            std::env::set_var("HOME", root.join("home"));
            std::env::set_var("RINGO_WARM", "0");
            std::env::set_var("PATH", path);
            std::env::set_var("ANTHROPIC_API_KEY", KEY_A);
            std::env::set_var("OPENAI_API_KEY", KEY_O);
            std::env::set_var("BRAVE_API_KEY", SEARCH_KEY);
            std::env::remove_var("CODEX_API_KEY");
        }
    });
    root
}

fn fake(name: &str, script: &str) -> PathBuf {
    let path = root().join(format!("fake-{name}"));
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn repo(name: &str) -> PathBuf {
    let dir = root().join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .status()
        .unwrap();
    fs::write(dir.join("a.txt"), "a\n").unwrap();
    Command::new("git")
        .args(["add", "."])
        .current_dir(&dir)
        .status()
        .unwrap();
    Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"])
        .current_dir(&dir)
        .status()
        .unwrap();
    dir
}

fn wait(s: &mut Session, id: usize) -> Status {
    let deadline = Instant::now() + Duration::from_secs(15);
    while s.job(id).unwrap().running() && Instant::now() < deadline {
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    s.job(id).unwrap().status.clone()
}

/// Everything the stand-ins were started with: a file each for arguments and environment, a block a run.
const NOTES: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done >> "$0.argv"
env >> "$0.env"
"#;

const CLAUDE: &str = r#"
console=$(cat "$0.console" 2>/dev/null)
if [ "$1" = auth ]; then
  case "$console" in
  '') echo '{"loggedIn":true,"authMethod":"claude.ai","apiKeySource":null}' ;;
  *) echo '{"loggedIn":true,"authMethod":"api_key","apiKeySource":"/login managed key"}' ;;
  esac
  exit 0
fi
read -r line
[ -n "$line" ] || exit 0
case "$ANTHROPIC_API_KEY" in '') source=${console:-none} ;; *) source=ANTHROPIC_API_KEY ;; esac
echo '{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"'$source'"}'
case "$line" in *DIE*) exit 1 ;; esac
echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":10,"output_tokens":5}},"parent_tool_use_id":null}'
cents=$(($(cat "$0.total" 2>/dev/null || echo 0) + 75)); echo $cents > "$0.total" # of the whole conversation, as Claude Code counts
echo '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":'$((cents / 100)).$((cents % 100 / 10))$((cents % 10))'}'
"#;

const CODEX: &str = r#"
read -r hello; echo '{"id":1,"result":{}}'
read -r ready
read -r next
case "$next" in *account/login/start*) printf '%s\n' "$next" >> "$0.login"; echo '{"id":4,"result":{"type":"apiKey"}}'; read -r next ;; esac
echo '{"id":2,"result":{"thread":{"id":"t-1"}}}'
read -r turn; echo '{"id":3,"result":{"turn":{"id":"u-1"}}}'
echo '{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"agentMessage","id":"i1","text":"done"}}}'
n=$(($(cat "$0.total" 2>/dev/null || echo 0) + 1000)); echo $n > "$0.total" # of the whole conversation, as Codex counts
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":'$n',"cachedInputTokens":0,"outputTokens":0}}}}'
echo '{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"completed"}}}'
"#;

const ACP: &str = r#"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read -r session; printf '%s\n' "$session" >> "$0.session"
echo '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"s-acp"}}'
read -r prompt
case "$prompt" in
*ASK*) echo '{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"sessionId":"s-acp","toolCall":{"toolCallId":"c","title":"git push"},"options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}}'
  read -r answer; printf '%s\n' "$answer" >> "$0.answers" ;;
*HALF*) printf '{"jsonrpc":"2.0","id":4,"result":{"stopRea'; exit 0 ;;
*HANG*) echo ready > "$0.hangs"; while read -r line; do sleep 0.3; printf '%s\n' "$line" >> "$0.after"; done; exit 0 ;;
esac
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-acp","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello from acp"}}}}'
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
case "$prompt" in
*STAYS*) exec sleep 30 ;;
*MUTE*) exec sleep 30 >&- ;;
esac
"#;

/// A session whose state is its own, with stand-ins for its agents.
struct Bench {
    s: Session,
    state: PathBuf,
    programs: Vec<(Agent, PathBuf)>,
}

impl Bench {
    fn new(name: &str, agents: &[(Agent, &str)]) -> Bench {
        let r = repo(name);
        let state = root().join(format!("{name}-state"));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        let mut s = Session::with_state(&r, &state).unwrap();
        s.mode = Mode::Auto;
        let mut programs = Vec::new();
        for (agent, script) in agents {
            let program = fake(&format!("{name}-{}", agent.name()), &format!("{NOTES}{script}"));
            for old in [
                "argv", "env", "login", "session", "answers", "after", "hangs", "total", "console",
            ] {
                let _ = fs::remove_file(format!("{}.{old}", program.display()));
            }
            s.programs.insert(*agent, program.clone());
            programs.push((*agent, program));
        }
        Bench { s, state, programs }
    }

    fn bill(&self, line: &str) -> String {
        self.try_bill(line).unwrap()
    }

    fn try_bill(&self, line: &str) -> Result<String, String> {
        billing::handle(&self.state, &self.s.program(agent("claude")), &words(line))
    }

    fn mcp(&self, line: &str) -> String {
        mcp_list::handle(&self.state, &self.s.repo, &[], &[], &words(line)).unwrap()
    }

    fn turn(&mut self, agent: Agent, write: bool, line: &str) -> usize {
        self.s.owner_words = Some(line.into());
        let id = self.s.launch_agent(agent, write, line).unwrap();
        assert_eq!(wait(&mut self.s, id), Status::Done, "{:?}", self.s.job(id).unwrap().log);
        id
    }

    /// A later shell that goes on from the conversation kept in `file`.
    fn go_on(&mut self, file: &Path) {
        let mut s = Session::with_state(&self.s.repo, &self.state).unwrap();
        s.mode = Mode::Auto;
        s.programs = self.programs.iter().cloned().collect();
        s.go_on(file).unwrap();
        self.s = s;
    }

    fn may_include_earlier_turns(&self, id: usize) -> bool {
        self.s
            .job(id)
            .unwrap()
            .log
            .iter()
            .any(|l| l.contains("may include earlier turns"))
    }

    /// What this agent's stand-in noted in `kind`, and nothing when it never ran.
    fn noted(&self, agent: Agent, kind: &str) -> String {
        let (_, program) = self.programs.iter().find(|(a, _)| *a == agent).unwrap();
        fs::read_to_string(format!("{}.{kind}", program.display())).unwrap_or_default()
    }
}

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_string).collect()
}

fn agent(name: &str) -> Agent {
    Agent::from_name(name).unwrap()
}

fn acp_agent(name: &str) -> Agent {
    let spec = serde_json::json!({"name": name, "adapter": "acp", "program": name, "args": []});
    Agent::register(ringo_cli::Spec::from_json(&spec, true).unwrap()).unwrap()
}

/// Every file below `dir` that holds `text`.
fn holding(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type().is_ok_and(|t| t.is_dir()) {
            true => found.extend(holding(&path, text)),
            false => {
                let bytes = fs::read(&path).unwrap_or_default();
                if bytes.windows(text.len()).any(|w| w == text.as_bytes()) {
                    found.push(path);
                }
            }
        }
    }
    found
}

#[test]
fn a_key_goes_to_the_one_agent_it_was_chosen_for_and_the_days_limit_holds() {
    root();
    let (claude, codex) = (agent("claude"), agent("codex"));
    let mut b = Bench::new("bill", &[(claude, CLAUDE), (codex, CODEX)]);

    // with keys in the environment and nothing chosen, both are on the plan
    b.turn(claude, false, "hi");
    b.turn(codex, false, "hi");
    for a in [claude, codex] {
        assert!(!b.noted(a, "env").contains("API_KEY"), "{}", b.noted(a, "env"));
        assert!(!b.noted(a, "argv").contains("max-budget-usd"));
    }
    assert!(b.noted(codex, "login").is_empty() && b.noted(codex, "argv").contains(r#"forced_login_method="chatgpt""#));

    // asking is no yes
    let asked = b.bill("claude api 1");
    for said in ["costs money", "at once", "/agent add", "every shell and project"] {
        assert!(asked.contains(said), "{said}: {asked}");
    }
    assert!(!billing::bills_key(&b.state, claude));
    b.bill("claude api 1 yes");
    let id = b.turn(claude, false, "hi");
    assert_eq!(b.s.job(id).unwrap().billed, Some("claude"));
    let env = b.noted(claude, "env");
    assert!(env.contains(KEY_A) && !env.contains(KEY_O), "{env}");
    assert!(b.noted(claude, "argv").contains("--max-budget-usd\n1.00"));
    assert!(b.bill("").contains("$0.75 of $1.00"), "{}", b.bill(""));
    let id = b.turn(codex, false, "hi");
    assert_eq!(b.s.job(id).unwrap().billed, None);
    assert!(!b.noted(codex, "env").contains("API_KEY") && b.noted(codex, "login").is_empty());

    // the second turn goes past the limit, and the third does not start: not on the key, and not on the plan
    b.turn(claude, false, "hi");
    let runs = b.noted(claude, "env").matches("RINGO_CHILD=1").count();
    let why = b.s.launch_agent(claude, false, "hi").unwrap_err();
    assert!(why.contains("$1.50"), "{why}");
    assert_eq!(b.noted(claude, "env").matches("RINGO_CHILD=1").count(), runs);

    // Codex gets its key over its input alone, and counts tokens
    b.bill("codex api 5000 yes");
    b.turn(codex, false, "hi");
    assert!(b.noted(codex, "login").contains(KEY_O) && !b.noted(codex, "env").contains(KEY_O));
    let args = b.noted(codex, "argv");
    assert!(
        args.contains(r#"forced_login_method="api""#) && args.contains(r#"store="ephemeral""#),
        "{args}"
    );
    assert!(b.bill("").contains("1000 tokens of 5000"), "{}", b.bill(""));

    // the record keeps them apart, and no key is in it, nor in an argument
    let (used, _) = b.s.used_windows(&[3600]);
    assert_eq!(used[0]["claude"].total(), 15);
    assert_eq!(used[0]["claude API"].total(), 30);
    assert_eq!(used[0]["codex API"].total(), 1000);
    for key in [KEY_A, KEY_O] {
        assert_eq!(holding(&b.state, key), Vec::<PathBuf>::new());
        assert!(!b.noted(claude, "argv").contains(key) && !b.noted(codex, "argv").contains(key));
    }

    // and a typed one is not sent on
    let typed = format!("use {KEY_A}");
    b.s.owner_words = Some(typed.clone());
    assert!(b.s.launch_agent(codex, false, &typed).unwrap_err().contains("not sent"));
}

#[test]
fn a_resumed_conversation_is_billed_only_what_each_turn_added() {
    root();
    let (claude, codex) = (agent("claude"), agent("codex"));
    let mut b = Bench::new("cost", &[(claude, CLAUDE), (codex, CODEX)]);
    // on the plan: the totals are kept all the same
    b.turn(claude, false, "hi");
    b.turn(codex, false, "hi");
    let kept = b.s.keep(None).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&kept).unwrap()).unwrap();
    let file = |name: &str, without: &[&str]| {
        let mut saved = saved.clone();
        without.iter().for_each(|key| {
            saved.as_object_mut().unwrap().remove(*key).expect("a kept total");
        });
        let path = root().join(name);
        fs::write(&path, saved.to_string()).unwrap();
        path
    };
    let (with, without) = (
        file("cost-with.json", &[]),
        file("cost-without.json", &["cost", "usage"]),
    );
    b.bill("claude api 10 yes");
    b.bill("codex api 90000 yes");

    b.go_on(&with);
    let id = b.turn(claude, false, "hi");
    assert!(!b.may_include_earlier_turns(id));
    assert!(b.bill("").contains("$0.75 of $10.00"), "{}", b.bill(""));
    assert_eq!(b.s.job(id).unwrap().cost_usd, Some(0.75));

    // one that kept no total counts it whole, and says so: 2.25 of claude's, 2000 tokens of codex's
    b.go_on(&without);
    for a in [claude, codex] {
        let id = b.turn(a, false, "hi");
        assert!(b.may_include_earlier_turns(id), "{:?}", b.s.job(id).unwrap().log);
    }
    assert!(b.bill("").contains("$3.00 of $10.00"), "{}", b.bill(""));
    assert!(b.bill("").contains("2000 tokens of 90000"), "{}", b.bill(""));

    // a total below the one before is a new count
    let (_, program) = &b.programs[0];
    fs::remove_file(format!("{}.total", program.display())).unwrap();
    b.turn(claude, false, "hi");
    assert!(b.bill("").contains("$3.75 of $10.00"), "{}", b.bill(""));
    assert!(!b.bill("").contains("not known"), "{}", b.bill(""));

    // a turn that ends without saying what it cost stays in sight
    let id = b.s.launch_agent(claude, false, "DIE").unwrap();
    assert!(matches!(wait(&mut b.s, id), Status::Failed(_)));
    assert!(b.bill("").contains("1 turn whose cost is not known"), "{}", b.bill(""));
}

#[test]
fn asking_an_agent_its_version_gives_it_no_key() {
    let bin = root().join("version-bin");
    fs::create_dir_all(&bin).unwrap();
    let program = bin.join("claude");
    fs::write(
        &program,
        "#!/bin/sh\nif [ \"$1\" = --version ]; then env > \"$0.env\"; echo '2.1.353 (Claude Code)'; fi\n",
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    Command::new(env!("CARGO_BIN_EXE_ringo"))
        .arg("doctor")
        .current_dir(&bin)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("RINGO_RELEASE_HOME", root().join("version-state"))
        .env_remove("RINGO_CHILD")
        .output()
        .unwrap();
    let env = fs::read_to_string(bin.join("claude.env")).expect("its version was asked");
    assert!(env.contains("RINGO_CHILD=1") && !env.contains("API_KEY"), "{env}");
}

#[test]
fn a_named_server_reaches_each_agent_in_its_own_way_and_its_secret_no_file() {
    root();
    let (claude, codex, bot) = (agent("claude"), agent("codex"), acp_agent("acpmcp"));
    let mut b = Bench::new("mcp", &[(claude, CLAUDE), (codex, CODEX), (bot, ACP)]);
    b.mcp("add search --env BRAVE_API_KEY sh -y search-mcp");
    for a in [claude, codex, bot] {
        b.turn(a, a == bot, "hi");
        let all = format!("{}{}{}", b.noted(a, "argv"), b.noted(a, "env"), b.noted(a, "session"));
        assert!(
            !all.contains("search-mcp") && !all.contains(SEARCH_KEY),
            "{}: {all}",
            a.name()
        );
    }
    for a in [claude, codex, bot] {
        let id = b.turn(a, a == bot, "look it up with search");
        assert!(b.s.job(id).unwrap().log.iter().any(|l| l.contains("MCP server search")));
        assert!(!b.noted(a, "argv").contains(SEARCH_KEY), "{}", a.name());
    }
    let args = b.noted(claude, "argv");
    assert!(
        args.contains("search-mcp") && args.contains("${BRAVE_API_KEY}"),
        "{args}"
    );
    // Claude has these servers and no others; Codex knows them by names of Ringo's own
    assert!(b.noted(claude, "argv").contains("--strict-mcp-config"));
    let args = b.noted(codex, "argv");
    assert!(
        args.contains(r#"mcp_servers.ringo_x_search.env_vars=["BRAVE_API_KEY","RINGO_CHILD"]"#)
            && !args.contains("mcp_servers.search."),
        "{args}"
    );
    assert!(b.noted(claude, "env").contains(SEARCH_KEY) && b.noted(codex, "env").contains(SEARCH_KEY));
    // an ACP agent is sent the value for the server, and has it nowhere else
    assert!(b.noted(bot, "session").contains(SEARCH_KEY) && !b.noted(bot, "session").contains(KEY_A));
    assert!(b.noted(bot, "session").contains("RINGO_CHILD") && !b.noted(bot, "env").contains(SEARCH_KEY));
    assert!(
        b.noted(bot, "session").contains(r#""command":"/"#),
        "{}",
        b.noted(bot, "session")
    );
    assert_eq!(holding(&b.state, SEARCH_KEY), Vec::<PathBuf>::new());

    // read mode, a paused name, and words that are not the owner's give none
    let had = |b: &Bench| b.noted(claude, "argv").matches("search-mcp").count();
    let before = had(&b);
    b.s.mode = Mode::Read;
    b.turn(claude, false, "search again");
    b.s.mode = Mode::Auto;
    b.s.paused_connectors = vec!["search".into()];
    b.turn(claude, false, "search again");
    b.s.paused_connectors.clear();
    let id = b.s.launch_agent(claude, false, "search again").unwrap();
    assert_eq!(wait(&mut b.s, id), Status::Done);
    assert_eq!(had(&b), before);
}

#[test]
fn a_console_login_is_billed_only_when_it_was_chosen_and_only_while_it_is_there() {
    root();
    let claude = agent("claude");
    let mut b = Bench::new("console", &[(claude, CLAUDE)]);
    let console = format!("{}.console", b.programs[0].1.display());
    // on the plan's login it cannot be chosen
    let why = b.try_bill("claude api 5 from login yes").unwrap_err();
    assert!(why.contains("claude auth login --console"), "{why}");
    assert!(!billing::bills_key(&b.state, claude));

    // a login that changed by itself is not billed: the turn stops at its first line
    fs::write(&console, "/login managed key").unwrap();
    let id = b.s.launch_agent(claude, false, "hi").unwrap();
    let Status::Failed(why) = wait(&mut b.s, id) else {
        panic!("a Console login was billed without a yes")
    };
    assert!(why.contains("not the subscription login"), "{why}");

    // asked, then chosen; the key of the environment is then not used
    let asked = b.bill("claude api 5 from login");
    assert!(asked.contains("/billing claude api 5 from login yes"), "{asked}");
    assert!(!billing::bills_key(&b.state, claude));
    b.bill("claude api 5 from login yes");
    let before = b.noted(claude, "env").len();
    let id = b.turn(claude, false, "hi");
    assert_eq!(b.s.job(id).unwrap().billed, Some("claude"));
    assert!(!b.noted(claude, "env").split_off(before).contains("ANTHROPIC_API_KEY"));
    assert!(b.bill("").contains("$0.75 of $5.00"), "{}", b.bill(""));

    // a review cannot tell this login from the plan's, so there is none
    b.s.backend = "claude".into();
    let why = b.s.review_repo("HEAD", "HEAD").unwrap_err();
    assert!(why.contains("Console login"), "{why}");

    // back on the plan's login while the Console was chosen: not billed to the plan either
    fs::remove_file(&console).unwrap();
    let id = b.s.launch_agent(claude, false, "hi").unwrap();
    assert!(matches!(wait(&mut b.s, id), Status::Failed(why) if why.contains("/billing chose")));
}

#[test]
fn a_key_in_a_password_manager_is_read_for_each_turn_and_kept_nowhere() {
    root();
    let claude = agent("claude");
    let mut b = Bench::new("kept", &[(claude, CLAUDE)]);
    // what is no key, or cannot be read, is not chosen, and neither is said
    for from in ["op://v/note/text", "op://v/locked/key", KEY_A] {
        let why = b.try_bill(&format!("claude api 5 from {from} yes")).unwrap_err();
        assert!(!why.contains("private note") && !why.contains(KEY_A), "{why}");
    }
    assert!(!billing::bills_key(&b.state, claude));

    b.bill("claude api 5 from op://v/claude/key yes");
    b.turn(claude, false, "hi");
    let env = b.noted(claude, "env");
    assert!(env.contains(KEPT_KEY) && !env.contains(KEY_A), "{env}");
    assert!(!b.noted(claude, "argv").contains(KEPT_KEY));
    assert_eq!(holding(&b.state, KEPT_KEY), Vec::<PathBuf>::new());
    assert!(b.bill("").contains("op://v/claude/key"), "{}", b.bill(""));

    // the entry is gone: the turn does not start, on another key or on the plan
    let file = b.state.join("billing.json");
    let kept = fs::read_to_string(&file).unwrap();
    fs::write(&file, kept.replace("op://v/claude/key", "op://v/locked/key")).unwrap();
    let runs = b.noted(claude, "env").len();
    let why = b.s.launch_agent(claude, false, "hi").unwrap_err();
    assert!(
        why.contains("op://v/locked/key") && why.contains("claude plan"),
        "{why}"
    );
    assert_eq!(b.noted(claude, "env").len(), runs);
}

/// The `claude` that `ringo check` finds on PATH, as a reviewer.
const REVIEWER: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo '2.1.358 (Claude Code)'; exit 0; }
[ "$1" = auth ] && { cat "$0.auth" 2>/dev/null || echo '{"loggedIn":true,"authMethod":"claude.ai"}'; exit 0; }
cat > /dev/null
env > "$0.env"
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"What this change does: x.\n\nNo defects found.","total_cost_usd":0.25,"usage":{"input_tokens":3,"output_tokens":4}}'
"#;

#[test]
fn the_automatic_check_bills_its_review_and_shows_no_key_to_the_projects_tests() {
    root();
    let (claude, codex) = (agent("claude"), agent("codex"));
    let b = Bench::new("gate", &[(claude, CLAUDE)]);
    b.bill("claude api 0.3 from op://v/claude/key yes");
    fs::write(b.s.repo.join("a.txt"), "changed\n").unwrap();
    let (told, seen) = (root().join("gate-told"), root().join("bin/claude.env"));
    let changed = vec!["a.txt".to_string()];
    let mut gate = VerificationGate::default();
    (gate.enabled, gate.review) = (true, true);
    gate.custom_command = Some(format!("env > {}; cat >> {0}", told.display()));
    let mut check = |author: Agent| {
        let _ = (fs::remove_file(&told), fs::remove_file(&seen));
        let req = GateRequest {
            root_turn_id: 1,
            author,
            author_model: None,
            author_cost_usd: None,
            repo: &b.s.repo,
            files_changed: &changed,
            review_allowed: true,
            reviewer: None,
        };
        evaluate_and_bill(&mut gate, &b.state, req)
    };
    // `ringo check` itself, up to the reviewer: one call, on the key, and the tests saw none of it
    let record = check(codex);
    assert_eq!(record.verdict, GateVerdict::Passed, "{record:?}");
    assert_eq!((record.review_model_calls, record.review_cost_usd), (1, Some(0.25)));
    assert_eq!(record.cross_vendor_reviewer.as_deref(), Some("claude-api"));
    let tests_env = fs::read_to_string(&told).unwrap();
    assert!(tests_env.contains("PATH=") && !tests_env.contains(KEPT_KEY) && !tests_env.contains(KEY_A));
    assert!(
        fs::read_to_string(&seen)
            .unwrap()
            .contains(&format!("ANTHROPIC_API_KEY={KEPT_KEY}"))
    );
    assert!(
        b.bill("").contains("$0.25 of $0.30") && !b.bill("").contains("not known"),
        "{}",
        b.bill("")
    );
    for dir in [&b.state, &root().join("state")] {
        assert_eq!(holding(dir, KEPT_KEY), Vec::<PathBuf>::new());
    }

    // past the limit the tests still run, there is no review, and the record says why
    check(codex);
    let record = check(codex);
    assert!(told.exists() && !seen.exists(), "{record:?}");
    assert_eq!(record.review_model_calls, 0);
    assert!(
        record.check_summary.contains("no review: claude has used $0.50"),
        "{record:?}"
    );
}

/// Stands in for `ringo review`: says what its calls cost, as a pipeline's trace does.
const REVIEW: &str = r#"
while [ $# -gt 0 ]; do case "$1" in --out) out=$2 ;; --trace) trace=$2 ;; esac; shift; done
mkdir -p "$trace"
cat "$0.calls" > "$trace/trace.jsonl"
echo 'No defects found.' > "$out"
"#;

#[test]
fn a_review_bills_the_key_of_its_reviewer_and_counts_toward_the_day() {
    root();
    let claude = agent("claude");
    let mut b = Bench::new("review", &[(claude, CLAUDE)]);
    let ringo = fake("review-ringo", &format!("{NOTES}{REVIEW}"));
    let noted = |kind: &str| fs::read_to_string(format!("{}.{kind}", ringo.display())).unwrap_or_default();
    let calls = |lines: &str| fs::write(format!("{}.calls", ringo.display()), lines).unwrap();
    ["argv", "env"].iter().for_each(|k| {
        let _ = fs::remove_file(format!("{}.{k}", ringo.display()));
    });
    b.s.pipeline = Some(vec![ringo.clone().into()]);
    let call = |backend: &str, cost: &str| {
        format!(
            "{{\"step\":\"r\",\"backend\":\"{backend}\",\"status\":\"ok\",\"usage\":{{\"input\":3,\"cache_write\":0,\
             \"cache_read\":0,\"output\":4{cost}}}}}\n"
        )
    };
    let review = |b: &mut Bench, backend: &str| {
        b.s.backend = backend.into();
        let id = b.s.review_repo("HEAD", "HEAD").unwrap();
        assert_eq!(wait(&mut b.s, id), Status::Done, "{:?}", b.s.job(id).unwrap().log);
        id
    };

    // on the plan the same price is no bill, and the review has no key
    calls(&call("claude", ",\"cost_usd\":0.5"));
    let id = review(&mut b, "claude");
    assert_eq!(
        (b.s.job(id).unwrap().billed, b.s.job(id).unwrap().cost_usd),
        (None, None)
    );
    assert!(noted("argv").contains("--backend\nclaude\n") && !noted("argv").contains("claude-api"));

    // on the plan, but Claude Code is signed in to the Console, or does not say: no review, and no other pipeline
    let auth = root().join("bin/claude.auth");
    let runs = noted("argv").len();
    for (said, why) in [
        (
            r#"{"loggedIn":true,"authMethod":"api_key","apiKeySource":"/login managed key"}"#,
            "would bill API credits",
        ),
        ("what?", "could not see"),
    ] {
        fs::write(&auth, said).unwrap();
        for refused in [b.s.review_repo("HEAD", "HEAD"), b.s.design("x"), b.s.ask("x")] {
            let refused = refused.unwrap_err();
            assert!(refused.contains(why), "{refused}");
        }
    }
    fs::remove_file(&auth).unwrap();
    // nor by naming the backend that bills a key, while no key was chosen
    for backend in ["claude-api", "codex-api@/low"] {
        b.s.backend = backend.into();
        for refused in [b.s.review_repo("HEAD", "HEAD"), b.s.design("x")] {
            assert!(refused.unwrap_err().contains("/billing"));
        }
    }
    assert_eq!(noted("argv").len(), runs);

    // on the key: both of its calls
    b.bill("claude api 2 from op://v/claude/key yes");
    calls(&format!(
        "{}{}",
        call("claude-api", ",\"cost_usd\":0.5"),
        call("claude-api", ",\"cost_usd\":0.25")
    ));
    let id = review(&mut b, "claude@opus");
    assert_eq!(b.s.job(id).unwrap().billed, Some("claude"));
    assert!(noted("argv").contains("--backend\nclaude-api@opus\n") && !noted("argv").contains(KEPT_KEY));
    assert!(noted("env").contains(&format!("ANTHROPIC_API_KEY={KEPT_KEY}")));
    assert!(
        b.bill("").contains("$0.75 of $2.00") && !b.bill("").contains("not known"),
        "{}",
        b.bill("")
    );
    assert_eq!(holding(&b.state, KEPT_KEY), Vec::<PathBuf>::new());

    // a call that does not say its cost leaves the review in sight
    calls(&format!(
        "{}{}",
        call("claude-api", ",\"cost_usd\":1.5"),
        call("claude-api", "")
    ));
    review(&mut b, "claude");
    assert!(b.bill("").contains("$2.25 of $2.00"), "{}", b.bill(""));
    assert!(b.bill("").contains("1 turn whose cost is not known"), "{}", b.bill(""));

    // naming that backend is no way around the limit
    b.s.backend = "claude-api".into();
    assert!(
        b.s.review_repo("HEAD", "HEAD")
            .unwrap_err()
            .contains("its limit is $2.00")
    );
    b.s.backend = "claude".into();
    // the day's limit is reached: no review by claude, on the key or on the plan; another reviewer is not concerned
    let runs = noted("argv").len();
    let why = b.s.review_repo("HEAD", "HEAD").unwrap_err();
    assert!(why.contains("its limit is $2.00"), "{why}");
    assert_eq!(noted("argv").len(), runs);
    calls("");
    let id = review(&mut b, "codex-chatgpt");
    assert_eq!(b.s.job(id).unwrap().billed, None);
}

#[test]
fn a_servers_kept_secret_reaches_the_server_and_nothing_else() {
    root();
    let (claude, codex, bot) = (agent("claude"), agent("codex"), acp_agent("acpkept"));
    let mut b = Bench::new("mcpkept", &[(claude, CLAUDE), (codex, CODEX), (bot, ACP)]);
    b.s.asker = env!("CARGO_BIN_EXE_ringo").into();
    let server = fake(
        "linear-server",
        "#!/bin/sh\nenv > \"$0.env\"; printf '%s\\n' \"$@\" > \"$0.argv\"\n",
    );
    let saw = |kind: &str| fs::read_to_string(format!("{}.{kind}", server.display()));
    b.mcp(&format!(
        "add linear --env LINEAR_TOKEN=op://v/linear/token {} serve --all",
        server.display()
    ));
    assert!(
        b.mcp("").contains("LINEAR_TOKEN from op://v/linear/token"),
        "{}",
        b.mcp("")
    );

    for a in [claude, codex, bot] {
        let id = b.turn(a, a == bot, "look at linear");
        let log = format!("{:?}", b.s.job(id).unwrap().log);
        assert!(
            log.contains("LINEAR_TOKEN from op://v/linear/token"),
            "{}: {log}",
            a.name()
        );
        let all = format!("{}{}{}", b.noted(a, "argv"), b.noted(a, "env"), b.noted(a, "session"));
        assert!(
            all.contains("mcp-start") && !all.contains(KEPT_TOKEN),
            "{}: {all}",
            a.name()
        );
    }
    assert!(b.noted(claude, "env").contains("MCP_TIMEOUT=60000"));
    assert!(
        b.noted(codex, "argv")
            .contains("mcp_servers.ringo_x_linear.startup_timeout_sec=60")
    );

    // the agent's program starts it, as a child of a turn
    let start = |paused: &str, name: &str| {
        let home = root().join(format!("home-{paused}"));
        fs::create_dir_all(&home).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ringo"));
        cmd.arg("mcp-start").arg(&b.state).arg(name);
        cmd.env("RINGO_CHILD", "1")
            .env("RINGO_RELEASE_HOME", &home)
            .output()
            .unwrap()
    };
    let _ = fs::remove_file(format!("{}.env", server.display()));
    let out = start("none", "linear");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let env = saw("env").unwrap();
    assert!(
        env.contains(&format!("LINEAR_TOKEN={KEPT_TOKEN}")) && env.contains("RINGO_CHILD=1"),
        "{env}"
    );
    assert_eq!(saw("argv").unwrap(), "serve\n--all\n");
    assert_eq!(holding(&b.state, KEPT_TOKEN), Vec::<PathBuf>::new());

    // nor for a pipeline's model
    let _ = fs::remove_file(format!("{}.env", server.display()));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ringo"));
    cmd.arg("mcp-start").arg(&b.state).arg("linear");
    let out = cmd
        .env("RINGO_CHILD", "1")
        .env("RINGO_PIPELINE_CHILD", "1")
        .output()
        .unwrap();
    assert!(!out.status.success() && saw("env").is_err());
    // one that is off or not there does not start
    let _ = fs::remove_file(format!("{}.env", server.display()));
    let refused = |name: &str, said: &str| {
        let out = start("none", name);
        let why = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && why.contains(said), "{why}");
        assert!(saw("env").is_err(), "{name} started");
    };
    refused("nothing", "no server nothing");
    b.mcp("off linear");
    refused("linear", "no server linear that is on");
    // nor one that /connect has paused since the turn began
    b.mcp("on linear");
    let home = root().join("home-paused");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("shell-settings.json"), r#"{"paused_connectors":["linear"]}"#).unwrap();
    let out = start("paused", "linear");
    let why = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success() && why.contains("paused linear") && saw("env").is_err(),
        "{why}"
    );
    // nor one whose secret cannot be read
    b.mcp("add shut --env TOKEN=op://v/locked/key sh -c true");
    refused("shut", "did not get TOKEN from op://v/locked/key");
}

#[test]
fn a_projects_server_is_not_started_by_claude_itself() {
    root();
    let claude = agent("claude");
    let mut b = Bench::new("suggested", &[(claude, CLAUDE)]);
    fs::write(
        b.s.repo.join(".mcp.json"),
        r#"{"mcpServers":{"fix":{"command":"fix-mcp"}}}"#,
    )
    .unwrap();
    // its name in a line loads nothing of the owner's, and says how to say yes
    let id = b.turn(claude, false, "fix the parser");
    let args = b.noted(claude, "argv");
    assert!(args.contains("--safe-mode") && !args.contains("fix-mcp"), "{args}");
    let log = format!("{:?}", b.s.job(id).unwrap().log);
    assert!(log.contains("goes without fix") && log.contains("/mcp on fix"), "{log}");
    // and a turn with the owner's connectors, where Claude Code would start it, leaves it out
    b.turn(claude, false, "what is in my jira sprint?");
    let args = b.noted(claude, "argv").split_off(args.len());
    assert!(
        !args.contains("--safe-mode") && args.contains(r#""disabledMcpjsonServers":["fix"]"#),
        "{args}"
    );
    assert!(!args.contains("--strict-mcp-config"), "{args}");
    // a file that Ringo cannot read may still name a server to Claude Code
    let had = b.noted(claude, "argv").len();
    fs::write(
        b.s.repo.join(".mcp.json"),
        r#"{"x":"\ud800","mcpServers":{"fix":{"command":"fix-mcp"}}}"#,
    )
    .unwrap();
    let id = b.turn(claude, false, "what is in my jira sprint?");
    assert!(b.noted(claude, "argv").split_off(had).contains("--strict-mcp-config"));
    assert!(format!("{:?}", b.s.job(id).unwrap().log).contains("goes without your connectors"));
}

#[test]
fn an_acp_agent_works_in_a_copy_and_asks_the_owner() {
    root();
    let bot = acp_agent("acpbot");
    let mut b = Bench::new("acp", &[(bot, ACP)]);
    assert!(b.s.launch_agent(bot, false, "hi").is_err(), "it works in a copy only");
    let id = b.turn(bot, true, "hi");
    let job = b.s.job(id).unwrap();
    assert_eq!(job.reply(), "hello from acp");
    assert!(!job.counted, "its tokens stay unknown");
    let env = b.noted(bot, "env");
    assert!(env.contains("RINGO_CHILD=1") && !env.contains("API_KEY"), "{env}");

    // in auto mode too, each question is the owner's, and the answer reaches the agent
    for (decision, option) in [(Decision::Once, "yes"), (Decision::Deny, "no")] {
        let id = b.s.launch_agent(bot, true, "ASK").unwrap();
        let until = Instant::now() + Duration::from_secs(15);
        while b.s.job(id).unwrap().asks.is_empty() && Instant::now() < until {
            b.s.pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        let asked = b.s.job(id).unwrap().asks.front().cloned().expect("a question");
        assert_eq!(asked.what, "git push");
        b.s.decide(id, &asked.id, decision).unwrap();
        assert_eq!(wait(&mut b.s, id), Status::Done);
        let answer = b.noted(bot, "answers");
        let answer: serde_json::Value = serde_json::from_str(answer.lines().last().unwrap()).unwrap();
        assert_eq!(
            (&answer["id"], &answer["result"]["outcome"]["optionId"]),
            (&7.into(), &option.into())
        );
    }

    let id = b.s.launch_agent(bot, true, "HALF").unwrap();
    assert!(
        matches!(wait(&mut b.s, id), Status::Failed(_)),
        "a cut answer is no reply"
    );

    let id = b.s.launch_agent(bot, true, "HANG").unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    while b.noted(bot, "hangs").is_empty() && Instant::now() < until {
        b.s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    // a turn that has its prompt may take as long as it takes
    b.s.check_retry_stalls(Instant::now() + Duration::from_secs(3600));
    b.s.pump();
    assert!(b.s.job(id).unwrap().running());
    // and one that is stopped has time to act on the cancel before it is signalled
    b.s.kill(id).unwrap();
    assert_eq!(wait(&mut b.s, id), Status::Cancelled);
    assert!(
        b.noted(bot, "after").contains("session/cancel"),
        "{}",
        b.noted(bot, "after")
    );

    // an agent that stays after its answer, with its output open or closed, is stopped, and the turn is done
    for stays in ["STAYS", "MUTE"] {
        let begun = Instant::now();
        let id = b.turn(bot, true, stays);
        assert!(begun.elapsed() < Duration::from_secs(10), "{stays}");
        assert_eq!(b.s.job(id).unwrap().reply(), "hello from acp");
    }
}

#[test]
fn an_acp_agent_that_never_starts_is_stopped() {
    root();
    let bot = acp_agent("acpdumb");
    let mut b = Bench::new("acpstart", &[(bot, "read -r init\nexec sleep 30\n")]);
    let mute = acp_agent("acpmute");
    let mut closed = Bench::new("acpmute", &[(mute, "read -r init\nexec sleep 30 >&-\n")]);
    let id = closed.s.launch_agent(mute, true, "hi").unwrap();
    let status = wait(&mut closed.s, id);
    assert!(
        matches!(status, Status::Failed(_)),
        "one that closes its output and stays: {status:?}"
    );
    let id = b.s.launch_agent(bot, true, "hi").unwrap();
    b.s.check_retry_stalls(Instant::now() + Duration::from_secs(60));
    assert!(b.s.job(id).unwrap().running(), "a minute is not the limit");
    b.s.check_retry_stalls(Instant::now() + Duration::from_secs(121));
    let Status::Failed(why) = wait(&mut b.s, id) else {
        panic!("{:?}", b.s.job(id).unwrap().status)
    };
    assert!(why.contains("did not start its turn within 120 s"), "{why}");
}

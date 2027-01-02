//! Ringo's own tools for a model at work in a folder: one tool, called with plain lines.
//!
//! A round trip costs a model its whole context again, so the unit here is a thought, not an operation: a script
//! looks, changes and proves in one call, and each answer brings what is usually asked next (the function around a
//! hit, who uses a symbol, the source a failure points at). Replies are bounded; whatever is left out is named by
//! the address that shows it. No model call is made here.
//!
//! `script` is the language, `code` finds symbols, `tree` lists and searches, `edit` changes text, `exec` runs
//! commands, `kept` those that outlive a call, `helper` hands tasks to other turns, `run` tells what came of both,
//! `gate` says which need the owner, `state` keeps what a conversation was shown, `view` words the answers, `mcp` serves it to other agents'
//! CLIs and `cli` is `ringo do`.

pub mod cage;
pub mod cli;
pub mod code;
pub mod edit;
pub mod exec;
pub mod gate;
pub mod helper;
pub mod kept;
mod keys;
pub mod local;
pub mod mcp;
pub(crate) mod os;
mod pdf;
mod run;
mod screen;
pub mod script;
pub mod sight;
mod state;
pub mod tree;
mod typing;
pub mod uses;
mod view;

use edit::Region;
use script::{Addr, Change, Step};
pub use state::forget;
use state::{State, Undo};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tree::{File, Found, Tree};

/// Starts the note under a command that failed in Ringo's sandbox.
pub(crate) const WALLED: &str = "note: the sandbox may have refused it something";
/// Bytes of one reply, about 7,000 tokens. A caller with a small window passes less. Lines asked for by name may take
/// it to 8/5 of this, which has to stay under what the agents take: past 50,000 characters Claude Code puts a reply in
/// a file and sends its path, and Codex cuts one at about 40 KB.
pub const DEFAULT_BUDGET: usize = 24 << 10;
const LEAST_SHARE: usize = 1200;
/// What a search is given before it is known what else wants room, and one that prints functions.
const SEARCH: (usize, usize) = (3000, 8000);
/// A command's output is mostly not worth a whole reply; past this its lines are named, not sent.
const LONGEST_OUTPUT: usize = 8 << 10;
/// An edit is shown to say where it landed; its writer knows the text.
const REPORT: usize = 4 << 10;

pub type Kept = dyn Fn(&str) -> Option<String> + Send + Sync;

pub struct Config {
    pub root: PathBuf,
    /// A private folder outside the workspace for saved output, undo copies and what was shown.
    pub state: PathBuf,
    /// Whether what one call showed is remembered on disk for the next process. Only when `state` belongs to one
    /// conversation: line numbers another conversation saw must not decide where this one's edit goes.
    pub resume: bool,
    pub write: bool,
    pub run: bool,
    /// Rules that need the owner's yes, which nothing here can ask for: what they name is refused.
    pub ask_rules: Vec<String>,
    /// When set, `run` takes only commands one of these rules allows (`Bash(cargo test:*)`).
    pub allow_rules: Option<Vec<String>>,
    /// Every call was put to the owner's shell before it came here (`gate`). With `access`, one that was allowed has a
    /// note that says so.
    pub asked: bool,
    /// Where the owner's shell writes what this turn may do now (`cage::Access`), read before each edit and command.
    /// Without it, a call that was put to the owner's shell is taken as allowed.
    pub access: Option<PathBuf>,
    /// Files outside `root` may be read by their full path, and changed when the call was put to the owner's shell.
    pub outside: bool,
    /// The program and arguments a command is started through: a sandbox of somebody else's.
    pub wrap: Vec<String>,
    /// Hold commands in Ringo's own sandbox (`cage`), as far as `access` lets them.
    pub sandbox: bool,
    /// Commands the owner lets run outside that sandbox without being asked.
    pub free_rules: Vec<String>,
    /// Told to the model with the steps: what commands may reach here.
    pub note: String,
    /// The agent has file tools and a shell of its own beside this one: it is told the core steps, and the others when
    /// it asks (`more`).
    pub beside: bool,
    /// Where to add a line about each call (`uses`), and the agent named in it.
    pub uses: Option<(PathBuf, String)>,
    /// How long a call waits for a command. One that takes longer is killed, or goes on in the background when there
    /// is a `keeper`.
    pub timeout: Duration,
    /// Ringo's own program, which keeps commands that outlive a call (`kept`). Without it none do.
    pub keeper: Option<PathBuf>,
    /// The process that kept commands are stopped with: Ringo's shell.
    pub owner: Option<u32>,
    /// The agents that can take a task from here (`agent TASK`), the one that asks first. Ringo's shell starts them.
    pub helpers: Vec<String>,
    pub budget: usize,
    /// Text kept elsewhere under a name the workspace does not have: `ev:…` handles and the session's record.
    pub kept: Option<Arc<Kept>>,
    /// Private socket served by `Session`'s `SecretBroker` for `run --secret NAME: COMMAND` (never holds a secret value).
    pub secret_socket: Option<PathBuf>,
    /// Whether the agent may suggest a turn at a set time (`schedule WHEN TEXT`), which Ringo's shell puts to the owner.
    pub schedules: bool,
    /// Paths no step may read, list or change.
    pub hidden: Option<Arc<tree::Hidden>>,
}

impl Config {
    pub fn offer(&self) -> mcp::Offer<'_> {
        mcp::Offer {
            write: self.write,
            run: self.run,
            keep: self.run && self.keeper.is_some(),
            leave: self.sandbox && self.asked,
            secret: self.run && self.asked && self.secret_socket.is_some(),
            schedule: self.asked && self.schedules,
            helpers: if self.keeper.is_some() { &self.helpers } else { &[] },
            beside: self.beside,
            note: &self.note,
        }
    }

    pub fn read_only(root: PathBuf, state: PathBuf) -> Self {
        Self {
            root,
            state,
            resume: false,
            write: false,
            run: false,
            ask_rules: Vec::new(),
            allow_rules: None,
            asked: false,
            access: None,
            outside: false,
            wrap: Vec::new(),
            sandbox: false,
            free_rules: Vec::new(),
            note: String::new(),
            beside: false,
            uses: None,
            timeout: Duration::from_secs(300),
            keeper: None,
            owner: None,
            helpers: Vec::new(),
            budget: DEFAULT_BUDGET,
            kept: None,
            secret_socket: None,
            schedules: false,
            hidden: None,
        }
    }
}

/// What a script did, for whoever shows or records the turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Read(PathBuf),
    Touched(PathBuf),
    Ran,
    /// A line for the owner's screen.
    Step(String),
}

#[derive(Debug, Default)]
pub struct Reply {
    pub text: String,
    pub events: Vec<Event>,
    /// Pictures a step showed, for a client that can pass them on.
    pub images: Vec<Image>,
    /// A step was refused, did not apply, or a command failed.
    pub failed: bool,
    /// The first word of each step that was refused or did not apply.
    pub refused: Vec<String>,
}

pub struct Image {
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} of {} bytes", self.mime, self.bytes.len())
    }
}

/// A file as a script's edits leave it, before anything is written.
struct Draft {
    /// The text on disk; `None` when there is no such file.
    before: Option<String>,
    after: Option<String>,
    /// What was done to its lines on the way.
    cuts: Vec<edit::Cut>,
    crlf: bool,
    /// The file whose permissions a moved one keeps.
    from: Option<String>,
}

type Recent = HashMap<(String, String), Vec<(usize, usize, u64)>>;
/// The files as a script found them: their text, and how many edits had been made by then.
type Bases = BTreeMap<String, (String, u64)>;

pub struct Workbench {
    cfg: Config,
    state: State,
    call: u64,
    /// This call's number among all of them, those of other processes too.
    id: u64,
    /// Lines shown by this process, by `(path, content hash)`: a long stretch is not sent twice within a few calls.
    recent: Recent,
    previous_failure: Option<[u8; 32]>,
    measuring: bool,
    /// Stretches answered with "unchanged": asked for again, they are sent.
    told: HashSet<(String, usize, usize)>,
    /// Whether the owner, or a rule of theirs, allowed this call (`gate::allow`).
    granted: bool,
    commands: run::Commands,
}

/// The first `max` characters of a line, or a few more when only those are left; what was cut is counted.
pub(crate) fn clip(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((at, _)) if line.len() > at + 16 => format!("{}…+{}", &line[..at], line[at..].chars().count()),
        _ => line.to_string(),
    }
}

impl Workbench {
    pub fn open(mut cfg: Config) -> Result<Self, String> {
        cfg.root = tree::canonical(&cfg.root).map_err(|e| format!("{}: {e}", cfg.root.display()))?;
        for rule in &mut cfg.ask_rules {
            if let Some((tool @ ("Edit" | "Write"), path)) = rule.split_once('(') {
                *rule = format!("{tool}({}", tree::spelled(Path::new(path)));
            }
        }
        let state = State::open(&cfg.state, cfg.resume)?;
        Ok(Self {
            cfg,
            state,
            call: 0,
            id: 0,
            recent: HashMap::new(),
            previous_failure: None,
            measuring: false,
            told: HashSet::new(),
            granted: false,
            commands: run::Commands::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.cfg.root
    }

    /// Whoever calls next has seen none of what was sent so far.
    fn new_reader(&mut self) {
        self.recent.clear();
        self.told.clear();
        self.previous_failure = None;
    }

    /// Runs a script. Reading steps each get a share of the reply; edits side by side are written together.
    pub fn call(&mut self, script: &str) -> Reply {
        let started = std::time::Instant::now();
        self.granted = self.cfg.asked && gate::take_yes(self.state.dir(), script);
        self.commands.new_call();
        let mut reply = self.answer(script);
        // Compare only adjacent calls in this reader. Persist neither content nor fingerprints. Taken before the news,
        // which is about other commands and says how long they took.
        let failure = (self.cfg.uses.is_some() && reply.failed && reply.images.is_empty()).then(|| {
            use sha2::{Digest, Sha256};
            let mut hash = Sha256::new();
            hash.update(script.len().to_le_bytes());
            hash.update(script.as_bytes());
            hash.update(reply.text.as_bytes());
            <[u8; 32]>::from(hash.finalize())
        });
        reply.text.push_str(&self.news());
        if let Some((path, agent)) = &self.cfg.uses {
            let repeated = failure.is_some() && self.previous_failure == failure;
            self.previous_failure = failure;
            uses::add(path, agent, script, &reply, started.elapsed(), repeated);
        }
        reply
    }

    fn answer(&mut self, script: &str) -> Reply {
        self.call += 1;
        let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        self.id = clock.map_or(0, |d| d.as_nanos() as u64).max(self.id + 1);
        let steps = script::parse(script);
        let mut reply = Reply::default();
        if steps.is_empty() {
            reply.text = mcp::describe(self.cfg.offer());
            return reply;
        }
        let root = self.cfg.root.clone();
        let hidden = self.cfg.hidden.clone();
        let mut tree = Tree::new(&root, hidden.as_deref());
        tree.outside = self.cfg.outside;
        // the tool sees no more than its commands do, and with the owner's yes what the call names as well: a link that
        // leads to something else was not shown to them
        if self.cfg.sandbox {
            let mut now = self.access().ok().flatten().unwrap_or_default();
            if self.granted {
                let named = gate::wants(&serde_json::Value::from(script), &root, Some(self.state.dir()));
                now.read
                    .extend(named.reads.into_iter().chain(named.writes).map(PathBuf::from));
            }
            tree.sight = Some(cage::seen(&root, &now));
        }
        // line numbers in this script were read before it ran, so nothing it shows itself can be what they mean
        let known = self.state.views();
        let mut bases = Bases::new();
        let mut broken = false;
        let mut needs = Vec::new();
        self.weigh(&tree, &steps, 0, &mut needs);
        // code asked for by name or lines is sent though it goes past the budget: asking again costs a whole round
        let exact = |t: &Addr| t.symbol.is_some() || t.lines.is_some();
        let most = if steps
            .iter()
            .any(|s| matches!(s, Step::Show(all) if all.iter().any(exact)))
        {
            needs
                .iter()
                .sum::<usize>()
                .clamp(self.cfg.budget, self.cfg.budget * 8 / 5)
        } else {
            self.cfg.budget
        };
        let mut unanswered: Vec<String> = Vec::new();
        let mut i = 0;
        while i < steps.len() {
            let left = most.saturating_sub(reply.text.len());
            let share = portion(&needs[i..], left).max(if left > 0 { LEAST_SHARE } else { LEAST_SHARE / 4 });
            let looks = matches!(
                steps[i],
                Step::Show(_) | Step::Find { .. } | Step::Refs { .. } | Step::Diff
            );
            if looks && left == 0 {
                unanswered.push(clip(&steps[i].label(), 100));
                i += 1;
                continue;
            }
            if steps[i].is_write() && steps[i] != Step::Undo {
                let n = steps[i..]
                    .iter()
                    .take_while(|s| s.is_write() && **s != Step::Undo)
                    .count();
                broken |= !self.edits(&tree, &steps[i..i + n], &known, &mut bases, most, &mut reply);
                tree.refresh();
                i += n;
                self.weigh(&tree, &steps, i, &mut needs);
                continue;
            }
            if matches!(steps[i], Step::Agent(_)) && !broken {
                // those side by side are at work side by side
                let briefs: Vec<&script::Brief> = steps[i..]
                    .iter()
                    .map_while(|s| if let Step::Agent(b) = s { Some(b) } else { None })
                    .collect();
                let (text, ok) = self.helpers(&mut tree, &briefs, share, &mut reply.events);
                reply.text.push_str(&text);
                reply.failed |= !ok;
                i += briefs.len();
                self.weigh(&tree, &steps, i, &mut needs);
                continue;
            }
            let done = match &steps[i] {
                Step::Show(targets) => {
                    let (text, all) = self.show(&tree, targets, share, &mut reply);
                    reply.failed |= !all;
                    Ok(text)
                }
                Step::Find { .. } | Step::Refs { .. } => self.search(&tree, &steps[i], share),
                Step::Diff => self.diff(&tree, share),
                Step::More => Ok(mcp::steps(self.cfg.offer()) + "\n"),
                Step::Undo => {
                    let undone = self.undo(&mut reply.events);
                    tree.refresh();
                    broken |= undone.is_err();
                    undone
                }
                Step::Run(_)
                | Step::Secret(_)
                | Step::Schedule(_)
                | Step::Start(_)
                | Step::Free { .. }
                | Step::Term { .. }
                | Step::Agent(_)
                    if broken =>
                {
                    Err("not run, because a step above did not go through".into())
                }
                Step::Type { .. } if broken => Err("not typed, because a step above did not go through".into()),
                Step::Secret(ask) => {
                    let (text, ok) = self.run_secret(script, ask, steps.len(), &mut reply.events);
                    reply.failed |= !ok;
                    text
                }
                Step::Schedule(asked) => self.scheduled(asked, steps.len()),
                Step::Run(command) | Step::Start(command) | Step::Free { command, .. } | Step::Term { command, .. } => {
                    let how = run::How {
                        start: matches!(steps[i], Step::Start(_) | Step::Free { start: true, .. }),
                        term: matches!(steps[i], Step::Term { .. }),
                        free: matches!(steps[i], Step::Free { .. } | Step::Term { free: true, .. }),
                    };
                    let (text, ok) = self.command(&mut tree, command, how, share, &mut reply.events);
                    reply.failed |= !ok;
                    text
                }
                Step::Type { id, typed } => {
                    let (text, ok) = self.type_into(&mut tree, *id, typed, share, &mut reply.events);
                    reply.failed |= !ok;
                    // what follows was written for a program that got this
                    broken |= text.is_err();
                    text
                }
                Step::Wait { ids, secs, text } => {
                    let (text, ok) = self.wait(&mut tree, ids, *secs, text.as_deref(), share, &mut reply.events);
                    reply.failed |= !ok;
                    text
                }
                Step::Stop(ids) => self.stop(&mut tree, ids, &mut reply.events),
                Step::Bad(why) => {
                    broken = true;
                    Err(why.clone())
                }
                _ => unreachable!("writes are taken above"),
            };
            match done {
                Ok(text) => reply.text.push_str(&text),
                Err(why) => {
                    reply.failed = true;
                    let label = steps[i].label();
                    reply.refused.push(uses::word(&label).into());
                    let label = if label == "?" {
                        String::new()
                    } else {
                        format!("{}: ", clip(&label, 100))
                    };
                    reply.text.push_str(&format!("!! {label}{why}\n"));
                }
            }
            if steps[i] == Step::Undo || steps[i].runs() {
                self.weigh(&tree, &steps, i + 1, &mut needs);
            }
            i += 1;
        }
        if !unanswered.is_empty() {
            reply.failed = true;
            let more = unanswered.len().saturating_sub(12);
            unanswered.truncate(12);
            let more = if more > 0 {
                format!("\nand {more} more steps")
            } else {
                String::new()
            };
            reply.text.push_str(&format!(
                "!! the reply is full, so these were not looked up; send them again:\n{}{more}\n",
                unanswered.join("\n")
            ));
        }
        reply.failed |= broken;
        self.state.save();
        reply
    }

    /// Size the reply without recording views for searches the budget might skip.
    fn weigh(&mut self, tree: &Tree, steps: &[Step], from: usize, needs: &mut Vec<usize>) {
        needs.truncate(from);
        let mut unchanged = true;
        for step in &steps[from..] {
            unchanged &= !(step.is_write() || step.runs());
            let most = self.need(tree, step);
            if unchanged && matches!(step, Step::Find { .. } | Step::Refs { .. }) {
                self.measuring = true;
                let text = self.search(tree, step, most);
                self.measuring = false;
                needs.push(text.map_or(200, |t| if t.len() + 600 < most { t.len() + 1 } else { most }));
            } else {
                needs.push(most);
            }
        }
    }

    fn search(&mut self, tree: &Tree, step: &Step, share: usize) -> Result<String, String> {
        match step {
            Step::Refs { name, paths } => self.refs(tree, name, paths, share),
            _ => self.find(tree, step, share),
        }
    }

    /// About how many bytes a step would like to answer with. Only what is cheap to know is looked up.
    fn need(&self, tree: &Tree, step: &Step) -> usize {
        match step {
            Step::Show(targets) => targets.iter().map(|t| self.need_of(tree, t)).sum(),
            Step::Find { show: true, .. } => SEARCH.1,
            Step::Find { .. } | Step::Refs { .. } => SEARCH.0,
            Step::Agent(_) => run::REPORT,
            Step::Diff
            | Step::Run(_)
            | Step::Secret(_)
            | Step::Start(_)
            | Step::Free { .. }
            | Step::Term { .. }
            | Step::Type { .. }
            | Step::Wait { .. } => 5000,
            _ => 500,
        }
    }

    fn need_of(&self, tree: &Tree, addr: &Addr) -> usize {
        const UNKNOWN: usize = 4000;
        let span = |f: &File, a: usize, b: usize| f.span(a, b.min(f.len())).len() + 200;
        if let Some(kept) = self.kept(tree, addr) {
            let (a, b) = addr.lines.unwrap_or((1, usize::MAX));
            return kept.map_or(200, |file| span(&file, a, b));
        }
        let Some(Found::File(path)) = tree.resolve(&addr.name) else {
            return UNKNOWN;
        };
        if view::is_image(&path) {
            return 200;
        }
        if view::is_pdf(&path) {
            return self.cfg.budget; // how much there is to read in it is not known before it is read
        }
        let Ok(file) = tree.load(&path) else { return 200 };
        match (&addr.symbol, addr.lines) {
            (Some(name), _) => {
                let hits = code::named(file.symbols(), name);
                hits.iter()
                    .map(|&h| span(&file, file.symbols()[h].doc, file.symbols()[h].end) + 400)
                    .sum::<usize>()
                    .max(200)
            }
            (None, Some((a, b))) => span(&file, a, b),
            (None, None) => {
                let whole = span(&file, 1, file.len());
                // past the single-file cap or reply budget only its outline is sent
                if whole > self.cfg.budget.min(view::WHOLE_CAP) {
                    view::OUTLINE
                } else {
                    whole
                }
            }
        }
    }

    /// Saved output or other kept text an address names; `None` when it names something in the workspace.
    fn kept(&self, tree: &Tree, addr: &Addr) -> Option<Result<File, String>> {
        if let Some(n) = addr.log {
            return Some(self.state.read_log(n).map(|text| File::new(&format!("@{n}"), text)));
        }
        let look = self.cfg.kept.as_ref()?;
        if tree.resolve(&addr.name).is_some() {
            return None;
        }
        let text = look(addr.name.trim_start_matches('@'));
        // the mark says it is text of no file, whose lines no edit may go by
        match text {
            Some(text) => Some(Ok(File::new(&format!("@{}", addr.name.trim_start_matches('@')), text))),
            None if addr.name.starts_with("ev:") => Some(Err("no evidence is kept by that name".into())),
            None => None,
        }
    }

    fn is_outside(&self, path: &str) -> bool {
        self.cfg.outside && tree::is_full(path)
    }

    /// Where a path is on disk, held to the folder worked in unless it may lead out.
    fn place(&self, path: &str) -> Result<PathBuf, String> {
        match self.is_outside(path) {
            true => tree::unlinked(path),
            false => crate::local_agent::confine_path(&self.cfg.root, path),
        }
    }

    /// What the owner lets this turn do now, where their shell keeps a word on it.
    fn access(&self) -> Result<Option<cage::Access>, String> {
        let Some(file) = &self.cfg.access else { return Ok(None) };
        let word = std::fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok());
        word.map(Some)
            .ok_or("not done, because Ringo's word on what this turn may do is missing".into())
    }

    fn refuse_edit(&self, path: &str) -> Option<String> {
        if !self.cfg.write {
            return Some("this turn may read, not edit".into());
        }
        let now = match self.access() {
            Ok(now) => now,
            Err(why) => return Some(why),
        };
        if now.as_ref().is_some_and(|now| !now.edit) {
            return Some(run::ONLY_LOOKS.into());
        }
        let outside = self.is_outside(path);
        if outside && !self.cfg.asked {
            return Some("it is outside the folder worked in, where this turn may read, not edit".into());
        }
        let unseen = outside && now.is_some() && !self.granted;
        if unseen {
            // the mode lets it through with full access, and in the sandbox where commands could write it too
            let open = !self.cfg.sandbox || cage::is_temporary(Path::new(path));
            if !(open && now.is_some_and(|now| now.unasked)) {
                return Some(
                    "it is outside the folder worked in, and the owner has not allowed this call; send it in a call \
                     of its own, and it is put to them"
                        .into(),
                );
            }
        }
        // a link or another spelling of a protected file is that file
        let named = self.cfg.root.join(path);
        let real = tree::real(&named).filter(|real| *real != named);
        [Some(named), real].into_iter().flatten().find_map(|full| {
            let path = tree::spelled(full.strip_prefix(&self.cfg.root).unwrap_or(&full));
            if path.split('/').any(|p| p.eq_ignore_ascii_case(".git")) {
                return Some("git's own files are changed with git".into());
            }
            if self.cfg.hidden.as_ref().is_some_and(|h| h(&path)) {
                return Some("the user prohibited this file".into());
            }
            // a full path was held against the owner's rules before the call was allowed
            ((!outside || unseen)
                && ["Edit", "Write"].iter().any(|tool| {
                    let p = crate::parse::Permission {
                        tool: (*tool).into(),
                        input: serde_json::json!({ "file_path": tree::spelled(&full) }),
                        ..Default::default()
                    };
                    crate::always_asks(&self.cfg.ask_rules, &p)
                }))
            .then(|| "an always-ask rule names this file, so its change needs the owner's yes".into())
        })
    }

    /// The file and region an edit's address names, in the text its earlier edits left.
    fn region(
        &mut self,
        tree: &Tree,
        addr: &Addr,
        drafts: &mut BTreeMap<String, Draft>,
        known: &state::Views,
        bases: &mut Bases,
    ) -> Result<(String, Region), String> {
        if addr.log.is_some() {
            return Err("saved output cannot be edited".into());
        }
        let (mut path, mut symbol) = (tree.relative(&addr.name), addr.symbol.clone());
        if !drafts.contains_key(&path) {
            path = match tree.resolve(&addr.name) {
                Some(Found::File(f)) => f,
                Some(Found::Many(f)) => return Err(format!("that names {} files: {}", f.len(), some(&f, 6))),
                Some(Found::Dir(d)) => return Err(format!("{d} is a folder")),
                None if symbol.is_none() && !addr.name.contains('/') => {
                    let found = tree.defining(&addr.name, &tree.list());
                    let places: Vec<String> = found
                        .iter()
                        .flat_map(|(f, hits)| hits.iter().map(move |&h| format!("{}#{}", f.path, f.label(h))))
                        .collect();
                    match places.as_slice() {
                        [] => {
                            return Err(format!(
                                "no file or symbol '{}'{}",
                                addr.name,
                                view::like(tree, &addr.name)
                            ));
                        }
                        [_] => {
                            symbol = Some(addr.name.clone());
                            found[0].0.path.clone()
                        }
                        many => return Err(format!("{} symbols have that name: {}", many.len(), some(many, 6))),
                    }
                }
                None => {
                    return Err(format!(
                        "{}; `write {} <<END` makes one",
                        tree.missing(&addr.name)?,
                        addr.name
                    ));
                }
            };
        }
        self.draft(tree, &path, drafts)?;
        let Some(text) = drafts[&path].after.clone() else {
            return Err("a step above deleted it".into());
        };
        let base = bases
            .entry(path.clone())
            .or_insert_with(|| {
                let text = drafts[&path].before.as_deref().unwrap_or_default();
                (self.state.keep(text), self.state.edits())
            })
            .clone();
        let file = File::new(&path, text);
        if let Some(name) = &symbol {
            let mut hits = code::named(file.symbols(), name);
            // `parse` is the function of that name before it is `Addr::parse`
            let exact: Vec<usize> = hits.iter().copied().filter(|&h| file.label(h) == *name).collect();
            if exact.len() == 1 {
                hits = exact;
            }
            return match hits.as_slice() {
                [one] => Ok((path, Region::Symbol(file.symbols()[*one].clone()))),
                [] => {
                    let names: Vec<String> = (0..file.symbols().len()).map(|i| file.label(i)).collect();
                    Err(format!("no `{name}` in {path}{}", close_names(name, &names)))
                }
                many => {
                    let at: Vec<String> = many
                        .iter()
                        .map(|&i| {
                            let s = &file.symbols()[i];
                            self.state.shown(&path, &file.text, s.line, s.end);
                            format!("{} at {path}:{}-{}", file.label(i), s.line, s.end)
                        })
                        .collect();
                    Err(format!("`{name}` is there {} times: {}", many.len(), some(&at, 6)))
                }
            };
        }
        let Some((a, b)) = addr.lines else {
            return Ok((path, Region::File));
        };
        // the numbers are those of the newest output that showed these lines, else of the file as it was found
        let seen = known.get(&path).and_then(|views| {
            // a line just past what was shown is counted on from there
            let mut spans = [(a, b, 0), (a, a, 0), (b, b, 0), (a, a, 3), (b, b, 3)].into_iter();
            spans.find_map(|(a, b, slack)| views.iter().rev().find(|v| v.covers(a, b, slack)))
        });
        let (hash, edits) = seen.map_or(base, |v| (v.hash.clone(), v.edits));
        let lines = self.state.blob(&hash).map_or(b, |t| t.lines().count());
        let b = b.min(lines.max(a));
        if a > lines.max(1) {
            return Err(format!("{path} has {lines} lines"));
        }
        let draft = &drafts[&path];
        let disk = draft.before.as_deref().unwrap_or_default();
        let found = self.state.follow(&path, (&hash, edits), disk, (a, b));
        // then through what this script did so far
        let found = match found {
            Ok(span) => edit::moved(&draft.cuts, span),
            Err(span) => Err(edit::moved(&draft.cuts, span).unwrap_or_else(|span| span)),
        };
        match found {
            Ok((a, b)) => Ok((path, Region::Lines(a, b))),
            Err((x, y)) => {
                let x = x.min(file.len().max(1));
                let y = y.min(x + 19).clamp(x, file.len().max(x));
                let now: String = (x..=y).map(|n| format!("{n} {}\n", file.line(n))).collect();
                self.state.shown(&path, &file.text, x, y);
                Err(format!(
                    "those lines changed since they were shown. Now, as {path}:{x}-{y}:\n{}",
                    now.trim_end()
                ))
            }
        }
    }

    fn draft(&self, tree: &Tree, path: &str, drafts: &mut BTreeMap<String, Draft>) -> Result<(), String> {
        if drafts.contains_key(path) {
            return Ok(());
        }
        let full = self.place(path)?;
        let before = if full.exists() { Some(tree.read(path)?) } else { None };
        // a file that ends every line with CRLF is edited with plain newlines and written back as it was
        let crlf = before.as_ref().is_some_and(|t| {
            let newlines = t.matches('\n').count();
            newlines > 0 && t.matches("\r\n").count() == newlines
        });
        let before = if crlf {
            before.map(|t| t.replace("\r\n", "\n"))
        } else {
            before
        };
        drafts.insert(
            path.into(),
            Draft {
                after: before.clone(),
                before,
                cuts: Vec::new(),
                crlf,
                from: None,
            },
        );
        Ok(())
    }

    /// Applies edits that stand side by side. Each good one is written though another fails: only the failed one has
    /// to be sent again. Says whether all went through.
    fn edits(
        &mut self,
        tree: &Tree,
        steps: &[Step],
        known: &state::Views,
        bases: &mut Bases,
        most: usize,
        reply: &mut Reply,
    ) -> bool {
        let mut drafts: BTreeMap<String, Draft> = BTreeMap::new();
        let mut notes: Vec<(String, String)> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        for step in steps {
            let done = match step {
                Step::Edit { addr, change } => {
                    let resolved = self.region(tree, addr, &mut drafts, known, bases);
                    resolved.and_then(|(path, at)| {
                        if let Some(why) = self.refuse_edit(&path) {
                            return Err(why);
                        }
                        // Text that has to match proves a guessed file is the one meant. Nothing else does.
                        let asked = tree.relative(&addr.name);
                        let by_symbol = addr.symbol.is_none() && matches!(at, Region::Symbol(_));
                        let proven = match change {
                            Change::Swap { .. } => true,
                            Change::Patch(hunks) => hunks.iter().any(|h| !h.old.is_empty()),
                            _ => false,
                        };
                        if path != asked && !path.ends_with(&format!("/{asked}")) && !by_symbol && !proven {
                            return Err(format!("no file {asked}; if you mean {path}, name it so"));
                        }
                        let draft = drafts.get_mut(&path).ok_or("no such file")?;
                        if matches!((&at, change), (Region::File, Change::Delete)) {
                            draft.after = None;
                            return Ok(());
                        }
                        let file = File::new(&path, draft.after.clone().unwrap_or_default());
                        let edited = edit::apply(&file, &at, change).map_err(|refused| {
                            // the next edit may go by the numbers this answer prints
                            for (a, b) in refused.lines {
                                self.state.shown(&path, &file.text, a, b);
                            }
                            refused.why
                        })?;
                        notes.extend(edited.notes.into_iter().map(|n| (path.clone(), n)));
                        draft.after = Some(edited.text);
                        draft.cuts.extend(edited.cuts);
                        Ok(())
                    })
                }
                Step::Write { path, text } => {
                    let path = tree.relative(path);
                    match self.refuse_edit(&path) {
                        Some(why) => Err(why),
                        None => self.draft(tree, &path, &mut drafts).map(|()| {
                            if let Some(draft) = drafts.get_mut(&path) {
                                let old = draft.after.as_deref().unwrap_or_default();
                                draft.cuts.extend(edit::cuts_between(old, text));
                                draft.after = Some(text.clone());
                            }
                        }),
                    }
                }
                Step::Move { from, to } => self.shift(tree, from, to, &mut drafts),
                _ => Ok(()),
            };
            if let Err(why) = done {
                reply.refused.push(uses::word(&step.label()).into());
                failed.push(format!("!! {}: {why}\n", clip(&step.label(), 100)));
            }
        }
        let mut undo: Vec<Undo> = Vec::new();
        // what is new first and what goes away last, so that a file that is moved is never nowhere
        let mut order: Vec<(&String, &Draft)> = drafts.iter().collect();
        order.sort_by_key(|(_, d)| match (&d.before, &d.after) {
            (None, _) => 0,
            (_, Some(_)) => 1,
            _ => 2,
        });
        let mut stay: HashSet<&str> = HashSet::new();
        for (path, draft) in order {
            if draft.before == draft.after {
                if failed.is_empty() && draft.before.is_some() {
                    reply.text.push_str(&format!("== {path} is already so\n"));
                }
                continue;
            }
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(self.cfg.root.join(path))
                    .ok()
                    .map(|m| m.permissions().mode() & 0o777)
            };
            #[cfg(not(unix))]
            let mode = None;
            let wrote = if stay.contains(path.as_str()) {
                Err("left as it was, because its text could not be put in its new place".into())
            } else {
                self.write(tree, path, draft)
            };
            if let Err(why) = wrote {
                failed.push(format!("!! {path}: {why}\n"));
                stay.extend(draft.from.as_deref());
                continue;
            }
            let full = self.cfg.root.join(path);
            undo.push(Undo {
                mode,
                path: path.clone(),
                before: draft.before.as_ref().map(|t| self.state.keep(t)),
                after: draft.after.as_ref().map(|t| self.state.keep(t)),
                crlf: draft.crlf,
            });
            reply.events.push(Event::Touched(full));
            if let (Some(before), Some(after)) = (&draft.before, &draft.after) {
                self.state.edited(path, before, after, draft.cuts.clone());
            }
            self.told_of(
                path,
                draft,
                &notes,
                most.saturating_sub(reply.text.len()).min(REPORT),
                reply,
            );
        }
        if !undo.is_empty() {
            self.state.remember(self.id, undo);
        }
        for why in &failed {
            // each says at least what failed; how to mend it only while there is room
            let room = (most.saturating_sub(reply.text.len())).max(LEAST_SHARE / 4);
            let cut = why
                .char_indices()
                .map(|(i, _)| i)
                .take_while(|i| *i <= room)
                .last()
                .unwrap_or(0);
            match why.len() > room {
                true => reply.text.push_str(&format!("{}…\n", &why[..cut])),
                false => reply.text.push_str(why),
            }
        }
        if !failed.is_empty() && failed.len() < steps.len() {
            reply
                .text
                .push_str("The other edits are in place: send only what failed.\n");
        }
        failed.is_empty()
    }

    /// The reply's account of one written file.
    fn told_of(&mut self, path: &str, draft: &Draft, notes: &[(String, String)], room: usize, reply: &mut Reply) {
        let (Some(after), before) = (&draft.after, draft.before.as_deref()) else {
            reply.text.push_str(&format!("== deleted {path}\n"));
            reply.events.push(Event::Step(format!("Delete {path}")));
            return;
        };
        let file = File::new(path, after.clone());
        let r = edit::report(before.unwrap_or(""), after, room, |line| {
            code::enclosing(file.symbols(), line).map(|i| file.label(i))
        });
        let what = if before.is_some() { "edited" } else { "wrote" };
        reply
            .events
            .push(Event::Step(format!("Edit {path} · +{} −{}", r.added, r.removed)));
        reply
            .text
            .push_str(&format!("== {what} {path} +{} -{}\n", r.added, r.removed));
        if before.is_some() {
            reply.text.push_str(&r.hunks);
        } else {
            // the writer of a new file knows its lines by heart, and may number them
            self.state.shown(path, after, 1, after.lines().count().max(1));
        }
        let lang = code::Lang::of(path);
        if lang.delimiters()
            && before.is_none_or(|b| code::unbalanced(&code::mask(b, lang)).is_none())
            && let Some((line, bracket, open)) = code::unbalanced(&code::mask(after, lang))
        {
            let how = if open { "is never closed" } else { "closes nothing" };
            let snippet = clip(file.line(line).trim(), 80);
            self.state.shown(path, after, line, line);
            reply.text.push_str(&format!(
                "note: `{bracket}` on line {line} {how}: `{snippet}` (fix it or `undo`)\n"
            ));
        }
        for (_, note) in notes.iter().filter(|(p, _)| p == path) {
            reply.text.push_str(&format!("note: {note}\n"));
        }
    }

    fn shift(&self, tree: &Tree, from: &str, to: &str, drafts: &mut BTreeMap<String, Draft>) -> Result<(), String> {
        let (from, to) = (tree.relative(from), tree.relative(to));
        for path in [&from, &to] {
            if let Some(why) = self.refuse_edit(path) {
                return Err(why);
            }
        }
        self.draft(tree, &from, drafts)?;
        self.draft(tree, &to, drafts)?;
        if drafts[&to].after.is_some() {
            return Err(format!("{to} already exists"));
        }
        let source = drafts.get_mut(&from).ok_or("no such file")?;
        let Some(text) = source.after.take() else {
            return Err("no such file".into());
        };
        let crlf = source.crlf;
        // moved twice, it is still the first file's text
        let from = source.from.take().unwrap_or(from);
        let target = drafts.get_mut(&to).ok_or("no such file")?;
        target.after = Some(text);
        target.crlf = crlf;
        target.from = Some(from);
        Ok(())
    }

    fn write(&self, tree: &Tree, path: &str, draft: &Draft) -> Result<(), String> {
        let raw = |t: &String| if draft.crlf { t.replace('\n', "\r\n") } else { t.clone() };
        let full = self.place(path)?;
        let now = if full.exists() { Some(tree.read(path)?) } else { None };
        // a file that is new to this script takes its line ends from the one it was moved from
        let expected = draft.before.as_ref().map(raw);
        if now != expected {
            return Err("it changed on disk while this ran, so it was left alone; look at it again".into());
        }
        match &draft.after {
            Some(text) => {
                let model = draft.from.as_ref().map(|f| self.cfg.root.join(f));
                self.put(&full, &raw(text), model.as_deref(), None, expected.as_deref())
            }
            None => std::fs::remove_file(&full).map_err(|e| e.to_string()),
        }
    }

    /// Puts a text on disk where, up to the last moment, `expected` is what is there.
    fn put(
        &self,
        full: &Path,
        text: &str,
        model: Option<&Path>,
        restore_mode: Option<u32>,
        expected: Option<&str>,
    ) -> Result<(), String> {
        let held = |real: &Path| real.starts_with(&self.cfg.root) || self.cfg.outside && real == full;
        let still = |real: &Path| held(real) && on_disk(real).is_ok_and(|now| now.as_deref() == expected);
        state::put_beside(full, text.as_bytes(), model, restore_mode, &still).map_err(|e| e.to_string())
    }

    /// Takes back the last call that edited something, file by file, unless a file has changed since.
    fn undo(&mut self, events: &mut Vec<Event>) -> Result<String, String> {
        if !self.cfg.write {
            return Err("this turn may read, not edit".into());
        }
        let Some((call, files)) = self.state.last_undo() else {
            return Err("there is no edit to take back".into());
        };
        // what may not be edited may not be put back either; the copies are kept for a turn that may
        let refused = files.iter().find_map(|undo| {
            let why = match self.place(&undo.path) {
                Ok(_) => self.refuse_edit(&undo.path)?,
                Err(why) => why,
            };
            Some(format!("{}: {why}", undo.path))
        });
        if let Some(why) = refused {
            self.state.remember(call, files);
            return Err(why);
        }
        let mut out = String::new();
        let mut pending = Vec::new();
        // what a move took away comes back before what it made goes
        let (back, gone): (Vec<&Undo>, Vec<&Undo>) = files.iter().rev().partition(|u| u.before.is_some());
        for undo in back.into_iter().chain(gone) {
            let full = self.cfg.root.join(&undo.path);
            if undo.before.is_none() && !pending.is_empty() {
                pending.push(undo.clone());
                out.push_str(&format!(
                    "!! {} was kept, because not everything could be put back\n",
                    undo.path
                ));
                continue;
            }
            let Ok(now) = on_disk(&full) else {
                pending.push(undo.clone());
                out.push_str(&format!(
                    "!! {} is no longer a text file, so it was left alone\n",
                    undo.path
                ));
                continue;
            };
            let raw = |hash: &Option<String>| -> Option<String> {
                let text = self.state.blob(hash.as_ref()?)?;
                Some(if undo.crlf { text.replace('\n', "\r\n") } else { text })
            };
            if now.is_some() != undo.after.is_some() || now != raw(&undo.after) {
                pending.push(undo.clone());
                out.push_str(&format!(
                    "!! {} changed since that edit, so it was left alone\n",
                    undo.path
                ));
                continue;
            }
            let put = match (raw(&undo.before), undo.before.is_some()) {
                (Some(text), _) => self.put(&full, &text, None, undo.mode, now.as_deref()),
                (None, false) => std::fs::remove_file(&full).map_err(|e| e.to_string()),
                (None, true) => Err("its earlier text is no longer kept".into()),
            };
            match put {
                Ok(()) => {
                    self.state.unedited(&undo.path, undo.after.as_deref());
                    events.push(Event::Touched(full));
                    out.push_str(&format!("== undid {}\n", undo.path));
                }
                Err(e) => {
                    pending.push(undo.clone());
                    out.push_str(&format!("!! {}: {e}\n", undo.path));
                }
            }
        }
        if !pending.is_empty() {
            pending.reverse();
            self.state.remember(call, pending);
            return Err(out);
        }
        Ok(out)
    }
}

/// The text at a path, or `None` only when there is nothing at all.
fn on_disk(full: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(full) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// One command with nothing in it the shell would expand, chain or redirect.
fn plain(command: &str) -> bool {
    !command.contains(|c: char| ";|&$<>()`\\\n{}".contains(c))
}

/// `Bash(cargo test:*)`, `Bash(exact command)` or `Bash`. A prefix rule covers one plain command only: anything the
/// shell would expand, chain or redirect could carry another past it.
fn allowed(rules: &[String], command: &str) -> bool {
    let command = command.trim();
    rules.iter().any(|rule| {
        if rule == "Bash" || rule == "Bash(*)" {
            return true;
        }
        let Some(body) = rule.strip_prefix("Bash(").and_then(|r| r.strip_suffix(')')) else {
            return false;
        };
        match body.strip_suffix(":*").or_else(|| body.strip_suffix(" *")) {
            Some(prefix) => {
                plain(command)
                    && command
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
            }
            None => body == command,
        }
    })
}

type Stamps = BTreeMap<String, (Option<std::time::SystemTime>, u64)>;

/// When each listed file last changed, to tell what a command wrote. Not taken of a very large tree.
fn stamps(tree: &Tree) -> Option<Stamps> {
    let list = tree.list();
    (list.len() <= 20_000).then(|| {
        list.iter()
            .filter_map(|p| {
                let m = std::fs::symlink_metadata(tree.root.join(p)).ok()?;
                Some((p.clone(), (m.modified().ok(), m.len())))
            })
            .collect()
    })
}

/// What the first of several may use of `left`: nobody gets more than it needs while another goes short, and what
/// nobody needs is the first one's to use.
fn portion(needs: &[usize], left: usize) -> usize {
    let others: usize = needs.iter().skip(1).sum();
    let Some(&first) = needs.first() else { return left };
    if first + others <= left {
        return left - others;
    }
    let mut sorted = needs.to_vec();
    sorted.sort_unstable();
    let mut left = left;
    for (i, need) in sorted.iter().enumerate() {
        let level = left / (sorted.len() - i);
        if *need >= level {
            return first.min(level);
        }
        left -= need;
    }
    first
}

/// The first `n` of a list, and how many more there are.
fn some(all: &[String], n: usize) -> String {
    let more = all.len().saturating_sub(n);
    let shown = all.iter().take(n).cloned().collect::<Vec<_>>().join(", ");
    if more > 0 {
        format!("{shown} and {more} more")
    } else {
        shown
    }
}

/// Whether one name is the other with a letter or two wrong, or two letters the wrong way round.
fn misspelt(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let most = if a.len().min(b.len()) >= 8 { 2 } else { 1 };
    if a.len().min(b.len()) < 3 || a.len().abs_diff(b.len()) > most {
        return false;
    }
    // edit distance; `older` is the row before `row`, which a swap of neighbours looks back to
    let mut older: Vec<usize> = Vec::new();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut next = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            next[j] = (row[j - 1] + usize::from(a[i - 1] != b[j - 1]))
                .min(row[j] + 1)
                .min(next[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                next[j] = next[j].min(older[j - 2] + 1);
            }
        }
        older = std::mem::replace(&mut row, next);
    }
    row[b.len()] <= most
}

/// Names like the one asked for, as `; close: a, b`.
fn close_names(name: &str, names: &[String]) -> String {
    let last = |s: &str| s.rsplit(['.', ':']).next().unwrap_or(s).to_lowercase();
    let want = last(name);
    if want.len() < 3 {
        return String::new();
    }
    let parts: Vec<&str> = want.split('_').filter(|p| p.len() > 2).collect();
    let mut close: Vec<(usize, &String)> = names
        .iter()
        .filter_map(|n| {
            let have = last(n);
            let shared = parts.iter().filter(|p| have.contains(*p)).count();
            let score = if have == want {
                0
            } else if misspelt(&have, &want) {
                1
            } else if have.contains(&want) || (have.len() > 4 && want.contains(&have)) {
                2
            } else if parts.len() > 1 && shared * 2 > parts.len() {
                3
            } else {
                return None;
            };
            Some((score, n))
        })
        .collect();
    close.sort();
    close.dedup();
    if close.is_empty() {
        return String::new();
    }
    let names: Vec<String> = close.into_iter().map(|(_, n)| n.clone()).collect();
    format!("; close: {}", some(&names, 5))
}

/// Where a workspace's tool state goes when no session names a place: outside it, by its path.
pub fn default_state(root: &Path) -> PathBuf {
    let id = crate::trace::sha256_hex(root.to_string_lossy().as_bytes());
    crate::state_root().join("workbench").join(&id[..16])
}

type Shared = Arc<File>;

#[cfg(test)]
mod tests;

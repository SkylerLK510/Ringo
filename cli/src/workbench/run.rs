//! The steps that run commands: what each may do, and what is told of how it went.

use super::exec::{self, Ran, Running};
use super::kept::{self, Input, Kept, Spec};
use super::script::Brief;
use super::tree::{Found, Tree};
use super::{Event, LONGEST_OUTPUT, WALLED, Workbench, allowed, cage, clip, code, gate, some, stamps, typing};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Child;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// What one call may take in all: agents' CLIs give up on a tool after half an hour.
const LONGEST_CALL: Duration = Duration::from_secs(1700);
/// `start` waits this long, so that a command that fails at once is told to have failed.
const SETTLE: Duration = Duration::from_secs(1);
/// What is shown of a command that still runs: the news, not the log.
pub(super) const PROGRESS: usize = 2 << 10;
/// What a helper has to say is what it was asked for, so it is sent whole up to here.
pub(super) const REPORT: usize = 10 << 10;

/// Said when the owner took a running turn down to read mode.
pub(super) const ONLY_LOOKS: &str = "the owner switched to read mode, so from here on this turn only looks";

/// What this process knows of the commands in the background.
pub(super) struct Commands {
    /// When the call has to be over.
    until: Instant,
    /// The one that a `run` of this call left running: those after it would count on its result.
    unfinished: Option<u32>,
    /// The one this call started last, which `type` goes into unless it says otherwise.
    pub latest: Option<u32>,
    /// The lines of each one's output that were told.
    told: HashMap<u32, usize>,
    /// The same for those with a terminal, where a line that was told may change.
    pub screens: HashMap<u32, typing::Told>,
    /// The processes to reap.
    children: Vec<Child>,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            until: Instant::now() + LONGEST_CALL,
            unfinished: None,
            latest: None,
            told: HashMap::new(),
            screens: HashMap::new(),
            children: Vec::new(),
        }
    }
}

impl Commands {
    pub fn new_call(&mut self) {
        self.until = Instant::now() + LONGEST_CALL;
        self.latest = None;
        self.unfinished = None;
        self.children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    }
}

/// How a step wants its command run.
#[derive(Clone, Copy)]
pub(super) struct How {
    /// In the background.
    pub start: bool,
    /// The same, in a terminal of its own.
    pub term: bool,
    /// Outside Ringo's sandbox.
    pub free: bool,
}

enum Waited {
    Over,
    /// The line of its output that says what was waited for.
    Said(usize),
    Still,
}

/// How a command ended, and whether it went well.
fn ending(ran: &Ran, why: Option<&str>) -> (bool, String) {
    let ok = ran.code == Some(0) && ran.hidden.is_none() && why.is_none();
    let how = match (why, ran.code, &ran.hidden) {
        (Some(why), ..) => why.to_string(),
        (_, _, Some((part, code))) => format!("`{part}` failed with exit {code}, though the pipe ended well"),
        (_, Some(code), _) => format!("exit {code}"),
        _ => "ended by a signal".into(),
    };
    (ok, how)
}

pub(super) fn first_line(command: &str) -> String {
    clip(command.lines().next().unwrap_or(command), 160)
}

/// Another program's sandbox, held to less when the owner took back a part since the turn began.
fn tightened(wrap: &[String], now: &cage::Access) -> Vec<String> {
    let less = |arg: &String| match arg.as_str() {
        "sandbox_mode=\"workspace-write\"" if !now.edit => "sandbox_mode=\"read-only\"".into(),
        "sandbox_workspace_write.network_access=true" if !now.net => {
            "sandbox_workspace_write.network_access=false".into()
        }
        _ => arg.clone(),
    };
    wrap.iter().map(less).collect()
}

impl Workbench {
    fn refuse_run(&self, command: &str, free: bool) -> Option<String> {
        if !self.cfg.run {
            return Some(
                "commands are not offered here; use a shell tool if you have one, or leave it to the owner".into(),
            );
        }
        let named = || crate::always_asks(&self.cfg.ask_rules, &gate::as_bash(command));
        if self.cfg.asked {
            let now = match self.access() {
                Ok(Some(now)) => now,
                Ok(None) => return None,
                Err(why) => return Some(why),
            };
            // what the owner allowed runs whatever the mode is by now, except that `walls` holds it to looking
            if self.granted {
                return None;
            }
            let why = match (
                named() || now.edit && free && self.cfg.sandbox,
                now.unasked || !now.edit,
            ) {
                (true, _) => "it needs the owner's yes, which this call does not have",
                (_, false) => "the owner changed the mode since this call was let through",
                _ => return None,
            };
            return Some(format!("{why}; send it in a call of its own, and it is put to them"));
        }
        if named() {
            return Some(
                "an always-ask rule names this command, so it needs the owner's yes, which cannot be asked for here"
                    .into(),
            );
        }
        match &self.cfg.allow_rules {
            Some(rules) if !allowed(rules, command) => Some(
                "the owner has not allowed this command ahead; run it with your own shell tool, which can ask".into(),
            ),
            _ => None,
        }
    }

    /// Executes `run --secret NAME: COMMAND` by asking the shell's in-memory `SecretBroker`.
    /// Ringo's shell runs the command itself and returns only redacted output, so the value never enters this process.
    pub(super) fn run_secret(
        &mut self,
        script: &str,
        ask: &crate::secrets::SecretAsk,
        total_steps: usize,
        events: &mut Vec<Event>,
    ) -> (Result<String, String>, bool) {
        let line = first_line(&ask.command);
        if total_steps != 1 {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            return (
                Err("refused: a `run --secret` step must be the only step in its `do` call".into()),
                false,
            );
        }
        if let Some(why) = crate::secrets::refusal(&ask.name, &ask.command) {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            return (Err(why.into()), false);
        }
        if !self.cfg.run || !self.cfg.asked {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            return (
                Err(
                    "run --secret requires RINGO_NATIVE_TOOLS in an interactive shell turn, where Ringo runs the command and keeps the secret out of the agent"
                        .into(),
                ),
                false,
            );
        }
        let Some(socket) = self.cfg.secret_socket.as_deref() else {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            return (
                Err("run --secret is not available here (read mode, helpers, peers, and schedules cannot ask for secrets)".into()),
                false,
            );
        };
        if let Ok(Some(now)) = self.access()
            && !now.edit
        {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            return (Err(ONLY_LOOKS.into()), false);
        }
        let req = crate::secrets::BrokerRequest {
            steps_hash: crate::trace::sha256_hex(script.as_bytes())[..32].to_string(),
            name: ask.name.clone(),
            command: ask.command.clone(),
        };
        events.push(Event::Ran);
        let res = match crate::secrets::request_via_socket(socket, &req) {
            Ok(res) => res,
            Err(why) => {
                events.push(Event::Step(format!("✗ $ {line} · not run")));
                return (Err(why), false);
            }
        };
        if let Some(err) = &res.error
            && res.output.is_empty()
            && !res.timed_out
        {
            events.push(Event::Step(format!("✗ $ {line} · {err}")));
            return (Err(err.clone()), false);
        }
        let n = self.state.log(&res.output);
        let how = if let Some(err) = &res.error {
            err.clone()
        } else if let Some(code) = res.code {
            format!("exit {code}")
        } else {
            "ended by a signal".into()
        };
        let mark = if res.ok { "✓" } else { "✗" };
        events.push(Event::Step(format!("{mark} $ {line} (secret {}) · {how}", ask.name)));
        let head = format!(
            "== run --secret {}: {line} · {how} · {:.1}s (@{n})\n",
            ask.name,
            res.took_ms as f64 / 1000.0
        );
        let mut out = head;
        out.push_str(&res.output);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        (Ok(out), res.ok)
    }

    /// What became of `schedule WHEN TEXT`. Ringo's shell has made the schedule by now if the owner said yes, and only then
    /// was this call allowed; the tool itself can make none.
    pub(super) fn scheduled(&self, asked: &str, total_steps: usize) -> Result<String, String> {
        if total_steps != 1 {
            return Err("refused: a `schedule` step must be the only step in its `do` call".into());
        }
        if !(self.cfg.asked && self.cfg.schedules) {
            return Err(format!(
                "not scheduled: this turn cannot ask the owner. Tell them the line that does it: /schedule {asked}"
            ));
        }
        if !self.granted {
            return Err("not scheduled: the owner did not say yes".into());
        }
        Ok(format!("== schedule {asked} \u{b7} the owner said yes\n"))
    }

    /// Runs a command and waits for it, or with `start` only until it is under way. One that takes longer than a call
    /// waits goes on in the background, where there is something to keep it.
    pub(super) fn command(
        &mut self,
        tree: &mut Tree,
        command: &str,
        How { start, term, free }: How,
        share: usize,
        events: &mut Vec<Event>,
    ) -> (Result<String, String>, bool) {
        let line = first_line(command);
        let refused = self.refuse_run(command, free).or_else(|| {
            let n = self.commands.unfinished?;
            Some(format!(
                "not run, because @{n} above still runs; wait @{n}, then send this again"
            ))
        });
        if let Some(why) = refused {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            return (Err(why), false);
        }
        let start = start || term;
        let (wrap, held) = match self.walls(command, free) {
            Ok(walls) => walls,
            Err(why) => {
                events.push(Event::Step(format!("✗ $ {line} · not run")));
                return (Err(why), false);
            }
        };
        let limit = match start {
            true => SETTLE,
            false => self.cfg.timeout,
        }
        .min(self.commands.until.saturating_duration_since(Instant::now()));
        let before = stamps(tree);
        let started = |e: std::io::Error| (Err(format!("could not start: {e}")), false);
        let name = match (start, term) {
            (_, true) => "term",
            (true, _) => "start",
            _ => "run",
        };
        let verb = &format!("{name}{}", if free { "!" } else { "" });
        if term && !cfg!(unix) {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            let why =
                "there are no terminals to give on this system; start COMMAND, and type goes into it all the same";
            return (Err(why.into()), false);
        }
        if let Some(keeper) = self.cfg.keeper.clone() {
            if start && self.alive().len() >= kept::MOST {
                events.push(Event::Step(format!("✗ $ {line} · not run")));
                let why = format!("{} commands run in the background already; stop one first", kept::MOST);
                return (Err(why), false);
            }
            events.push(Event::Ran);
            let n = self.state.next_log();
            if start {
                self.commands.latest = Some(n); // also when it is over at once: what is typed next was meant for it
            }
            let input = match (start, term) {
                (_, true) => Input::Terminal,
                (true, _) => Input::Pipe,
                _ => Input::None,
            };
            let mut spec = Spec::new(command, &self.cfg.root, &wrap, self.cfg.owner, input);
            spec.held = held;
            let held = match kept::begin(self.state.dir(), n, &keeper, spec) {
                Ok(held) => held,
                Err(e) => return started(e),
            };
            let kept = held.kept.clone();
            let waited = {
                let running = Running::begin();
                let mut waited = self.watch(&kept, limit, None, &|| running.cancelled());
                // a program in a terminal soon shows something; nothing yet would only be asked about
                for _ in 0..8 {
                    if !(term && matches!(waited, Waited::Still) && kept.text().trim().is_empty()) {
                        break;
                    }
                    waited = self.watch(&kept, SETTLE / 4, None, &|| running.cancelled());
                }
                waited
            };
            tree.refresh();
            if let (Waited::Over, Some((ran, why))) = (&waited, kept.ran()) {
                if kept.left() {
                    self.commands.children.push(held.let_go());
                } else {
                    held.done();
                }
                let (mut out, ok) = self.over(
                    tree,
                    &kept,
                    &format!("{verb} {line}"),
                    &ran,
                    why.as_deref(),
                    share,
                    events,
                );
                out.push_str(&self.changed(tree, before, events));
                return (Ok(out), ok);
            }
            // it is one of them itself by now
            if !start && self.alive().len() > kept::MOST && kept.stop() {
                held.done();
                let why = format!(
                    "stopped after {}s, because {} commands run in the background already",
                    limit.as_secs(),
                    kept::MOST
                );
                if let Some((ran, _)) = kept.ran() {
                    let what = format!("{verb} {line}");
                    let (mut out, ok) = self.over(tree, &kept, &what, &ran, Some(&why), share, events);
                    out.push_str(&self.changed(tree, before, events));
                    return (Ok(out), ok);
                }
                return (Err(why), false);
            }
            self.commands.children.push(held.let_go());
            events.push(Event::Step(format!("$ {line} · runs in the background as @{n}")));
            let how = if start {
                format!("runs as @{n}")
            } else {
                self.commands.unfinished = Some(n);
                format!(
                    "still runs after {}s, from now on in the background as @{n} (wait @{n}, stop @{n})",
                    limit.as_secs()
                )
            };
            let mut out = format!("== {verb} {line} · {how}\n{}", self.progress(&kept, PROGRESS));
            out.push_str(&self.changed(tree, before, events));
            return (Ok(out), true);
        }
        if start {
            events.push(Event::Step(format!("✗ $ {line} · not run")));
            return (
                Err("commands cannot go on in the background here; use run".into()),
                false,
            );
        }
        events.push(Event::Ran);
        let watched = held.as_ref().and_then(|held| cage::Watched::new(&self.cfg.root, held));
        let ran = match exec::run(command, &self.cfg.root, limit, &wrap) {
            Ok(ran) => ran,
            Err(e) => return started(e),
        };
        let mut mended = cage::Mended::default();
        watched.into_iter().for_each(|mut w| w.mend(&mut mended));
        tree.refresh();
        let killed = ran.timed_out.then(|| format!("killed after {}s", limit.as_secs()));
        let n = self.state.log(&ran.output);
        let (mut out, ok) = self.told(
            tree,
            &format!("{verb} {line}"),
            &ran,
            killed.as_deref(),
            n,
            share,
            events,
        );
        out.push_str(&self.walled(ok, !wrap.is_empty(), command, &ran.output));
        out.push_str(&mended.said());
        out.push_str(&self.changed(tree, before, events));
        (Ok(out), ok)
    }

    /// The sandbox a command is started in, and what that lets it do: none for one that asked to run outside it, or
    /// that the owner lets.
    fn walls(&self, command: &str, free: bool) -> Result<(Vec<String>, Option<cage::Access>), String> {
        let now = self.access()?;
        let looks = now.as_ref().is_some_and(|now| !now.edit);
        if free && looks {
            return Err("this turn only reads: there is no leave to run outside the sandbox".into());
        }
        let (Some(now), Some(file)) = (now, &self.cfg.access) else {
            return match free && !self.cfg.wrap.is_empty() {
                true => Err("there is no leave to run outside the sandbox in this turn; use run".into()),
                // nothing changes what this one lets through
                false => Ok((
                    self.cfg.wrap.clone(),
                    (!self.cfg.wrap.is_empty()).then(Default::default),
                )),
            };
        };
        if !self.cfg.sandbox {
            return match self.cfg.wrap.is_empty() {
                true if looks => Err(ONLY_LOOKS.into()),
                true => Ok((Vec::new(), None)),
                false if free => Err("there is no leave to run outside the sandbox in this turn; use run".into()),
                false => Ok((tightened(&self.cfg.wrap, &now), Some(now))),
            };
        }
        if self.cfg.asked && !looks && (free || allowed(&self.cfg.free_rules, command)) {
            return Ok((Vec::new(), None));
        }
        Ok((
            cage::wrap(&self.cfg.root, file.parent().unwrap_or(file), &now),
            Some(now),
        ))
    }

    /// What a failure in the sandbox may be about.
    fn walled(&self, ok: bool, walls: bool, command: &str, output: &str) -> String {
        const SIGNS: [&str; 10] = [
            "Operation not permitted",
            "Read-only file system",
            "Could not resolve host",
            "Temporary failure in name resolution",
            "Network is unreachable",
            "Permission denied (publickey",
            "could not read Username",
            "SecKeychain",
            "error -54",
            "sandbox",
        ];
        if ok || !walls || !self.cfg.sandbox {
            return String::new();
        }
        let hidden = self.hidden_from(command, output);
        if hidden.is_empty() && !SIGNS.iter().any(|s| output.contains(s)) {
            return String::new();
        }
        let way = match (self.cfg.asked, self.cfg.beside && self.cfg.write) {
            (true, _) => "; if it has to, `run! COMMAND` asks the owner to let it run outside",
            (false, true) => "; if it has to, your own shell can ask for more",
            (false, false) => "",
        };
        match hidden.is_empty() {
            true => format!("{WALLED}{way}\n"),
            false => format!("{WALLED}: it cannot see {}, the owner's own{way}\n", some(&hidden, 4)),
        }
    }

    /// The private files and variables that a failed command or its output names: on Linux they are simply not there,
    /// and nothing says why.
    fn hidden_from(&self, command: &str, output: &str) -> Vec<String> {
        static PATHS: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?:^|[^\w.~/-])(~?/[\w.@+/-]*[\w/])").expect("a regex"));
        let Ok(Some(now)) = self.access() else {
            return Vec::new();
        };
        let sight = cage::seen(&self.cfg.root, &now);
        let output = &output[output.floor_char_boundary(output.len().saturating_sub(16 << 10))..];
        let mut out: Vec<String> = Vec::new();
        // A variable the command names matters more than incidental paths in its output.
        let secrets = cage::secrets_in_env();
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        for text in [command, output] {
            let words: HashSet<&str> = text.split(|c| !word(c)).collect();
            for name in &secrets {
                if words.contains(name.as_str()) && !out.contains(name) {
                    out.push(name.clone());
                }
            }
            for name in PATHS
                .captures_iter(text)
                .take(400)
                .map(|c| c.get(1).map_or("", |m| m.as_str()))
            {
                let full = match name.strip_prefix("~/") {
                    Some(rest) => super::sight::home().unwrap_or_default().join(rest),
                    None => name.into(),
                };
                // the folders the project is in are named all the time, and what is beside it in them is not meant
                let above = self.cfg.root.starts_with(&full);
                let hides = |real: PathBuf| !sight.is_open(&real);
                let there = !above && full.exists() && super::tree::real(&full).is_some_and(hides);
                if there && !out.iter().any(|o| o == name) {
                    out.push(name.into());
                }
            }
        }
        out
    }

    /// The commands in the background that run now.
    fn alive(&self) -> Vec<Kept> {
        let mut all = Kept::all(self.state.dir());
        all.retain(Kept::alive);
        all
    }

    /// Waits until a command is over, says something, or the time is up.
    fn watch(&self, kept: &Kept, limit: Duration, said: Option<&Regex>, cancelled: &dyn Fn() -> bool) -> Waited {
        let (since, mut nap, mut read) = (Instant::now(), Duration::from_millis(2), None);
        loop {
            // looked at before the output is, or its last words could be missed
            let over = kept.end().is_some() || !kept.alive();
            if let Some(said) = said
                && let now = Some(kept.size())
                && (now != read || over)
            {
                read = now;
                if let Some(at) = kept.text().lines().position(|l| said.is_match(l)) {
                    return Waited::Said(at + 1);
                }
            }
            if over {
                return Waited::Over;
            }
            if since.elapsed() >= limit || cancelled() {
                return Waited::Still;
            }
            std::thread::sleep(nap.min(limit.saturating_sub(since.elapsed())));
            nap = (nap * 2).min(Duration::from_millis(40));
        }
    }

    /// The end of a kept command, told once: from here on its number names saved output like any other.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn over(
        &mut self,
        tree: &Tree,
        kept: &Kept,
        what: &str,
        ran: &Ran,
        why: Option<&str>,
        share: usize,
        events: &mut Vec<Event>,
    ) -> (String, bool) {
        if kept.spec.helper.is_some() {
            let out = self.report(kept, ran, why, share.max(PROGRESS), events);
            self.put_away(kept, &ran.output);
            return out;
        }
        let (mut out, ok) = self.told(tree, what, ran, why, kept.n, share, events);
        out.push_str(&self.walled(ok, !kept.spec.wrap.is_empty(), &kept.spec.command, &ran.output));
        out.push_str(&kept.end().map_or(String::new(), |e| e.mended.said()));
        if kept.left() {
            kept.mark_told();
            out.push_str(&format!("what it started still runs, as @{} (stop @{0})\n", kept.n));
        } else {
            self.put_away(kept, &ran.output);
        }
        (out, ok)
    }

    fn put_away(&mut self, kept: &Kept, output: &str) {
        self.state.log_as(kept.n, output);
        self.commands.told.remove(&kept.n);
        self.commands.screens.remove(&kept.n);
        kept.remove();
    }

    /// How a command ended and what of its output is worth telling.
    #[allow(clippy::too_many_arguments)]
    fn told(
        &mut self,
        tree: &Tree,
        what: &str,
        ran: &Ran,
        why: Option<&str>,
        n: u32,
        share: usize,
        events: &mut Vec<Event>,
    ) -> (String, bool) {
        let (ok, end) = ending(ran, why);
        let line = what.split_once(' ').map_or(what, |(_, line)| line);
        events.push(Event::Step(format!("{}$ {line} · {end}", if ok { "" } else { "✗ " })));
        let name = format!("@{n}");
        let shown = exec::digest(&ran.output, ok, share.saturating_sub(300).min(LONGEST_OUTPUT), &name);
        let saved = if shown.trim_end() == ran.output.trim_end() {
            String::new()
        } else {
            format!(" · {} lines saved as {name}", ran.output.lines().count())
        };
        let mut out = format!("== {what} · {end}, {:.1}s{saved}\n{shown}", ran.took.as_secs_f32());
        if !ok {
            out.push_str(&self.sources(tree, &shown, events));
        }
        (out, ok)
    }

    /// What a running command has said since it was last told of.
    pub(super) fn progress(&mut self, kept: &Kept, most: usize) -> String {
        if kept.spec.helper.is_some() {
            return "(no report yet)\n".into();
        }
        if let Some(shown) = kept.shown() {
            return self.progress_on(kept, shown, most);
        }
        let text = kept.text();
        // its last line may not be whole yet
        let whole = text.matches('\n').count();
        let told = self.commands.told.insert(kept.n, whole).unwrap_or(0).min(whole);
        let shown = exec::digest_after(&text, told, true, most, &format!("@{}", kept.n));
        match (shown.trim().is_empty(), told) {
            (true, 0) => "(nothing printed yet)\n".into(),
            (true, _) => "(nothing new)\n".into(),
            _ => shown,
        }
    }

    /// Hands each task to a helper, and waits for the reports of those that are not to go on in the background.
    pub(super) fn helpers(
        &mut self,
        tree: &mut Tree,
        briefs: &[&Brief],
        share: usize,
        events: &mut Vec<Event>,
    ) -> (String, bool) {
        let before = stamps(tree);
        let (mut out, mut good, mut held) = (String::new(), true, Vec::new());
        for brief in briefs {
            match self.hand_over(brief) {
                Ok(helper) => held.push((helper, brief.start)),
                Err(why) => {
                    good = false;
                    events.push(Event::Step(format!("✗ {} · not started", clip(&brief.label(), 160))));
                    out.push_str(&format!("!! {}: {why}\n", clip(&brief.label(), 100)));
                }
            }
        }
        let share = share / held.len().max(1);
        for (held, start) in held {
            let kept = held.kept.clone();
            let line = first_line(&kept.spec.command);
            events.push(Event::Step(format!("{line} · @{}", kept.n)));
            let waited = if start {
                Waited::Still
            } else {
                let running = Running::begin();
                let left = self.commands.until.saturating_duration_since(Instant::now());
                self.watch(&kept, left, None, &|| running.cancelled())
            };
            tree.refresh();
            if let (Waited::Over, Some((ran, why))) = (waited, kept.ran()) {
                held.done();
                let (told, ok) = self.over(tree, &kept, &line, &ran, why.as_deref(), share, events);
                out.push_str(&told);
                good &= ok;
                continue;
            }
            self.commands.children.push(held.let_go());
            let n = kept.n;
            out.push_str(&match start {
                true => format!("== @{n} {line} · at work. It ends with your turn: wait @{n} before you finish\n"),
                false => format!("== @{n} {line} · still at work; wait @{n} again\n"),
            });
        }
        out.push_str(&self.changed(tree, before, events));
        (out, good)
    }

    fn hand_over(&mut self, brief: &Brief) -> Result<kept::Held, String> {
        let names = &self.cfg.helpers;
        let Some(keeper) = self.cfg.keeper.clone().filter(|_| !names.is_empty()) else {
            return Err("there are no helpers here; do it yourself".into());
        };
        if let Some(name) = brief.name.as_ref().filter(|n| !names.contains(n)) {
            return Err(format!("there is no @{name} here: {}", names.join(", ")));
        }
        if brief.edit && !self.cfg.write {
            return Err("this turn only reads, and so do its helpers: use agent".into());
        }
        if self.alive().len() >= kept::MOST {
            return Err(format!("{} run in the background already; stop one first", kept::MOST));
        }
        let failed = |e: std::io::Error| format!("could not start: {e}");
        let n = self.state.next_log();
        let tasks = super::helper::hand_over(self.state.dir(), n, brief).map_err(failed)?;
        let mut spec = Spec::new(&brief.label(), &self.cfg.root, &[], self.cfg.owner, Input::None);
        spec.helper = Some(tasks);
        kept::begin(self.state.dir(), n, &keeper, spec).map_err(failed)
    }

    /// A helper's report, or why there is none.
    fn report(
        &self,
        kept: &Kept,
        ran: &Ran,
        why: Option<&str>,
        most: usize,
        events: &mut Vec<Event>,
    ) -> (String, bool) {
        let (n, line, ok) = (
            kept.n,
            first_line(&kept.spec.command),
            ran.code == Some(0) && why.is_none(),
        );
        let end = match (ok, why) {
            (true, _) => "done",
            (_, Some(why)) => why,
            _ => "failed",
        };
        events.push(Event::Step(format!(
            "{}@{n} {end} · {line}",
            if ok { "" } else { "✗ " }
        )));
        let text = ran.output.trim();
        let (mut shown, mut left) = (text, String::new());
        if text.len() > most {
            // whole lines, unless the first alone is too long
            let mut at = text.floor_char_boundary(most);
            at = text[..at].rfind('\n').filter(|at| *at > 0).unwrap_or(at);
            shown = &text[..at];
            let (next, all) = (shown.lines().count() + 1, text.lines().count());
            left = format!("… cut here: show @{n}:{next}-{all}\n");
        }
        let took = ran.took.as_secs_f32();
        (format!("== @{n} {line} · {end}, {took:.0}s\n{shown}\n{left}"), ok)
    }

    /// `wait @N`: until each is over, or one says `text`, or the time is up.
    pub(super) fn wait(
        &mut self,
        tree: &mut Tree,
        ids: &[u32],
        secs: Option<u64>,
        text: Option<&str>,
        share: usize,
        events: &mut Vec<Event>,
    ) -> (Result<String, String>, bool) {
        let said = match text.map(|t| match t.strip_prefix('/').and_then(|t| t.strip_suffix('/')) {
            Some(regex) if !regex.is_empty() => Regex::new(regex),
            _ => Regex::new(&regex::escape(t)),
        }) {
            Some(Err(e)) => return (Err(format!("not a regex: {e}")), false),
            Some(Ok(said)) => Some(said),
            None => None,
        };
        let all = match self.chosen(ids) {
            Ok(all) => all,
            Err(why) => return (Err(why), false),
        };
        let limit = secs.map_or(self.cfg.timeout, Duration::from_secs).min(LONGEST_CALL);
        let until = (Instant::now() + limit).min(self.commands.until);
        let before = stamps(tree);
        let (mut out, mut good) = (String::new(), true);
        let count = all.len();
        for kept in all {
            let (n, line) = (kept.n, first_line(&kept.spec.command));
            let left = until.saturating_duration_since(Instant::now());
            let waited = {
                let running = Running::begin();
                self.watch(&kept, left, said.as_ref(), &|| running.cancelled())
            };
            tree.refresh();
            let ago = kept.running_for().as_secs();
            match (waited, kept.ran()) {
                (Waited::Said(at), None) => {
                    let text = kept.text();
                    let line = clip(text.lines().nth(at - 1).unwrap_or(""), 300);
                    out.push_str(&format!(
                        "== @{n} says so on line {at}: {line}\n{}",
                        self.progress(&kept, PROGRESS)
                    ));
                }
                (waited, Some((ran, why))) => {
                    let what = format!("@{n} {line}");
                    let (told, ok) = self.over(tree, &kept, &what, &ran, why.as_deref(), share / count, events);
                    out.push_str(&told);
                    good &= ok;
                    if said.is_some() && !matches!(waited, Waited::Said(_)) {
                        good = false;
                        out.push_str("it is over without having said that\n");
                    }
                }
                (_, None) => {
                    let yet = if said.is_some() { ", and has not said that" } else { "" };
                    out.push_str(&format!(
                        "== @{n} {line} · still runs after {ago}s{yet}\n{}",
                        self.progress(&kept, PROGRESS)
                    ));
                    events.push(Event::Step(format!("@{n} still runs · {line}")));
                }
            }
        }
        out.push_str(&self.changed(tree, before, events));
        (Ok(out), good)
    }

    /// The commands a step names; with no name, the one started last that still runs.
    pub(super) fn chosen(&self, ids: &[u32]) -> Result<Vec<Kept>, String> {
        if ids.is_empty() {
            let last = Kept::all(self.state.dir()).pop();
            return last.map(|k| vec![k]).ok_or("nothing runs in the background".into());
        }
        let find = |n: &u32| {
            Kept::at(self.state.dir(), *n).ok_or_else(|| match self.state.read_log(*n) {
                Ok(_) => format!("@{n} is over and was told of; show @{n} has its output"),
                Err(why) => why,
            })
        };
        ids.iter().map(find).collect()
    }

    pub(super) fn stop(&mut self, tree: &mut Tree, ids: &[u32], events: &mut Vec<Event>) -> Result<String, String> {
        let mut out = String::new();
        for kept in self.chosen(ids)? {
            let (n, line) = (kept.n, first_line(&kept.spec.command));
            if !kept.stop() {
                return Err(format!("{out}@{n} did not end when it was told to"));
            }
            let news = self.progress(&kept, PROGRESS);
            events.push(Event::Step(format!("stop @{n} · {line}")));
            out.push_str(&format!("== stopped @{n} {line}\n{news}"));
            self.put_away(&kept, &kept.text());
        }
        tree.refresh();
        Ok(out)
    }

    /// Commands that ended in the background since the last call. It costs nothing to say so here, and a question
    /// that is asked for nothing costs a round trip.
    pub(super) fn news(&mut self) -> String {
        let mut out = String::new();
        for kept in Kept::all(self.state.dir()) {
            if kept.alive() {
                continue;
            }
            let Some((ran, why)) = kept.ran() else { continue };
            if kept.spec.helper.is_some() {
                // it was asked for, so it is not left to be asked for again
                out.push_str(&self.report(&kept, &ran, why.as_deref(), REPORT, &mut Vec::new()).0);
            } else if !kept.is_told() {
                let how = ending(&ran, why.as_deref()).1;
                let (n, line) = (kept.n, first_line(&kept.spec.command));
                let took = ran.took.as_secs_f32();
                out.push_str(&format!("== @{n} is over: {line} · {how}, {took:.1}s (show @{n})\n"));
            }
            self.put_away(&kept, &ran.output);
        }
        out
    }

    /// The files that are others than `before`.
    pub(super) fn changed(&self, tree: &Tree, before: Option<super::Stamps>, events: &mut Vec<Event>) -> String {
        let Some(before) = before else { return String::new() };
        let after = stamps(tree).unwrap_or_default();
        let mut changed: Vec<String> = after
            .iter()
            .filter(|(path, stamp)| before.get(*path) != Some(stamp))
            .map(|(path, _)| path.clone())
            .collect();
        changed.extend(
            before
                .keys()
                .filter(|p| !after.contains_key(*p))
                .map(|p| format!("{p} (gone)")),
        );
        changed.sort();
        if changed.is_empty() {
            return String::new();
        }
        let path = |p: &String| self.cfg.root.join(p.trim_end_matches(" (gone)"));
        events.extend(changed.iter().map(|p| Event::Touched(path(p))));
        format!("it changed {}\n", some(&changed, 8))
    }

    /// The source at the places a failure names, unless the output already quotes it.
    fn sources(&mut self, tree: &Tree, shown: &str, events: &mut Vec<Event>) -> String {
        let mut out = String::new();
        let mut done: Vec<(String, usize)> = Vec::new();
        for (path, line) in exec::places(shown) {
            if done.len() == 4 {
                break;
            }
            let Some(Found::File(path)) = tree.resolve(&path) else {
                continue;
            };
            let Ok(file) = tree.load(&path) else { continue };
            let text = file.line(line).trim();
            if text.is_empty() || shown.contains(text) || done.iter().any(|(p, l)| *p == path && l.abs_diff(line) < 5) {
                continue;
            }
            let (mut a, mut b) = (line.saturating_sub(3).max(1), (line + 2).min(file.len()));
            let mut within = String::new();
            if let Some(i) = code::enclosing(file.symbols(), line) {
                let s = &file.symbols()[i];
                (a, b) = (a.max(s.doc), b.min(s.end));
                within = format!(" in {}", file.label(i));
            }
            out.push_str(&format!("== {path}:{a}-{b}{within}\n"));
            out.push_str(&self.listing(&file, a, b, usize::MAX));
            events.push(Event::Read(self.cfg.root.join(&path)));
            done.push((path, line));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codexs_sandbox_is_held_to_what_the_owner_took_back() {
        let wrap = [
            "codex",
            "sandbox",
            "-c",
            "sandbox_mode=\"workspace-write\"",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "--",
        ];
        let wrap = wrap.map(String::from);
        let now = |edit, net| cage::Access {
            edit,
            net,
            ..Default::default()
        };
        assert_eq!(tightened(&wrap, &now(true, true)), wrap);
        let less = tightened(&wrap, &now(false, false));
        assert_eq!(less[3], "sandbox_mode=\"read-only\"");
        assert_eq!(less[5], "sandbox_workspace_write.network_access=false");
        assert_eq!((less.len(), &less[6]), (wrap.len(), &wrap[6]));
    }
}

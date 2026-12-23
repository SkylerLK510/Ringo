//! The commands agents left running in the background (`workbench::kept`), as the shell shows them to the owner: which
//! there are, how one ended when nobody was there to hear it, and how to stop one.
use super::*;
use workbench::kept::Kept;

/// How old the list may get. Looking costs a few small files.
const FRESH: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct Behind {
    pub agent: Agent,
    pub line: String,
    kept: Kept,
}

impl Behind {
    /// What the owner types for it: `claude@3`.
    pub fn name(&self) -> String {
        format!("{}@{}", self.agent.name(), self.kept.n)
    }

    pub fn age(&self) -> Duration {
        self.kept.running_for()
    }
}

impl Session {
    pub fn background(&self) -> &[Behind] {
        &self.background
    }

    /// What ended with no turn of its agent there to be told, a line each, once.
    pub fn background_news(&mut self) -> Vec<String> {
        std::mem::take(&mut self.background_news)
    }

    fn all_behind(&self) -> Vec<Behind> {
        let agents = fs::read_dir(self.dir.join("native")).into_iter().flatten().flatten();
        let mut all = Vec::new();
        for agent in agents.filter_map(|e| Agent::from_name(e.file_name().to_str()?)) {
            // a helper is a job, and shown as one
            for kept in Kept::all(&self.tool_folder(agent))
                .into_iter()
                .filter(|k| k.spec.helper.is_none())
            {
                let line = parse::short(&kept.spec.command, 80);
                all.push(Behind { agent, line, kept });
            }
        }
        all.sort_by_key(|b| (b.agent.name(), b.kept.n));
        all
    }

    /// Looks again when the last look is old. True when there is something new to show.
    pub(super) fn look_behind(&mut self) -> bool {
        if self.background_at.is_some_and(|at| at.elapsed() < FRESH) {
            return false;
        }
        self.background_at = Some(Instant::now());
        let mut now = self.all_behind();
        now.retain(|b| b.kept.alive());
        let same = |a: &Behind, b: &Behind| a.name() == b.name();
        let gone: Vec<Behind> = std::mem::take(&mut self.background)
            .into_iter()
            .filter(|old| !now.iter().any(|b| same(b, old)))
            .collect();
        for old in &gone {
            // a turn at work hears of it from its tool, and one that was told has put it away
            if self.busy_for(old.agent).is_some() || !old.kept.dir.exists() {
                continue;
            }
            let Some((ran, why)) = old.kept.ran() else { continue };
            let end = why.unwrap_or_else(|| ran.code.map_or("ended by a signal".into(), |c| format!("exit {c}")));
            let name = old.name();
            self.background_news.push(format!(
                "{name} is over: {} · {end} (/show {name}; {} is told at its next step)",
                old.line,
                old.agent.name()
            ));
        }
        self.background = now;
        !gone.is_empty() || !self.background.is_empty() // the clocks of those that run go on
    }

    pub(super) fn next_look_behind(&self) -> Option<Instant> {
        let at = self.background_at.filter(|_| !self.background.is_empty())?;
        Some(at + FRESH)
    }

    fn one_behind(&self, agent: Option<Agent>, n: u32) -> Result<Option<Behind>, String> {
        let mut found = self.all_behind();
        found.retain(|b| b.kept.n == n && agent.is_none_or(|a| a == b.agent));
        match found.as_slice() {
            [_, _, ..] => {
                let names: Vec<String> = found.iter().map(Behind::name).collect();
                Err(format!("which one: {}?", names.join(" or ")))
            }
            _ => Ok(found.pop()),
        }
    }

    /// `/kill claude@3`: stops the command and what it started.
    pub fn stop_behind(&mut self, agent: Option<Agent>, n: u32) -> Result<String, String> {
        let behind = self.one_behind(agent, n)?.filter(|b| b.kept.alive());
        let behind = behind.ok_or(format!("no command @{n} runs in the background"))?;
        behind.kept.ask_to_stop();
        self.background_at = None;
        Ok(format!("stopping {}: {}", behind.name(), behind.line))
    }

    /// `/show claude@3`: the end of its output.
    pub fn show_behind(&self, agent: Option<Agent>, n: u32) -> Result<String, String> {
        let (name, text) = match self.one_behind(agent, n)? {
            Some(b) => (format!("{}: {}", b.name(), b.line), b.kept.text()),
            // told already: what is left of it is its saved output
            None => {
                let agent = agent.ok_or(format!(
                    "no command @{n} here; for saved output name the agent: claude@{n}"
                ))?;
                let file = self.tool_folder(agent).join("logs").join(n.to_string());
                let text = fs::read_to_string(file).map_err(|_| format!("{} has no output @{n}", agent.name()))?;
                (format!("{}@{n}", agent.name()), text)
            }
        };
        let lines: Vec<&str> = text.lines().collect();
        let last = lines[lines.len().saturating_sub(40)..].join("\n");
        Ok(format!("{name}: its last lines of {}\n{last}", lines.len()))
    }

    pub(super) fn end_background(&self) {
        for command in self.all_behind() {
            command.kept.ask_to_stop();
        }
    }

    /// The commands of a conversation that is over: nobody can wait for them or stop them any more.
    pub(super) fn end_behind(&self, state: &Path) {
        for kept in Kept::all(state) {
            kept.ask_to_stop();
        }
    }
}

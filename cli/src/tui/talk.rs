//! Multi-agent `/discuss` orchestration state machine (SRP).
//!
//! Extracted from `tui.rs` so `App` handles only UI rendering and job dispatch, while [`Talk`]
//! owns participant ordering, prompt framing, turn-limit and agreement termination, and owner
//! interjections.

use ringo_cli::{Agent, Status};
use std::time::Instant;

/// How many times each agent speaks in a talk (`/discuss`) at most, a line of the owner's aside:
/// with `n` agents a talk is at most `n * TALK_ROUNDS` turns.
pub(super) const TALK_ROUNDS: usize = 2;

/// What a talk's first speaker is told of how it works, so it writes its part and leaves the
/// carrying to Ringo.
pub(super) const TALK_RELAY: &str = "Your reply is shown to them and theirs come back to you here, so write only your own part: do not \
                          try to reach them, and do not speak for them.";

/// Whether a reply in a talk adds nothing: the one word its turn was asked for.
pub(super) fn agreed(reply: &str) -> bool {
    reply.trim().trim_end_matches(['.', '!']).eq_ignore_ascii_case("agreed")
}

/// Names as a sentence lists them: `a, b and c`.
pub(super) fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}

/// A validated `/discuss` opening plan ready for `App` to launch.
pub(super) struct TalkPlan {
    pub(super) order: Vec<Agent>,
    pub(super) prompt: String,
    pub(super) owner_words: Option<String>,
    pub(super) banner: String,
}

/// Next action decided by [`Talk::advance`] after a turn ends.
pub(super) enum TalkStep {
    Next {
        agent: Agent,
        prompt: String,
        owner_words: Option<String>,
        owner_spoke: bool,
    },
    Over(String),
}

/// The agents' talk under way (`/discuss`): they take turns in the conversation they share, each
/// answering what the others said, until none has more to add or each has spoken `TALK_ROUNDS`
/// times.
#[derive(Clone)]
pub(super) struct Talk {
    pub(super) order: Vec<Agent>,
    /// Whose turn runs now (in `order`), and its job (0 when restored paused before resuming).
    pub(super) at: usize,
    pub(super) job: usize,
    /// Jobs launched in this shell process, total turns taken (survives restart), and round limit.
    pub(super) jobs: Vec<usize>,
    pub(super) count: usize,
    pub(super) limit: usize,
    /// Replies in a row that added nothing.
    pub(super) passes: usize,
    /// The owner's lines since the running turn began, which the next speaker hears.
    pub(super) said: Vec<String>,
    /// True after a restart until the owner explicitly resumes with `/discuss`.
    pub(super) paused: bool,
    /// True when the saved talk had an in-flight turn that the restart interrupted.
    pub(super) was_running: bool,
    /// Seconds elapsed before a restart.
    pub(super) prior_elapsed: u64,
    pub(super) started: Instant,
}

impl Talk {
    /// Validates participants and topic, rotates the speaking order, and builds the opening prompt
    /// and status banner.
    pub(super) fn plan(
        named: Vec<Agent>,
        available: &[Agent],
        main: Agent,
        topic: String,
        separate: bool,
        has_conversation: impl Fn(Agent) -> bool,
    ) -> Result<TalkPlan, String> {
        if separate {
            return Err("the agents work separately here, so none hears the others: /together first".into());
        }
        let mut order: Vec<Agent> = if named.is_empty() {
            available.iter().copied().filter(|a| a.spec().read).collect()
        } else {
            Vec::new()
        };
        for agent in named {
            if !available.contains(&agent) {
                return Err(format!("{} is not set up here; /setup adds it", agent.name()));
            }
            if !agent.spec().read {
                return Err(format!(
                    "{0} works only in its own copy of the folder, where it hears no one: a talk is for agents \
                                    that work here",
                    agent.name()
                ));
            }
            if !order.contains(&agent) {
                order.push(agent);
            }
        }
        if order.len() < 2 {
            return Err(format!(
                "a talk takes two agents that work in this folder, and here there is {}: /setup adds another, \
                                /agent add makes a specialist of your own",
                order
                    .first()
                    .map_or("none".to_string(), |a| format!("only {}", a.name()))
            ));
        }
        if topic.is_empty() && !order.iter().any(|a| has_conversation(*a)) {
            return Err(
                "say what they should talk over: /discuss TOPIC (alone, it is the last turn, and there is none yet)"
                    .into(),
            );
        }
        // The agent the owner talks to opens a topic. With none it is the last turn they talk over,
        // which that agent took, so the others answer it first.
        let main_pos = order.iter().position(|a| *a == main);
        let opens = match (main_pos, topic.is_empty()) {
            (Some(at), false) => at,
            (Some(at), true) => (at + 1) % order.len(),
            (None, _) => 0,
        };
        order.rotate_left(opens);

        let names: Vec<&str> = order.iter().map(|a| a.name()).collect();
        let others = listed(&names[1..]);
        let prompt = match topic.is_empty() {
            false => format!(
                "I want you and {others} to talk this over; I am reading along: {topic}\n\n{TALK_RELAY} You \
                              speak first. Say what you think and what you would do, in a few short paragraphs. Look at the \
                              files if it helps; change nothing."
            ),
            true => format!(
                "I want you and {others} to talk the last turn above over; I am reading along.\n\n{TALK_RELAY} \
                             You speak first. Say where you agree with it, where you differ and why, and what you would do, \
                             in a few short paragraphs. Look at the files if it helps; change nothing."
            ),
        };
        let banner = format!(
            "  {} talk it over, one at a time, looking but not touching · at most {TALK_ROUNDS} turns each · a line \
                         of yours joins in · Esc stops them",
            listed(&names)
        );
        Ok(TalkPlan {
            order,
            prompt,
            owner_words: (!topic.is_empty()).then_some(topic),
            banner,
        })
    }

    /// Creates an active [`Talk`] state once the opening turn `job` has launched.
    pub(super) fn start(order: Vec<Agent>, job: usize) -> Self {
        let limit = order.len() * TALK_ROUNDS;
        Self {
            order,
            at: 0,
            job,
            jobs: vec![job],
            count: 1,
            limit,
            passes: 0,
            said: Vec::new(),
            paused: false,
            was_running: false,
            prior_elapsed: 0,
            started: Instant::now(),
        }
    }

    /// Serializes this talk for `resume.json`.
    pub(super) fn to_kept(&self, running: bool) -> ringo_cli::KeptTalk {
        ringo_cli::KeptTalk {
            order: self.order.iter().map(|a| a.name().to_string()).collect(),
            at: self.at,
            job: self.job,
            count: self.count,
            limit: self.limit,
            passes: self.passes,
            said: self.said.clone(),
            was_running: running,
            elapsed_secs: self.elapsed_secs(),
        }
    }

    /// Restores a saved talk in the paused state so a restart never auto-starts a turn.
    pub(super) fn from_kept(kept: &ringo_cli::KeptTalk) -> Result<Self, String> {
        let mut order = Vec::with_capacity(kept.order.len());
        for name in &kept.order {
            let agent = Agent::from_name(name).ok_or_else(|| format!("agent `{name}` is no longer set up"))?;
            order.push(agent);
        }
        if order.len() < 2 {
            return Err("saved talk has fewer than two agents".into());
        }
        if kept.at >= order.len() {
            return Err("saved talk speaker index is out of range".into());
        }
        let limit = kept.limit.max(order.len());
        Ok(Self {
            order,
            at: kept.at,
            job: 0,
            jobs: Vec::new(),
            count: kept.count.max(1),
            limit,
            passes: kept.passes,
            said: kept.said.clone(),
            paused: true,
            was_running: kept.was_running,
            prior_elapsed: kept.elapsed_secs,
            started: Instant::now(),
        })
    }

    pub(super) fn elapsed_secs(&self) -> u64 {
        self.prior_elapsed.saturating_add(self.started.elapsed().as_secs())
    }

    /// Human-readable status banner shown after a restart.
    pub(super) fn paused_banner(&self) -> String {
        let names: Vec<&str> = self.order.iter().map(|a| a.name()).collect();
        let state = if self.was_running {
            format!("{}'s turn was interrupted", self.order[self.at].name())
        } else {
            let next = self.order[(self.at + 1) % self.order.len()];
            format!("next: {}", next.name())
        };
        let said_note = if self.said.is_empty() {
            String::new()
        } else if self.said.len() == 1 {
            " · 1 line of yours waiting".into()
        } else {
            format!(" · {} lines of yours waiting", self.said.len())
        };
        format!(
            "  a talk is open ({}) · {}/{} turns · {state}{said_note} · /discuss goes on with it, /discuss stop puts it away",
            listed(&names),
            self.count,
            self.limit
        )
    }

    /// Prepares the next turn when the owner explicitly resumes a paused talk.
    pub(super) fn prepare_resume(&mut self) -> Result<(Agent, String, Option<String>, bool), String> {
        let said = std::mem::take(&mut self.said);
        let owner_spoke = !said.is_empty();
        let adds = if owner_spoke {
            format!("I add: {}\n\n", said.join("\n"))
        } else {
            String::new()
        };
        if self.was_running {
            let speaker = self.order[self.at];
            let others: Vec<&str> = self.order.iter().filter(|a| **a != speaker).map(|a| a.name()).collect();
            let prompt = format!(
                "{adds}Ringo restarted while your previous turn in this talk was running, so it was interrupted. \
                 Pick up the talk with {}: write only your own part (where you agree, where you differ and why, \
                 what you would do, in a few short paragraphs; change nothing). If you have nothing to add, reply \
                 with the one word AGREED.",
                listed(&others)
            );
            self.paused = false;
            self.was_running = false;
            return Ok((speaker, prompt, owner_spoke.then(|| said.join("\n")), owner_spoke));
        }
        if !owner_spoke && self.count >= self.limit {
            return Err("the saved talk has already reached its round limit; /discuss TOPIC starts a new one".into());
        }
        self.at = (self.at + 1) % self.order.len();
        let next = self.order[self.at];
        let others: Vec<&str> = self.order.iter().filter(|a| **a != next).map(|a| a.name()).collect();
        let prompt = format!(
            "{adds}Go on with the talk: answer what {} said above{}. Write only your own part: where \
                              you agree, where you differ and why, what you would do, in a few short paragraphs; change \
                              nothing. If you have nothing to add, reply with the one word AGREED.",
            listed(&others),
            if owner_spoke { ", and what I add" } else { "" }
        );
        self.paused = false;
        Ok((next, prompt, owner_spoke.then(|| said.join("\n")), owner_spoke))
    }

    /// Advances the state machine after the current turn ends with `status` and `reply`.
    pub(super) fn advance(&mut self, status: &Status, reply: &str) -> TalkStep {
        let (done, speaker) = (*status == Status::Done, self.order[self.at]);
        self.passes = if done && agreed(reply) { self.passes + 1 } else { 0 };
        let rounds = self.limit / self.order.len();
        let over = match status {
            Status::Done if !self.said.is_empty() => None, // the owner spoke: the next one answers them
            Status::Done if self.passes + 1 >= self.order.len() => Some("no one has more to add".to_string()),
            Status::Done if self.count >= self.limit => Some(format!(
                "each has spoken {}",
                match rounds {
                    1 => "once".into(),
                    2 => "twice".into(),
                    n => format!("{n} times"),
                }
            )),
            Status::Done => None,
            Status::Cancelled => Some("stopped".into()),
            _ => Some(format!("{}'s turn failed", speaker.name())),
        };
        if let Some(why) = over {
            return TalkStep::Over(why);
        }

        self.at = (self.at + 1) % self.order.len();
        let next = self.order[self.at];
        let others: Vec<&str> = self.order.iter().filter(|a| **a != next).map(|a| a.name()).collect();
        let said = std::mem::take(&mut self.said);
        let owner_spoke = !said.is_empty();
        let adds = if owner_spoke {
            format!("I add: {}\n\n", said.join("\n"))
        } else {
            String::new()
        };
        let prompt = format!(
            "{adds}Go on with the talk: answer what {} said above{}. Write only your own part: where \
                              you agree, where you differ and why, what you would do, in a few short paragraphs; change \
                              nothing. If you have nothing to add, reply with the one word AGREED.",
            listed(&others),
            if owner_spoke { ", and what I add" } else { "" }
        );
        TalkStep::Next {
            agent: next,
            prompt,
            owner_words: owner_spoke.then(|| said.join("\n")),
            owner_spoke,
        }
    }

    /// Records the newly launched turn `job` after [`TalkStep::Next`] or [`Talk::prepare_resume`].
    pub(super) fn record_launched(&mut self, job: usize, owner_spoke: bool) {
        self.job = job;
        self.jobs.push(job);
        self.count += 1;
        self.paused = false;
        self.was_running = false;
        if owner_spoke {
            self.passes = 0;
        }
    }

    /// Records the re-launched turn `job` for an interrupted speaker without double-counting `count`.
    pub(super) fn record_resumed_interrupted(&mut self, job: usize, owner_spoke: bool) {
        self.job = job;
        self.jobs.push(job);
        self.paused = false;
        self.was_running = false;
        if owner_spoke {
            self.passes = 0;
        }
    }

    /// Queues an owner interjection for the next speaker and extends the round limit.
    pub(super) fn join(&mut self, line: String) -> String {
        self.said.push(line);
        self.limit = self.limit.max(self.count + self.order.len());
        let next = if self.was_running {
            self.order[self.at]
        } else {
            self.order[(self.at + 1) % self.order.len()]
        };
        if self.paused {
            format!("  ↳ saved for {} · /discuss goes on with the talk", next.name())
        } else {
            format!("  ↳ {} hears this next, and the talk goes on", next.name())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agreed_recognizes_case_and_trailing_punctuation() {
        assert!(agreed("AGREED"));
        assert!(agreed("  agreed. "));
        assert!(agreed("Agreed!"));
        assert!(!agreed("I agree with most of that"));
    }

    #[test]
    fn listed_formats_natural_english() {
        assert_eq!(listed(&[]), "");
        assert_eq!(listed(&["claude"]), "claude");
        assert_eq!(listed(&["claude", "codex"]), "claude and codex");
        assert_eq!(listed(&["claude", "codex", "agy"]), "claude, codex and agy");
    }

    #[test]
    fn talk_state_machine_stops_on_agreement_or_round_limit() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();

        let mut talk = Talk::start(vec![claude, codex], 1);
        match talk.advance(&Status::Done, "AGREED") {
            TalkStep::Over(why) => assert_eq!(why, "no one has more to add"),
            TalkStep::Next { .. } => panic!("expected talk to end when 1 of 2 agrees"),
        }

        let mut talk2 = Talk::start(vec![claude, codex], 1);
        for next_job in 2..=4 {
            match talk2.advance(&Status::Done, "Here is my point") {
                TalkStep::Next { owner_spoke, .. } => {
                    assert!(!owner_spoke);
                    talk2.record_launched(next_job, owner_spoke);
                }
                TalkStep::Over(why) => panic!("unexpected end before round limit: {why}"),
            }
        }
        match talk2.advance(&Status::Done, "Final point") {
            TalkStep::Over(why) => assert_eq!(why, "each has spoken twice"),
            TalkStep::Next { .. } => panic!("expected talk to end after TALK_ROUNDS rounds"),
        }
    }

    #[test]
    fn talk_survives_restart_at_every_step_without_auto_starting() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();

        // 1. Mid-turn (was_running = true), with an owner interjection already queued.
        let mut talk = Talk::start(vec![claude, codex], 1);
        talk.join("keep it minimal".into());
        let saved = talk.to_kept(true);
        assert_eq!((saved.at, saved.count, saved.limit, saved.was_running), (0, 1, 4, true));
        assert_eq!(saved.said, vec!["keep it minimal".to_string()]);
        let mut restored = Talk::from_kept(&saved).unwrap();
        assert!(restored.paused && restored.was_running);
        assert!(restored.paused_banner().contains("interrupted"));
        let (speaker, prompt, owner_words, owner_spoke) = restored.prepare_resume().unwrap();
        assert_eq!(speaker, claude);
        assert!(owner_spoke && owner_words.as_deref() == Some("keep it minimal"));
        assert!(prompt.contains("restarted") && prompt.contains("keep it minimal"));
        restored.record_resumed_interrupted(7, owner_spoke);
        assert_eq!(restored.count, 1, "re-running interrupted turn must not double-count");

        // 2. Between turns with one AGREED pass preserved.
        let mut talk2 = Talk::start(vec![claude, codex], 1);
        talk2.passes = 1;
        let saved2 = talk2.to_kept(false);
        let mut restored2 = Talk::from_kept(&saved2).unwrap();
        assert!(restored2.paused && !restored2.was_running);
        assert!(restored2.paused_banner().contains("next: codex"));
        let (next, _, _, spoke) = restored2.prepare_resume().unwrap();
        assert_eq!(next, codex);
        restored2.record_launched(9, spoke);
        assert_eq!(restored2.count, 2);
        match restored2.advance(&Status::Done, "AGREED") {
            TalkStep::Over(why) => assert_eq!(why, "no one has more to add"),
            TalkStep::Next { .. } => panic!("preserved pass should finish the talk on next AGREED"),
        }

        // 3. Restart at round limit: refuses without owner line, extends with owner line.
        let mut at_limit = Talk::start(vec![claude, codex], 1);
        at_limit.count = at_limit.limit;
        let saved_limit = at_limit.to_kept(false);
        let mut restored_limit = Talk::from_kept(&saved_limit).unwrap();
        assert!(restored_limit.prepare_resume().is_err());
        restored_limit.join("one more angle".into());
        let (speaker, _, _, owner_spoke) = restored_limit.prepare_resume().unwrap();
        assert_eq!(speaker, codex);
        assert!(owner_spoke);

        // 4. Invalid agent or out-of-range index fails cleanly.
        let mut bad = saved2.clone();
        bad.at = 99;
        assert!(Talk::from_kept(&bad).is_err());
        let mut bad_agent = saved2;
        bad_agent.order = vec!["nonexistent".into(), "codex".into()];
        assert!(Talk::from_kept(&bad_agent).is_err());
    }
}

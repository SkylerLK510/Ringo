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
pub(super) struct Talk {
    pub(super) order: Vec<Agent>,
    /// Whose turn runs now (in `order`), and its job.
    pub(super) at: usize,
    pub(super) job: usize,
    /// Its turns so far, the running one included, and the most it may take: a line of the owner's adds a round.
    pub(super) jobs: Vec<usize>,
    pub(super) limit: usize,
    /// Replies in a row that added nothing.
    pub(super) passes: usize,
    /// The owner's lines since the running turn began, which the next speaker hears.
    pub(super) said: Vec<String>,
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
            limit,
            passes: 0,
            said: Vec::new(),
            started: Instant::now(),
        }
    }

    /// Advances the state machine after the current turn ends with `status` and `reply`.
    pub(super) fn advance(&mut self, status: &Status, reply: &str) -> TalkStep {
        let (done, speaker) = (*status == Status::Done, self.order[self.at]);
        self.passes = if done && agreed(reply) { self.passes + 1 } else { 0 };
        let rounds = self.limit / self.order.len();
        let over = match status {
            Status::Done if !self.said.is_empty() => None, // the owner spoke: the next one answers them
            Status::Done if self.passes + 1 >= self.order.len() => Some("no one has more to add".to_string()),
            Status::Done if self.jobs.len() >= self.limit => Some(format!(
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

    /// Records the newly launched turn `job` after [`TalkStep::Next`].
    pub(super) fn record_launched(&mut self, job: usize, owner_spoke: bool) {
        self.job = job;
        self.jobs.push(job);
        if owner_spoke {
            self.passes = 0;
        }
    }

    /// Queues an owner interjection for the next speaker and extends the round limit.
    pub(super) fn join(&mut self, line: String) -> String {
        self.said.push(line);
        self.limit = self.limit.max(self.jobs.len() + self.order.len());
        let next = self.order[(self.at + 1) % self.order.len()];
        format!("  ↳ {} hears this next, and the talk goes on", next.name())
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
}

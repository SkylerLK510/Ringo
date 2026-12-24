//! Terminal alerts: a bell or a desktop notification when a turn ends or waits, and only when the owner is away.
//! The text never holds the task, a reply, a command or a file name: it can show on a locked screen.

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

/// `/alerts off|bell|notify`. The default is `bell`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Bell,
    Notify,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "bell" => Some(Self::Bell),
            "notify" => Some(Self::Notify),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Bell => "bell",
            Self::Notify => "notify",
        }
    }

    pub fn from_setting(value: Option<&str>) -> Self {
        value.and_then(Self::parse).unwrap_or(Self::Bell)
    }
}

/// Whether the terminal has focus. Unknown until the terminal reports a focus event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Focused,
    Away,
    Unknown,
}

/// What the owner is called back for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Finished,
    Stopped,
    NeedsYou,
}

/// Control characters in the project's name are removed: they would move the cursor or end the OSC sequence.
pub fn project_name(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).collect()
}

/// The alert's text. It always starts with a word: `OSC 9 ; 4` is a progress bar in iTerm2.
pub fn text(agent: &str, event: Event, project: &str) -> String {
    let verb = match event {
        Event::Finished => "finished",
        Event::Stopped => "stopped",
        Event::NeedsYou => "needs you",
    };
    format!("Ringo: {agent} {verb} · {}", project_name(project))
}

/// While the terminal has focus, stay quiet. A terminal that never reports focus counts as unknown: alert only
/// for a turn that took 20 seconds or more, and always for a question.
pub fn should_alert(focus: Focus, event: Event, turn: Duration) -> bool {
    match focus {
        Focus::Focused => false,
        Focus::Away => true,
        Focus::Unknown => event == Event::NeedsYou || turn >= Duration::from_secs(20),
    }
}

/// OSC 9 is documented by iTerm2 and known on a few other terminals. Elsewhere `notify` rings the bell.
pub fn notify_known(term_program: Option<&str>, wt_session: bool) -> bool {
    matches!(
        term_program,
        Some("iTerm.app" | "WezTerm" | "ghostty" | "Ghostty" | "vscode")
    ) || wt_session
}

/// The bytes to write: a bell, or OSC 9 with the text. None when alerts are off.
pub fn sequence(mode: Mode, text: &str, notify_ok: bool) -> Option<Vec<u8>> {
    match mode {
        Mode::Off => None,
        Mode::Bell => Some(b"\x07".to_vec()),
        Mode::Notify if notify_ok => {
            let mut out = b"\x1b]9;".to_vec();
            out.extend(text.as_bytes());
            out.push(0x07);
            Some(out)
        }
        Mode::Notify => Some(b"\x07".to_vec()),
    }
}

/// Several alerts within 2 seconds become one: the first goes at once, later ones in that window are dropped.
#[derive(Default)]
pub struct Coalesce {
    last: Option<Instant>,
}

impl Coalesce {
    pub fn take(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(2))
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// Write the alert when output is a terminal. Nothing is sent otherwise.
pub fn emit(mode: Mode, text: &str) -> bool {
    if mode == Mode::Off || !std::io::stdout().is_terminal() {
        return false;
    }
    let notify_ok = notify_known(
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        std::env::var_os("WT_SESSION").is_some(),
    );
    let Some(bytes) = sequence(mode, text, notify_ok) else {
        return false;
    };
    let mut out = std::io::stdout();
    out.write_all(&bytes).is_ok() && out.flush().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_event_has_its_text_and_the_project_name_is_cleaned() {
        assert_eq!(
            text("claude", Event::Finished, "my-project"),
            "Ringo: claude finished · my-project"
        );
        assert_eq!(
            text("codex", Event::Stopped, "my-project"),
            "Ringo: codex stopped · my-project"
        );
        assert_eq!(
            text("claude", Event::NeedsYou, "my-project"),
            "Ringo: claude needs you · my-project"
        );
        let dirty = text("claude", Event::Finished, "my\x1b]9;pwned\x07-project");
        assert_eq!(dirty, "Ringo: claude finished · my]9;pwned-project");
        assert!(!dirty.contains('\x1b') && !dirty.contains('\x07'));
        assert!(dirty.starts_with("Ringo:"));
    }

    #[test]
    fn focus_away_unknown_and_present() {
        let short = Duration::from_secs(5);
        let long = Duration::from_secs(20);
        assert!(!should_alert(Focus::Focused, Event::Finished, long));
        assert!(!should_alert(Focus::Focused, Event::NeedsYou, short));
        assert!(should_alert(Focus::Away, Event::Finished, short));
        assert!(should_alert(Focus::Away, Event::NeedsYou, short));
        assert!(!should_alert(Focus::Unknown, Event::Finished, short));
        assert!(should_alert(Focus::Unknown, Event::Finished, long));
        assert!(should_alert(Focus::Unknown, Event::Stopped, long));
        assert!(should_alert(Focus::Unknown, Event::NeedsYou, short));
    }

    #[test]
    fn two_alerts_within_two_seconds_become_one() {
        let mut c = Coalesce::default();
        let t0 = Instant::now();
        assert!(c.take(t0));
        assert!(!c.take(t0 + Duration::from_millis(500)));
        assert!(!c.take(t0 + Duration::from_secs(1)));
        assert!(c.take(t0 + Duration::from_secs(2)));
    }

    #[test]
    fn notify_falls_back_to_the_bell_where_osc_9_is_unknown() {
        let msg = text("claude", Event::Finished, "p");
        assert_eq!(sequence(Mode::Bell, &msg, true).unwrap(), b"\x07");
        assert_eq!(
            sequence(Mode::Notify, &msg, true).unwrap(),
            format!("\x1b]9;{msg}\x07").into_bytes()
        );
        assert_eq!(sequence(Mode::Notify, &msg, false).unwrap(), b"\x07");
        assert!(sequence(Mode::Off, &msg, true).is_none());
        assert!(notify_known(Some("iTerm.app"), false));
        assert!(!notify_known(Some("Apple_Terminal"), false));
        assert!(notify_known(None, true));
    }

    #[test]
    fn nothing_is_sent_when_output_is_not_a_terminal() {
        // cargo test's stdout is not a terminal
        assert!(!std::io::stdout().is_terminal());
        assert!(!emit(Mode::Bell, "Ringo: claude finished · p"));
        assert!(!emit(Mode::Notify, "Ringo: claude finished · p"));
    }
}

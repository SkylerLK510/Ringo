//! `type` and `press`: what goes into a program that runs, and what it shows for it.

use super::exec::{self, Running};
use super::kept::{Input, Kept, Taken};
use super::keys::Typed;
use super::run::{ONLY_LOOKS, first_line};
use super::screen::Shown;
use super::tree::Tree;
use super::{Event, LONGEST_OUTPUT, Workbench, clip, gate, stamps};
use std::path::Path;
use std::time::{Duration, Instant};

/// A program that says nothing for this long after it was typed into has said what it has to say, or takes its time.
const QUIET: Duration = Duration::from_millis(1500);
/// Shorter once there was an answer, and shorter still when the line it asked with before stands there again.
const ANSWERED: Duration = Duration::from_millis(700);
const ASKS_AGAIN: Duration = Duration::from_millis(100);
/// One that never falls silent is not waited out.
const LONGEST: Duration = Duration::from_secs(10);
/// A full screen is worth seeing whole.
const SCREEN: usize = 6 << 10;

/// What was last told of a terminal.
pub(super) struct Told {
    text: String,
    full: Option<Vec<String>>,
}

fn last_line(text: &str) -> &str {
    text.rsplit('\n').next().unwrap_or("").trim_end()
}

impl Workbench {
    /// What `type` and `press` go into: the program with this number, else the one this call started, else the only
    /// one there is.
    fn takes_input(&self, id: Option<u32>) -> Result<Kept, String> {
        let kept = match id.or(self.commands.latest) {
            Some(n) => self.chosen(&[n])?.remove(0),
            None => {
                let mut all = Kept::all(self.state.dir());
                all.retain(Kept::takes_input);
                match all.len() {
                    1 => all.remove(0),
                    0 => return Err("nothing runs that takes input; term COMMAND starts it with a terminal".into()),
                    _ => {
                        let names = all
                            .iter()
                            .map(|k| format!("@{} {}", k.n, clip(&first_line(&k.spec.command), 40)));
                        return Err(format!("which one? {}", names.collect::<Vec<_>>().join(", ")));
                    }
                }
            }
        };
        let n = kept.n;
        match kept.spec.input {
            _ if kept.spec.helper.is_some() => Err(format!("@{n} is a helper; agent @{n} TASK asks it for more")),
            _ if !kept.alive() || kept.end().is_some() => Err(format!("@{n} is over; wait @{n} says how it ended")),
            Input::None => Err(format!(
                "@{n} was started with run, which gives it no input; stop @{n}, then term COMMAND or start COMMAND"
            )),
            _ if kept.is_closed() => Err(format!("the input of @{n} has ended, so it takes no more")),
            _ => Ok(kept),
        }
    }

    /// Why this may not be typed: it would do more than the turn may do now.
    fn refuse_typing(&self, kept: &Kept, typed: &Typed) -> Option<String> {
        if typed.only_ends() {
            return None;
        }
        let named = typed
            .text()
            .lines()
            .any(|l| crate::always_asks(&self.cfg.ask_rules, &gate::as_bash(l)));
        let now = match self.access() {
            Ok(now) => now,
            Err(why) => return Some(why),
        };
        let within = match (&kept.spec.held, &now) {
            (Some(held), Some(now)) => held.is_within(now),
            (held, None) => held.is_some() || self.cfg.wrap.is_empty() && !self.cfg.sandbox,
            (None, Some(_)) => false,
        };
        let looks = now.as_ref().is_some_and(|now| !now.edit);
        if looks && !within {
            return Some(format!("{ONLY_LOOKS}, and @{} may do more than that", kept.n));
        }
        if self.cfg.asked {
            let now = now?;
            if self.granted {
                return None;
            }
            let why = match (named || self.cfg.sandbox && !within, now.unasked || looks) {
                (true, _) => "it needs the owner's yes, which this call does not have",
                (_, false) => "the owner changed the mode since this call was let through",
                _ => return None,
            };
            return Some(format!("{why}; send it in a call of its own, and it is put to them"));
        }
        if named {
            return Some(
                "an always-ask rule names it, so it needs the owner's yes, which cannot be asked for here".into(),
            );
        }
        if self.cfg.allow_rules.is_some() && !looks {
            return Some("the owner allowed only commands named ahead, and what is typed is none of them".into());
        }
        (!within).then(|| {
            format!(
                "@{} was started when more was allowed than now; stop it and start it again",
                kept.n
            )
        })
    }

    pub(super) fn type_into(
        &mut self,
        tree: &mut Tree,
        id: Option<u32>,
        typed: &Typed,
        share: usize,
        events: &mut Vec<Event>,
    ) -> (Result<String, String>, bool) {
        let kept = match self.takes_input(id) {
            Ok(kept) => kept,
            Err(why) => return (Err(why), false),
        };
        let (n, line) = (kept.n, first_line(&kept.spec.command));
        if let Some(why) = self.refuse_typing(&kept, typed) {
            events.push(Event::Step(format!("✗ into @{n} · not typed")));
            return (Err(why), false);
        }
        if kept.spec.input == Input::Pipe
            && let Typed::Keys(all) = typed
            && let Some(key) = all.iter().find(|k| {
                k.chars().count() > 1 && !matches!(k.as_str(), "enter" | "tab" | "space" | "ctrl-c" | "ctrl-d")
            })
        {
            let why = format!("@{n} has no terminal, so {key} means nothing to it; term COMMAND starts it with one");
            return (Err(why), false);
        }
        let before = stamps(tree);
        let asked = last_line(&kept.text()).to_string();
        let size = kept.size();
        let file = match kept.give(typed) {
            Ok(file) => file,
            Err(e) => return (Err(format!("it could not be typed: {e}")), false),
        };
        events.push(Event::Ran);
        let taken = self.settle(&kept, &file, typed, &asked, size);
        tree.refresh();
        let screen = kept.shown().map(|_| kept.text());
        let unseen = match &screen {
            Some(_) => taken.as_ref().is_some_and(|t| t.unseen),
            // a pipe shows nothing of what goes into it, so what it asks for has to say
            None => ringo_safety::secrets::looks_secret(&format!("{asked} {}", kept.spec.command), &typed.text()),
        };
        let did = did(typed, screen.as_deref(), unseen);
        let lost = taken.as_ref().is_some_and(|t| t.lost);
        events.push(Event::Step(match lost {
            true => format!("✗ {did} into @{n} · it takes no more"),
            false => format!("{did} into @{n}"),
        }));
        let mut out = format!("== {did} into @{n}");
        if lost {
            out.push_str(" · not all of it got there, because it takes no more");
        }
        let most = share.clamp(super::run::PROGRESS, LONGEST_OUTPUT);
        if let Some((ran, why)) = kept.ran() {
            let (end, ok) = self.over(tree, &kept, &format!("@{n} {line}"), &ran, why.as_deref(), most, events);
            out.push_str(&format!("\n{end}{}", self.changed(tree, before, events)));
            return (Ok(out), ok);
        }
        let how = match (&taken, kept.is_closed()) {
            _ if lost => "",
            (_, true) => " · its input has ended",
            (None, _) => " · it has not read that yet",
            _ => "",
        };
        out.push_str(&format!("{how}\n{}", self.progress(&kept, most)));
        out.push_str(&self.changed(tree, before, events));
        (Ok(out), !lost)
    }

    /// Waits until a program has answered what was typed. Says how it was taken, or nothing when it still waits.
    fn settle(
        &self,
        kept: &Kept,
        file: &Path,
        typed: &Typed,
        asked: &str,
        mut size: (u64, u64, Option<std::time::SystemTime>),
    ) -> Option<Taken> {
        let running = Running::begin();
        let keys = if let Typed::Keys(all) = typed {
            all.len() as u32
        } else {
            1
        };
        let (began, patience) = (
            Instant::now(),
            Duration::from_secs(3) + keys * Duration::from_millis(120),
        );
        while file.exists() && kept.alive() {
            if began.elapsed() > patience || running.cancelled() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // still there when the program and its keeper are gone
        let taken = match file.exists() {
            true => Taken {
                lost: true,
                unseen: true,
            },
            false => Taken::of(file),
        };
        let (began, mut since, mut answered, mut again) = (Instant::now(), Instant::now(), false, None);
        let full = kept.shown().is_some_and(|s| s.full.is_some());
        while kept.end().is_none() && kept.alive() && began.elapsed() < LONGEST && !running.cancelled() {
            let now = kept.size();
            if now != size {
                (size, since, answered, again) = (now, Instant::now(), true, None);
            }
            let quiet = since.elapsed();
            if answered && quiet >= ASKS_AGAIN {
                // looked at once, when it falls silent
                let again = *again.get_or_insert_with(|| {
                    let text = kept.text();
                    !asked.is_empty() && last_line(&text) == asked && !full
                });
                if again || quiet >= ANSWERED || full && quiet >= ANSWERED / 2 {
                    break;
                }
            }
            if quiet >= QUIET {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        // its end is noted a moment after it closed what it wrote to
        for _ in 0..10 {
            if kept.end().is_some() || !kept.shown().is_some_and(|_| kept.is_closed()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Some(taken)
    }

    /// What stands on a terminal now and did not when it was last told of.
    pub(super) fn progress_on(&mut self, kept: &Kept, shown: Shown, most: usize) -> String {
        let name = format!("@{}", kept.n);
        let text = kept.text();
        let told = Told {
            text: text.clone(),
            full: shown.full.clone(),
        };
        let before = self.commands.screens.insert(kept.n, told);
        if let Some(rows) = shown.full {
            return full_screen(&rows, before.and_then(|b| b.full).as_deref(), shown.cursor);
        }
        let before = before.map_or(String::new(), |b| b.text);
        let same = text.lines().zip(before.lines()).take_while(|(a, b)| a == b).count();
        let news = exec::digest_after(&text, same, true, most, &name);
        match (news.trim().is_empty(), before.is_empty()) {
            (true, true) => "(nothing shown yet)\n".into(),
            (true, false) => "(nothing new)\n".into(),
            _ => news,
        }
    }
}

/// What was typed, for the reply and the log. On a terminal only what stands on it: a password is typed unseen.
fn did(typed: &Typed, screen: Option<&str>, unseen: bool) -> String {
    let (verb, what) = match typed {
        Typed::Text(text) => ("typed", first_line(text)),
        Typed::Keys(all) => ("pressed", all.join(" ")),
    };
    let text = match typed {
        Typed::Text(text) => first_line(text),
        Typed::Keys(_) => typed.text(),
    };
    let seen = !unseen && screen.is_none_or(|s| text.lines().all(|l| s.contains(l.trim())));
    match seen && !what.trim().is_empty() {
        true => format!("{verb} {}", clip(what.trim(), 80)),
        false => verb.into(),
    }
}

/// The screen of a program that draws: all of it, or after a small change the rows that are others now.
fn full_screen(rows: &[String], before: Option<&[String]>, (row, col): (usize, usize)) -> String {
    let at = format!("cursor {row}:{col}");
    let old = |i: usize| before.and_then(|b| b.get(i)).map_or("", String::as_str);
    let count = before.map_or(0, |b| b.len()).max(rows.len());
    let new = |i: usize| rows.get(i).map_or("", String::as_str);
    let changed: Vec<usize> = (0..count).filter(|i| old(*i) != new(*i)).collect();
    let (head, body) = if before.is_none() || changed.len() * 2 > rows.len() {
        (format!("(its screen, {at})"), rows.join("\n"))
    } else if changed.is_empty() {
        return format!("(its screen is the same, {at})\n");
    } else {
        let rows = changed.iter().map(|i| format!("{}: {}", i + 1, new(*i)));
        (
            format!("(rows of its screen that changed, {at})"),
            rows.collect::<Vec<_>>().join("\n"),
        )
    };
    let end = body.floor_char_boundary(SCREEN);
    let cut = if end < body.len() { "…" } else { "" };
    format!("{head}\n{}{cut}\n", &body[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_typed_unseen_is_not_repeated() {
        let text = |t: &str| Typed::Text(t.into());
        let keys = |all: &[&str]| Typed::Keys(all.iter().map(|k| k.to_string()).collect());
        assert_eq!(did(&text("hunter2"), Some("Password:"), false), "typed");
        assert_eq!(
            did(&text("P"), Some("Password:"), true),
            "typed",
            "it stands there by chance"
        );
        assert_eq!(did(&keys(&["h", "u", "enter"]), Some("Password:"), false), "pressed");
        let both = keys(&["m", "e", "enter", "h", "u", "enter"]);
        assert_eq!(
            did(&both, Some("Name: me\nPassword:"), false),
            "pressed",
            "all of it counts"
        );
        assert_eq!(did(&text("6*7"), Some(">>> 6*7\n42"), false), "typed 6*7");
        assert_eq!(did(&text("Ada\nmore"), None, false), "typed Ada");
        assert_eq!(
            did(&keys(&["down", "enter"]), Some("a menu"), false),
            "pressed down enter"
        );
    }

    #[test]
    fn a_screen_is_told_whole_once_and_then_by_what_changed() {
        let rows = |text: &str| text.lines().map(String::from).collect::<Vec<_>>();
        let first = rows("menu\n\n⟦one⟧\ntwo\nthree\nfour");
        assert_eq!(
            full_screen(&first, None, (3, 1)),
            "(its screen, cursor 3:1)\nmenu\n\n⟦one⟧\ntwo\nthree\nfour\n"
        );
        let then = rows("menu\n\none\n⟦two⟧\nthree\nfour");
        assert_eq!(
            full_screen(&then, Some(&first), (4, 1)),
            "(rows of its screen that changed, cursor 4:1)\n3: one\n4: ⟦two⟧\n"
        );
        assert_eq!(
            full_screen(&then, Some(&then), (4, 2)),
            "(its screen is the same, cursor 4:2)\n"
        );
        assert!(full_screen(&rows("bye"), Some(&then), (1, 1)).starts_with("(its screen, "));
    }
}

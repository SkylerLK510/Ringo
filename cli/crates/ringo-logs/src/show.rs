//! A conversation as text for an agent or a screen, without the lines that may hold a credential.
use crate::{Conversation, Entry, Ran};
use ringo_safety::escapes::plain;
use ringo_safety::secrets::{HIDDEN, may_print_secrets, text_without_secrets, words_without_secrets};
use std::fmt::Write;
use std::path::Path;

/// What stands for all output of a command that may print a credential.
pub const WITHHELD: &str = "[left out: this command may print credentials]";
/// Lines shown before and after one that was looked for.
const AROUND: usize = 3;

/// How to show a conversation.
pub struct How<'a> {
    /// What the commands printed too, not only the commands.
    pub outputs: bool,
    /// Only what has this text in it, in any case of letters: a command that has it with all it printed, and of what
    /// another one printed the lines around it.
    pub find: Option<&'a str>,
    /// The most bytes of the conversation: the newest are kept.
    pub most: usize,
    /// The home folder, for the places where people keep secrets.
    pub home: Option<&'a Path>,
}

/// The output of a command, or what stands for it.
pub fn output_of(ran: &Ran, home: Option<&Path>) -> String {
    match may_print_secrets(&ran.command, home) {
        true => WITHHELD.into(),
        false => or_hidden(text_without_secrets(ran.output.trim_end()), &ran.output),
    }
}

/// The start and the end of a text longer than `most` bytes, and how much is left out between them.
pub fn middle_cut(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_string();
    }
    let (from, to) = (
        text.floor_char_boundary(most / 2),
        text.ceil_char_boundary(text.len() - most / 2),
    );
    format!(
        "{}\n[{} bytes left out here]\n{}",
        &text[..from],
        to - from,
        &text[to..]
    )
}

/// As `middle_cut`, but when that would cut out all there is of `find` (in small letters), the text around its first.
fn cut(text: &str, find: Option<&str>, most: usize) -> String {
    let short = middle_cut(text, most);
    let Some(find) = find.filter(|f| text.len() > most && !short.to_lowercase().contains(f)) else {
        return short;
    };
    let Some(at) = text.to_lowercase().find(find) else {
        return short;
    };
    // a small letter can take more bytes than its capital, so the place is counted out
    let mut small = 0;
    let at = text.char_indices().find(|(_, c)| {
        let here = small;
        small += c.to_lowercase().map(char::len_utf8).sum::<usize>();
        here >= at
    });
    let at = at.map_or(0, |(at, _)| at);
    let side = most.saturating_sub(find.len()) / 2;
    let from = text.floor_char_boundary(at.saturating_sub(side));
    let to = text.ceil_char_boundary((at + find.len() + side).min(text.len()));
    let left_out = |bytes: usize| match bytes {
        0 => String::new(),
        _ => format!("[{bytes} bytes left out here]"),
    };
    let parts = [left_out(from), text[from..to].to_string(), left_out(text.len() - to)];
    parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The conversation, oldest first; `None` when nothing in it is to be shown.
pub fn conversation(all: &Conversation, how: &How) -> Option<String> {
    let find = how.find.map(str::to_lowercase);
    let mut kept: Vec<String> = Vec::new(); // newest first
    let (mut size, mut left_out) = (0, 0);
    let each = (how.most / 4).max(400);
    for entry in all.entries.iter().rev() {
        let text = match entry {
            Entry::Owner(text) => said("owner", text, find.as_deref(), each),
            Entry::Agent(text) => said("agent", text, find.as_deref(), each),
            Entry::Command(ran) => command(ran, how, find.as_deref(), each),
        };
        let Some(text) = text else { continue };
        if left_out > 0 || size + text.len() > how.most {
            left_out += 1;
            continue;
        }
        size += text.len();
        kept.push(text);
    }
    if kept.is_empty() && left_out == 0 {
        return None;
    }
    let mut out = String::new();
    if left_out > 0 {
        let _ = writeln!(
            out,
            "[{left_out} older entries left out: narrow it with --find, or allow more with --max]\n"
        );
    }
    out.extend(kept.iter().rev().map(String::as_str));
    Some(out)
}

fn or_hidden(kept: String, of: &str) -> String {
    match kept.is_empty() && !of.trim().is_empty() {
        true => HIDDEN.into(),
        false => kept,
    }
}

fn said(who: &str, text: &str, find: Option<&str>, most: usize) -> Option<String> {
    let text = words_without_secrets(text.trim());
    if find.is_some_and(|f| !text.to_lowercase().contains(f)) {
        return None;
    }
    Some(format!("{who}: {}\n\n", cut(&text, find, most)))
}

fn command(ran: &Ran, how: &How, find: Option<&str>, most: usize) -> Option<String> {
    let line = or_hidden(text_without_secrets(ran.command.trim()), &ran.command);
    let named = find.is_some_and(|f| line.to_lowercase().contains(f));
    let output = match find {
        None if !how.outputs => String::new(),
        // of another command than the one looked for, the lines that have it
        Some(f) if !named => around(&output_of(ran, how.home), f)?,
        _ => output_of(ran, how.home),
    };
    let mut out = format!("$ {}{}\n", cut(&line, find, most), plain(&ran.how));
    if !output.is_empty() {
        let _ = writeln!(out, "{}", cut(&output, find, most));
    }
    out.push('\n');
    Some(out)
}

/// The lines with `find` in them and some around each; `None` when there are none.
fn around(text: &str, find: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    let mut next = 0; // the first line not yet shown
    for (n, _) in lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.to_lowercase().contains(find))
    {
        let (from, to) = (n.saturating_sub(AROUND).max(next), (n + AROUND + 1).min(lines.len()));
        if from > next {
            let _ = writeln!(out, "[{} lines]", from - next);
        }
        for line in &lines[from.min(to)..to] {
            let _ = writeln!(out, "{line}");
        }
        next = next.max(to);
    }
    if next == 0 {
        return None;
    }
    if next < lines.len() {
        let _ = writeln!(out, "[{} lines]", lines.len() - next);
    }
    out.truncate(out.trim_end().len());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Conversation {
        let ran = |command: &str, output: &str| {
            Entry::Command(Ran {
                command: command.into(),
                how: String::new(),
                output: output.into(),
            })
        };
        let long: String = (0..50).map(|n| format!("row {n}\n")).collect();
        Conversation {
            entries: vec![
                Entry::Owner("Which keys are locked? My password is hunter2".into()),
                ran("opsctl policy locked-keys", "region\nkms\n"),
                ran("make report", &long),
                ran("cat .env", "A=hunter2"),
                Entry::Agent("Four keys.\nThe token budget is fine.".into()),
            ],
            ..Default::default()
        }
    }

    fn show(outputs: bool, find: Option<&str>, most: usize) -> Option<String> {
        let home = None;
        conversation(
            &all(),
            &How {
                outputs,
                find,
                most,
                home,
            },
        )
    }

    #[test]
    fn the_record_has_words_and_commands_and_the_outputs_when_asked() {
        let text = show(false, None, 9999).unwrap();
        assert_eq!(
            text,
            format!(
                "owner: {HIDDEN}\n\n$ opsctl policy locked-keys\n\n$ make report\n\n$ {HIDDEN}\n\nagent: Four keys.\nThe token budget is fine.\n\n"
            )
            .replace(&format!("$ {HIDDEN}"), "$ cat .env")
        );
        let text = show(true, None, 9999).unwrap();
        assert!(text.contains("$ opsctl policy locked-keys\nregion\nkms\n"), "{text}");
        assert!(
            text.contains(&format!("$ cat .env\n{WITHHELD}\n")) && !text.contains("hunter2"),
            "{text}"
        );
    }

    #[test]
    fn a_search_gives_the_command_whole_and_other_output_by_the_lines() {
        assert_eq!(
            show(false, Some("OPSCTL"), 9999).unwrap(),
            "$ opsctl policy locked-keys\nregion\nkms\n\n"
        );
        assert_eq!(
            show(false, Some("row 20"), 9999).unwrap(),
            "$ make report\n[17 lines]\nrow 17\nrow 18\nrow 19\nrow 20\nrow 21\nrow 22\nrow 23\n[26 lines]\n\n"
        );
        assert_eq!(show(false, Some("elephant"), 9999), None);
        // what is left out is not found either
        assert_eq!(show(true, Some("hunter2"), 9999), None);
    }

    #[test]
    fn what_was_looked_for_is_never_cut_out() {
        // İ is two bytes and its small letter three
        for pad in ["a", "é", "İ"] {
            let long = format!("{}Needle{}", pad.repeat(6000), pad.repeat(6000));
            let short = cut(&long, Some("needle"), 1000);
            assert!(short.contains("Needle") && short.len() < 1100, "{pad} {}", short.len());
            assert!(short.starts_with('[') && short.ends_with("left out here]"), "{pad}");
        }
        assert!(cut(&"a".repeat(6000), Some("a"), 1000).starts_with('a'));
    }

    #[test]
    fn matches_close_together_are_shown_once() {
        let text: String = (0..9)
            .map(|n| format!("{n}{}\n", if n == 3 || n == 5 { " x" } else { "" }))
            .collect();
        assert_eq!(around(&text, "x").unwrap(), "0\n1\n2\n3 x\n4\n5 x\n6\n7\n8");
        assert_eq!(around("x", "x").unwrap(), "x");
        assert_eq!(around("a", "x"), None);
    }

    #[test]
    fn the_newest_are_kept_and_what_is_left_out_is_said() {
        let text = show(false, None, 60).unwrap();
        assert!(
            text.starts_with("[3 older entries left out") && text.ends_with("budget is fine.\n\n"),
            "{text}"
        );
        // an entry too long on its own is said to be left out, not lost
        assert!(show(false, None, 5).unwrap().starts_with("[5 older entries left out"));
        assert_eq!(middle_cut("ééééé", 5), "é\n[6 bytes left out here]\né");
    }
}

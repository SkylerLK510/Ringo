//! Reads the conversations that Claude Code and Codex save on this machine, whichever program they ran in: what the
//! owner and the agent said, which commands ran and what those printed, and the tokens used.
//!
//! Both formats belong to their vendors and can change. A line that is not understood is passed over, so a new kind of
//! line is missing from what is read here and is no error. Nothing is written and no model is called.
//!
//! [`Conversation::entries`] holds the text as saved. [`show`] is what may be given to an agent or a screen: there the
//! lines that may hold a credential are left out.
mod claude;
mod codex;
pub mod show;

pub use claude::Calls;
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The most read of the start of a file, to learn whose conversation it is.
const HEAD_BYTES: u64 = 512 << 10;
/// A longer line is passed over: no message is that long, and a broken file must not fill the memory.
const LINE_BYTES: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Claude,
    Codex,
}

impl Vendor {
    pub fn name(self) -> &'static str {
        match self {
            Vendor::Claude => "claude",
            Vendor::Codex => "codex",
        }
    }
}

/// Where the vendors keep their conversations.
pub struct Places {
    /// `CLAUDE_CONFIG_DIR`, or `~/.claude`; empty when there is neither.
    pub claude: PathBuf,
    /// `CODEX_HOME`, or `~/.codex`.
    pub codex: PathBuf,
}

/// A saved conversation.
#[derive(Clone, Debug)]
pub struct Saved {
    pub vendor: Vendor,
    pub id: String,
    pub path: PathBuf,
    /// The folder it was started in.
    pub folder: PathBuf,
    pub changed: SystemTime,
    pub bytes: u64,
}

/// A command and what it printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub command: String,
    /// How it ended when not well, as ` · exit 1`; else empty.
    pub how: String,
    pub output: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Owner(String),
    Agent(String),
    Command(Ran),
}

/// Tokens as the vendor counted them. `input` is what no cache had.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub output: u64,
}

#[derive(Debug, Default)]
pub struct Conversation {
    /// Oldest first.
    pub entries: Vec<Entry>,
    pub usage: Usage,
}

/// The conversations saved here, the one changed last first; with a folder, only those started in it. Subagents'
/// conversations are not listed.
pub fn list(places: &Places, folder: Option<&Path>) -> Vec<Saved> {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let folder = folder.map(real);
    let mut files = Vec::new();
    // projects/FOLDER/ID.jsonl; a subagent's file lies deeper
    let below = |place: &Path, dir: &str, depth, files: &mut Vec<PathBuf>| {
        // no place is known: not the folder this runs in
        if !place.as_os_str().is_empty() {
            jsonl_below(&place.join(dir), depth, files);
        }
    };
    below(&places.claude, "projects", 1, &mut files);
    let claude = files.len();
    // sessions/YYYY/MM/DD/rollout-TIME-ID.jsonl
    below(&places.codex, "sessions", 3, &mut files);
    let mut all: Vec<Saved> = files
        .into_iter()
        .enumerate()
        .filter_map(|(n, path)| {
            let about = std::fs::metadata(&path).ok()?;
            let head = BufReader::new(File::open(&path).ok()?.take(HEAD_BYTES));
            let vendor = if n < claude { Vendor::Claude } else { Vendor::Codex };
            let (id, started) = match vendor {
                Vendor::Claude => claude::about(&path, head)?,
                Vendor::Codex => codex::about(head)?,
            };
            if folder.as_ref().is_some_and(|f| real(&started) != *f) {
                return None;
            }
            Some(Saved {
                vendor,
                id,
                path,
                folder: started,
                changed: about.modified().ok()?,
                bytes: about.len(),
            })
        })
        .collect();
    all.sort_by(|a, b| b.changed.cmp(&a.changed).then_with(|| a.id.cmp(&b.id)));
    all
}

/// The `.jsonl` files exactly `depth` folders below `dir`. Links are not followed.
fn jsonl_below(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, Ok(kind)) = (entry.path(), entry.file_type()) else {
            continue;
        };
        if depth > 0 && kind.is_dir() {
            jsonl_below(&path, depth - 1, out);
        } else if depth == 0 && kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
            out.push(path);
        }
    }
}

/// Reads a whole conversation, a line at a time.
pub fn read(saved: &Saved) -> io::Result<Conversation> {
    read_first(saved, u64::MAX)
}

/// The owner's first message, when it is near the start of the file.
pub fn opening(saved: &Saved) -> Option<String> {
    let start = read_first(saved, HEAD_BYTES).ok()?;
    start.entries.into_iter().find_map(|e| match e {
        Entry::Owner(text) => Some(text),
        _ => None,
    })
}

fn read_first(saved: &Saved, bytes: u64) -> io::Result<Conversation> {
    let mut lines = values(BufReader::new(File::open(&saved.path)?.take(bytes)));
    let all = match saved.vendor {
        Vendor::Claude => claude::read(&mut lines),
        Vendor::Codex => codex::read(&mut lines),
    };
    // a part of a conversation is not told as the whole
    match lines.failed {
        Some(why) => Err(why),
        None => Ok(all),
    }
}

/// The lines that are JSON. A program may be writing the last one, and one broken line does not end the rest.
fn values<R: BufRead>(from: R) -> Values<R> {
    Values {
        from,
        line: Vec::new(),
        failed: None,
    }
}

struct Values<R> {
    from: R,
    line: Vec<u8>,
    /// Why reading ended before the end of the file.
    failed: Option<io::Error>,
}

impl<R: BufRead> Values<R> {
    /// The next line, without what is too long of it; `false` at the end.
    fn next_line(&mut self) -> io::Result<bool> {
        self.line.clear();
        let read = (&mut self.from).take(LINE_BYTES).read_until(b'\n', &mut self.line)?;
        if read as u64 == LINE_BYTES && !self.line.ends_with(b"\n") {
            self.line.clear();
            self.from.skip_until(b'\n')?;
        }
        Ok(read > 0)
    }
}

impl<R: BufRead> Iterator for Values<R> {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        loop {
            match self.next_line() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(why) => {
                    self.failed = Some(why);
                    return None;
                }
            }
            if let Ok(value) = serde_json::from_slice(&self.line) {
                return Some(value);
            }
        }
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn number(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(all: &[Value]) -> impl Iterator<Item = Value> {
        // with a line that is still being written, and one that is no JSON
        let text = all.iter().map(|v| format!("{v}\n")).collect::<String>() + "not json\n{\"type\": \"us";
        values(io::Cursor::new(text.into_bytes()))
    }

    fn ran(command: &str, how: &str, output: &str) -> Entry {
        Entry::Command(Ran {
            command: command.into(),
            how: how.into(),
            output: output.into(),
        })
    }

    #[test]
    fn a_claude_conversation_is_its_owners_words_the_replies_and_the_commands() {
        let usage = json!({"input_tokens": 2, "cache_creation_input_tokens": 30, "cache_read_input_tokens": 400, "output_tokens": 5});
        let user = |content: Value| json!({"type": "user", "cwd": "/w", "message": {"content": content}});
        let with = |mut line: Value, key: &str| {
            line[key] = true.into();
            line
        };
        let reply = |id: &str, block: Value| json!({"type": "assistant", "message": {"id": id, "content": [block], "usage": usage}});
        let result = |id: &str, content: Value, failed: bool| {
            user(json!([{"type": "tool_result", "tool_use_id": id, "content": content, "is_error": failed}]))
        };
        let read = claude::read(&mut lines(&[
            json!({"type": "mode", "mode": "x"}),
            user(json!("fix it")),
            with(user(json!("not the owner's")), "isMeta"),
            with(user(json!("a summary")), "isCompactSummary"),
            with(user(json!("a subagent's")), "isSidechain"),
            user(json!("<task-notification>done</task-notification>")),
            reply("m1", json!({"type": "text", "text": "I look."})),
            // the same message goes on in a second line, with the same usage
            reply(
                "m1",
                json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "make"}}),
            ),
            result(
                "t1",
                json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]),
                true,
            ),
            result("t9", json!("of no call"), false),
            reply(
                "m2",
                json!({"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "x"}}),
            ),
            result("t2", json!("a file"), false),
            user(
                json!([{"type": "text", "text": "<system-reminder>x</system-reminder>"}, {"type": "text", "text": "thanks"}]),
            ),
        ]));
        assert_eq!(
            read.entries,
            [
                Entry::Owner("fix it".into()),
                Entry::Agent("I look.".into()),
                ran("make", " · failed", "a\nb"),
                Entry::Owner("thanks".into()),
            ]
        );
        let twice = Usage {
            input: 4,
            cache_write: 60,
            cache_read: 800,
            output: 10,
        };
        assert_eq!(read.usage, twice);
    }

    #[test]
    fn a_codex_conversation_is_its_finished_items_and_its_last_count() {
        let item = |item: Value| json!({"type": "event_msg", "payload": {"type": "item_completed", "item": item}});
        let command = |command: Value, exit: Value, status: &str| {
            item(
                json!({"type": "CommandExecution", "command": command, "aggregated_output": "out", "exit_code": exit, "status": status}),
            )
        };
        let count = |input: u64| {
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage":
                {"input_tokens": input, "cached_input_tokens": 100, "cache_write_input_tokens": 0, "output_tokens": 7}}}})
        };
        let read = codex::read(&mut lines(&[
            item(json!({"type": "UserMessage", "content": [{"type": "text", "text": "fix it"}]})),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"text": "told twice"}]}}),
            command(json!(["/bin/zsh", "-lc", "make | tail"]), json!(0), "completed"),
            command(json!(["git", "status"]), json!(2), "failed"),
            command(json!("make"), Value::Null, "declined"),
            command(json!("make"), Value::Null, "password=hunter2"),
            count(150),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": null}}),
            item(json!({"type": "Reasoning", "summary_text": ["x"]})),
            item(json!({"type": "AgentMessage", "content": [{"type": "Text", "text": "Done."}]})),
            count(190),
        ]));
        assert_eq!(
            read.entries,
            [
                Entry::Owner("fix it".into()),
                ran("make | tail", "", "out"),
                ran("git status", " · exit 2", "out"),
                ran("make", " · declined", "out"),
                ran("make", " · not finished", "out"),
                Entry::Agent("Done.".into()),
            ]
        );
        let last = Usage {
            input: 90,
            cache_write: 0,
            cache_read: 100,
            output: 7,
        };
        assert_eq!(read.usage, last);
    }

    #[test]
    fn a_line_without_end_is_passed_over_and_a_failed_read_is_told() {
        let long = io::repeat(b'x').take(LINE_BYTES * 2);
        let mut lines = values(BufReader::new(long.chain(io::Cursor::new("\n{\"a\": 1}\n"))));
        assert_eq!(lines.next(), Some(json!({"a": 1})));
        assert!(lines.next().is_none() && lines.failed.is_none());
        assert!(lines.line.capacity() as u64 <= LINE_BYTES * 2);

        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("gone"))
            }
        }
        let mut lines = values(BufReader::new(io::Cursor::new("{\"a\": 1}\n").chain(Broken)));
        assert!(lines.next().is_some() && lines.next().is_none());
        assert_eq!(lines.failed.unwrap().to_string(), "gone");
    }

    #[test]
    fn counts_too_large_to_add_do_not_crash() {
        let most = u64::MAX;
        let read = codex::read(&mut lines(&[
            json!({"type": "event_msg", "payload": {"type": "token_count", "info":
            {"total_token_usage": {"input_tokens": 5, "cached_input_tokens": most, "cache_write_input_tokens": 1}}}}),
        ]));
        assert_eq!((read.usage.input, read.usage.cache_read), (0, most));
        let reply = |id: &str| json!({"type": "assistant", "message": {"id": id, "content": [], "usage": {"output_tokens": most}}});
        assert_eq!(claude::read(&mut lines(&[reply("a"), reply("b")])).usage.output, most);
    }

    #[test]
    fn a_subagents_conversation_is_not_the_owners() {
        let about = |more: Value| {
            let mut payload = json!({"id": "i", "cwd": "/w"});
            payload
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            codex::about(io::Cursor::new(format!(
                "{}\n",
                json!({"type": "session_meta", "payload": payload})
            )))
        };
        assert_eq!(about(json!({"source": "vscode"})), Some(("i".into(), "/w".into())));
        assert_eq!(about(json!({"thread_source": "subagent"})), None);
        assert_eq!(about(json!({"source": {"subagent": {"thread_spawn": {}}}})), None);
        assert_eq!(codex::about(io::Cursor::new("{}\n")), None);
    }
}

//! `ringo do`: the tool from a shell, and the server that offers it to another agent's CLI.

use super::{Config, DEFAULT_BUDGET, Workbench, default_state, mcp};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

const MAX_SCRIPT: u64 = 8 << 20;

pub const USAGE: &str = "\
usage: ringo do [--edit] [--run] [--repo PATH] [--state DIR] [STEP...]
       ringo do --mcp [--edit] [--run] ...

Look, change and check code in one go. Steps are plain lines, given as arguments or on stdin, and share one bounded
reply. Starts no model. `ringo do` with no steps on a terminal lists them.

  --edit         Allow steps that change files
  --run          Allow `run COMMAND`
  --allow RULE   Allow only commands a rule like 'Bash(cargo test:*)' names (repeatable; implies --run)
  --ask-rule RULE  Refuse what this rule names, besides the owner's own always-ask rules (repeatable)
  --repo PATH    Work in this folder (default: the git project here)
  --state DIR    Keep saved output, undo copies and shown line numbers here, for one conversation's calls
  --budget N     Bytes of one reply (default 24576)
  --timeout N    Seconds one command may take (default 300)
  --mcp          Serve the tool over stdio MCP

examples:
  ringo do 'show src/lib.rs' 'refs load_config'
  ringo do --edit 'edit src/lib.rs#limit 10 ==> 20' diff
";

struct Options {
    cfg: Config,
    state: Option<PathBuf>,
    mcp: bool,
    steps: Vec<String>,
}

fn parse(args: &[OsString]) -> Result<Option<Options>, String> {
    let mut o = Options {
        cfg: Config::read_only(PathBuf::new(), PathBuf::new()),
        state: None,
        mcp: false,
        steps: Vec::new(),
    };
    let mut repo = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let text = arg.to_string_lossy().into_owned();
        if !o.steps.is_empty() || !text.starts_with('-') {
            o.steps.push(text);
            continue;
        }
        let mut value = || rest.next().cloned().ok_or(format!("{text} needs a value"));
        let number = |v: OsString| v.to_str().and_then(|v| v.parse::<usize>().ok()).filter(|n| *n > 0);
        match text.as_str() {
            "--edit" => o.cfg.write = true,
            "--run" => o.cfg.run = true,
            "--mcp" => o.mcp = true,
            "--allow" => {
                let rule = value()?.to_string_lossy().into_owned();
                o.cfg.allow_rules.get_or_insert_default().push(rule);
                o.cfg.run = true;
            }
            "--ask-rule" => o.cfg.ask_rules.push(value()?.to_string_lossy().into_owned()),
            "--repo" => repo = Some(PathBuf::from(value()?)),
            "--state" => o.state = Some(PathBuf::from(value()?)),
            "--budget" => o.cfg.budget = number(value()?).ok_or("--budget needs a number of bytes")?,
            "--timeout" => {
                let secs = number(value()?).ok_or("--timeout needs a number of seconds")?;
                o.cfg.timeout = Duration::from_secs(secs as u64);
            }
            "-h" | "--help" => return Ok(None),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    o.cfg.budget = o.cfg.budget.clamp(2048, 16 * DEFAULT_BUDGET);
    o.cfg.root = match repo {
        Some(repo) => repo,
        None => {
            let here = std::env::current_dir().map_err(|e| format!("the current folder cannot be read: {e}"))?;
            crate::snapshot::git(&here, &["rev-parse", "--show-toplevel"]).map_or(here, PathBuf::from)
        }
    };
    o.cfg.root = std::fs::canonicalize(&o.cfg.root).map_err(|e| format!("{}: {e}", o.cfg.root.display()))?;
    o.cfg.ask_rules.extend(crate::ask_rules(&crate::state_root()));
    Ok(Some(o))
}

pub fn run(args: &[OsString]) -> i32 {
    let mut o = match parse(args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            print!("{USAGE}\n{}\n", mcp::describe(true, true));
            return 0;
        }
        Err(why) => {
            eprintln!("ringo do: {why}\n\n{USAGE}");
            return 2;
        }
    };
    o.cfg.resume = o.state.is_some();
    let own = default_state(&o.cfg.root);
    // a server with no folder of its own must not mix its saved output with another's
    let passing = (o.mcp && o.state.is_none()).then(|| own.join(crate::task::request_id()));
    o.cfg.state = passing.clone().or(o.state).unwrap_or(own);
    let served = o.mcp;
    #[cfg(unix)]
    if o.cfg.run {
        super::exec::install(served);
    }
    let code = match Workbench::open(o.cfg) {
        Err(why) => {
            eprintln!("ringo do: {why}");
            2
        }
        Ok(mut bench) if served => match mcp::serve(&mut bench, std::io::stdin().lock(), std::io::stdout().lock()) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("ringo do --mcp: {e}");
                2
            }
        },
        Ok(mut bench) => match script(&o.steps) {
            Err(why) => {
                eprintln!("ringo do: {why}");
                2
            }
            Ok(script) => {
                let reply = bench.call(&script);
                let text = reply.text.trim_end();
                // a reader that stopped early (`| head`) is not an error
                let _ = writeln!(std::io::stdout().lock(), "{text}");
                i32::from(reply.failed)
            }
        },
    };
    if let Some(dir) = passing {
        let _ = std::fs::remove_dir_all(dir);
    }
    code
}

/// Arguments as a script: each is a step when the first is a whole one (`'show a.rs' diff`), else they are the words
/// of one (`show a.rs`).
fn script(steps: &[String]) -> Result<String, String> {
    use std::io::IsTerminal;
    match steps {
        [] if std::io::stdin().is_terminal() => Ok(String::new()),
        [] => {
            let mut text = String::new();
            let read = std::io::stdin().lock().take(MAX_SCRIPT).read_to_string(&mut text);
            read.map_err(|e| format!("the steps could not be read: {e}"))?;
            Ok(text)
        }
        [first, ..] if first.contains(char::is_whitespace) => Ok(steps.join("\n")),
        words => Ok(words.join(" ")),
    }
}

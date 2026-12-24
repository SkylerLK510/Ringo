//! `ringo do`: the tool from a shell, and the server that offers it to another agent's CLI.

use super::{Config, DEFAULT_BUDGET, Workbench, default_state, mcp, uses};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

const MAX_SCRIPT: u64 = 8 << 20;

pub const USAGE: &str = "\
usage: ringo do [--edit] [--run] [--repo PATH] [--state DIR] [STEP...]
       ringo do --mcp [--edit] [--run] ...
       ringo do --report

Look, change and check code in one go. Steps are plain lines, given as arguments or on stdin, and share one bounded
reply. Starts no model. `ringo do` with no steps on a terminal lists them.

  --edit         Allow steps that change files
  --run          Allow `run COMMAND`
  --allow RULE   Allow only commands a rule like 'Bash(cargo test:*)' names (repeatable; implies --run)
  --ask-rule RULE  Refuse what this rule names, besides the owner's own always-ask rules (repeatable)
  --free-rule RULE  Run what this rule names outside --sandbox (repeatable)
  --repo PATH    Work in this folder (default: the git project here)
  --state DIR    Keep saved output, undo copies and shown line numbers here, for one conversation's calls
  --budget N     Bytes of one reply (default 24576)
  --timeout N    Seconds to wait for a command (default 300); one that takes longer is stopped
  --owner PID    Let commands go on in the background instead, until this process is gone
  --mcp          Serve the tool over stdio MCP
  --wrap JSON    Start each command through this program and its arguments, such as a sandbox (implies --run)
  --access FILE  Do no more than FILE says, which is read before each edit and command
  --sandbox FILE The same, and hold commands in Ringo's own sandbox (macOS, Linux; implies --run)
  --asked        The client puts every call to the owner first (implies --run); with --access, one that the owner
                 allowed has a note in --state
  --outside      Let steps name files outside the folder by their full path: read them, and with --asked edit them
  --record FILE  Offer the handoff archive by its exact path, leaving adjacent files private
  --beside       The agent has file tools of its own too: list the core steps only, and the others at `more`
  --note TEXT    Tell the model this with the list of steps, such as what its commands may reach
  --uses NAME    Count this agent's calls for --report: step names and sizes, never code or paths
  --report       How agents have used the tool so far, and which steps failed them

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
            "--wrap" => {
                let wrap = value()?;
                o.cfg.wrap = serde_json::from_str(&wrap.to_string_lossy())
                    .ok()
                    .filter(|w: &Vec<String>| w.first().is_some_and(|p| !p.is_empty()))
                    .ok_or("--wrap needs a JSON list: a program and its arguments")?;
                o.cfg.run = true;
            }
            "--asked" => (o.cfg.asked, o.cfg.run) = (true, true),
            "--access" => o.cfg.access = Some(PathBuf::from(value()?)),
            "--sandbox" => {
                o.cfg.access = Some(PathBuf::from(value()?));
                (o.cfg.sandbox, o.cfg.run) = (true, true);
            }
            "--outside" => o.cfg.outside = true,
            "--beside" => o.cfg.beside = true,
            "--record" => {
                let file = PathBuf::from(value()?);
                o.cfg.kept = Some(std::sync::Arc::new(move |name| {
                    if std::path::Path::new(name) != file || !file.symlink_metadata().is_ok_and(|m| m.is_file()) {
                        return None;
                    }
                    std::fs::read_to_string(&file).ok()
                }));
            }
            "--note" => o.cfg.note = value()?.to_string_lossy().into_owned(),
            "--uses" => {
                let agent = value()?.to_string_lossy().into_owned();
                o.cfg.uses = Some((uses::file(&crate::state_root()), agent));
            }
            "--helpers" => {
                let names = value()?.to_string_lossy().into_owned();
                o.cfg.helpers = names.split(',').map(str::to_string).collect();
            }
            "--free-rule" => o.cfg.free_rules.push(value()?.to_string_lossy().into_owned()),
            "--ask-rule" => o.cfg.ask_rules.push(value()?.to_string_lossy().into_owned()),
            "--repo" => repo = Some(PathBuf::from(value()?)),
            "--state" => o.state = Some(PathBuf::from(value()?)),
            "--budget" => o.cfg.budget = number(value()?).ok_or("--budget needs a number of bytes")?,
            "--timeout" => {
                let secs = number(value()?).ok_or("--timeout needs a number of seconds")?;
                o.cfg.timeout = Duration::from_secs(secs as u64);
            }
            "--owner" => {
                let pid = number(value()?).ok_or("--owner needs the number of a process")?;
                o.cfg.owner = Some(pid as u32);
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
    // with nobody to end with, a command that goes on by itself could go on for good
    if o.cfg.owner.is_some() {
        o.cfg.keeper = std::env::current_exe().ok();
    }
    // where Ringo's shell judged the call, the rules are the ones it judged by, not what the file says by now
    match o.cfg.asked {
        true => o.cfg.ask_rules.extend(crate::ALWAYS_ASK.map(String::from)),
        false => o.cfg.ask_rules.extend(crate::ask_rules(&crate::state_root())),
    }
    Ok(Some(o))
}

pub fn run(args: &[OsString]) -> i32 {
    if args.first().is_some_and(|a| a == "--report") {
        println!("{}", uses::report(&uses::file(&crate::state_root())));
        return 0;
    }
    if let [flag, dir] = args
        && flag == "--keep"
    {
        return super::kept::keep(std::path::Path::new(dir)); // how the tool keeps a command that outlives a call
    }
    if let [flag, dir, n] = args
        && flag == "--helper"
        && let Some(n) = n.to_str().and_then(|n| n.parse().ok())
    {
        return super::helper::wait(std::path::Path::new(dir), n); // how a helper's report gets back to who asked
    }
    let mut o = match parse(args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            let all = mcp::Offer {
                write: true,
                run: true,
                keep: true,
                leave: super::cage::available(),
                helpers: &[],
                beside: false,
                note: "",
            };
            print!("{USAGE}\n{}\n", mcp::describe(all));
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
    #[cfg(windows)]
    super::os::keep_own_pipes();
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

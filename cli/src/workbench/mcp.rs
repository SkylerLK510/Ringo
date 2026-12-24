//! The tool as an MCP server on stdin and stdout (`ringo do --mcp`), for Claude's and Codex's own CLIs: one tool
//! with one string.

use super::{Workbench, gate};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

pub const SERVER: &str = "ringo_work";
pub const TOOL: &str = "do";

/// What a turn is given.
#[derive(Clone, Copy, Debug, Default)]
pub struct Offer<'a> {
    pub write: bool,
    pub run: bool,
    /// Commands may go on in the background.
    pub keep: bool,
    /// Commands run in Ringo's sandbox, and the owner can be asked to let one out.
    pub leave: bool,
    /// Agents that take tasks, the one that asks first.
    pub helpers: &'a [String],
    /// What only the one who started the server knows: what its commands may reach, and which of the agent's own tools
    /// are off.
    pub note: &'a str,
}

/// The language, and only the steps this turn has. It is sent with every request, so each line has to earn its place.
pub fn steps(offer: Offer) -> String {
    let Offer {
        write,
        run,
        keep,
        leave,
        helpers,
        ..
    } = offer;
    let mut out = String::from(
        "Work on the files here. Send a whole plan at once, one step per line; steps run in order and share one reply. \
         Text is literal: nothing is quoted or escaped.\n\
         show TARGET...        file (outline if long), picture, PDF (a.pdf:3-5 pages), folder, path:10-40, path#name, or just a function or type name\n\
         find TEXT [in PATH...] [| show]    literal, or /regex/; `| show` prints the functions that match\n\
         refs NAME             where it is declared and everything that uses it\n\
         diff                  what differs from the last commit\n",
    );
    if write {
        out.push_str(
            "edit TARGET OLD ==> NEW    change one place; TARGET narrows it (path, path#name, path:10-40)\n\
             edit TARGET <<END     the lines up to END replace the target, or hold OLD, a line `==>`, NEW\n\
             after TARGET <<END    insert below it; also `before`\n\
             write PATH <<END      new file or full rewrite\n\
             delete TARGET / move PATH PATH / undo\n",
        );
    }
    if run {
        out.push_str(
            "run COMMAND           shell; skipped if an edit above failed; long output is kept as @N (show @3:50-90)\n",
        );
    }
    if keep {
        out.push_str(
            "start COMMAND         shell in the background, for servers and long jobs; a slow `run` goes on there too\n\
             wait [@N] [SECONDS] [for TEXT] / stop @N    until it ends or prints TEXT; show @N has the output so far\n\
             type [@N] TEXT        a line and Enter into what `start` runs (type @N <<END for more), and what it answers\n",
        );
    }
    if keep && cfg!(unix) {
        out.push_str(
            "term COMMAND          like start, in a real terminal: for what asks, draws menus or fills the screen\n\
             press [@N] KEY...     into it: enter down*3 tab esc ctrl-c y\n",
        );
    } else if keep {
        out.push_str("press [@N] ctrl-c     ends what runs, as in a terminal; ctrl-d: no more to type\n");
    }
    if leave {
        out.push_str("run! COMMAND          outside the sandbox, once the owner says yes; also start! and term!\n");
    }
    if let [_, others @ ..] = helpers {
        out.push_str(
            "agent TASK            a helper with a context of its own does it and reports back: for wide searches and separate parts. \
             Tell it all it needs (or agent <<END). Several in a row work at once; start agent TASK: in the background; \
             agent @N TASK: ask helper N more\n",
        );
        if write {
            out.push_str("agent! TASK           the same, and it may change files\n");
        }
        if !others.is_empty() {
            let names = others.iter().map(|n| format!("@{n}")).collect::<Vec<_>>().join(", ");
            out.push_str(&format!("agent @NAME TASK      another model takes it: {names}\n"));
        }
    }
    out.push_str(if write {
        "Line numbers are the ones you were shown; your own edits do not move them."
    } else {
        "Files are read here, not changed."
    });
    out
}

/// A script that shows how a thought goes into one call.
pub fn example(write: bool, run: bool) -> &'static str {
    match (write, run) {
        (true, true) => {
            "edit src/a.py#load return None ==> return {}\nafter src/a.py#load <<END\ndef save(x):\n    ...\nEND\nrun pytest -q tests/test_a.py"
        }
        (true, false) => "show parse_args\nedit src/a.py#load return None ==> return {}\ndiff",
        _ => "show src/config.py parse_args\nfind timeout in src | show",
    }
}

pub fn describe(offer: Offer) -> String {
    let gap = if offer.note.is_empty() { "" } else { "\n" };
    let example = example(offer.write, offer.run);
    format!("{}{gap}{}\nExample:\n{example}", steps(offer), offer.note)
}

// Keep the advertised schema stable. An empty script already returns describe(offer),
// including examples and only the commands this particular server allows.
fn quick_reference(offer: Offer) -> String {
    let mut text = String::from(
        "Local files. One literal step per line, in order. show PATH... (or path:10-40, path#name, symbol), \
         find TEXT [in PATH] [| show], refs NAME, diff.",
    );
    if offer.write {
        text.push_str(" edit TARGET OLD ==> NEW (unique match), write PATH <<END (body then END alone).");
    } else {
        text.push_str(" Files are read here, not changed.");
    }
    if offer.run {
        text.push_str(" run COMMAND.");
    }
    text.push_str(" Send empty steps (\"\") for all syntax and examples.");
    if !offer.note.is_empty() {
        text.push(' ');
        text.push_str(offer.note);
    }
    text
}

pub fn tools(offer: Offer) -> Value {
    listed_tools(offer, false)
}

fn listed_tools(offer: Offer, adaptive: bool) -> Value {
    let Offer { write, run, .. } = offer;
    json!({"tools": [{
        "name": TOOL,
        "description": if adaptive { quick_reference(offer) } else { describe(offer) },
        "inputSchema": {
            "type": "object",
            "required": ["steps"],
            "properties": {"steps": {"type": "string"}}
        },
        // Claude Code hides MCP tools behind a search unless told not to: that would cost the round trip this saves
        "_meta": {"anthropic/alwaysLoad": true},
        "annotations": {"readOnlyHint": !write && !run, "destructiveHint": run, "openWorldHint": run}
    }]})
}

/// Answers JSON-RPC lines until the input ends.
pub fn serve(bench: &mut Workbench, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    for line in input.lines() {
        let Ok(msg) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue; // a notification
        };
        if msg["method"] == "initialize" {
            bench.new_reader();
        }
        let result = match msg["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")}
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(listed_tools(bench.cfg.offer(), bench.cfg.adaptive_do)),
            "tools/call" if msg["params"]["name"] == TOOL => {
                let reply = bench.call(&gate::steps_of(&msg["params"]["arguments"]));
                let mut content = vec![json!({"type": "text", "text": reply.text})];
                content.extend(
                    reply
                        .images
                        .iter()
                        .map(|i| json!({"type": "image", "mimeType": i.mime, "data": STANDARD.encode(&i.bytes)})),
                );
                // a failed step is in the text; `isError` would make some clients drop what the others found
                Ok(json!({"content": content, "isError": false}))
            }
            "tools/call" => Err(json!({"code": -32602, "message": "the only tool here is `do`"})),
            other => Err(json!({"code": -32601, "message": format!("no method {other}")})),
        };
        let reply = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}

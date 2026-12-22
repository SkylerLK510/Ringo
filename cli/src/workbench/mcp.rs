//! The tool as an MCP server on stdin and stdout (`ringo do --mcp`), for Claude's and Codex's own CLIs: one tool
//! with one string.

use super::Workbench;
use serde_json::{Value, json};
use std::io::{BufRead, Write};

pub const SERVER: &str = "ringo_work";
pub const TOOL: &str = "do";

/// The language, and only the steps this turn has. It is sent with every request, so each line has to earn its place.
pub fn steps(write: bool, run: bool) -> String {
    let mut out = String::from(
        "Work on the files here. Send a whole plan at once, one step per line; steps run in order and share one reply. \
         Text is literal: nothing is quoted or escaped.\n\
         show TARGET...        file (outline if long), folder, path:10-40, path#name, or just a function or type name\n\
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

pub fn describe(write: bool, run: bool) -> String {
    format!("{}\nExample:\n{}", steps(write, run), example(write, run))
}

pub fn tools(write: bool, run: bool) -> Value {
    json!({"tools": [{
        "name": TOOL,
        "description": describe(write, run),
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
            "tools/list" => Ok(tools(bench.cfg.write, bench.cfg.run)),
            "tools/call" if msg["params"]["name"] == TOOL => {
                let args = &msg["params"]["arguments"];
                // a list of lines, or another name for the field, is still plainly a script
                let steps = match args
                    .as_object()
                    .and_then(|o| o.get("steps").or_else(|| o.values().next()))
                {
                    Some(Value::Array(lines)) => lines.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
                    Some(v) => v.as_str().unwrap_or("").to_string(),
                    None => args.as_str().unwrap_or("").to_string(),
                };
                let reply = bench.call(&steps);
                // a failed step is in the text; `isError` would make some clients drop what the others found
                Ok(json!({"content": [{"type": "text", "text": reply.text}], "isError": false}))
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

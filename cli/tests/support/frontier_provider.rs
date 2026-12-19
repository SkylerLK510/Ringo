//! Stand-in for provider CLIs. Compiled only by the frontier integration tests.
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, BufRead, Write},
    process,
};

fn main() {
    let exe = env::current_exe().unwrap();
    let root = exe.parent().unwrap().parent().unwrap();
    let provider = exe.file_stem().unwrap().to_str().unwrap();
    let args: Vec<_> = env::args().skip(1).collect();
    fs::write(root.join(format!("{provider}_args.txt")), args.join("\n")).unwrap();
    let marker = root.join("turn_counter");
    if provider == "failure" || (provider == "retry" && !marker.exists()) {
        fs::write(marker, "").unwrap();
        eprintln!("transient error");
        process::exit(1);
    }

    let mut input = io::stdin().lock().lines();
    // A persistent Claude: each launch's arguments, then each stdin line, appended to claude.log; one result per line.
    if provider == "logging" {
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("claude.log"))
            .unwrap();
        let mut launch = String::from("=== launch\n");
        for arg in &args {
            launch.push_str(&format!("ARG {arg}\n"));
        }
        log.write_all(launch.as_bytes()).unwrap();
        for line in input {
            let line = line.unwrap();
            log.write_all(format!("STDIN {line}\n").as_bytes()).unwrap();
            println!(
                "{}",
                r#"{"type":"system","subtype":"init","session_id":"sess-b","model":"claude-sonnet"}"#
            );
            println!(
                "{}",
                r#"{"type":"result","subtype":"success","session_id":"sess-b","result":"ok","usage":{"input_tokens":100,"cache_read_input_tokens":50,"cache_creation_input_tokens":0,"output_tokens":20}}"#
            );
            io::stdout().flush().unwrap();
        }
        return;
    }
    // What a provider read on stdin, line by line, for tests that pin the exact bytes a turn sends.
    let stdin_log = root.join(format!("{provider}_stdin.txt"));
    let record = |line: &str| {
        let mut f = OpenOptions::new().create(true).append(true).open(&stdin_log).unwrap();
        f.write_all(format!("{line}\n").as_bytes()).unwrap();
    };
    if provider == "codex" {
        for line in input {
            let line = line.unwrap();
            record(&line);
            if line.contains(r#""method":"initialize""#) {
                println!("{}", r#"{"id":1,"result":{"userAgent":"codex-cli 0.177.1"}}"#);
            } else if line.contains(r#""method":"thread/start""#) {
                println!("{}", r#"{"id":2,"result":{"thread":{"id":"thr-1"},"model":"gpt-5.4"}}"#);
            } else if line.contains(r#""method":"turn/start""#) {
                println!("{}", r#"{"id":3,"result":{"turn":{"id":"turn-1"}}}"#);
                println!("{}", r#"{"method":"item/agentMessage/delta","params":{"delta":"ok"}}"#);
                println!(
                    "{}",
                    r#"{"method":"item/completed","params":{"threadId":"thr-1","item":{"type":"agentMessage","text":"ok"}}}"#
                );
                println!(
                    "{}",
                    r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":200,"cachedInputTokens":100,"outputTokens":20}}}}"#
                );
                println!(
                    "{}",
                    r#"{"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed"}}}"#
                );
                break;
            }
            io::stdout().flush().unwrap();
        }
        return;
    }
    if let Some(Ok(line)) = input.next() {
        record(&line);
    }
    match provider {
        "agy" => {
            println!("{}", r#"{"event":"init","conversation_id":"agy-1"}"#);
            println!(
                "{}",
                r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","usage":{"input_tokens":80,"cache_read_tokens":20,"output_tokens":15}}}"#
            );
        }
        "retry" => {
            println!(
                "{}",
                r#"{"type":"system","subtype":"init","session_id":"sess-cont-1","model":"claude-sonnet"}"#
            );
            println!(
                "{}",
                r#"{"type":"result","subtype":"success","session_id":"sess-cont-1","result":"ok","usage":{"input_tokens":100,"cache_read_input_tokens":50,"cache_creation_input_tokens":0,"output_tokens":20}}"#
            );
        }
        "claude" => {
            println!(
                "{}",
                r#"{"type":"system","subtype":"init","session_id":"sess-claude-1","model":"claude-sonnet"}"#
            );
            println!(
                "{}",
                r#"{"type":"result","subtype":"success","session_id":"sess-claude-1","result":"ok","usage":{"input_tokens":120,"cache_read_input_tokens":400,"cache_creation_input_tokens":50,"output_tokens":30}}"#
            );
        }
        _ => panic!("unsupported provider"),
    }
}

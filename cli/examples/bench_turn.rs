//! One live benchmark turn. The parent owns scheduling, private inputs and grading.
use ringo_cli::{Agent, Decision, Kind, Mode, Session, Status};
use serde_json::json;
use std::{env, path::Path, time::Duration};

fn main() -> Result<(), String> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [binary, provider, model, seconds, access, mode] = args.as_slice() else {
        return Err("expected RINGO PROVIDER MODEL SECONDS read|write ask|auto".into());
    };
    let limit = Duration::from_secs(seconds.parse().map_err(|_| "bad timeout")?);
    let prompt = std::io::read_to_string(std::io::stdin()).map_err(|e| e.to_string())?;
    let root = env::current_dir().unwrap();
    let mut s = Session::with_state_home(&root.join("repo"), &root.join("state"), &root.join("home"))?;
    s.asker = Path::new(binary).to_owned();
    s.mode = match mode.as_str() {
        "ask" => Mode::Ask,
        "auto" => Mode::Auto,
        _ => return Err("the mode is ask or auto".into()),
    };
    s.gateway_orchestrator = false;
    s.tools_mcp = false;
    let agent = Agent::from_name(provider).ok_or("unknown agent")?;
    s.models.insert(agent, model.clone()); // a helper it starts of its own kind runs on the same model
    let id = s.launch_agent_with_model(agent, access == "write", &prompt, Some(model))?;
    let mut denied = 0;
    let mut approved = 0;
    let mut timeout = false;
    while s.job(id)?.running() {
        s.pump();
        while let Some((pending, _)) = s.pending() {
            let p = s.pending().map(|(_, p)| p.clone()).unwrap();
            if env::var_os("BENCH_APPROVE").is_some() && !s.always_asks(&p) {
                s.decide(pending, Decision::Session)?;
                approved += 1;
                continue;
            }
            s.decide(pending, Decision::Deny)?;
            denied += 1;
        }
        if s.job(id)?.running() && s.job(id)?.age() >= limit {
            timeout = true;
            s.kill(id)?;
            // stop_group escalates to SIGKILL on a background thread after three seconds.
            std::thread::sleep(Duration::from_secs(4));
            s.pump();
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let j = s.job(id)?;
    // the turns of helpers are paid for too
    let mut t = j.tokens;
    let mut calls = j.calls;
    let mut usage = Vec::new();
    for job in &s.jobs {
        if job.id != id {
            t.add(job.tokens);
            calls += job.calls;
        }
        let Kind::Agent { agent, .. } = &job.kind else {
            continue;
        };
        usage.push(
            json!({"provider": agent.name(), "model": job.model, "input": job.tokens.input,
            "cache_read": job.tokens.cache_read, "cache_write": job.tokens.cache_write, "output": job.tokens.output}),
        );
    }
    let offered = if s.native_cli && !j.workbench_offered {
        "cli"
    } else if !j.workbench_offered {
        "baseline"
    } else if s.native_strict {
        "strict"
    } else if s.native_choice {
        "choice"
    } else {
        "additive"
    };
    println!(
        "{}",
        json!({
            "offered": offered, "done": matches!(j.status, Status::Done) && !timeout, "timeout":timeout,
            "status": format!("{:?}", j.status), "model":j.model, "denied":denied, "approved":approved,
            "opening_cache":j.claude_opening_cache.map(|(read, write)| json!({"read":read,"write":write})),
            "calls":calls,"usage":usage, "input":t.input, "cache_read":t.cache_read,
            "cache_write":t.cache_write,"output":t.output,"tokens":t.total(),
            "reply":j.reply(),"tree":j.worktree.as_ref().unwrap_or(&root.join("repo")),
        })
    );
    Ok(())
}

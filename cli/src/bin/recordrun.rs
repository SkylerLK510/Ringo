//! Offline: the handoff record at every turn of a recorded conversation, as a fresh agent would be sent it.
//! `scripts/record_replay.py` drives it. No agent runs and nothing is sent anywhere.
use std::io::{Read, Write};
use std::process::ExitCode;

fn run() -> Result<(), String> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if std::env::args().nth(1).as_deref() == Some("--names") {
        let names = serde_json::to_string(&ringo_cli::record_select::FEATURES).map_err(|e| e.to_string())?;
        return writeln!(out, "{names}").map_err(|e| e.to_string());
    }
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).map_err(|e| e.to_string())?;
    let job = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    ringo_cli::replay_records(&job, &mut out)?;
    out.flush().map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("recordrun: {why}");
            ExitCode::from(2)
        }
    }
}

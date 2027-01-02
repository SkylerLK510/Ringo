//! Private observations of one decision: at the start of a read turn that could resume an agent's conversation,
//! whether it did (`Resume`) or started fresh from Ringo's record (`Fresh`). See docs/reference/TOKEN-USAGE.md.
//! Two rows go in the job's own folder: `planned` before dispatch, `final` when the job ends. A planned row alone
//! is an incomplete observation. Nothing here feeds back into a turn, and every write error is dropped: an
//! observation is never a reason to fail or change one. The synchronous local writes can still add I/O latency.
//!
//! A row holds fixed words, numbers, the provider's own model name and CLI version, and ids. Never a prompt, a reply,
//! a tool's content, a path, a failure's text or a conversation id. What is not known is null, never zero. An `_est` or
//! `_assumed` key is `context_policy`'s estimate or assumption, never a measurement. `proposal` is what the cost model
//! would do (often only a shadow), `selected` what Ringo chose, `requested` what the launch asked for and `observed`
//! what the provider showed. `outcome` is how the process ended, not the quality of a reply or a completed task.

use super::context_policy::{self, Action, Mode, Signals, Verdict};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const SCHEMA: u64 = 1;
pub const FILE: &str = "decisions.jsonl";
// Bound retained diagnostic identifiers, not an agent's messages, tools, context or output.
const METADATA_BYTES: usize = 256;

fn metadata(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty() && v.len() <= METADATA_BYTES && !v.chars().any(char::is_control))
}

/// A local job-folder identity, not a provider id. Copying a journal into another job cannot rebind it.
fn id_for(dir: &Path) -> String {
    format!("d-{}", crate::rt::sha256_hex(dir.as_os_str().as_encoded_bytes()))
}

/// What the handoff knew, as it decided. A signal it did not gather on the branch it took is None.
pub(crate) struct Plan {
    /// A hash of the repository's path: tells which rows share one, without the path.
    pub repo_scope: String,
    pub agent: &'static str,
    pub mode: Mode,
    /// What decided: `pinned`, `off`, `size_only` (no cost model for this agent's CLI), `static` or `adaptive`.
    pub control: &'static str,
    pub eligible: bool,
    /// The verdict, and whether it was only a shadow one (it decided nothing).
    pub proposal: Option<(Verdict, bool)>,
    /// Whether the record passed the half-size guard, when it was built for the proposal.
    pub proposal_fits: Option<bool>,
    pub selected: Action,
    /// Why a wanted fresh start was not selected: `half_size` or `no_record`.
    pub refused: Option<&'static str>,
    pub threshold: u64,
    pub context_fill: Option<u64>,
    pub base: Option<u64>,
    pub signals: Option<Signals>,
    /// The estimate the proposal read (bytes / 4), task assignment difference included.
    pub record_estimate: Option<u64>,
    /// The selected fresh start's record in bytes: the part sent inline, without the text Ringo puts around it (the
    /// usage row's `record_inline_bytes` counts that text too), and the whole record.
    pub record_bytes: Option<(u64, u64)>,
    /// Whether the agent has a previous read turn in this lane: without one, what the previous turn did is unknown.
    pub previous: bool,
    /// Wall-clock idle seconds since the previous turn ended (None on backward clock jump or unknown).
    pub wall_idle_s: Option<u64>,
    /// Monotonic idle seconds since the previous turn ended (in-process only).
    pub mono_idle_s: Option<u64>,
    /// Estimated host sleep seconds during the idle gap (`awake::slept_secs`).
    pub idle_host_slept_s: Option<u64>,
    /// True when the system wall clock stepped backward since the previous turn ended.
    pub clock_jump: bool,
    /// Source of the active cache TTL (`static`, `env_fixed`, `auto_pav`, `auto_fallback`).
    pub ttl_source: Option<&'static str>,
}

/// How the job ended, from what the session already holds.
pub(crate) struct End<'a> {
    /// `done`, `failed` or `cancelled`.
    pub status: &'static str,
    /// A process started, or a kept one took the turn. Not proof that a provider read it.
    pub started: bool,
    /// The root conversation the provider named, when it named one. Naming one is not delivery.
    pub thread: Option<&'a str>,
    /// The usage row: None when the job left none, else whether it was written.
    pub usage_row: Option<bool>,
    /// `reported`, `partial` or `unknown`.
    pub counts: &'static str,
    pub model: Option<&'a str>,
    pub cli_version: Option<&'a str>,
    pub compactions: u32,
    pub ephemeral_5m: Option<u64>,
    pub ephemeral_1h: Option<u64>,
    pub is_using_overage: Option<bool>,
}

/// One job's observation while it runs: held on the job, dropped with it.
pub(crate) struct Observation {
    pub id: String,
    file: PathBuf,
    /// The conversation the turn could resume. In memory only, to compare with the one the provider names.
    prior: String,
    selected: Action,
    /// What the launch asked the agent's CLI for, once it got that far.
    pub requested: Option<Action>,
    /// The provider acted on this turn or counted new usage for it. Creating or compacting its conversation alone
    /// is not proof that the current request reached the model.
    pub delivered: bool,
    /// The selected task's id and revision, once read for this turn.
    pub task: Option<(String, u64)>,
    closed: bool,
}

fn mode_word(mode: Mode) -> &'static str {
    match mode {
        Mode::Static => "static",
        Mode::Adaptive => "adaptive",
        Mode::Off => "off",
    }
}

impl Observation {
    /// Writes the planned row with an id bound to this job's folder. A retry is a new job with its own id.
    pub fn plan(dir: &Path, prior: String, plan: Plan) -> Observation {
        let id = id_for(dir);
        let s = plan.signals.as_ref();
        let previous = s.filter(|_| plan.previous);
        let row = json!({
            "schema": SCHEMA, "event": "planned", "decision_id": id, "agent": plan.agent,
            "policy_revision": context_policy::REVISION, "repo_scope": plan.repo_scope,
            "mode": mode_word(plan.mode), "control": plan.control, "eligible": plan.eligible,
            "proposal": plan.proposal.as_ref().map(|(v, shadow)| json!({
                "action": v.action.word(), "reason": v.reason, "saving_est": v.saving, "shadow": shadow,
                "fits": plan.proposal_fits})),
            "selected": plan.selected.word(), "refused": plan.refused,
            "signals": {
                "context_fill": plan.context_fill, "threshold": plan.threshold, "base_est": plan.base,
                "record_est": plan.record_estimate,
                "idle_s": s.and_then(|s| s.idle_s),
                "wall_idle_s": plan.wall_idle_s,
                "mono_idle_s": plan.mono_idle_s,
                "idle_host_slept_s": plan.idle_host_slept_s,
                "clock_jump": plan.clock_jump,
                "cache_ttl_assumed_s": s.map(|s| s.ttl_s),
                "cache_read_permille_assumed": s.map(|s| s.price.read_permille),
                "rebuild_permille_assumed": s.map(|s| s.price.write_permille),
                "base_kept_percent_assumed": s.map(|s| s.price.base_kept_percent),
                "continuation": s.map(|s| s.continuation),
                "previous_ended_badly": previous.map(|s| s.previous_ended_badly),
                "fresh_last_turn": previous.map(|s| s.fresh_last_turn),
                "ttl_source": plan.ttl_source,
            },
            "record_inline_bytes": plan.record_bytes.map(|b| b.0),
            "record_whole_bytes": plan.record_bytes.map(|b| b.1),
        });
        let file = dir.join(FILE);
        append(&file, &row);
        Observation {
            id,
            file,
            prior,
            selected: plan.selected,
            requested: None,
            delivered: false,
            task: None,
            closed: false,
        }
    }

    /// Writes the final row, once.
    pub fn finish(&mut self, end: End) {
        if std::mem::replace(&mut self.closed, true) {
            return;
        }
        let observed = end.thread.filter(|_| self.delivered).map(|thread| {
            if thread == self.prior {
                Action::Resume
            } else {
                Action::Fresh
            }
        });
        let model = metadata(end.model);
        let cli_version = metadata(end.cli_version);
        let omitted: Vec<&str> = [
            ("model", end.model.is_some() && model.is_none()),
            ("cli_version", end.cli_version.is_some() && cli_version.is_none()),
        ]
        .into_iter()
        .filter_map(|(name, skip)| skip.then_some(name))
        .collect();
        let row = json!({
            "schema": SCHEMA, "event": "final", "decision_id": self.id,
            "outcome": if end.started { end.status } else { "never_dispatched" },
            "process": end.status,
            "selected": self.selected.word(),
            "requested": self.requested.map(Action::word),
            "delivered": self.delivered,
            "observed": observed.map(Action::word),
            "conversation": match end.thread {
                None => "unknown",
                Some(thread) if thread == self.prior => "same",
                Some(_) => "different",
            },
            "usage": {
                "row": match end.usage_row { None => "none", Some(true) => "written", Some(false) => "write_failed" },
                "counts": end.counts,
            },
            "task": self.task.as_ref().map(|(id, revision)| json!({"id": id, "revision": revision})),
            "model": model, "cli_version": cli_version, "metadata_omitted": omitted,
            "native_compactions": end.compactions,
            "ephemeral_5m": end.ephemeral_5m,
            "ephemeral_1h": end.ephemeral_1h,
            "is_using_overage": end.is_using_overage,
        });
        append(&self.file, &row);
    }
}

/// Do not follow a redirected journal or block opening a FIFO. Regular filesystem I/O can still add latency.
fn open_regular(file: &Path, writing: bool) -> Option<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).create(writing).append(writing);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let handle = options.open(file).ok()?;
    handle.metadata().ok()?.file_type().is_file().then_some(handle)
}

/// One write, the newline first too, so a torn line before it costs that line alone. Errors are dropped.
fn append(file: &Path, row: &Value) {
    if let Some(mut f) = open_regular(file, true) {
        let _ = f.write_all(format!("\n{row}\n").as_bytes());
    }
}

/// A job's observation as its file has it. No `end`: incomplete (it still runs, or its end was never written).
#[derive(Clone, Debug, PartialEq)]
pub struct Joined {
    pub planned: Value,
    pub end: Option<Value>,
}

fn is_action(v: &Value) -> bool {
    matches!(v.as_str(), Some("resume" | "fresh"))
}

fn planned_is_valid(row: &Value) -> bool {
    let proposal = &row["proposal"];
    matches!(row["mode"].as_str(), Some("static" | "adaptive" | "off"))
        && matches!(
            row["control"].as_str(),
            Some("pinned" | "off" | "size_only" | "static" | "adaptive")
        )
        && row["agent"].is_string()
        && row["policy_revision"].is_u64()
        && row["repo_scope"].is_string()
        && row["eligible"].is_boolean()
        && is_action(&row["selected"])
        && row["signals"]["threshold"].is_u64()
        && (proposal.is_null() || is_action(&proposal["action"]) && proposal["shadow"].is_boolean())
}

fn final_is_valid(row: &Value) -> bool {
    let expected_observed = match (row["delivered"].as_bool(), row["conversation"].as_str()) {
        (Some(true), Some("same")) => json!("resume"),
        (Some(true), Some("different")) => json!("fresh"),
        _ => Value::Null,
    };
    let (requested, observed, task) = (row.get("requested"), row.get("observed"), row.get("task"));
    matches!(
        row["outcome"].as_str(),
        Some("done" | "failed" | "cancelled" | "never_dispatched")
    ) && matches!(row["process"].as_str(), Some("done" | "failed" | "cancelled"))
        && (row["outcome"] == row["process"] || row["outcome"] == "never_dispatched")
        && is_action(&row["selected"])
        && requested.is_some_and(|v| v.is_null() || is_action(v))
        && row["delivered"].is_boolean()
        && observed == Some(&expected_observed)
        && (row["outcome"] != "never_dispatched" || row["delivered"] == false && row["conversation"] == "unknown")
        && matches!(row["conversation"].as_str(), Some("unknown" | "same" | "different"))
        && matches!(row["usage"]["row"].as_str(), Some("none" | "written" | "write_failed"))
        && matches!(
            row["usage"]["counts"].as_str(),
            Some("reported" | "partial" | "unknown")
        )
        && ["model", "cli_version"]
            .iter()
            .all(|key| row[*key].is_null() || row[*key].as_str().is_some_and(|s| metadata(Some(s)) == Some(s)))
        && row["native_compactions"].is_u64()
        && task.is_some_and(|t| t.is_null() || t["id"].is_string() && t["revision"].is_u64())
}

/// The observations in a job's folder. A row that is unreadable, malformed or of another schema is skipped: a plan
/// whose end is, stays incomplete. An id planned or ended twice, or ended before its plan or with another selection, is
/// ambiguous and left out whole.
pub fn read(dir: &Path) -> Vec<Joined> {
    let mut bytes = Vec::new();
    if open_regular(&dir.join(FILE), false).is_none_or(|mut file| file.read_to_end(&mut bytes).is_err()) {
        return Vec::new();
    }
    let expected_id = id_for(dir);
    let mut joined: Vec<Joined> = Vec::new();
    let mut ambiguous: Vec<Value> = Vec::new();
    for row in bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
    {
        if row["schema"] != SCHEMA || row["decision_id"].as_str() != Some(expected_id.as_str()) {
            continue;
        }
        let known = joined
            .iter_mut()
            .find(|j| j.planned["decision_id"] == row["decision_id"]);
        match (row["event"].as_str(), known) {
            (Some("planned"), None) if planned_is_valid(&row) => joined.push(Joined {
                planned: row,
                end: None,
            }),
            (Some("final"), Some(j))
                if j.end.is_none() && final_is_valid(&row) && j.planned["selected"] == row["selected"] =>
            {
                j.end = Some(row)
            }
            (Some("final"), Some(j)) if j.end.is_none() && !final_is_valid(&row) => {}
            (Some("planned"), Some(_)) | (Some("final"), _) => ambiguous.push(row["decision_id"].clone()),
            _ => {}
        }
    }
    joined.retain(|j| !ambiguous.contains(&j.planned["decision_id"]));
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo-decisions-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plan() -> Plan {
        Plan {
            repo_scope: "scope".into(),
            agent: "codex",
            mode: Mode::Off,
            control: "off",
            eligible: true,
            proposal: None,
            proposal_fits: None,
            selected: Action::Resume,
            refused: None,
            threshold: 150_000,
            context_fill: None,
            base: None,
            signals: None,
            record_estimate: None,
            record_bytes: None,
            previous: false,
            wall_idle_s: None,
            mono_idle_s: None,
            idle_host_slept_s: None,
            clock_jump: false,
            ttl_source: None,
        }
    }

    fn end() -> End<'static> {
        End {
            status: "done",
            started: true,
            thread: None,
            usage_row: None,
            counts: "unknown",
            model: None,
            cli_version: None,
            compactions: 0,
            ephemeral_5m: None,
            ephemeral_1h: None,
            is_using_overage: None,
        }
    }

    #[test]
    fn a_planned_row_alone_is_incomplete_and_unknowns_are_null() {
        let dir = folder("unknown");
        Observation::plan(&dir, "t-prior".into(), plan());
        let rows = read(&dir);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].end, None);
        let p = &rows[0].planned;
        assert_eq!(
            (p["policy_revision"].as_u64(), p["repo_scope"].as_str()),
            (Some(context_policy::REVISION), Some("scope"))
        );
        assert_eq!(
            (
                p["schema"].as_u64(),
                p["mode"].as_str(),
                p["control"].as_str(),
                p["selected"].as_str()
            ),
            (Some(1), Some("off"), Some("off"), Some("resume"))
        );
        assert!(p["proposal"].is_null() && p["refused"].is_null() && p["record_inline_bytes"].is_null());
        for key in [
            "context_fill",
            "base_est",
            "record_est",
            "idle_s",
            "cache_ttl_assumed_s",
            "cache_read_permille_assumed",
            "rebuild_permille_assumed",
            "base_kept_percent_assumed",
            "continuation",
            "previous_ended_badly",
            "fresh_last_turn",
        ] {
            assert!(p["signals"].get(key).is_some_and(Value::is_null), "{key}: {p}");
        }
    }

    #[test]
    fn flags_about_a_previous_turn_are_unknown_without_one() {
        let signals = Signals {
            fills: 9,
            base: None,
            record: Some(0),
            idle_s: None,
            ttl_s: 1800,
            price: context_policy::Price::CODEX,
            previous_ended_badly: false,
            continuation: true,
            fresh_last_turn: false,
        };
        let verdict = Verdict {
            action: Action::Fresh,
            reason: "guard: x".into(),
            saving: Some(-4),
        };
        for previous in [false, true] {
            let dir = folder(&format!("previous-{previous}"));
            Observation::plan(
                &dir,
                "t".into(),
                Plan {
                    signals: Some(signals.clone()),
                    previous,
                    proposal: Some((verdict.clone(), true)),
                    proposal_fits: Some(false),
                    ..plan()
                },
            );
            let rows = read(&dir);
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].planned["signals"]["previous_ended_badly"],
                if previous { json!(false) } else { Value::Null }
            );
            assert!(
                rows[0].planned["signals"]["record_est"].is_null(),
                "a stand-in zero is not an estimate"
            );
            assert_eq!(rows[0].planned["signals"]["continuation"], true);
            assert_eq!(
                rows[0].planned["proposal"],
                json!({"action": "fresh", "reason": "guard: x", "saving_est": -4, "shadow": true, "fits": false})
            );
        }
    }

    #[test]
    fn the_final_row_joins_once_past_a_torn_tail_and_a_corrupt_row() {
        let dir = folder("torn");
        let mut o = Observation::plan(&dir, "t-prior".into(), plan());
        o.requested = Some(Action::Resume);
        o.task = Some(("t-1".into(), 3));
        let mut f = fs::OpenOptions::new().append(true).open(dir.join(FILE)).unwrap();
        f.write_all(b"\xff not json\n{\"schema\":1,\"event\":\"fin").unwrap();
        o.finish(End {
            thread: Some("t-prior"),
            usage_row: Some(true),
            counts: "reported",
            ..end()
        });
        o.finish(End {
            status: "failed",
            ..end()
        });
        let rows = read(&dir);
        assert_eq!(rows.len(), 1);
        let e = rows[0].end.as_ref().unwrap();
        assert_eq!(
            (e["outcome"].as_str(), e["conversation"].as_str()),
            (Some("done"), Some("same"))
        );
        assert_eq!(e["usage"], json!({"row": "written", "counts": "reported"}));
        assert_eq!(e["task"], json!({"id": "t-1", "revision": 3}));
        assert!(e["model"].is_null() && e["cli_version"].is_null());
        assert!(
            !String::from_utf8_lossy(&fs::read(dir.join(FILE)).unwrap()).contains("t-prior"),
            "a conversation id is compared, never written"
        );
    }

    #[test]
    fn a_turn_no_process_took_was_never_dispatched() {
        let dir = folder("never");
        let mut o = Observation::plan(&dir, "t".into(), plan());
        o.finish(End {
            status: "cancelled",
            started: false,
            ..end()
        });
        let e = read(&dir)[0].end.clone().unwrap();
        assert_eq!(
            (e["outcome"].as_str(), e["process"].as_str()),
            (Some("never_dispatched"), Some("cancelled"))
        );
        assert!(e["requested"].is_null() && e["observed"].is_null() && e["delivered"] == false);
        assert_eq!(
            (e["conversation"].as_str(), e["usage"]["row"].as_str()),
            (Some("unknown"), Some("none"))
        );
    }

    #[test]
    fn an_action_is_observed_only_when_delivered_in_a_conversation_the_provider_named() {
        let cases = [
            (false, Some("t-prior"), None),
            (false, Some("t-new"), None),
            (true, None, None),
            (true, Some("t-prior"), Some("resume")),
            (true, Some("t-new"), Some("fresh")),
        ];
        for (n, (delivered, thread, observed)) in cases.into_iter().enumerate() {
            let dir = folder(&format!("observed-{n}"));
            let mut o = Observation::plan(&dir, "t-prior".into(), plan());
            o.requested = Some(Action::Resume);
            o.delivered = delivered;
            o.finish(End { thread, ..end() });
            let e = read(&dir)[0].end.clone().unwrap();
            assert_eq!(
                (e["delivered"].as_bool(), e["observed"].as_str()),
                (Some(delivered), observed),
                "case {n}"
            );
            assert_eq!(e["requested"], "resume");
        }
    }

    #[test]
    fn a_corrupt_ledger_never_reads_as_a_complete_observation() {
        let dir = folder("corrupt");
        Observation::plan(&dir, "t".into(), plan()).finish(end());
        let text = fs::read_to_string(dir.join(FILE)).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let (p, e) = (&rows[0], &rows[1]);
        let seen = |rows: &[&Value]| {
            fs::write(
                dir.join(FILE),
                rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
            )
            .unwrap();
            read(&dir)
        };
        let with = |row: &Value, key: &str, value: Value| {
            let mut row = row.clone();
            row[key] = value;
            row
        };
        let without = |row: &Value, key: &str| {
            let mut row = row.clone();
            row.as_object_mut().unwrap().remove(key);
            row
        };
        assert!(seen(&[p, e])[0].end.is_some());
        // ambiguous: left out whole
        for rows in [
            &[p, p, e][..],
            &[p, e, p],
            &[p, e, e],
            &[e, p],
            &[e, p, e],
            &[e],
            &[p, &with(e, "selected", json!("fresh"))],
            &[p, e, &with(e, "outcome", json!(7))],
        ] {
            assert!(seen(rows).is_empty(), "{rows:?}");
        }
        // a plan that lacks or mistypes a field is none, and leaves its end nothing to join
        for key in [
            "schema",
            "decision_id",
            "agent",
            "policy_revision",
            "repo_scope",
            "mode",
            "control",
            "eligible",
            "selected",
            "signals",
        ] {
            assert!(seen(&[&without(p, key), e]).is_empty(), "{key}");
            assert!(seen(&[&with(p, key, json!([])), e]).is_empty(), "{key}");
        }
        assert!(seen(&[&with(p, "schema", json!(2)), e]).is_empty());
        // an end that does leaves its plan incomplete
        for key in [
            "outcome",
            "process",
            "selected",
            "requested",
            "delivered",
            "observed",
            "conversation",
            "usage",
            "task",
            "native_compactions",
        ] {
            for bad in [without(e, key), with(e, key, json!([]))] {
                let found = seen(&[p, &bad]);
                assert_eq!(
                    found.iter().map(|j| j.end.is_none()).collect::<Vec<_>>(),
                    [true],
                    "{key}"
                );
            }
        }
        for (key, value) in [
            ("observed", json!("fresh")),
            ("task", json!({"id": 1})),
            ("outcome", json!("solved")),
            ("process", json!("failed")),
        ] {
            assert!(seen(&[p, &with(e, key, value)])[0].end.is_none(), "{key}");
        }
    }

    #[test]
    fn a_file_that_cannot_be_written_is_no_error() {
        let dir = folder("denied");
        fs::create_dir(dir.join(FILE)).unwrap();
        let mut o = Observation::plan(&dir, "t".into(), plan());
        o.finish(end());
        assert!(read(&dir).is_empty());
    }
    #[test]
    fn contradictory_observed_actions_remain_incomplete() {
        let dir = folder("contradictory");
        let mut o = Observation::plan(&dir, "prior".into(), plan());
        o.delivered = true;
        o.requested = Some(Action::Resume);
        o.finish(End {
            thread: Some("prior"),
            ..end()
        });
        let rows: Vec<Value> = fs::read_to_string(dir.join(FILE))
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        for (key, bad) in [
            ("observed", json!("fresh")),
            ("observed", Value::Null),
            ("conversation", json!("different")),
            ("delivered", json!(false)),
            ("outcome", json!("never_dispatched")),
        ] {
            let mut changed = rows.clone();
            changed[1][key] = bad;
            fs::write(
                dir.join(FILE),
                changed.iter().map(|r| format!("{r}\n")).collect::<String>(),
            )
            .unwrap();
            let found = read(&dir);
            assert_eq!(found.len(), 1);
            assert!(found[0].end.is_none(), "{key}: {found:?}");
        }
    }

    #[test]
    fn a_complete_journal_cannot_be_rebound_by_copying_it_into_another_job() {
        let from = folder("origin");
        let to = folder("misplaced");
        Observation::plan(&from, "prior".into(), plan()).finish(end());
        assert!(read(&from)[0].end.is_some());
        fs::copy(from.join(FILE), to.join(FILE)).unwrap();
        assert_ne!(id_for(&from), id_for(&to));
        assert!(read(&to).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_symlink_destinations_do_not_block_or_redirect_a_journal_write() {
        use std::{
            ffi::CString,
            os::unix::fs::{OpenOptionsExt, symlink},
            sync::mpsc,
            thread,
            time::Duration,
        };
        // Exercise both the pre-dispatch append and a destination replaced before completion.
        for final_append in [false, true] {
            let dir = folder(&format!("fifo-{final_append}"));
            let mut observation = if final_append {
                Some(Observation::plan(&dir, "prior".into(), plan()))
            } else {
                None
            };
            let file = dir.join(FILE);
            if file.exists() {
                fs::remove_file(&file).unwrap();
            }
            let name = CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let (tx, rx) = mpsc::channel();
            let worker_dir = dir.clone();
            let worker = thread::spawn(move || {
                if let Some(o) = observation.as_mut() {
                    o.finish(end());
                } else {
                    Observation::plan(&worker_dir, "prior".into(), plan());
                }
                let _ = tx.send(());
            });
            let timely = rx.recv_timeout(Duration::from_secs(2)).is_ok();
            // Release an old blocking implementation before asserting, so a regression cannot hang the suite.
            let reader = if timely {
                None
            } else {
                fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&file)
                    .ok()
            };
            worker.join().unwrap();
            drop(reader);
            assert!(timely, "a FIFO must never wait for a reader");
            assert!(
                read(&dir).is_empty(),
                "the offline reader also refuses a nonregular destination"
            );
        }
        let dir = folder("symlink");
        let target = dir.join("untouched");
        fs::write(&target, "unchanged").unwrap();
        symlink(&target, dir.join(FILE)).unwrap();
        Observation::plan(&dir, "prior".into(), plan()).finish(end());
        assert_eq!(fs::read_to_string(target).unwrap(), "unchanged");
        assert!(read(&dir).is_empty());
    }

    #[test]
    fn oversized_or_control_character_metadata_is_omitted_without_changing_the_attempt() {
        let dir = folder("metadata");
        let mut o = Observation::plan(&dir, "prior".into(), plan());
        let too_long = "m".repeat(METADATA_BYTES + 1);
        o.finish(End {
            model: Some(&too_long),
            cli_version: Some("version\nnot an identifier"),
            ..end()
        });
        let rows = read(&dir);
        let final_row = rows[0].end.as_ref().unwrap();
        assert!(final_row["model"].is_null() && final_row["cli_version"].is_null());
        assert_eq!(final_row["metadata_omitted"], json!(["model", "cli_version"]));
        assert_eq!(final_row["outcome"], "done");
        let raw = fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(!raw.contains(&too_long) && !raw.contains("not an identifier"));
    }
}

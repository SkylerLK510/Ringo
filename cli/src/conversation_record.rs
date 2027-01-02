//! Context handoffs and conversation records.
use super::*;

/// Leave room for the original request and recent turns before shortening an adaptive handoff.
const MIN_ADAPTIVE_RECORD_BYTES: usize = 8_000;

const COUNT_MARK: &str = "[Ringo repeat count";
const COUNT_LABEL: &str = "[repeats counted] ";
const COUNT_HEADER: &str = "Owner excerpts (Ringo marks line counts in brackets):\n";
const EXACT_NOTICE: &str = "the owner's words are exact";
const SELECT_NOTICE: &str = " It was too long to send whole: […] marks where something is left out, and a turn's \
                             [lines] are where it is in that file.";
const SELECT_NOTICE_ALONE: &str = " It was too long to send whole: […] marks where something is left out.";
const COUNT_NOTICE: &str = "repeat counts are Ringo metadata. Read the original record for literal owner input";

fn count_repeats_enabled(agent: Agent, mode: context_policy::Mode) -> bool {
    matches!(agent.spec().adapter, Adapter::Claude | Adapter::Codex)
        && mode == context_policy::Mode::Adaptive
        && std::env::var_os("RINGO_COMPACT_REPEATS").is_some_and(|v| v == "1")
}

/// A step as a record keeps it: to STEP_CHARS, marked "…" where cut. A failed step ends in what became of it
/// (` · exit 2`, or the tool's error), and that end is kept inside the bound: a cut never hides why it failed.
fn step_head(step: &str, redact: bool) -> String {
    // Inspect the step before shortening it, including in complete records and the recovery file.
    let clean;
    let step = if redact {
        clean = record_select::step_without_secrets(step);
        &clean
    } else {
        step
    };
    let upto = |text: &str, n: usize| match text.char_indices().nth(n) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    };
    if step.chars().count() <= STEP_CHARS {
        return step.to_string();
    }
    match step.rsplit_once(" · ").filter(|_| step.starts_with(parse::FAILED)) {
        Some((body, end)) => {
            let end = upto(end, STEP_CHARS / 2);
            format!("{} · {end}", upto(body, STEP_CHARS - 3 - end.chars().count()))
        }
        None => upto(step, STEP_CHARS),
    }
}

/// How a record that does not hold everything is made: picked by what it is worth (`record_select`).
struct Pick {
    weights: record_select::Weights,
    /// Set when the latest record made with this was picked: one that holds everything, or cannot be, is not.
    used: std::cell::Cell<bool>,
}

impl Pick {
    fn new(weights: record_select::Weights) -> Self {
        let used = std::cell::Cell::new(false);
        Pick { weights, used }
    }
}

/// As many files' changes as fit `room` bytes, each whole: `newest` names files, the last touched first, and those go
/// first. The start of the first one when not even that fits.
fn whole_files(diff: &str, newest: &[String], room: usize) -> String {
    if diff.len() <= room {
        return diff.to_string();
    }
    let mut files: Vec<&str> = Vec::new();
    let mut start = 0;
    for (at, _) in diff.match_indices("\ndiff --git ") {
        files.push(&diff[start..=at]);
        start = at + 1;
    }
    files.push(&diff[start..]);
    let touched = |file: &str| {
        let head = file.lines().next().unwrap_or("");
        newest
            .iter()
            .position(|name| head.ends_with(name.as_str()))
            .unwrap_or(usize::MAX)
    };
    files.sort_by_key(|file| touched(file)); // stable: git's order among the rest
    let mark = |n: usize| format!("(the change to {n} more files is in the whole record)\n");
    let space = room.saturating_sub(mark(files.len()).len());
    let mut out = String::new();
    let mut left = 0;
    for file in &files {
        if out.len() + file.len() <= space {
            out.push_str(file);
        } else {
            left += 1;
        }
    }
    if out.is_empty() {
        return record_head(files[0], room);
    }
    out + &mark(left)
}

fn repeat_markers(text: &str) -> bool {
    text.contains(COUNT_MARK) || text.contains(COUNT_LABEL) || text.contains(COUNT_HEADER)
}

/// Only replace an already clipped excerpt, and only when the entire request fits
/// after counting adjacent, byte-identical lines. Never splice different turns,
/// infer which failures were resolved, or rewrite the archived request.
fn counted_excerpt(text: &str, old: &str) -> Option<String> {
    if text.len() > 64 * 1024 {
        return None;
    }
    let text = text.trim();
    if old.len() >= text.len() || repeat_markers(text) {
        return None;
    }
    let mut out = String::new();
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let mut count = 1;
        while lines.next_if_eq(&line).is_some() {
            count += 1;
        }
        out.push_str(line);
        if count > 1 {
            let note = format!("{COUNT_MARK} for previous line: {count} total]\n");
            if !line.trim().is_empty() && note.len() < line.len() * (count - 1) {
                out.push_str(&note);
            } else {
                out.extend(std::iter::repeat_n(line, count - 1));
            }
        }
        if out.len() >= old.len() {
            return None;
        }
    }
    (out.chars().count() <= OWNER_WORDS_CHARS).then_some(out)
}

/// A carried record can already contain an omission notice. Preserve its oldest owner request (all of the owner's
/// message, to a bound) as well as the newest turns when it has to be shortened again.
pub(super) fn carried_excerpt(record: &str, room: usize) -> String {
    if record.len() <= room {
        return record.to_string();
    }
    let mut start = 0;
    let mut owner = None;
    for line in record.split_inclusive('\n') {
        owner = line
            .split_once(" · the owner to ")
            .filter(|_| line.starts_with('#'))
            .and_then(|(_, rest)| rest.split_once(':'))
            .map(|(who, _)| who.to_string());
        if owner.is_some() {
            break;
        }
        start += line.len();
    }
    let Some(who) = owner else {
        return newest(record, room);
    };
    // the owner's message runs to the agent's reply, or the next turn
    let mut end = start;
    for (n, line) in record[start..].split_inclusive('\n').enumerate() {
        if n > 0 && (starts_turn(line) || line.starts_with(&format!("{who}:")) || line.starts_with(&format!("{who} (")))
        {
            break;
        }
        end += line.len();
    }
    let pin = record_head(record[start..end].trim_end(), OWNER_PIN_BYTES.min(room / 3));
    if pin.is_empty() {
        return newest(record, room);
    }
    let marker = "(the rest of that turn, and the turns after it up to the ones below, are cut here; the whole record has them)\n";
    let tail = newest_with(&record[end..], room - pin.len() - 1, marker);
    format!("{pin}\n{tail}")
}

impl Session {
    /// The finished turns here that `agent`'s conversation holds, before job `upto`, oldest first: since /clear, every
    /// agent's turns in the shared conversation and its own; in /separate its own alone. /compact is no turn of it.
    pub(super) fn lane(&self, agent: Agent, upto: usize) -> Vec<&Job> {
        self.jobs[self.start - 1..upto - 1]
            .iter()
            .filter(|j| match j.kind {
                Kind::Agent { agent: a, write: false } => {
                    !j.restored
                        && !j.running()
                        && j.title_full.trim() != "/compact"
                        && (a == agent || (!self.separate && j.lane.is_none()))
                }
                _ => false,
            })
            .collect()
    }

    /// The file of earlier command output that `agent`'s conversation, going on with turn `id`, was told of.
    pub(super) fn outputs_told(&self, agent: Agent, id: usize) -> Option<PathBuf> {
        let lane = self.lane(agent, id);
        let own = |j: &&&Job| matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent);
        lane.iter().rev().find(own)?.outputs.clone()
    }

    /// Whether the last turn of `agent`'s conversation before job `upto` called a connector, here or, with none here
    /// yet, before a restart or `ringo --resume`.
    pub(super) fn reached(&self, agent: Agent, upto: usize) -> bool {
        match self.lane(agent, upto).last() {
            Some(j) => j.reached,
            None => self.reached_before.contains(&agent),
        }
    }

    /// The turns in `lane` that `agent`, going on with its conversation, has not been told: the other agents'. Agents
    /// work side by side, so a turn can end after a later one began: this is no position in the lane.
    pub(super) fn unheard<'a>(&self, agent: Agent, lane: &[&'a Job]) -> Vec<&'a Job> {
        let heard = self.heard.get(&agent);
        lane.iter()
            .copied()
            .filter(|j| {
                !matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent)
                    && !heard.is_some_and(|h| h.contains(&j.id))
            })
            .collect()
    }

    /// The other agents' turns still at work in this folder as `agent`'s turn `id` starts, in the shared conversation:
    /// one line each, its task and the files it has edited so far, so the new turn neither redoes nor undoes them.
    /// It hears how they ended at its next turn, as any turn it was away for.
    pub(super) fn in_flight(&self, id: usize, agent: Agent) -> Option<String> {
        // a turn started in /separate is its agent's own, even after /together
        let shared = |j: &&Job| !self.separate && j.id != id && j.running() && j.lane.is_none();
        let busy: Vec<String> = self
            .jobs
            .iter()
            .filter(shared)
            .filter_map(|j| {
                let Kind::Agent {
                    agent: other,
                    write: false,
                } = j.kind
                else {
                    return None;
                };
                let squash = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
                // the lines the owner steered it with are appended to its request (`steered`): told apart, so the
                // request is not a run-on cut mid-word
                let mut said = j.title_full.split("\n\nthen, while it worked: ");
                let first = squash(said.next().unwrap_or_default());
                let steered: Vec<String> = said.map(squash).collect();
                // to `max` characters, marked "…", at a space when one is in the last fifth
                let clip = |text: &str, max: usize| match text.char_indices().nth(max) {
                    Some((at, _)) => {
                        let head = &text[..at];
                        let end = head.rfind(' ').filter(|&space| space >= at - at / 5).unwrap_or(at);
                        format!("{}…", head[..end].trim_end())
                    }
                    None => text.to_string(),
                };
                let task = match steered.split_last() {
                    None => match first.char_indices().nth(300) {
                        Some((at, _)) => format!("\"{}…\"", &first[..at]),
                        None => format!("\"{first}\""),
                    },
                    Some((latest, earlier)) => format!(
                        "\"{}\"; the owner's latest line while it worked: \"{}\"{}",
                        clip(&first, 200),
                        clip(latest, 200),
                        match earlier.len() {
                            0 => String::new(),
                            1 => " (1 earlier line left out)".to_string(),
                            n => format!(" ({n} earlier lines left out)"),
                        }
                    ),
                };
                let edited = match j.touched.is_empty() {
                    true => String::new(),
                    false => format!("; edited so far: {}", files(&j.touched)),
                };
                (other != agent).then(|| format!("#{} {}, asked: {task}{edited}", j.id, other.name()))
            })
            .collect();
        (!busy.is_empty()).then(|| {
            format!(
                "Still at work in this folder as you start, so leave their work to them; \
                                            you hear how they end at your next turn:\n{}\n\n",
                busy.join("\n")
            )
        })
    }

    /// What `agent`'s turn `id` is sent instead of the owner's `prompt` alone, and a line for its log. In the shared
    /// conversation, a conversation it continues hears what the other agents did that it has not been told, and one
    /// it starts hears all of it; either way it hears which of their turns are still at work here. A conversation
    /// past `handoff_at` tokens starts fresh from the record (`resume` goes), when the record is at most half its
    /// size. Ringo's own code writes the record from what it kept of each turn: no model call, and never a summary of
    /// a summary. The record uncut goes in the job's folder.
    /// The third value is the bytes of Ringo's record (anchor included) inside the text, for the assembly report.
    pub(super) fn handoff(
        &mut self,
        id: usize,
        agent: Agent,
        resume: &mut Option<String>,
        prompt: &str,
    ) -> Option<(String, String, usize)> {
        let heading = self.jobs[id - 1].message_heading();
        let fills = self.context.get(&agent).copied().unwrap_or(0);
        let threshold = self.static_threshold(agent);
        let mut notes: Vec<String> = Vec::new();
        if let Some(bad) = self.context_note.take() {
            notes.push(format!(
                "RINGO_CONTEXT={bad} is not static, adaptive or off: the default mode is used"
            ));
        }
        let (mode, pinned) = (self.context_mode, self.handoff_pinned);
        let eligible = agent.spec().adapter.capabilities().supports_adaptive_compaction;
        // The owner's own words go into the session's state ledger (Guardrails G1/G2): `owner_words`, never the
        // dispatched `prompt`. That can carry other agents' words (an ask relayed by `take_asks`, a reply and patch
        // inlined by `{#N}`) and Ringo's own (a /discuss opener), which may neither add an owner rule nor take one back.
        let mut state_ledger = crate::state_ledger::StateLedger::load(&self.dir);
        if let Some(words) = self.owner_words.take() {
            let before = (
                state_ledger.active_constraints().len(),
                state_ledger.superseded_constraints().len(),
            );
            if let Err(e) = state_ledger.record_user_turn(id as u32, &words) {
                notes.push(format!("a rule in this line may not be kept for later turns: {e}"));
            }
            let after = (
                state_ledger.active_constraints().len(),
                state_ledger.superseded_constraints().len(),
            );
            if after != before {
                let _ = crate::trace::TraceChain::open(&self.dir).record(
                    None,
                    &format!("e{}-#{id}", self.trace.epoch.max(1)),
                    0,
                    crate::trace::SpanKind::ConstraintMutate,
                    agent.name(),
                    None,
                    &format!("owner rules active={} superseded={}", after.0, after.1),
                    Vec::new(),
                    None,
                    None,
                    None,
                    None,
                );
            }
        }
        let lane = self.lane(agent, id);
        let unheard = self.unheard(agent, &lane);
        // The agent's measured base (what the cost model uses too), and what a conversation being replaced lets its
        // record add: a brand-new conversation saves nothing, so its record stays lean.
        let base = self.base_median(agent);
        let extra = if resume.is_some() {
            self.assignment_extra(agent, resume.as_deref())
        } else {
            0
        };
        let extra_tokens = (extra as u64).div_ceil(4);
        let mut cap = if resume.is_some() {
            record_cap(fills, base).saturating_sub(extra)
        } else {
            0
        };
        let last_mine = lane
            .iter()
            .rev()
            .find(|j| matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent))
            .copied();
        let idle_meas = self.idle_measurement(agent, last_mine);
        struct Candidate {
            fresh: bool,
            text: String,
            tokens: u64,
            envelope_bytes: usize,
            span: String,
            whole: String,
            inline_bytes: usize,
            ids: Vec<usize>,
            needs_archive: bool,
            pins: usize,
            outputs_at: String,
        }
        let outputs_file = self.jobs[id - 1].dir.join("outputs.md");
        // The agent's own turns alone: its old conversation held their output, and no other agent's.
        let own: Vec<(usize, PathBuf)> = lane
            .iter()
            .filter(|j| matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent))
            .map(|j| (j.id, j.dir.clone()))
            .collect();
        // An agent on another machine or in a container cannot open a file here, nor can Claude without a matching rule.
        let with_outputs = self.record_outputs
            && !self.is_remote()
            && !own.is_empty()
            && command_outputs::is_covered(agent.spec().adapter)
            && (agent.spec().adapter != Adapter::Claude
                || self.native_strict
                || !command_outputs::read_rules(&outputs_file).is_empty());
        let brief = self.epoch_brief_enabled(agent.spec().adapter);
        // Pre-render `<ringo_epoch_brief>` before candidate sizing so `record_est`, `half_size`, and rich refill
        // all account for its exact byte cost.
        let epoch_brief_data = if brief {
            let ev_count = crate::session_evidence::SessionEvidenceStore::open(&self.dir).count_entries();
            if !state_ledger.is_empty() || ev_count > 0 {
                let tools = agent.spec().adapter.capabilities().native_tools_without_mcp || self.context_mcp_enabled();
                let mut rendered = state_ledger.render_epoch_brief(id as u32, ev_count, Some(&self.repo), tools);
                let receipt = state_ledger.verify_and_sign(&mut rendered, ev_count, Some(&self.repo));
                Some((rendered.xml, receipt))
            } else {
                None
            }
        } else {
            None
        };
        let build = |fresh: bool, rich: usize, limit: usize| -> Option<Candidate> {
            let turns = if fresh { &lane[..] } else { &unheard[..] };
            let restarted = fresh && self.carried(agent).is_some();
            let span = match (turns.first(), turns.last()) {
                (Some(f), Some(l)) if f.id == l.id => format!("#{}", f.id),
                (Some(f), Some(l)) => format!("#{} to #{}", f.id, l.id),
                _ if restarted => String::new(),
                _ => return None,
            };
            let span = match (restarted, span.is_empty()) {
                (true, true) => "the turns before the restart".to_string(),
                (true, false) => format!("the turns before the restart and {span}"),
                _ => span,
            };
            // agy opens the whole record only in read mode, so elsewhere no line of it is named
            let opens_whole = agent.spec().adapter != Adapter::Agy || self.mode == Mode::Read;
            let first_line = opens_whole.then_some(1);
            let pick = self.select_record.then(|| Pick::new(record_select::Weights::default()));
            let (record, whole, complete) = if fresh {
                self.fresh_record_picked(agent, turns, rich, limit, true, first_line, pick.as_ref())
            } else {
                self.assemble_record(turns, 0, RECORD_BYTES, false, first_line, pick.as_ref())
            };
            let head = match fresh {
                true => "Ringo's record of this conversation so far, which you start fresh from",
                false => "While you were away, other agents took turns in this conversation. Ringo's record of them",
            };
            // A complete inline record needs no second read. A cut one keeps a recovery path; agy can only open
            // that path in read mode, where --add-dir grants the job folder (never in an edits turn).
            let pointer = format!(
                " The whole record, uncut, is in {}. Read only the parts needed to recover a missing \
                                   constraint or detail.",
                self.jobs[id - 1].dir.join("record.md").display()
            );
            let mut whole_at = if complete || !opens_whole {
                String::new()
            } else {
                pointer.clone()
            };
            if pick.as_ref().is_some_and(|pick| pick.used.get()) {
                whole_at += if opens_whole {
                    SELECT_NOTICE
                } else {
                    SELECT_NOTICE_ALONE
                };
            }
            // A restart may carry a counted excerpt even after the option is disabled.
            let owner_notice = if (count_repeats_enabled(agent, mode) || self.carried(agent).is_some())
                && record.contains(COUNT_MARK)
            {
                COUNT_NOTICE
            } else {
                EXACT_NOTICE
            };
            // The epoch brief tells the owner's rules itself, and a complete record has nothing to pin.
            let (pins, pinned) = if fresh && !brief && !complete {
                self.handoff_pins(id, turns, &state_ledger, &record)
            } else {
                (String::new(), 0)
            };
            let outputs_at = match fresh && with_outputs {
                true => command_outputs::note(&outputs_file),
                false => String::new(),
            };
            let mut text = format!(
                "{head} ({owner_notice}; the replies and steps are the agents' own account \
                                and can be wrong; the files here are the truth).{whole_at}\n\n{pins}{}\n\n{outputs_at}",
                record.trim_end()
            );
            if !self.turn_policy.handoff_instruction.is_empty() {
                text = format!("{}\n\n{text}", self.turn_policy.handoff_instruction);
            }
            if fresh && let Some((brief_xml, _)) = epoch_brief_data.as_ref() {
                text = format!("{brief_xml}\n\n{text}");
            }
            let about = (text.len() as u64).div_ceil(4); // the owner's message goes either way
            // a complete record rebuilt shorter names the whole one, and may be picked
            let notices = pointer.len() + if self.select_record { SELECT_NOTICE.len() } else { 0 };
            let wrap = text.len() - record.trim_end().len() + if whole_at.is_empty() { notices } else { 0 };
            let ids: Vec<usize> = turns.iter().map(|j| j.id).collect();
            Some(Candidate {
                fresh,
                text,
                tokens: about,
                envelope_bytes: wrap,
                span,
                whole,
                inline_bytes: record.trim_end().len(),
                ids,
                needs_archive: !whole_at.is_empty(),
                pins: pinned,
                outputs_at,
            })
        };
        let mut fresh_built = None;
        let mut verdict: Option<context_policy::Verdict> = None;
        let mut shortened = false;
        let mut shortened_fits = false;
        let mut shadow = false;
        // Kept for the observation of this decision, and read by nothing else.
        let (mut control, mut signals_seen, mut record_est, mut previous) = ("size_only", None, None, false);
        let want = if resume.is_none() {
            true
        } else if pinned && !(mode == context_policy::Mode::Adaptive && self.context_from_policy) {
            // the owner's pinned number, exactly, whatever RINGO_CONTEXT says (a policy that also names adaptive
            // asks for the cost model, with its number as the fallback)
            control = "pinned";
            if mode == context_policy::Mode::Adaptive {
                verdict = Some(context_policy::Verdict {
                    action: if fills > threshold {
                        context_policy::Action::Fresh
                    } else {
                        context_policy::Action::Resume
                    },
                    reason: format!("owner handoff_at {}k", self.handoff_at / 1000),
                    saving: None,
                });
            }
            fills > threshold
        } else if mode == context_policy::Mode::Off {
            control = "off";
            false
        } else if !eligible {
            fills > threshold
        } else {
            let last = last_mine;
            let idle_s = idle_meas.wall_idle_s;
            let ttl_s = self.effective_cache_ttl_s(agent).unwrap_or(u64::MAX);
            let open_edit_tx = self.edit_tx_guard && last.is_some_and(|j| !j.touched.is_empty() && !j.ran);
            let price = self.price_of(agent);
            let mut signals = context_policy::Signals {
                fills,
                base,
                record: base.is_none().then_some(0),
                idle_s,
                ttl_s,
                price,
                previous_ended_badly: last
                    .is_some_and(|j| matches!(j.status, Status::Failed(_) | Status::Cancelled | Status::Lost(_))),
                continuation: context_policy::is_continuation(prompt),
                fresh_last_turn: last.is_some_and(|j| j.started_fresh),
            };
            // Rendering includes a git diff, so skip it when continuity or the economics already say resume.
            if fills > threshold
                || (signals.continuity_guard(threshold).is_none()
                    && context_policy::could_start_fresh(fills, base, signals.cold(), price))
            {
                fresh_built = build(true, 0, RECORD_BYTES);
            }
            if fresh_built.is_some() && extra > 0 {
                notes.push(format!(
                    "ctx {}: a fresh start also sends the full task assignment, {extra} bytes more \
                                    than resuming (counted in the record estimate)",
                    agent.name()
                ));
            }
            record_est = fresh_built.as_ref().map(|b| b.tokens + extra_tokens);
            signals.record = record_est.or(signals.record);
            let window = self.windows.get(&agent).copied().unwrap_or(0);
            let mut v = context_policy::decide_with_edit_tx(&signals, threshold, window, open_edit_tx);
            let adaptive = mode == context_policy::Mode::Adaptive;
            let adaptive_cap = if let Some(base) = base.filter(|_| v.saving.is_some()) {
                let room = context_policy::record_room(fills, base, signals.without_margin(threshold), price);
                cap.min(room.saturating_sub(extra_tokens).saturating_mul(4) as usize)
            } else {
                cap
            };
            if adaptive {
                cap = adaptive_cap;
            }
            if let Some(standard) = fresh_built.as_ref()
                && (v.action == context_policy::Action::Resume || (standard.tokens + extra_tokens) * 2 > fills)
            {
                let limit = adaptive_cap.saturating_sub(standard.envelope_bytes);
                if (MIN_ADAPTIVE_RECORD_BYTES..RECORD_BYTES).contains(&limit)
                    && let Some(candidate) = build(true, 0, limit)
                {
                    let size = candidate.tokens + extra_tokens;
                    let compact = context_policy::Signals {
                        record: Some(size),
                        ..signals
                    };
                    let compact_verdict =
                        context_policy::decide_with_edit_tx(&compact, threshold, window, open_edit_tx);
                    if compact_verdict.action == context_policy::Action::Fresh && size * 2 <= fills {
                        record_est = Some(size);
                        signals = compact;
                        v = compact_verdict;
                        shortened_fits = true;
                        if adaptive {
                            fresh_built = Some(candidate);
                            shortened = true;
                        }
                    }
                }
            }
            shadow = !adaptive;
            control = if adaptive { "adaptive" } else { "static" };
            previous = last.is_some();
            signals_seen = Some(signals);
            let action = v.action;
            verdict = Some(v);
            if adaptive {
                action == context_policy::Action::Fresh
            } else {
                fills > threshold
            }
        };
        // the half-size guard below applies to any fresh start, so a verdict is compared after it, like the rule's
        let fits = shortened_fits
            || fresh_built
                .as_ref()
                .is_some_and(|b| (b.tokens + extra_tokens) * 2 <= fills);
        let proposal_fits = fresh_built.as_ref().map(|_| fits);
        let mut refused = None; // why a wanted fresh start was not picked, for the observation alone
        let picked = [want, false].into_iter().find_map(|fresh| {
            let built = if fresh {
                fresh_built.take().or_else(|| build(true, 0, RECORD_BYTES))
            } else {
                build(false, 0, RECORD_BYTES)
            };
            if fresh && built.is_none() {
                refused = Some("no_record");
            }
            let built = built?;
            let ok = !fresh || resume.is_none() || (built.tokens + extra_tokens) * 2 <= fills;
            if !ok {
                refused = Some("half_size");
            }
            ok.then_some(built)
        });
        // Decided on the lean record, a fresh start of a conversation in use then carries the detail its saving pays
        // for: the record rebuilt with the cap less what the text adds around it, so the whole text sent stays within
        // `record_cap` (3/8 of fills less base, in tokens) and can neither undo the decision nor trip the half-size
        // guard, which the verdict and shadow lines above saw on the lean size.
        let mut picked = picked;
        let refill_mode = std::env::var("RINGO_RECORD_REFILL")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase());
        if !shortened
            && resume.is_some()
            && refill_mode.as_deref() != Some("lean")
            && let Some(candidate) = picked.as_ref().filter(|p| p.fresh)
            && cap > candidate.envelope_bytes
        {
            let lean = candidate.tokens;
            let base_cap = cap
                .saturating_sub(candidate.envelope_bytes)
                .min(RECORD_BYTES.saturating_sub(128));
            let rich_cap = if refill_mode.as_deref() == Some("half") {
                base_cap / 2
            } else {
                base_cap
            };
            if rich_cap > 0
                && let Some(rich) = build(true, rich_cap, RECORD_BYTES).filter(|r| {
                    r.tokens >= lean
                        && r.tokens.saturating_mul(4) <= cap as u64
                        && r.tokens.saturating_add(extra_tokens).saturating_mul(2) <= fills
                })
            {
                picked = Some(rich);
            }
        }
        let file = self.jobs[id - 1].dir.join("record.md");
        let mut write_ok = false;
        if let Some(candidate) = &mut picked {
            // Mirror the uncut record at `<session_dir>/record.md` so `ringo_hydrate(id="record.md")` works across turns.
            let _ = fs::write(self.dir.join("record.md"), &candidate.whole);
            // Record the trace span and note for the already-folded `<ringo_epoch_brief>` on a fresh handoff.
            if candidate.fresh
                && let Some((brief_xml, receipt)) = epoch_brief_data.as_ref()
            {
                let mut chain = crate::trace::TraceChain::open(&self.dir);
                let _ = chain.record(
                    None,
                    &format!("e{}-#{id}", self.trace.epoch.max(1)),
                    0,
                    crate::trace::SpanKind::EpochBriefFingerprinted,
                    agent.name(),
                    None,
                    &format!(
                        "fingerprinted <ringo_epoch_brief> constraints={} superseded={} refuted={} ev={}",
                        receipt.active_constraints,
                        receipt.superseded_listed,
                        receipt.refuted_hypotheses,
                        receipt.evidence_handles
                    ),
                    Vec::new(),
                    Some(receipt.brief_sha256.clone()),
                    None,
                    Some(brief_xml.len()),
                    None,
                );
                notes.push(format!(
                    "ctx {}: attached <ringo_epoch_brief> (constraints={} superseded={} refuted={} ev={} ecc={} sha256={})",
                    agent.name(),
                    receipt.active_constraints,
                    receipt.superseded_listed,
                    receipt.refuted_hypotheses,
                    receipt.evidence_handles,
                    if receipt.ecc_passed { "ok" } else { "fail" },
                    &receipt.brief_sha256[..12.min(receipt.brief_sha256.len())]
                ));
            }
            if candidate.pins > 0 {
                notes.push(format!(
                    "ctx {}: pinned {} line(s) from the turns the record leaves out",
                    agent.name(),
                    candidate.pins
                ));
            }
            match fs::write(&file, &candidate.whole) {
                Ok(()) => {
                    write_ok = true;
                    if shortened {
                        notes.push(format!(
                            "ctx {}: shortened the inline record to {}; the full record is on disk",
                            agent.name(),
                            fmt_k(candidate.tokens)
                        ));
                    }
                }
                Err(e) => {
                    notes.push(format!("the whole record could not be kept: {e}"));
                    // A fresh replacement that links to omitted details needs a readable recovery file.
                    if candidate.fresh && candidate.needs_archive && resume.is_some() {
                        refused = Some("record_write_failed");
                        picked = build(false, 0, RECORD_BYTES);
                        if let Some(candidate) = &picked {
                            write_ok = fs::write(&file, &candidate.whole).is_ok();
                        }
                    }
                }
            }
        }
        if write_ok && picked.as_ref().is_some_and(|p| p.needs_archive) {
            self.jobs[id - 1].archive = Some(file.clone());
        }
        if let Some(candidate) = picked.as_mut().filter(|c| !c.outputs_at.is_empty()) {
            let kept = command_outputs::collect(agent.spec().adapter, &own);
            let written = kept.map(|k| state_file::replace(&outputs_file, k.text.as_bytes()).map(|()| k.commands));
            if let Some(Ok(commands)) = written {
                notes.push(format!(
                    "ctx {}: what {commands} earlier command(s) printed is kept in {}",
                    agent.name(),
                    outputs_file.display()
                ));
                self.jobs[id - 1].outputs = Some(outputs_file);
            } else {
                // nothing to point to, so the text goes without the appended pointer
                if let Some((before, after)) = candidate.text.rsplit_once(&candidate.outputs_at) {
                    candidate.text = format!("{before}{after}");
                    candidate.tokens = (candidate.text.len() as u64).div_ceil(4);
                }
                if let Some(Err(e)) = written {
                    notes.push(format!("what earlier commands printed could not be kept: {e}"));
                }
            }
        }
        if resume.is_some() && !picked.as_ref().is_some_and(|p| p.fresh) {
            let idle_s = signals_seen.as_ref().and_then(|s| s.idle_s);
            self.jobs[id - 1].opening_resumed = idle_s.zip(base).map(|(idle_s, base)| (idle_s, fills, base));
        }
        // Observed before anything of this turn is sent. A new conversation had nothing to resume, so there was no
        // decision to observe.
        if self.observe_decisions
            && let Some(prior) = resume.clone()
        {
            let fresh = picked.as_ref().filter(|p| p.fresh);
            let plan = decision_ledger::Plan {
                repo_scope: rt::sha256_hex(self.repo.as_os_str().as_encoded_bytes()),
                agent: agent.name(),
                mode,
                control,
                eligible,
                proposal: (control != "pinned")
                    .then(|| verdict.clone().map(|v| (v, shadow)))
                    .flatten(),
                proposal_fits,
                selected: if fresh.is_some() {
                    context_policy::Action::Fresh
                } else {
                    context_policy::Action::Resume
                },
                refused,
                threshold,
                context_fill: self.context.get(&agent).copied(),
                base,
                signals: signals_seen,
                record_estimate: record_est,
                record_bytes: fresh.map(|p| (p.inline_bytes as u64, p.whole.len() as u64)),
                previous,
                wall_idle_s: idle_meas.wall_idle_s,
                mono_idle_s: idle_meas.mono_idle_s,
                idle_host_slept_s: idle_meas.idle_host_slept_s,
                clock_jump: idle_meas.clock_jump,
                ttl_source: self.effective_cache_ttl_source(agent),
            };
            if idle_meas.clock_jump {
                self.invalidate_sticky_tools(Some(agent), crate::sticky_tools::InvalidationReason::ClockJump);
            } else if fresh.is_some() {
                self.invalidate_sticky_tools(Some(agent), crate::sticky_tools::InvalidationReason::Handoff);
            }
            let seen = decision_ledger::Observation::plan(&self.jobs[id - 1].dir, prior, plan);
            self.jobs[id - 1].decision = Some(seen);
        }
        if resume.is_some()
            && let Some(v) = verdict
        {
            let did_fresh = picked.as_ref().is_some_and(|p| p.fresh);
            let who = agent.name();
            if shadow {
                // only when it would have done otherwise than the static rule did
                let would = v.action == context_policy::Action::Fresh && fits;
                if would != did_fresh {
                    let word = if would { "fresh" } else { "resume" };
                    notes.push(format!("ctx {who} (shadow): adaptive would {word} — {}", v.reason));
                }
            } else if v.action == context_policy::Action::Fresh && !did_fresh {
                notes.push(format!(
                    "ctx {who}: resume — {}; {}",
                    match refused {
                        Some("record_write_failed") => "the full record could not be written".to_string(),
                        Some("no_record") => "there is no handoff record".to_string(),
                        _ => format!("the record is over half of {}", fmt_k(fills)),
                    },
                    v.reason
                ));
            } else {
                notes.push(format!("ctx {who}: {} — {}", v.action.word(), v.reason));
            }
        }
        if picked.as_ref().is_some_and(|p| p.fresh) {
            self.jobs[id - 1].started_fresh = true;
        }
        for note in notes {
            self.jobs[id - 1].push_log(note);
        }
        let busy = self.in_flight(id, agent);
        let heard = self.heard.entry(agent).or_default();
        match &picked {
            Some(p) if p.fresh => *heard = p.ids.iter().copied().collect(),
            Some(p) => heard.extend(&p.ids),
            None if resume.is_none() => heard.clear(), // a new conversation, with nothing to tell it
            None => {}
        }
        let Some(Candidate {
            fresh,
            text,
            tokens: about,
            span,
            whole,
            inline_bytes: body,
            ..
        }) = picked
        else {
            return busy.map(|busy| {
                (
                    format!("{busy}{heading}:\n{prompt}"),
                    format!("told {} which turns are still at work here", agent.name()),
                    0,
                )
            });
        };
        let note = match (fresh, resume.is_some()) {
            (true, true) => format!(
                "handoff: {} starts fresh from Ringo's record of {span} (about {} tokens) instead \
                                     of re-reading {} at every call",
                agent.name(),
                fmt_k(about),
                fmt_k(fills)
            ),
            (true, false) => format!(
                "told {} the conversation so far, {span} (about {} tokens)",
                agent.name(),
                fmt_k(about)
            ),
            _ => format!("told {} what {span} did (about {} tokens)", agent.name(), fmt_k(about)),
        };
        let note = if busy.is_some() {
            note + ", and which turns are still at work here"
        } else {
            note
        };
        let record_inline = text.len() as u64;
        let record_whole = whole.len() as u64;
        let text = format!("{text}{}{heading}:\n{prompt}", busy.unwrap_or_default());
        if fresh {
            self.jobs[id - 1].record_bytes = Some((record_inline, write_ok.then_some(record_whole)));
            self.told.remove(&agent); // the turns before the restart it had not heard are in the record (`carried`)
        }
        if fresh && let Some(old) = resume.take() {
            let usage = self.usage_so_far.remove(&(agent, old.clone()));
            let reasoning = self.reasoning_so_far.remove(&(agent, old.clone()));
            // The replacement conversation has not been observed here: its watermark, if restored, is untrusted again.
            self.usage_synced.remove(&(agent, old.clone()));
            let context = self.context.remove(&agent);
            self.threads.remove(&agent);
            let saved = fills.saturating_sub(base.unwrap_or(0).saturating_add(about));
            self.compactions += 1;
            self.context_saved = self.context_saved.saturating_add(saved);
            // Stashed on the job so a failure before dispatch can put the conversation back.
            self.jobs[id - 1].fresh_rollback = Some(FreshRollback {
                thread: old,
                usage,
                reasoning,
                context,
                saved,
            });
        }
        Some((text, note, body))
    }

    /// The UTF-8 bytes a fresh start's complete task assignment adds over what resuming `thread` would send now
    /// (a delta, or nothing): 0 with no task selected, or when it cannot be measured (the turn's own preparation
    /// then reports the problem). Rendered without persisting or acknowledging anything, and without a model call.
    pub(super) fn assignment_extra(&self, agent: Agent, thread: Option<&str>) -> usize {
        let Ok(Some(task)) = self.selected_task() else { return 0 };
        let Ok(store) = task_assignment::AssignmentStore::new(&self.root, &task.repository) else {
            return 0;
        };
        let policy = task_assignment::ContextPolicy::bounded();
        let thread = thread.filter(|t| !self.compacted_threads.contains(&(agent, t.to_string())));
        let full = store.measure(&task, agent.name(), None, policy).unwrap_or(0);
        let resumed = match thread {
            Some(thread) => store.measure(&task, agent.name(), Some(thread), policy).unwrap_or(full),
            None => full,
        };
        full.saturating_sub(resumed)
    }

    /// Undoes this turn's optimistic state after a failure before dispatch: the generic-handoff markers, and a
    /// fresh handoff's replaced conversation, so a refused launch leaves everything retryable.
    pub(super) fn roll_back_turn(
        &mut self,
        id: usize,
        agent: Agent,
        heard: Option<BTreeSet<usize>>,
        untold: Option<String>,
    ) {
        match heard {
            Some(heard) => {
                self.heard.insert(agent, heard);
            }
            None => {
                self.heard.remove(&agent);
            }
        };
        if let Some(untold) = untold {
            self.told.insert(agent, untold);
        }
        if std::mem::take(&mut self.jobs[id - 1].had_fork_notice) {
            self.fork_notice.insert(agent);
        }
        if let Some(FreshRollback {
            thread: old,
            usage,
            reasoning,
            context,
            saved,
        }) = self.jobs[id - 1].fresh_rollback.take()
        {
            if let Some(usage) = usage {
                self.usage_so_far.insert((agent, old.clone()), usage);
            }
            if let Some(reasoning) = reasoning {
                self.reasoning_so_far.insert((agent, old.clone()), reasoning);
            }
            self.threads.insert(agent, old);
            if let Some(context) = context {
                self.context.insert(agent, context);
            }
            self.compactions = self.compactions.saturating_sub(1);
            self.context_saved = self.context_saved.saturating_sub(saved);
        }
        self.jobs[id - 1].outputs = self.outputs_told(agent, id); // what that conversation was told of
    }

    /// The median of the agent's last measured bases (what its first call of a new conversation read beyond the
    /// message), or None before one is measured.
    pub(super) fn base_median(&self, agent: Agent) -> Option<u64> {
        let mut bases: Vec<u64> = self
            .bases
            .get(&agent)
            .map(|b| b.iter().copied().collect())
            .unwrap_or_default();
        bases.sort_unstable();
        bases.get(bases.len() / 2).copied()
    }

    /// The turns before a /restart that `agent`'s fresh start begins with: the record of its conversation there, or,
    /// from a shell that handed on no records, the turns it had yet to be told (its own were never recorded).
    pub(super) fn carried(&self, agent: Agent) -> Option<&String> {
        self.before.get(&agent).or_else(|| self.told.get(&agent))
    }

    /// Ringo's record for `agent`'s fresh start: the turns before a /restart that its conversation held, if any, then
    /// `turns`, as `record` gives them; the older turns are cut first. It has no anchor: this is the record a restart
    /// carries, and the fresh start it ends in puts its own anchor on top (`fresh_record_full`), so anchors never stack.
    pub(super) fn fresh_record(&self, agent: Agent, turns: &[&Job], cap: usize) -> (String, String) {
        let (record, whole, _) = self.fresh_record_within(agent, turns, cap, RECORD_BYTES, false);
        (record, whole)
    }

    /// A short anchor prepended to a fresh start's record (zero model calls). It never repeats the selected task's
    /// owner state: a fresh start always carries a complete task assignment (a new provider conversation gets the
    /// full one), so the anchor points at it instead of copying it, and nothing required is ever cut here. A failed
    /// turn is not named here: the record keeps the newest turn, and tells how every failed one ended. At most
    /// ANCHOR_BYTES, and the anchor and the record share RECORD_BYTES (`fresh_record_full`).
    pub(super) fn ground_truth_anchor(&self) -> String {
        let mut items: Vec<String> = Vec::new();
        if let Ok(Some(task)) = self.selected_task() {
            items.push(format!("- Task {} at revision {}: its complete owner state (objective, constraints, decisions, \
                                rejected approaches, next action, open issues) is the RINGO TASK ASSIGNMENT block of this \
                                message; it is not repeated here.", task.id, task.revision));
        }
        if items.is_empty() {
            return String::new();
        }
        // already bounded by construction (a task id and a number); the cut is the hard stop behind that
        record_head(&format!("{GROUND_TRUTH_HEAD}{}\n\n", items.join("\n")), ANCHOR_BYTES)
    }

    /// `fresh_record` with its anchor, and whether the inline record holds everything the whole one does. The
    /// anchor and the inline record together stay within RECORD_BYTES: the record is built within what the anchor
    /// leaves (`record_within`), so prepending it never breaks the record's own bound.
    #[cfg(test)]
    pub(super) fn fresh_record_full(&self, agent: Agent, turns: &[&Job], cap: usize) -> (String, String, bool) {
        self.fresh_record_within(agent, turns, cap, RECORD_BYTES, true)
    }

    /// `fresh_record_full` within `limit`. `anchored`: whether the record starts with the anchor (a fresh start does;
    /// the record a restart carries does not).
    fn fresh_record_within(
        &self,
        agent: Agent,
        turns: &[&Job],
        cap: usize,
        limit: usize,
        anchored: bool,
    ) -> (String, String, bool) {
        self.fresh_record_picked(agent, turns, cap, limit, anchored, None, None)
    }

    /// `first_line`: the line the whole record starts on, or None where the agent is given no whole record to open.
    #[allow(clippy::too_many_arguments)]
    fn fresh_record_picked(
        &self,
        agent: Agent,
        turns: &[&Job],
        cap: usize,
        limit: usize,
        anchored: bool,
        mut first_line: Option<usize>,
        pick: Option<&Pick>,
    ) -> (String, String, bool) {
        let mut anchor = if anchored {
            self.ground_truth_anchor()
        } else {
            String::new()
        };
        if anchored && turns.iter().any(|job| self.trace.current_turn(job.id).is_some()) {
            let lineage = self
                .trace
                .render_lineage_header(agent.name(), self.separate, turns.len());
            let max_lineage = ANCHOR_BYTES.saturating_sub(anchor.len()).min(768);
            if !lineage.is_empty() && lineage.len() + 2 <= max_lineage {
                anchor.push_str(&lineage);
                anchor.push_str("\n\n");
            }
        }
        let bounded = limit < RECORD_BYTES;
        let limit = limit.saturating_sub(anchor.len());
        let prepend = |text: String| {
            if anchor.is_empty() {
                text
            } else {
                format!("{anchor}{text}")
            }
        };
        let count_repeats = count_repeats_enabled(agent, self.context_mode);
        let separator = "\n\n(Ringo restarted here; the turns since are numbered from #1 again)\n\n";
        if let Some(line) = first_line.as_mut() {
            // what stands before the turns in the whole record: the anchor, and the record a restart carried
            let lines = |text: &str| text.matches('\n').count();
            *line += lines(&anchor);
            if let Some(before) = self.carried(agent).filter(|b| !b.trim().is_empty()) {
                *line += lines(before.trim_end()) + lines(separator);
            }
        }
        let render = |cap, limit| self.assemble_record(turns, cap, limit, count_repeats, first_line, pick);
        let Some(before) = self.carried(agent) else {
            let (rec, whole, complete) = render(cap.saturating_sub(anchor.len()), limit);
            return (prepend(rec), prepend(whole), complete);
        };
        let older_room = if bounded && !turns.is_empty() {
            before.len().min(limit / 3).saturating_add(separator.len())
        } else {
            0
        };
        let (lean, whole, lean_complete) = render(0, limit.saturating_sub(older_room));
        let join = |a: &str, b: &str| match (a.is_empty(), b.is_empty()) {
            (true, _) => b.to_string(),
            (_, true) => a.trim_end().to_string(),
            _ => format!("{}{separator}{b}", a.trim_end()),
        };
        // The turns before the restart keep the room the lean record leaves them (the owner's earlier words are
        // worth more than the later paragraphs of newer replies); the rich tier gets only what is left of the cap.
        let kept = carried_excerpt(before, limit.saturating_sub(lean.len() + separator.len()));
        let kept_reserved = if kept.trim_end().is_empty() {
            0
        } else {
            kept.trim_end().len() + separator.len()
        };
        // `cap` is already scoped to the record body (including anchor), while `limit` already had `anchor.len()`
        // subtracted: avoid double-subtracting `anchor.len()` against `limit`.
        let rich = cap
            .min(RECORD_BYTES - 128)
            .saturating_sub(anchor.len() + kept_reserved)
            .min(limit.saturating_sub(kept_reserved));
        let (record, complete) = if rich > lean.len() {
            let (record, _, complete) = render(rich, limit);
            (record, complete)
        } else {
            (lean, lean_complete)
        };
        let complete = complete && kept.trim_end() == before.trim_end();
        (prepend(join(&kept, &record)), prepend(join(before, &whole)), complete)
    }

    /// Ringo's record of `turns`, oldest first, and the same uncut: each turn's message from the owner, word for
    /// word; the agent's reply (the newest whole, older ones' first paragraph); its failed steps and its last ones;
    /// the files it changed and, in the whole record, the files it read; then the files the turns read (one line,
    /// newest first, without the ones already listed as changed) and the change the turns made, as a diff. Newest
    /// first into RECORD_BYTES; an older turn past it is left to the whole record.
    pub(super) fn record(&self, turns: &[&Job]) -> (String, String) {
        self.record_with(turns, 0)
    }

    /// `record` with a rich tier: when the lean record (as `record` gives it) is smaller than `cap` bytes, kept older
    /// turns are given their whole form (the reply to 6000 characters and the last steps), newest first, each if its
    /// extra bytes fit in what is left of `min(cap, RECORD_BYTES - 128)`; a turn that does not fit is skipped and an
    /// older one tried. Turns already whole are never touched, the diff and the files-read line stay, and the record
    /// never passes RECORD_BYTES. The whole record is the same for any cap; cap 0 is exactly `record`.
    pub(super) fn record_with(&self, turns: &[&Job], cap: usize) -> (String, String) {
        let (record, whole, _) = self.record_full(turns, cap);
        (record, whole)
    }

    /// `record_with`, and whether the inline record holds everything the whole one does: no turn left out or shown
    /// short of its whole form, the files-read line naming every file read, and the diff uncut. Decided from what was
    /// built, not by comparing the texts (the files read are one line inline and a line per turn in the whole record).
    pub(super) fn record_full(&self, turns: &[&Job], cap: usize) -> (String, String, bool) {
        self.record_within(turns, cap, RECORD_BYTES)
    }

    /// `record_full` within `limit` inline bytes instead of RECORD_BYTES (a fresh start's anchor takes the rest).
    /// `limit` is RECORD_BYTES less an anchor of at most ANCHOR_BYTES, so every bound below keeps its slack. The least
    /// it is ever given: an adaptive record (MIN_ADAPTIVE_RECORD_BYTES) less the anchor, of which the turns before a
    /// restart may take a third and the separator (70 bytes), and the 128 bytes held back for a notice.
    pub(super) fn record_within(&self, turns: &[&Job], cap: usize, limit: usize) -> (String, String, bool) {
        self.assemble_record(turns, cap, limit, false, None, None)
    }

    /// What a fresh start whose record leaves turns out must not lose, and how many lines it is: the owner's rules in
    /// force and the commands whose last run failed (with what a plan refuted), each only when `record` does not tell
    /// it already. A line that does not fit in PINS_BYTES is left out, never cut: half a rule says something else.
    fn handoff_pins(
        &self,
        id: usize,
        turns: &[&Job],
        ledger: &crate::state_ledger::StateLedger,
        record: &str,
    ) -> (String, usize) {
        let head = "<ringo_pins note=\"from the turns left out below: the owner's rules in force, and commands that \
                    failed with no later run that passed\">\n";
        let foot = "</ringo_pins>\n\n";
        let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut lines: Vec<String> = Vec::new();
        let mut used = head.len() + foot.len();
        let mut add = |line: String, room: usize| {
            if used + line.len() <= room {
                used += line.len();
                lines.push(line);
            }
        };
        let escape = crate::state_ledger::xml_escape;
        // this turn's own words are the message itself; the rules leave room for a failed command
        for rule in ledger.active_constraints().iter().rev() {
            // the ledger itself cuts a long rule, and marks that
            let whole = !rule.text.trim_end().ends_with('…');
            if whole && rule.turn as usize != id && !record.contains(rule.text.trim()) {
                add(
                    format!("- owner rule: {}\n", escape(&flat(&rule.text))),
                    PINS_BYTES * 3 / 4,
                );
            }
        }
        for (turn, step) in still_failing(turns).into_iter().rev() {
            let step = step_head(step, true);
            if !record.contains(&step) {
                add(format!("- #{turn} {}\n", escape(&step)), PINS_BYTES);
            }
        }
        for item in ledger.refuted_hypotheses().iter().rev() {
            let (claim, witness) = (flat(&item.claim), flat(&item.witness_ref));
            add(
                format!("- refuted ({}): {}\n", escape(&witness), escape(&claim)),
                PINS_BYTES,
            );
        }
        match lines.len() {
            0 => (String::new(), 0),
            n => (format!("{head}{}{foot}", lines.concat()), n),
        }
    }

    /// `turns` as `record_select` reads them: what each said and ran, and where it is in the whole record.
    fn turns_to_pick(&self, turns: &[&Job], whole: &[String], first_line: Option<usize>) -> Vec<record_select::Turn> {
        let mut line = first_line;
        turns
            .iter()
            .zip(whole)
            .map(|(j, text)| {
                let who = match j.kind {
                    Kind::Agent { agent, .. } => agent.name(),
                    Kind::Ringo { .. } => "ringo",
                };
                let asker = self.asker(j);
                let count = text.trim_end().lines().count();
                let lines = line.map(|at| (at, at + count.saturating_sub(1)));
                line = line.map(|at| at + text.matches('\n').count() + 1); // the turns are joined by a line end
                let reply = j.reply().trim().to_string();
                let mut seen = BTreeSet::new();
                let (failed, done): (Vec<&String>, Vec<&String>) = j
                    .steps
                    .iter()
                    .filter(|s| seen.insert(s.as_str()))
                    .partition(|s| parse::StepMeta::from_display(s).is_failed());
                let (ran, other): (Vec<&String>, Vec<&String>) = done.into_iter().partition(|s| s.starts_with("$ "));
                // a command known by its step alone (Ringo's own tools run some); a kept one's step is its first line
                let kept = |step: &str| j.commands.iter().any(|c| c.starts_with(step.trim_end_matches('…')));
                let known = ran.iter().map(|s| &s[2..]).filter(|s| !kept(s));
                let known = known
                    .map(ringo_safety::secrets::without_secrets)
                    .filter(|c| !c.is_empty());
                let told =
                    |steps: Vec<&String>| -> Vec<String> { steps.into_iter().map(|s| step_head(s, true)).collect() };
                record_select::Turn {
                    head: match asker {
                        Some(asker) => format!("#{} · {asker} asked {who} (relayed by Ringo): ", j.id),
                        None => format!("#{} · the owner to {who}: ", j.id),
                    },
                    reply_head: match (&j.status, reply.is_empty()) {
                        (Status::Done, _) => format!("{who}: "),
                        (Status::Failed(why), true) => format!("{who}: (failed: {})", parse::short(why, 300)),
                        (Status::Failed(why), false) => {
                            format!(
                                "{who} (failed: {}; what it said before it ended): ",
                                parse::short(why, 300)
                            )
                        }
                        (Status::Lost(why), true) => format!("{who}: (connection lost: {})", parse::short(why, 300)),
                        (Status::Lost(why), false) => {
                            format!(
                                "{who} (connection lost: {}; what it said before it dropped): ",
                                parse::short(why, 300)
                            )
                        }
                        (_, true) => format!("{who}: (stopped before it finished)"),
                        (_, false) => format!("{who} (stopped before it finished; what it said by then): "),
                    },
                    ended_badly: j.status != Status::Done,
                    owner: asker.is_none(),
                    talk: j.talk || asker.is_some(),
                    said: j.title_full.trim().to_string(),
                    reply,
                    failed: told(failed),
                    commands: j.commands.iter().cloned().chain(known).collect(),
                    steps: told(other),
                    changed: match j.changed.is_empty() {
                        false => j.changed.clone(),
                        true => j.touched.iter().cloned().collect(),
                    },
                    read: j.read.clone(),
                    undone: j.taken_back(20).unwrap_or_default(),
                    left: j.left.clone(),
                    lines,
                }
            })
            .collect()
    }

    /// The agent whose question `j` answers: a question another agent put through Ringo is not the owner's words.
    fn asker(&self, j: &Job) -> Option<&'static str> {
        j.handoff_from
            .or_else(|| j.asked_by.as_ref().map(|(by, _)| *by))
            .and_then(|by| match self.jobs.get(by.checked_sub(1)?)?.kind {
                Kind::Agent { agent, .. } => Some(agent.name()),
                Kind::Ringo { .. } => None,
            })
    }

    /// `first_line`: the line of the whole record that `turns` start on, or None where the agent cannot open it.
    fn assemble_record(
        &self,
        turns: &[&Job],
        cap: usize,
        limit: usize,
        count_repeats: bool,
        first_line: Option<usize>,
        pick: Option<&Pick>,
    ) -> (String, String, bool) {
        // Never mix literal count syntax in one owner turn with generated metadata in another.
        let count_repeats = count_repeats && !turns.iter().any(|j| repeat_markers(&j.title_full));
        debug_assert!(((MIN_ADAPTIVE_RECORD_BYTES - ANCHOR_BYTES) * 2 / 3 - 128..=RECORD_BYTES).contains(&limit));
        let cut = |text: &str, n: usize| match text.char_indices().nth(n) {
            Some((at, _)) => format!("{}… (cut; the whole is in the record)", &text[..at]),
            None => text.to_string(),
        };
        let who = |j: &Job| match j.kind {
            Kind::Agent { agent, .. } => agent.name(),
            Kind::Ringo { .. } => "ringo",
        };
        let asker = |j: &Job| self.asker(j);
        // The owner's words in left-out turns, newest first into `room` bytes, told oldest first. A relayed question
        // is not the owner's, so it is not here (the coverage index still names its turn).
        let owner_words = |omitted: &[&Job], room: usize| {
            let head = "The owner's words in those turns, exact (newest kept when cut):\n";
            let mut used = head.len();
            let mut counted = false;
            let mut lines = Vec::new();
            for j in omitted.iter().rev().filter(|j| asker(j).is_none()) {
                let prefix = format!("#{} · the owner to {}: ", j.id, who(j));
                let text = cut(j.title_full.trim(), OWNER_WORDS_CHARS);
                if text.is_empty() {
                    continue;
                }
                let room = room.saturating_sub(used + prefix.len() + 1);
                let shown = record_head(&text, room);
                if shown.is_empty() || (shown == RECORD_CUT && shown != text) {
                    continue;
                }
                // Charge the original length. Otherwise a shorter excerpt can
                // pull thousands of bytes of older replies back into the prompt.
                used += prefix.len() + shown.len() + 1;
                let line = if count_repeats
                    && let Some(folded) = counted_excerpt(&j.title_full, &shown)
                    && COUNT_LABEL.len() + folded.len() + (COUNT_NOTICE.len() - EXACT_NOTICE.len()) < shown.len()
                {
                    counted = true;
                    format!("{prefix}{COUNT_LABEL}{folded}\n")
                } else {
                    format!("{prefix}{shown}\n")
                };
                lines.push(line);
            }
            lines.reverse();
            match lines.is_empty() {
                true => (String::new(), 0),
                false => {
                    let header = if counted { COUNT_HEADER } else { head };
                    (format!("{header}{}", lines.concat()), used)
                }
            }
        };
        let render = |j: &Job, whole: bool, full: bool| {
            let who = who(j);
            let said = j.title_full.trim();
            let owner = if full {
                said.to_string()
            } else {
                // In a tight record, leave room for the reply even if the request is long or multibyte.
                record_head(&cut(said, 4000), limit / 4)
            };
            let mut part = match asker(j) {
                Some(asker) => format!("#{} · {asker} asked {who} (relayed by Ringo): {owner}\n", j.id),
                None => format!("#{} · the owner to {who}: {owner}\n", j.id),
            };
            let reply = j.reply();
            // an earlier turn that changed files: its big code blocks go, in the inline record only (elide_code_blocks)
            let reply = match !full && !j.changed.is_empty() && turns.last().is_some_and(|last| last.id != j.id) {
                true => elide_code_blocks(reply.trim()),
                false => reply.trim().to_string(),
            };
            let reply = reply.as_str();
            // a reply is told as a finished turn's is: whole when full, to 6000 when whole, else its first paragraph
            let form = match (full, whole) {
                (true, _) => reply.to_string(),
                (_, true) => cut(reply, 6000),
                _ => cut(reply.split("\n\n").next().unwrap_or(""), 600),
            };
            part += &match &j.status {
                Status::Done => format!("{who}: {form}\n"),
                // a turn that ended badly may have said its piece first (exit 143 after the answer)
                Status::Failed(why) if !reply.is_empty() => {
                    let why = if full { why.clone() } else { cut(why, 300) };
                    format!("{who} (failed: {why}; what it said before it ended): {form}\n")
                }
                Status::Failed(why) => format!("{who}: (failed: {why})\n"),
                Status::Lost(why) if !reply.is_empty() => {
                    let why = if full { why.clone() } else { cut(why, 300) };
                    format!("{who} (connection lost: {why}; what it said before it dropped): {form}\n")
                }
                Status::Lost(why) => format!("{who}: (connection lost: {why})\n"),
                _ if !reply.is_empty() => format!("{who} (stopped before it finished; what it said by then): {form}\n"),
                _ => format!("{who}: (stopped before it finished)\n"),
            };
            // Keep distinct failures: a completed reply does not establish that each failure was resolved.
            let mut failed = BTreeSet::new();
            let picked: Vec<&str> = j
                .steps
                .iter()
                .map(String::as_str)
                .filter(|s| parse::StepMeta::from_display(s).is_failed() && failed.insert(*s))
                .take(5)
                .chain(
                    j.steps
                        .iter()
                        .rev()
                        .take(match (whole, &j.status) {
                            (true, _) => 5,
                            (false, Status::Done) => 0,
                            // an older turn that ended badly keeps the last steps it took
                            _ => 3,
                        })
                        .rev()
                        .map(String::as_str)
                        .filter(|s| !parse::StepMeta::from_display(s).is_failed()),
                )
                .collect();
            // when the pick holds every step, they are told in the order they ran, as the whole record tells them
            let every = j.steps.iter().all(|s| picked.contains(&s.as_str()));
            let steps: Vec<&str> = match full || every {
                true => j.steps.iter().map(String::as_str).collect(),
                false => picked,
            };
            if !steps.is_empty() {
                // The steps are the agents' own account, and in real records they are most of it (71-75% of the
                // chars in two real 11-turn sessions, measured 2026-11-14). So each keeps a head (`step_head`) —
                // what a step did is told by the changed files and the diff below, and its whole text stays in the
                // job's events file — and a step run more than once is told once, with how many times the turn ran
                // it: "(3 times)" names the step it means, where a bare "same again" read as the one before it.
                let mut counts = BTreeMap::new();
                for s in &j.steps {
                    *counts.entry(s.as_str()).or_insert(0) += 1;
                }
                let steps: Vec<String> = steps
                    .into_iter()
                    .filter_map(|s| counts.remove(s).map(|count| (s, count)))
                    .map(|(s, count)| match count {
                        1 => step_head(s, self.select_record || pick.is_some()),
                        n => format!("{} ({n} times)", step_head(s, self.select_record || pick.is_some())),
                    })
                    .collect();
                part += &format!("steps ({} in all): {}\n", j.steps.len(), steps.join(" | "));
            }
            if !j.changed.is_empty() {
                let names = if full {
                    j.changed.join(", ")
                } else {
                    files(&j.changed.iter().cloned().collect())
                };
                part += &format!(
                    "changed: {names}{}\n",
                    j.taken_back(if full { usize::MAX } else { 20 })
                        .map_or(String::new(), |back| format!(" ({back})"))
                );
            } else if !j.touched.is_empty() {
                // nothing git saw as its own: no snapshot of the folder (no /undo here: the home folder, a large one),
                // or another turn at work here at the same time ran commands; the files it said it edited
                part += &format!("edited (as it reported): {}\n", files(&j.touched));
            }
            let outside = j.outside();
            if !outside.is_empty() {
                part += &format!(
                    "changed outside the project: {}{}\n",
                    outside.iter().take(20).cloned().collect::<Vec<_>>().join(", "),
                    j.taken_back(if full { usize::MAX } else { 20 })
                        .map_or(String::new(), |back| format!(" ({back})"))
                );
            }
            // the files it read: all of them, in the whole record only (the inline record has one line for all turns)
            if full && !j.read.is_empty() {
                part += &format!("read: {}\n", j.read.join(", "));
            }
            part
        };
        let mut whole: Vec<String> = turns.iter().map(|j| render(j, true, true)).collect();
        // The commands as they were run, which a pick adds to the whole record: they are nowhere in the steps when the
        // agent describes them instead.
        let commands_ran = |j: &Job| -> String {
            if pick.is_none() || j.commands.is_empty() {
                return String::new();
            }
            let ran: Vec<String> = j.commands.iter().map(|c| format!("$ {c}\n")).collect();
            format!("commands it ran:\n{}", ran.concat())
        };
        // Where each turn stands in the whole record, when its reader can open that.
        let line_ranges: Vec<(usize, usize)> = first_line.map_or_else(Vec::new, |first| {
            let mut line = first;
            turns
                .iter()
                .zip(&whole)
                .map(|(j, text)| {
                    let lines = text.matches('\n').count() + commands_ran(j).matches('\n').count();
                    let at = (line, line + lines.saturating_sub(1));
                    line += lines + 1; // the turns are joined by a line end
                    at
                })
                .collect()
        });
        let is_whole = |i: usize, j: &Job| i + 1 == turns.len() || j.talk || asker(j).is_some();
        // Fill the inline record newest first within `limit`. With `pinned` the first turn is not a candidate (its
        // owner words are pinned by the caller), so the omission notice names #2 to #k and is followed by the owner's
        // words in those turns. Returns the pieces, the turn each renders (None: a notice), and any additional
        // space the owner excerpts still need after using the space left by the kept turns.
        let fill = |limit: usize, pinned: bool, reserved: usize, words_limit: usize| {
            let mut kept: Vec<String> = Vec::new();
            let mut kept_turn: Vec<Option<usize>> = Vec::new();
            let mut used = 0;
            let mut left_out = false;
            let mut shortfall = 0;
            let mut saved = 0;
            for (i, j) in turns.iter().enumerate().rev() {
                if pinned && i == 0 {
                    break;
                }
                let part = render(j, is_whole(i, j), false);
                // Reserve space for an omission notice; count the join separators too. Even one turn can overflow
                // through a huge file list, failure message or multibyte text, so the newest turn must also be bounded.
                let part = record_head(&part, limit.saturating_sub(128));
                if used + part.len() + usize::from(!kept.is_empty()) > limit && !kept.is_empty() {
                    let first_idx = usize::from(pinned);
                    let first = turns[first_idx].id;
                    let count = i + 1 - first_idx;
                    let mut omitted = format!(
                        "(#{first} to #{}, {count} earlier turns, are in the whole record)\n",
                        j.id
                    );
                    let omitted_ids: Vec<usize> = turns[first_idx..=i].iter().map(|t| t.id).collect();
                    let (excerpts, charged) = owner_words(&turns[first_idx..=i], words_limit);
                    saved = charged - excerpts.len();
                    let spare = (limit + reserved + 128).saturating_sub(used + omitted.len() + 1);
                    shortfall = charged.saturating_sub(spare);
                    if shortfall > 0 {
                        // Jump past budgets that keep the same turns at the same lengths. With one turn, only
                        // clipping that reply can free space. With more, the oldest kept turn can be dropped.
                        let unchanged = if kept.len() == 1 { 128 + used } else { used };
                        shortfall += limit.saturating_sub(unchanged);
                    }
                    let index_budget = spare.saturating_sub(charged).min(limit / 5).min(4_000);
                    let cov_index = self.trace.render_coverage_index(&omitted_ids, index_budget);
                    let archive_budget = index_budget.saturating_sub(cov_index.len()).min(800);
                    // the first turn is here too when it is pinned: only its request stays inline
                    let archive_index = match line_ranges.get(..=i) {
                        Some(ranges) => archive_line_index(&turns[..=i], ranges, archive_budget),
                        None => String::new(),
                    };
                    omitted.push_str(&excerpts);
                    omitted.push_str(&cov_index);
                    omitted.push_str(&archive_index);
                    kept.push(omitted);
                    kept_turn.push(None);
                    left_out = true;
                    break;
                }
                used += part.len() + usize::from(!kept.is_empty());
                kept.push(part);
                kept_turn.push(Some(i));
            }
            (kept, kept_turn, left_out, shortfall, saved)
        };
        let (mut kept, mut kept_turn, left_out, _, mut saved) = fill(limit.saturating_sub(128), false, 0, 0);
        if left_out && turns.len() > 1 {
            // The first turn is the owner's original request and the newest-first fill leaves it out first, so a long
            // session lost the very words everything after it builds on. Pin those words (to OWNER_PIN_BYTES) at the
            // top and fill the rest in what is left. A session that fits whole never gets here, so it is unchanged.
            let words = record_head(
                &format!(
                    "#{} · the owner to {}: {}\n",
                    turns[0].id,
                    who(turns[0]),
                    turns[0].title_full.trim()
                ),
                OWNER_PIN_BYTES,
            );
            let pin = format!("{words}(the rest of #{} is in the whole record)\n", turns[0].id);
            let pinned_limit = limit.saturating_sub(128 + pin.len() + 1);
            let words_limit = (limit / 5).min(OWNER_WORDS_BYTES);
            let (mut k, mut kt, _, mut shortfall, mut saved_bytes) = fill(pinned_limit, true, 0, words_limit);
            let mut reserved = 0;
            // Try the space already left by the kept turns first. Only shrink the turn budget when the excerpt
            // needs more space. A refill can expose more omitted turns and their excerpts.
            while shortfall > 0 {
                reserved += shortfall;
                (k, kt, _, shortfall, saved_bytes) =
                    fill(pinned_limit.saturating_sub(reserved), true, reserved, words_limit);
            }
            k.push(pin);
            kt.push(None);
            kept = k;
            kept_turn = kt;
            saved = saved_bytes;
        }
        kept.reverse();
        kept_turn.reverse();
        // The files the turns read, in one line before the diff: only if it fits what the turns left, and before the
        // diff takes its share (a big diff used to leave the line nothing).
        let total =
            |kept: &[String]| kept.iter().map(String::len).sum::<usize>() + kept.len().saturating_sub(1) + saved;
        // only the files a changed or edited line names (`files` names 20): one past them is still told as read
        let changed: BTreeSet<&str> = turns
            .iter()
            .flat_map(|j| {
                let listed: BTreeSet<&str> = match j.changed.is_empty() {
                    true => j.touched.iter().map(String::as_str).collect(),
                    false => j.changed.iter().map(String::as_str).collect(),
                };
                listed.into_iter().take(20)
            })
            .collect();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let read: Vec<&str> = turns
            .iter()
            .rev()
            .flat_map(|j| j.read.iter().rev().map(String::as_str))
            .filter(|f| !changed.contains(f) && seen.insert(f))
            .collect();
        let (line, named) = read_line(&read, READ_LINE_BYTES.min(limit.saturating_sub(total(&kept) + 1)));
        let mut complete = named == read.len();
        if !line.is_empty() {
            kept.push(line);
            kept_turn.push(None);
        }
        let mut diff_cut = false;
        let mut change = None;
        // The change the turns made: from before the first to after the one that ended last (agents work side by
        // side, so that need not be the last in the list), in their files only.
        // ceiling: a file one of these turns changed that a turn left out of them (its agent's own) changed too
        // shows that turn's lines as well.
        let files: BTreeSet<&str> = turns
            .iter()
            .flat_map(|j| j.changed.iter().map(String::as_str))
            .collect();
        let first = turns.iter().find_map(|j| j.before.as_deref());
        let last = turns
            .iter()
            .filter(|j| j.after.is_some())
            .max_by_key(|j| j.started + j.age())
            .and_then(|j| j.after.as_deref());
        if let (Some(first), Some(last), false) = (first, last, files.is_empty()) {
            let mut args = vec!["diff", first, last, "--"];
            args.extend(&files);
            if let Ok(diff) = run_git(self.folder(), &args).map(|d| String::from_utf8_lossy(&d).into_owned()) {
                let label = "The change these turns made, as git shows it:\n";
                let room = limit.saturating_sub(total(&kept) + label.len() + 1).min(16_000);
                let shown = record_head(&diff, room);
                diff_cut = shown.len() != diff.len();
                if !shown.is_empty() {
                    kept.push(format!("{label}{shown}"));
                }
                whole.push(format!("{label}{diff}"));
                change = Some(diff);
            }
        }
        // The rich tier: the saving pays for the replies and steps the lean record cut.
        let mut room = cap.min(limit.saturating_sub(128)).saturating_sub(total(&kept));
        for (at, i) in kept_turn.iter().enumerate().rev() {
            let Some(i) = *i else { continue };
            if room == 0 {
                break;
            }
            let j = turns[i];
            if is_whole(i, j) {
                continue;
            }
            let richer = record_head(&render(j, true, false), limit.saturating_sub(128));
            if let Some(extra) = richer.len().checked_sub(kept[at].len()).filter(|extra| *extra <= room) {
                room -= extra;
                kept[at] = richer;
            }
        }
        // complete: every turn kept, each as its whole form shows it (less the files-read line the whole form ends
        // with, which the inline line covers)
        complete &= !diff_cut && kept_turn.iter().flatten().count() == turns.len();
        for (at, i) in kept_turn.iter().enumerate() {
            let Some(i) = *i else { continue };
            let full = &whole[i];
            let reads = format!("read: {}\n", turns[i].read.join(", "));
            let bare = if turns[i].read.is_empty() {
                full.as_str()
            } else {
                full.strip_suffix(&reads).unwrap_or(full)
            };
            complete &= kept[at] == bare;
        }
        let recent = kept.join("\n");
        if let Some(pick) = pick {
            pick.used.set(false);
        }
        let Some(pick) = pick.filter(|_| !complete) else {
            return (recent, whole.join("\n"), complete);
        };
        for (j, text) in turns.iter().zip(&mut whole) {
            text.push_str(&commands_ran(j));
        }
        // Never more bytes than the record this stands in for, so what the context policy decided on still holds.
        // Charge the extra instructions as well as the selected text. Both versions already
        // include the recovery pointer when a whole record can be opened.
        let notice = if first_line.is_some() {
            SELECT_NOTICE
        } else {
            SELECT_NOTICE_ALONE
        };
        let budget = recent.trim_end().len().saturating_sub(notice.len());
        let label = "The change these turns made, as git shows it:\n";
        let share = change
            .as_ref()
            .map_or(0, |d| (label.len() + d.len() + 1).min(budget / 5));
        let ids: Vec<usize> = turns.iter().map(|j| j.id).collect();
        let parts = self.turns_to_pick(turns, &whole, first_line);
        let picked = record_select::select(&parts, &ids, budget - share, &pick.weights);
        let Some(mut record) = picked else {
            return (recent, whole.join("\n"), complete);
        };
        pick.used.set(true);
        if let Some(diff) = change {
            let room = (budget - record.len()).saturating_sub(label.len() + 1).min(16_000);
            let newest: Vec<String> = parts
                .iter()
                .rev()
                .flat_map(|t| t.changed.iter().rev().cloned())
                .collect();
            let shown = whole_files(&diff, &newest, room);
            if !shown.is_empty() {
                record.push_str(&format!("\n{label}{shown}"));
            }
        }
        (record, whole.join("\n"), complete)
    }
}

/// Where the turns left out of the inline record stand in the whole one, a line each in at most `budget` bytes, so the
/// next agent opens the lines it needs and not the file. The newest are kept when they do not all fit.
fn archive_line_index(omitted: &[&Job], ranges: &[(usize, usize)], budget: usize) -> String {
    let head = "<archive_index note=\"line ranges in the whole record\">\n";
    let foot = "</archive_index>\n";
    let mut used = head.len() + foot.len();
    let mut lines = Vec::new();
    for (j, (start, end)) in omitted.iter().zip(ranges).rev() {
        let status = match &j.status {
            Status::Failed(_) => " [failed]",
            Status::Cancelled => " [stopped]",
            Status::Lost(_) => " [lost]",
            _ => "",
        };
        let who = match j.kind {
            Kind::Agent { agent, .. } => agent.name(),
            Kind::Ringo { .. } => "ringo",
        };
        let files = if !j.changed.is_empty() {
            format!(" ({} changed)", j.changed.len())
        } else if !j.read.is_empty() {
            format!(" ({} read)", j.read.len())
        } else {
            String::new()
        };
        let line = format!("- #{} {who} L{start}-L{end}{status}{files}\n", j.id);
        if used + line.len() > budget {
            break;
        }
        used += line.len();
        lines.push(line);
    }
    if lines.is_empty() {
        return String::new();
    }
    lines.reverse();
    format!("{head}{}{foot}", lines.concat())
}

/// The commands whose last run in `turns` failed, oldest first, with the turn and the step that tells it: a later run
/// that passed takes the command off. Commands that only look are left out, as they fail when they find nothing.
fn still_failing<'a>(turns: &[&'a Job]) -> Vec<(usize, &'a str)> {
    const LOOKING: [&str; 13] = [
        "rg", "grep", "ls", "cat", "sed", "head", "tail", "find", "test", "[", "which", "diff", "stat",
    ];
    let mut failing: Vec<(usize, &str, &str)> = Vec::new();
    for (j, step) in turns.iter().flat_map(|j| j.steps.iter().map(move |s| (*j, s))) {
        let step = step.lines().next().unwrap_or("");
        let (failed, body) = match step.strip_prefix(parse::FAILED) {
            Some(body) => (true, body),
            None => (false, step),
        };
        // without what came of it, which only a failed step tells
        let command = body.split(" · ").next().unwrap_or(body);
        let Some(program) = command.strip_prefix("$ ").and_then(|c| c.split_whitespace().next()) else {
            continue;
        };
        failing.retain(|(_, known, _)| *known != command);
        if failed && !LOOKING.contains(&program) {
            failing.push((j.id, command, step));
        }
    }
    failing.into_iter().map(|(id, _, step)| (id, step)).collect()
}

/// Records at every turn of a recorded conversation, for `recordrun` (scripts/record_replay.py): `{"turns": [...],
/// "budgets": [...], "arms": [...], "features": bool}` in, one line per record out. No agent runs.
#[cfg(feature = "turnrun")]
pub fn replay_records(job: &serde_json::Value, out: &mut dyn std::io::Write) -> Result<(), String> {
    use serde_json::{Value, json};
    let text = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_string();
    let list = |v: &Value, key: &str| -> Vec<String> {
        let items = v[key].as_array().map(Vec::as_slice).unwrap_or_default();
        items.iter().filter_map(Value::as_str).map(str::to_string).collect()
    };
    // a folder this call made, and nobody else can read: it is removed at the end
    let home = (0..100)
        .map(|n| std::env::temp_dir().join(format!("ringo-recordrun-{}-{n}", std::process::id())))
        .find(|dir| fs::create_dir(dir).is_ok())
        .ok_or("cannot create a folder for the replay")?;
    let repo = home.join("repo");
    let result = (|| {
        private_dir(&home)?;
        private_dir(&repo)?;
        let mut s = Session::with_state(&repo, &home.join("state"))?;
        // The replay arm controls selection, independent of the invoking shell's settings.
        s.select_record = false;
        let turns = job["turns"].as_array().ok_or("turns must be a list")?;
        for turn in turns {
            let agent = Agent::from_name(&text(turn, "agent")).ok_or("unknown agent")?;
            let id = s.new_job(Kind::Agent { agent, write: false }, &text(turn, "owner"))?;
            let j = &mut s.jobs[id - 1];
            j.status = Status::Done;
            j.steps = list(turn, "steps");
            j.touched = list(turn, "touched").into_iter().collect();
            j.read = list(turn, "read");
            list(turn, "commands")
                .iter()
                .for_each(|c| j.keep_command(&command_for_record(c)));
            fs::write(j.dir.join("reply.md"), text(turn, "reply")).map_err(|e| e.to_string())?;
        }
        let arms = list(job, "arms");
        for at in 3..turns.len() {
            let lane: Vec<&Job> = s.jobs[..at].iter().collect();
            if job["features"] == true {
                let whole = vec![String::new(); lane.len()];
                let known = record_select::features(&s.turns_to_pick(&lane, &whole, None));
                writeln!(out, "{}", json!({"at": at, "terms": known})).map_err(|e| e.to_string())?;
            }
            // The archive is independent of the byte budget. Send it once per arm and boundary.
            let mut sent = BTreeSet::new();
            for budget in job["budgets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
            {
                if !((MIN_ADAPTIVE_RECORD_BYTES - ANCHOR_BYTES) * 2 / 3 - 128..=RECORD_BYTES)
                    .contains(&(budget as usize))
                {
                    return Err(format!("unsupported record budget: {budget}"));
                }
                let limit = budget as usize;
                let began = Instant::now();
                let (recent, recent_whole, complete) = s.assemble_record(&lane, limit, limit, false, Some(1), None);
                let recent_took = began.elapsed();
                if complete {
                    continue; // everything fits: nothing is chosen
                }
                for arm in &arms {
                    let weights = match arm.as_str() {
                        "recent" => None,
                        "select" => Some(record_select::Weights::default()),
                        name => Some(
                            name.strip_prefix("no-")
                                .and_then(record_select::Weights::without)
                                .ok_or("unknown arm")?,
                        ),
                    };
                    let began = Instant::now();
                    let (record, whole, took, notice_bytes) = match weights {
                        None => (recent.clone(), recent_whole.clone(), recent_took, 0),
                        Some(weights) => {
                            let pick = Pick::new(weights);
                            let (record, whole, _) =
                                s.assemble_record(&lane, limit, limit, false, Some(1), Some(&pick));
                            let notice = if pick.used.get() { SELECT_NOTICE.len() } else { 0 };
                            (record, whole, began.elapsed(), notice)
                        }
                    };
                    let whole = if sent.insert(arm) { whole.as_str() } else { "" };
                    let row = json!({"at": at, "budget": budget, "arm": arm, "text": record, "recent_bytes": recent.len(),
                                     "notice_bytes": notice_bytes,
                                     "whole": whole, "micros": took.as_micros() as u64});
                    writeln!(out, "{row}").map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&home);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session() -> Session {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ringo-conv-record-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let repo = path.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        Session::with_state(&repo, &path.join("state")).unwrap()
    }

    fn add_turn(s: &mut Session, task: &str) -> usize {
        let agent = Agent::from_name("codex").unwrap();
        let id = s.new_job(Kind::Agent { agent, write: false }, task).unwrap();
        s.jobs[id - 1].status = Status::Done;
        id
    }

    /// A conversation too long to send whole, its commands known and one of them told by its description alone.
    fn long_conversation(s: &mut Session) {
        for n in 1..=9 {
            let id = add_turn(s, &format!("step {n}, please"));
            let job = &mut s.jobs[id - 1];
            job.steps = vec!["Run the drain check".into(), "✗ cargo build · exit 101".into()];
            job.keep_command(&format!("make drain SHARD_ID=shard-{n:02}"));
            let filler = "This part went as planned and there is nothing more to add to it. ".repeat(20);
            let reply = format!("{filler}\nThe pool in `pool/size_{n}.rs` stays at {n}04 workers.\n{filler}");
            fs::write(job.dir.join("reply.md"), reply).unwrap();
        }
    }

    #[test]
    fn a_picked_record_is_no_longer_than_the_one_it_stands_in_for_and_names_the_right_lines() {
        let mut s = test_session();
        long_conversation(&mut s);
        let agent = Agent::from_name("codex").unwrap();
        s.before.insert(agent, "earlier: keep it flat\nand small".into());
        let turns = s.lane(agent, s.jobs.len() + 1);
        for limit in [6_000, 9_000] {
            let (recent, _, complete) = s.fresh_record_within(agent, &turns, 0, limit, true);
            assert!(!complete);
            let pick = Pick::new(record_select::Weights::default());
            let (record, whole, complete) = s.fresh_record_picked(agent, &turns, 0, limit, true, Some(1), Some(&pick));
            assert!(pick.used.get());
            assert!(
                !complete && record.trim_end().len() + SELECT_NOTICE.len() <= recent.trim_end().len(),
                "{} of {}",
                record.len(),
                recent.len()
            );
            assert!(
                record.contains(record_select::GAP) && record.contains("keep it flat"),
                "{record}"
            );
            assert!(
                !recent.contains("SHARD_ID=") && record.contains("$ make drain SHARD_ID=shard-09"),
                "{record}"
            );
            let lines: Vec<&str> = whole.lines().collect();
            let mut named = 0;
            for line in record.lines().filter(|l| l.contains("[lines ")) {
                let (head, rest) = line.split_once("[lines ").unwrap();
                let (first, last) = rest.split_once(']').unwrap().0.split_once('-').unwrap();
                let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
                assert!(
                    lines[first - 1].starts_with(head),
                    "line {first} is {:?}, not {head:?}",
                    lines[first - 1]
                );
                assert!(
                    lines[last - 1].starts_with("$ make drain"),
                    "line {last} is {:?}",
                    lines[last - 1]
                );
                named += 1;
            }
            assert!(named >= 5, "{record}");
        }
    }

    #[test]
    fn a_conversation_that_fits_is_told_whole_whether_or_not_records_are_picked() {
        let mut s = test_session();
        add_turn(&mut s, "one");
        add_turn(&mut s, "two");
        let agent = Agent::from_name("codex").unwrap();
        let turns = s.lane(agent, 3);
        let pick = Pick::new(record_select::Weights::default());
        assert_eq!(
            s.fresh_record_within(agent, &turns, 0, RECORD_BYTES, true),
            s.fresh_record_picked(agent, &turns, 0, RECORD_BYTES, true, Some(1), Some(&pick))
        );
        assert!(!pick.used.get());
    }

    #[test]
    fn a_picked_record_takes_commands_from_steps_too_and_no_credential_from_either() {
        let mut s = test_session();
        long_conversation(&mut s);
        let job = s.jobs.last_mut().unwrap();
        job.keep_command(&command_for_record(&format!(
            "python3 - <<'EOF'\n{}\nEOF",
            "work(ROUND_9)\n".repeat(300)
        )));
        job.steps = vec![
            "$ make drain SHARD_ID=shard-09".into(), // kept as a command as well
            "$ rg LEASE_TTL_MS src/lease.rs".into(), // one of Ringo's own tools ran it
            "✗ $ mysql --password=hunter2 · exit 1".into(),
        ];
        let agent = Agent::from_name("codex").unwrap();
        let turns = s.lane(agent, s.jobs.len() + 1);
        let whole = vec![String::new(); turns.len()];
        let last = s.turns_to_pick(&turns, &whole, None).pop().unwrap();
        assert_eq!(
            last.failed,
            ["✗ [a line that may hold a credential was left out] · exit 1"]
        );
        assert_eq!(last.commands.len(), 3, "{:?}", last.commands);
        assert_eq!(last.commands[0], "make drain SHARD_ID=shard-09");
        assert_eq!(last.commands[2], "rg LEASE_TTL_MS src/lease.rs");
        let cut = &last.commands[1];
        assert!(
            cut.len() <= 2_000 && cut.ends_with(&format!("\n{}", record_select::GAP)),
            "{cut}"
        );
    }

    #[test]
    fn command_redaction_covers_complete_records_and_the_recovery_file() {
        for long in [false, true] {
            let mut s = test_session();
            if long {
                long_conversation(&mut s);
            }
            let id = add_turn(&mut s, "test the connection");
            s.jobs[id - 1].steps = vec![
                "✗ $ mysql --password=example-only · exit 1".into(),
                "· $ curl -u test:example-only https://example.org".into(),
                "$ make check".into(),
            ];
            let turns = s.lane(Agent::from_name("codex").unwrap(), id + 1);
            let pick = Pick::new(record_select::Weights::default());
            let (inline, archive, complete) = s.assemble_record(&turns, 0, 6_000, false, Some(1), Some(&pick));
            assert_eq!(complete, !long);
            assert_eq!(pick.used.get(), long);
            assert!(!inline.contains("example-only") && !archive.contains("example-only"));
            assert!(archive.contains("exit 1") && archive.contains("make check"));
            s.select_record = true;
            let carried = s.carry_record();
            assert!(carried.iter().any(|(_, _, text)| text.contains("make check")));
            assert!(carried.iter().all(|(_, _, text)| !text.contains("example-only")));
            let saved = fs::read_to_string(s.dir.join("record-codex.md")).unwrap();
            assert!(!saved.contains("example-only"));
        }
    }

    #[test]
    fn a_change_too_long_to_show_is_shown_a_file_at_a_time_the_last_touched_first() {
        let file = |name: &str, n: usize| format!("diff --git a/{name} b/{name}\n{}", "+line\n".repeat(n));
        let diff = [file("a.rs", 50), file("b.rs", 10), file("c.rs", 10)].concat();
        assert_eq!(whole_files(&diff, &[], diff.len()), diff);
        let shown = whole_files(&diff, &["c.rs".into(), "a.rs".into()], 260);
        let mark = "(the change to 1 more files is in the whole record)\n";
        assert_eq!(shown, [file("c.rs", 10), file("b.rs", 10), mark.into()].concat());
        assert!(whole_files(&diff, &["a.rs".into()], 120).starts_with("diff --git a/a.rs b/a.rs\n+line"));
    }

    #[test]
    fn owner_words_survive_when_pinning_turn_one_pushes_turn_two_out() {
        let mut s = test_session();
        let agent = Agent::from_name("codex").unwrap();
        let id1 = add_turn(&mut s, &"A".repeat(1_800));
        s.jobs[id1 - 1].talk = true;
        fs::write(s.jobs[id1 - 1].dir.join("reply.md"), "r".repeat(2_000)).unwrap();

        let turn2_words = "TURN-2-CORRECTION: keep the JSON schema flat";
        let id2 = add_turn(&mut s, turn2_words);
        s.jobs[id2 - 1].talk = true;
        fs::write(s.jobs[id2 - 1].dir.join("reply.md"), "r".repeat(2_600)).unwrap();

        let id3 = add_turn(&mut s, "task 3");
        s.jobs[id3 - 1].talk = true;
        fs::write(s.jobs[id3 - 1].dir.join("reply.md"), "r".repeat(2_600)).unwrap();

        let id4 = add_turn(&mut s, "task 4");
        s.jobs[id4 - 1].talk = true;
        fs::write(s.jobs[id4 - 1].dir.join("reply.md"), "r".repeat(2_600)).unwrap();

        // Limit fits #2..#4 (~8 KB) without #1 (~3.8 KB), so pass 1 omits only #1;
        // pinning #1 (~1.8 KB) then pushes #2 out, and #2's owner words must still stay inline.
        let limit = 9_000;
        let (inline, _, complete) = s.record_within(&s.lane(agent, s.jobs.len() + 1), 0, limit);
        assert!(inline.len() <= limit, "{} bytes", inline.len());
        assert!(!complete);
        assert!(inline.contains("(#2 to #2, 1 earlier turns, are in the whole record)"));
        assert!(inline.contains(turn2_words), "turn #2's owner words dropped:\n{inline}");
    }

    #[test]
    fn owner_words_clip_instead_of_dropping_all_under_tight_limit() {
        let mut s = test_session();
        let agent = Agent::from_name("codex").unwrap();
        for n in 1..=6 {
            let msg = format!("TIGHT-{n}-MARKER {}", "w".repeat(1_200));
            let id = add_turn(&mut s, &msg);
            s.jobs[id - 1].talk = true;
            fs::write(s.jobs[id - 1].dir.join("reply.md"), "r".repeat(1_500)).unwrap();
        }
        let limit = 3_840;
        let (inline, _, complete) = s.record_within(&s.lane(agent, s.jobs.len() + 1), 0, limit);
        assert!(inline.len() <= limit, "{} bytes", inline.len());
        assert!(!complete);
        assert!(
            inline.contains("The owner's words in those turns, exact (newest kept when cut):\n"),
            "oversized newest omitted turn emptied owner_words:\n{inline}"
        );
        assert!(
            inline.contains("TIGHT-5-MARKER") || inline.contains("TIGHT-4-MARKER"),
            "expected newest omitted turn marker:\n{inline}"
        );
    }

    #[test]
    fn owner_excerpt_uses_spare_bytes_before_cutting_the_latest_reply() {
        let mut s = test_session();
        let agent = Agent::from_name("codex").unwrap();
        for (task, reply) in [
            ("A".repeat(1_800), "r".repeat(1_500)),
            ("use the flat schema".into(), "r".repeat(1_500)),
            (
                "last question".into(),
                format!("{}END-OF-LATEST-REPLY", "r".repeat(3_780)),
            ),
        ] {
            let id = add_turn(&mut s, &task);
            s.jobs[id - 1].talk = true;
            fs::write(s.jobs[id - 1].dir.join("reply.md"), reply).unwrap();
        }
        let (inline, _, _) = s.record_within(&s.lane(agent, 4), 0, 6_000);
        assert!(inline.contains("#2 to #2") && inline.contains("use the flat schema"));
        assert!(inline.contains("END-OF-LATEST-REPLY"));
        assert!(inline.len() <= 6_000);
    }

    // Compare the same omission and byte budget with and without counting.
    #[test]
    fn late_owner_correction_survives_repeated_diagnostics() {
        let mut s = test_session();
        let agent = Agent::from_name("codex").unwrap();
        add_turn(&mut s, "Export CSV with stable key order. Do not publish.");
        let repeated = "build 17 | schema validation failed on customer.id ⚠, waiting for the next attempt\n";
        let change = format!(
            "Use the local fixture.\n{}Reject the staging destination.\n{}Change the format to JSON.",
            repeated.repeat(24),
            repeated.repeat(24)
        );
        add_turn(&mut s, &change);
        for n in 0..3 {
            let id = add_turn(&mut s, &format!("Inspect sample {n}"));
            s.jobs[id - 1].talk = true;
            fs::write(s.jobs[id - 1].dir.join("reply.md"), "r".repeat(2400)).unwrap();
        }
        let turns = s.lane(agent, s.jobs.len() + 1);
        let (baseline, original, _) = s.record_within(&turns, 0, 9000);
        let (record, archive, complete) = s.assemble_record(&turns, 0, 9000, true, None, None);
        assert!(!baseline.contains("Change the format to JSON."));
        assert_eq!(original, archive);
        assert!(record.len() < baseline.len() && baseline.len() <= 9000);
        assert!(!complete && archive.contains(&change));
        assert!(record.contains("#2 to #2"), "expected the second turn to be omitted");
        assert!(record.contains("Change the format to JSON."), "late correction dropped");
        assert!(record.contains("Reject the staging destination."));
        assert!(record.contains("Do not publish."));
        assert_eq!(record.matches("24 total]").count(), 2);
        assert_eq!(record.matches(repeated).count(), 2);
        assert!(record.contains("stable key order"));
        assert!(record.contains("Inspect sample 2"));
        // Verify that the freed bytes don't admit a different reply or an older turn.
        for limit in [4_800, 6_000, 8_000, 9_000, 11_000, RECORD_BYTES] {
            let (before, _, _) = s.record_within(&turns, limit, limit);
            let (after, _, _) = s.assemble_record(&turns, limit, limit, true, None, None);
            assert!(after.len() <= before.len() && before.len() <= limit);
            let replies = |s: &str| {
                s.lines()
                    .filter(|l| l.starts_with("codex:"))
                    .map(str::len)
                    .collect::<Vec<_>>()
            };
            assert_eq!(replies(&before), replies(&after));
            if limit == RECORD_BYTES {
                assert_eq!(before, after);
            }
        }
        s.jobs[0].title_full.push_str(" Example: [repeats counted] literal");
        let turns = s.lane(agent, s.jobs.len() + 1);
        assert_eq!(
            s.record_within(&turns, 0, 9000),
            s.assemble_record(&turns, 0, 9000, true, None, None)
        );
    }

    #[test]
    fn counted_excerpts_keep_ambiguous_or_unprofitable_input_verbatim() {
        let line = "A repeated, multi-byte diagnostic ⚠ with an exact server response.\r\n";
        let text = format!("{}done", line.repeat(4));
        let clipped = &line.repeat(3);
        let folded = counted_excerpt(&text, clipped).unwrap();
        assert_eq!(
            folded,
            format!("{line}[Ringo repeat count for previous line: 4 total]\ndone")
        );
        assert!(counted_excerpt(&text, &text).is_none());
        assert!(counted_excerpt(&text, "tiny").is_none());
        assert!(counted_excerpt(&format!("{text}{folded}"), clipped).is_none());
        assert!(counted_excerpt(&line.repeat(2000), clipped).is_none());
        assert!(counted_excerpt(&format!("{}{text}", " ".repeat(65536)), clipped).is_none());
        let distinct = format!("{line}B\n{line}C\n{line}D\n");
        assert!(counted_excerpt(&distinct, clipped).is_none());
        assert!(counted_excerpt(&"\n".repeat(1000), clipped).is_none());
        let long_tail = format!("{text}{}", "x".repeat(1001));
        assert!(counted_excerpt(&long_tail, &"x".repeat(1200)).is_none());
    }
}

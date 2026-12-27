//! Session-level Proof-Carrying State Ledger (PCSL), deterministic Epoch Brief renderer,
//! and Epistemic Completeness Check (ECC) with signed SHA-256 receipts.
//!
//! Invariants enforced deterministically (zero LLM calls; the one thing a model adds, `slm_delta`'s quotes of an
//! agent's reply, is listed as unchecked and touches nothing below):
//! - **G1 / G2 (Trust Boundary & Monotonic Supersession):** Only the owner's own messages, recorded by the shell
//!   (`Session::handoff`; not a question one agent relays to another, not the local worker's prompt), may add
//!   or supersede constraints (`REQUIRE`, `FORBID`, `PROCESS`). Assistant or tool outputs can never
//!   mutate constraints. A constraint is superseded only by a later owner sentence that opens with an
//!   explicit retraction ("actually", "instead", "never mind", "forget", "ignore that") and shares a topic word
//!   with it. Superseded constraints stay in the Epoch Brief, listed apart with the words that replaced
//!   them, so a wrong match can never silently drop one of the owner's rules.
//! - **G3 (Witness-Linked Refutations):** Every `RefutedHypothesis` must carry a concrete witness
//!   reference (`ev:<id>`, `git:<sha>`, or failed command/test step) so dead ends are grounded.
//! - **Git Blob Freshness:** Tracks the Git blob hash at the time a file was last read and marks
//!   files `LIVE` or `STALE_REQUIRES_READ` against the current working tree.
//! - **ECC + Receipt:** Before any Epoch Brief is handed to a fresh model context, ECC checks the
//!   rendered brief against the ledger it came from (every active constraint listed, no superseded one
//!   listed as active, every superseded one still shown, lookup contract present), then appends a
//!   `CompactionInvariantReceipt` with the brief's SHA-256 hash to `<session_dir>/compaction_receipts.jsonl`.
//!   This is a self-consistency check of the brief, not a check that the task succeeded, and the hash is
//!   a fingerprint, not a signature.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConstraintKind {
    Require,
    Forbid,
    Process,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConstraintStatus {
    Active,
    Superseded { by_turn: u32, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Constraint {
    pub id: String,
    pub kind: ConstraintKind,
    pub text: String,
    pub turn: u32,
    pub status: ConstraintStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RefutedHypothesis {
    pub id: String,
    pub claim: String,
    pub witness_ref: String,
    pub turn: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FreshnessState {
    Live,
    StaleRequiresRead,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackedFile {
    pub path: String,
    pub blob_sha: Option<String>,
    pub last_turn: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LedgerEvent {
    AddConstraint {
        id: String,
        kind: ConstraintKind,
        text: String,
        turn: u32,
    },
    SupersedeConstraint {
        id: String,
        by_turn: u32,
        reason: String,
    },
    AddRefuted {
        id: String,
        claim: String,
        witness_ref: String,
        turn: u32,
    },
    TrackFile {
        path: String,
        blob_sha: Option<String>,
        turn: u32,
    },
    AddInterfaceContract {
        id: String,
        text: String,
        turn: u32,
    },
    AddConcurrentDiffDigest {
        digest: String,
        turn: u32,
    },
    AddRolloutDistillate {
        text: String,
        witness_ref: String,
        turn: u32,
    },
    /// A word-for-word quote of an agent's reply. Nobody checked it.
    AddAgentStatement {
        quote: String,
        turn: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochBrief {
    pub epoch: u32,
    pub xml: String,
    pub active_constraint_ids: Vec<String>,
    pub superseded_count: usize,
    pub refuted_count: usize,
    pub stale_files: Vec<String>,
    /// Whether the brief told the agent it has the `ringo_hydrate` / `ringo_evidence_search` tools.
    pub tools: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactionInvariantReceipt {
    pub epoch: u32,
    pub created_unix: u64,
    pub active_constraints: usize,
    pub superseded_listed: usize,
    pub refuted_hypotheses: usize,
    pub evidence_handles: usize,
    /// True only when the brief as first rendered had no issues; an auto-repaired brief does not pass.
    pub ecc_passed: bool,
    /// True only when the first rendering had issues and the second had none.
    pub auto_repaired: bool,
    pub issues: Vec<String>,
    pub brief_sha256: String,
}

/// Event-sourced Proof-Carrying State Ledger for a Ringo session.
#[derive(Debug, Clone, Default)]
pub struct StateLedger {
    path: PathBuf,
    receipts_path: PathBuf,
    constraints: Vec<Constraint>,
    refuted: Vec<RefutedHypothesis>,
    files: BTreeMap<String, TrackedFile>,
    next_turn: u32,
    interface_contracts: Vec<(String, String, u32)>,
    concurrent_digests: Vec<(String, u32)>,
    rollout_distillates: Vec<(String, String, u32)>,
    agent_statements: Vec<(String, u32)>,
}

/// How many agent statements a brief carries, the newest.
const BRIEF_STATEMENTS: usize = 20;

impl StateLedger {
    pub fn load(session_dir: &Path) -> Self {
        let path = session_dir.join("state_ledger.jsonl");
        let receipts_path = session_dir.join("compaction_receipts.jsonl");
        let mut ledger = Self::empty(path, receipts_path);
        // a file that cannot be read shows nothing here, and stops a write (`lock_for_write`)
        let _ = ledger.reload_from_disk();
        ledger
    }

    /// Reloads the ledger under `blackboard.lock`, ignoring a truncated trailing JSONL line.
    pub fn load_locked(dir: &Path) -> std::io::Result<(crate::blackboard_lock::LockGuard, Self)> {
        fs::create_dir_all(dir)?;
        let guard = crate::blackboard_lock::acquire_blackboard_lock(dir)?;
        Ok((guard, Self::load(dir)))
    }

    fn empty(path: PathBuf, receipts_path: PathBuf) -> Self {
        Self {
            path,
            receipts_path,
            constraints: Vec::new(),
            refuted: Vec::new(),
            files: BTreeMap::new(),
            next_turn: 0,
            interface_contracts: Vec::new(),
            concurrent_digests: Vec::new(),
            rollout_distillates: Vec::new(),
            agent_statements: Vec::new(),
        }
    }

    fn reload_from_disk(&mut self) -> io::Result<()> {
        self.constraints.clear();
        self.refuted.clear();
        self.files.clear();
        self.interface_contracts.clear();
        self.concurrent_digests.clear();
        self.rollout_distillates.clear();
        self.agent_statements.clear();
        self.next_turn = 0;
        // Read bytes: a torn multibyte character in the last record must not hide the valid prefix.
        let bytes = match fs::read(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            read => read?,
        };
        for line in bytes.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(line) else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<LedgerEvent>(text) {
                self.apply_event(ev);
            }
        }
        Ok(())
    }

    pub fn event_count_on_disk(&self) -> usize {
        use std::io::{BufRead, BufReader};
        let Ok(file) = fs::File::open(&self.path) else {
            return 0;
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut count = 0usize;
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.strip_suffix('\n').unwrap_or(&line);
                    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
                    if serde_json::from_str::<LedgerEvent>(trimmed).is_ok() {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    /// The highest epoch a brief of this session has a receipt for, or 0. Fresh handoffs number theirs by job.
    pub fn last_epoch(&self) -> u32 {
        let bytes = fs::read(&self.receipts_path).unwrap_or_default();
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(|line| serde_json::from_str::<CompactionInvariantReceipt>(line).ok())
            .map(|receipt| receipt.epoch)
            .max()
            .unwrap_or(0)
    }

    pub fn rollout_distillates(&self) -> &[(String, String, u32)] {
        &self.rollout_distillates
    }

    pub fn interface_contracts(&self) -> &[(String, String, u32)] {
        &self.interface_contracts
    }

    pub fn concurrent_digests(&self) -> &[(String, u32)] {
        &self.concurrent_digests
    }

    pub fn is_empty(&self) -> bool {
        self.constraints.is_empty()
            && self.refuted.is_empty()
            && self.files.is_empty()
            && self.interface_contracts.is_empty()
            && self.concurrent_digests.is_empty()
            && self.rollout_distillates.is_empty()
            && self.agent_statements.is_empty()
    }

    /// What agents said, each with its turn, oldest first.
    pub fn agent_statements(&self) -> &[(String, u32)] {
        &self.agent_statements
    }

    pub fn active_constraints(&self) -> Vec<&Constraint> {
        self.constraints
            .iter()
            .filter(|c| matches!(c.status, ConstraintStatus::Active))
            .collect()
    }

    pub fn superseded_constraints(&self) -> Vec<&Constraint> {
        self.constraints
            .iter()
            .filter(|c| matches!(c.status, ConstraintStatus::Superseded { .. }))
            .collect()
    }

    pub fn refuted_hypotheses(&self) -> &[RefutedHypothesis] {
        &self.refuted
    }

    fn apply_event(&mut self, ev: LedgerEvent) {
        match ev {
            LedgerEvent::AddConstraint { id, kind, text, turn } => {
                self.next_turn = self.next_turn.max(turn);
                if !self.constraints.iter().any(|c| c.id == id) {
                    self.constraints.push(Constraint {
                        id,
                        kind,
                        text,
                        turn,
                        status: ConstraintStatus::Active,
                    });
                }
            }
            LedgerEvent::SupersedeConstraint { id, by_turn, reason } => {
                self.next_turn = self.next_turn.max(by_turn);
                if let Some(c) = self.constraints.iter_mut().find(|c| c.id == id) {
                    c.status = ConstraintStatus::Superseded { by_turn, reason };
                }
            }
            LedgerEvent::AddRefuted {
                id,
                claim,
                witness_ref,
                turn,
            } => {
                self.next_turn = self.next_turn.max(turn);
                if !self.refuted.iter().any(|r| r.id == id) {
                    self.refuted.push(RefutedHypothesis {
                        id,
                        claim,
                        witness_ref,
                        turn,
                    });
                }
            }
            LedgerEvent::TrackFile { path, blob_sha, turn } => {
                self.next_turn = self.next_turn.max(turn);
                self.files.insert(
                    path.clone(),
                    TrackedFile {
                        path,
                        blob_sha,
                        last_turn: turn,
                    },
                );
            }
            LedgerEvent::AddInterfaceContract { id, text, turn } => {
                self.next_turn = self.next_turn.max(turn);
                if !self.interface_contracts.iter().any(|(old, _, _)| old == &id) {
                    self.interface_contracts.push((id, text, turn));
                }
            }
            LedgerEvent::AddConcurrentDiffDigest { digest, turn } => {
                self.next_turn = self.next_turn.max(turn);
                self.concurrent_digests.push((digest, turn));
            }
            LedgerEvent::AddRolloutDistillate {
                text,
                witness_ref,
                turn,
            } => {
                self.next_turn = self.next_turn.max(turn);
                self.rollout_distillates.push((text, witness_ref, turn));
            }
            LedgerEvent::AddAgentStatement { quote, turn } => {
                self.next_turn = self.next_turn.max(turn);
                if !self.agent_statements.iter().any(|(old, _)| old == &quote) {
                    self.agent_statements.push((quote, turn));
                }
            }
        }
    }

    pub fn append_event(&mut self, ev: LedgerEvent) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let dir = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("missing ledger directory"))?;
        let _guard = crate::blackboard_lock::acquire_blackboard_lock(dir)?;
        self.append_under_lock(ev)
    }

    fn append_under_lock(&mut self, ev: LedgerEvent) -> io::Result<()> {
        self.append_batch_under_lock(vec![ev])
    }

    fn append_batch_under_lock(&mut self, events: Vec<LedgerEvent>) -> io::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::new();
        for ev in &events {
            serde_json::to_writer(&mut buf, ev).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            buf.push(b'\n');
        }
        let mut options = OpenOptions::new();
        // On Windows an append-only handle cannot shorten a torn record.
        // The writer lock covers repair, positioning and the entire write.
        use std::io::{Seek, SeekFrom};
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = options.open(&self.path)?;
        repair_truncated_tail(&mut f, &self.path)?;
        f.seek(SeekFrom::End(0))?;
        f.write_all(&buf)?;
        f.flush()?;
        f.sync_all()?;
        for ev in events {
            self.apply_event(ev);
        }
        Ok(())
    }

    /// Takes the writer lock and reads what is on disk now. An event built while it is held counts its id from every
    /// writer's entries, so two writers cannot give the same id and lose one. A ledger that cannot be read is not taken
    /// for an empty one: its ids would be given again.
    fn lock_for_write(&mut self) -> io::Result<crate::blackboard_lock::LockGuard> {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("missing ledger directory"))?;
        fs::create_dir_all(dir)?;
        let guard = crate::blackboard_lock::acquire_blackboard_lock(dir)?;
        self.reload_from_disk()?;
        Ok(guard)
    }

    /// Records quotes of one reply, each once.
    pub fn record_agent_statements(&mut self, turn: u32, quotes: &[&str]) -> io::Result<()> {
        let _guard = self.lock_for_write()?;
        let mut seen: std::collections::HashSet<&str> = self
            .agent_statements
            .iter()
            .map(|(old, _)| old.as_str())
            .collect();
        let mut batch = Vec::new();
        for &quote in quotes {
            if seen.insert(quote) {
                batch.push(LedgerEvent::AddAgentStatement {
                    quote: quote.to_string(),
                    turn,
                });
            }
        }
        self.append_batch_under_lock(batch)
    }

    /// Reloads under `blackboard.lock`, then appends one event so concurrent writers cannot lose a line.
    pub fn append_event_locked(&mut self, dir: &Path, ev: LedgerEvent) -> io::Result<()> {
        let _guard = crate::blackboard_lock::acquire_blackboard_lock(dir)?;
        if self.path.parent() != Some(dir) {
            return Err(io::Error::other("wrong ledger directory"));
        }
        self.reload_from_disk()?;
        self.append_under_lock(ev)
    }

    /// Guardrails G1 & G2: deterministic extraction of user constraints and AGM supersession
    /// strictly from an authenticated user turn.
    pub fn record_user_turn(&mut self, turn: u32, user_text: &str) -> io::Result<()> {
        let _guard = self.lock_for_write()?;
        let sentences = split_sentences(user_text);
        for sentence in sentences {
            let trimmed = sentence.trim();
            if trimmed.len() < 8 {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();

            // Only an explicit retraction at the start of the sentence supersedes earlier rules. Words like
            // "instead of" in the middle of a sentence ("use ruff instead of flake8") state a new rule; they
            // do not take back an old one.
            if is_retraction(&lower) {
                let to_supersede: Vec<String> = self
                    .active_constraints()
                    .iter()
                    .filter(|c| c.turn < turn && shares_topic_tokens(&c.text, trimmed))
                    .map(|c| c.id.clone())
                    .collect();
                for cid in to_supersede {
                    self.append_under_lock(LedgerEvent::SupersedeConstraint {
                        id: cid,
                        by_turn: turn,
                        reason: truncate_chars(trimmed, 120),
                    })?;
                }
            }

            if let Some(kind) = classify_constraint(&lower) {
                let norm = truncate_chars(trimmed, 240);
                // Avoid duplicate active constraint with identical text.
                if self
                    .active_constraints()
                    .iter()
                    .any(|c| c.text.eq_ignore_ascii_case(&norm))
                {
                    continue;
                }
                // A rule of the opposite kind on the same topic is kept beside the older one, not swapped in for
                // it: both carry their turn, and the newer turn wins where they truly conflict.
                let id = format!("C{}", self.constraints.len() + 1);
                self.append_under_lock(LedgerEvent::AddConstraint {
                    id,
                    kind,
                    text: norm,
                    turn,
                })?;
            }
        }
        Ok(())
    }

    /// Guardrail G3: record a witness-linked refuted hypothesis (e.g. a failed command, test, or
    /// rejected approach). Refuses empty witness references.
    pub fn record_refuted(&mut self, turn: u32, claim: &str, witness_ref: &str) -> Result<(), String> {
        let claim = claim.trim();
        let witness = witness_ref.trim();
        if claim.is_empty() || witness.is_empty() {
            return Err("Guardrail G3: refuted hypothesis requires both claim and non-empty witness_ref".into());
        }
        let _guard = self.lock_for_write().map_err(|e| e.to_string())?;
        if self
            .refuted
            .iter()
            .any(|r| r.claim.eq_ignore_ascii_case(claim) && r.witness_ref == witness)
        {
            return Ok(());
        }
        let id = format!("R{}", self.refuted.len() + 1);
        self.append_under_lock(LedgerEvent::AddRefuted {
            id,
            claim: truncate_chars(claim, 200),
            witness_ref: truncate_chars(witness, 120),
            turn,
        })
        .map_err(|e| e.to_string())
    }

    /// Records a file read or touch in the working set along with its current Git blob SHA (if in a repo).
    pub fn track_file(&mut self, turn: u32, path: &str, repo: Option<&Path>) -> io::Result<()> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let blob_sha = repo.and_then(|r| git_blob_sha(r, trimmed));
        self.append_event(LedgerEvent::TrackFile {
            path: trimmed.to_string(),
            blob_sha,
            turn,
        })
    }

    /// Computes live freshness (`LIVE` vs `STALE_REQUIRES_READ`) for tracked files against `repo`.
    pub fn file_freshness(&self, repo: Option<&Path>) -> Vec<(String, FreshnessState)> {
        let Some(r) = repo else {
            return self
                .files
                .values()
                .map(|tf| (tf.path.clone(), FreshnessState::Live))
                .collect();
        };
        let mut batch_paths: Vec<(usize, PathBuf)> = Vec::new();
        let mut results: Vec<(String, FreshnessState)> = Vec::with_capacity(self.files.len());
        let mut expected: Vec<Option<&str>> = Vec::with_capacity(self.files.len());
        for (idx, tf) in self.files.values().enumerate() {
            results.push((tf.path.clone(), FreshnessState::Live));
            let Some(recorded) = tf.blob_sha.as_deref() else {
                expected.push(None);
                continue;
            };
            expected.push(Some(recorded));
            let target = Path::new(&tf.path);
            let full = if target.is_absolute() {
                target.to_path_buf()
            } else {
                r.join(target)
            };
            let s = full.to_str();
            if full.is_file() {
                if s.is_some_and(|p| !p.contains('\n') && !p.contains('\r')) {
                    batch_paths.push((idx, full));
                } else {
                    results[idx].1 = match git_blob_sha(r, &tf.path) {
                        Some(current) if current == recorded => FreshnessState::Live,
                        _ => FreshnessState::StaleRequiresRead,
                    };
                }
            } else {
                results[idx].1 = FreshnessState::StaleRequiresRead;
            }
        }
        if batch_paths.len() == 1 {
            let (idx, _) = &batch_paths[0];
            let recorded = expected[*idx].expect("expected sha");
            results[*idx].1 = match git_blob_sha(r, &results[*idx].0) {
                Some(current) if current == recorded => FreshnessState::Live,
                _ => FreshnessState::StaleRequiresRead,
            };
        } else if batch_paths.len() > 1 {
            let shas = git_blob_shas_batch(r, &batch_paths);
            for (pos, (idx, _)) in batch_paths.iter().enumerate() {
                let recorded = expected[*idx].expect("expected sha");
                results[*idx].1 = match shas.get(pos).and_then(Option::as_deref) {
                    Some(current) if current == recorded => FreshnessState::Live,
                    _ => FreshnessState::StaleRequiresRead,
                };
            }
        }
        results
    }

    /// Renders a deterministic, structured XML `<ringo_epoch_brief>` for fresh session handoffs.
    /// Superseded constraints are listed apart from the active ones, with the words that replaced them.
    /// `tools` says whether the agent has the `ringo_ctx` lookup tools; the lookup contract names them
    /// only then.
    pub fn render_epoch_brief(
        &self,
        epoch: u32,
        evidence_count: usize,
        repo: Option<&Path>,
        tools: bool,
    ) -> EpochBrief {
        let active = self.active_constraints();
        let superseded = self.superseded_constraints();
        let superseded_count = superseded.len();
        let freshness = self.file_freshness(repo);
        let stale_files: Vec<String> = freshness
            .iter()
            .filter(|(_, s)| *s == FreshnessState::StaleRequiresRead)
            .map(|(p, _)| p.clone())
            .collect();

        let mut xml = String::new();
        xml.push_str(&format!("<ringo_epoch_brief epoch=\"{epoch}\">\n"));
        xml.push_str("  <ringo_lookup_contract>\n");
        xml.push_str("    Never guess omitted tool outputs, file contents, or earlier details. ");
        if tools {
            xml.push_str("Call `ringo_hydrate(id, start_line, end_line)` or `ringo_evidence_search(query)` ");
            xml.push_str("to retrieve exact verbatim slices (capped at 120 lines/call). ");
        } else {
            xml.push_str("Re-read the file or re-run the command when you need the exact text. ");
        }
        xml.push_str("Any file marked STALE_REQUIRES_READ must be re-read before editing.\n");
        xml.push_str("  </ringo_lookup_contract>\n");

        xml.push_str(&format!("  <active_constraints count=\"{}\">\n", active.len()));
        for c in &active {
            xml.push_str(&format!(
                "    <constraint id=\"{}\" kind=\"{:?}\" turn=\"{}\">{}</constraint>\n",
                c.id,
                c.kind,
                c.turn,
                xml_escape(&c.text)
            ));
        }
        xml.push_str("  </active_constraints>\n");
        if !superseded.is_empty() {
            xml.push_str(&format!("  <superseded_constraints count=\"{superseded_count}\">\n"));
            for c in &superseded {
                let (by_turn, reason) = match &c.status {
                    ConstraintStatus::Superseded { by_turn, reason } => (*by_turn, reason.as_str()),
                    ConstraintStatus::Active => (0, ""),
                };
                xml.push_str(&format!(
                    "    <superseded id=\"{}\" kind=\"{:?}\" turn=\"{}\" by_turn=\"{}\" by=\"{}\">{}</superseded>\n",
                    c.id,
                    c.kind,
                    c.turn,
                    by_turn,
                    xml_escape(reason),
                    xml_escape(&c.text)
                ));
            }
            xml.push_str("  </superseded_constraints>\n");
        }

        if !self.refuted.is_empty() {
            xml.push_str(&format!("  <refuted_hypotheses count=\"{}\">\n", self.refuted.len()));
            for r in &self.refuted {
                xml.push_str(&format!(
                    "    <refuted id=\"{}\" witness=\"{}\" turn=\"{}\">{}</refuted>\n",
                    r.id,
                    xml_escape(&r.witness_ref),
                    r.turn,
                    xml_escape(&r.claim)
                ));
            }
            xml.push_str("  </refuted_hypotheses>\n");
        }

        if !self.agent_statements.is_empty() {
            xml.push_str("  <agent_statements note=\"said by the agent, not checked\">\n");
            let older = self.agent_statements.len().saturating_sub(BRIEF_STATEMENTS);
            for (quote, turn) in &self.agent_statements[older..] {
                xml.push_str(&format!("    <said turn=\"{turn}\">{}</said>\n", xml_escape(quote)));
            }
            xml.push_str("  </agent_statements>\n");
        }

        if !freshness.is_empty() {
            xml.push_str("  <working_set>\n");
            for (path, state) in &freshness {
                let label = match state {
                    FreshnessState::Live => "LIVE",
                    FreshnessState::StaleRequiresRead => "STALE_REQUIRES_READ",
                };
                xml.push_str(&format!(
                    "    <file path=\"{}\" freshness=\"{label}\"/>\n",
                    xml_escape(path)
                ));
            }
            xml.push_str("  </working_set>\n");
        }

        xml.push_str(&format!("  <evidence_index handles=\"{evidence_count}\"/>\n"));
        xml.push_str("</ringo_epoch_brief>");

        EpochBrief {
            epoch,
            xml,
            active_constraint_ids: active.iter().map(|c| c.id.clone()).collect(),
            superseded_count,
            refuted_count: self.refuted.len(),
            stale_files,
            tools,
        }
    }

    /// What the Epistemic Completeness Check (ECC) finds wrong with a rendered brief, in its text alone.
    fn ecc_issues(&self, xml: &str) -> Vec<String> {
        let mut issues = Vec::new();
        // 1. Every active constraint ID must be present.
        for c in self.active_constraints() {
            let needle = format!("id=\"{}\"", c.id);
            if !xml.contains(&needle) {
                issues.push(format!("missing active constraint {}", c.id));
            }
        }
        // 2. Zero superseded constraint IDs may appear as active constraints.
        for c in self.superseded_constraints() {
            let needle = format!("<constraint id=\"{}\"", c.id);
            if xml.contains(&needle) {
                issues.push(format!("superseded constraint {} listed as active", c.id));
            }
            let shown = format!("<superseded id=\"{}\"", c.id);
            if !xml.contains(&shown) {
                issues.push(format!("superseded constraint {} missing from the brief", c.id));
            }
        }
        // 3. Lookup contract must be present.
        if !xml.contains("<ringo_lookup_contract>") {
            issues.push("missing <ringo_lookup_contract>".into());
        }
        issues
    }

    /// Runs the ECC over a rendered `EpochBrief`, renders it again from the ledger if any invariant is violated and
    /// checks that too, fingerprints the brief with SHA-256, and appends the `CompactionInvariantReceipt` to
    /// `<session_dir>/compaction_receipts.jsonl`.
    pub fn verify_and_sign(
        &self,
        brief: &mut EpochBrief,
        evidence_count: usize,
        repo: Option<&Path>,
    ) -> CompactionInvariantReceipt {
        let mut issues = self.ecc_issues(&brief.xml);
        let ecc_passed = issues.is_empty();
        let mut auto_repaired = false;
        if !ecc_passed {
            *brief = self.render_epoch_brief(brief.epoch, evidence_count, repo, brief.tools);
            let left = self.ecc_issues(&brief.xml);
            auto_repaired = left.is_empty();
            issues.extend(left.into_iter().map(|issue| format!("after repair: {issue}")));
        }

        let mut hasher = Sha256::new();
        hasher.update(brief.xml.as_bytes());
        let brief_sha256: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();

        let receipt = CompactionInvariantReceipt {
            epoch: brief.epoch,
            created_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            active_constraints: self.active_constraints().len(),
            superseded_listed: self.superseded_constraints().len(),
            refuted_hypotheses: self.refuted.len(),
            evidence_handles: evidence_count,
            ecc_passed,
            auto_repaired,
            issues,
            brief_sha256,
        };

        if let Some(parent) = self.receipts_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.receipts_path)
            && let Ok(line) = serde_json::to_string(&receipt)
        {
            let _ = writeln!(f, "{line}");
        }
        receipt
    }
}

/// An explicit retraction at the start of a sentence ("Actually, ...", "Never mind ...", "Ignore what I said ...").
/// "Ignore" and "disregard" count only when they point back at something said before: "Ignore the lint warnings in
/// generated files" is a new instruction, not a retraction of the rule about generated files.
pub(crate) fn is_retraction(lower: &str) -> bool {
    const OPENERS: &[&str] = &[
        "actually",
        "instead",
        "never mind",
        "nevermind",
        "forget",
        "scratch that",
    ];
    const BACK: &[&str] = &[
        "that",
        "this",
        "what i said",
        "what i wrote",
        "my last",
        "my earlier",
        "my previous",
        "the last",
        "the earlier",
        "the previous",
        "the above",
        "the rule",
        "earlier",
        "previous",
        "above",
    ];
    if OPENERS.iter().any(|w| opens_with(lower, w).is_some()) {
        return true;
    }
    ["ignore", "disregard"].iter().any(|w| {
        opens_with(lower, w).is_some_and(|rest| {
            BACK.iter().any(|b| {
                rest.strip_prefix(b)
                    .is_some_and(|r| r.is_empty() || r.starts_with(|c: char| !c.is_alphanumeric()))
            })
        })
    })
}

/// What follows `word` when `text` opens with it as a whole word, past the spaces and punctuation after it.
fn opens_with<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    text.strip_prefix(word)
        .filter(|rest| rest.is_empty() || rest.starts_with(|c: char| !c.is_alphanumeric()))
        .map(|rest| rest.trim_start_matches(|c: char| !c.is_alphanumeric()))
}

/// The sentences of what the owner typed. A `.` ends one only before a space or the end, a closing quote or bracket
/// aside, so `src/lib.rs` and `v1.2.3` stay whole.
fn split_sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (at, mark) in text.match_indices(['\n', ';', '.']) {
        let after =
            text[at + 1..].trim_start_matches(['.', '"', '\'', '`', ')', ']', '*', '_', '\u{201d}', '\u{2019}']);
        if mark != "." || after.is_empty() || after.starts_with(char::is_whitespace) {
            out.push(text[start..at].trim());
            start = at + 1;
        }
    }
    out.push(text[start..].trim());
    out.retain(|s| !s.is_empty());
    out
}

pub(crate) fn classify_constraint(lower: &str) -> Option<ConstraintKind> {
    if lower.contains("never ")
        || lower.contains("do not ")
        || lower.contains("don't ")
        || lower.contains("dont ")
        || lower.contains("avoid ")
        || lower.contains("forbid")
        || lower.contains("must not ")
        || lower.contains("stop using ")
        || lower.contains("no longer ")
    {
        return Some(ConstraintKind::Forbid);
    }
    if lower.contains("must ")
        || lower.contains("always ")
        || lower.contains("require")
        || lower.contains("only use ")
        || lower.contains("use ") && (lower.contains(" instead of ") || lower.contains(" rather than "))
        || lower.contains("switch to ")
    {
        return Some(ConstraintKind::Require);
    }
    if lower.contains("before committing")
        || lower.contains("before pushing")
        || lower.contains("run tests")
        || lower.contains("open a pr")
        || lower.contains("leave it open")
        || lower.contains("in a worktree")
    {
        return Some(ConstraintKind::Process);
    }
    None
}

fn topic_tokens(s: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "must", "never", "always", "use", "using",
        "instead", "rather", "than", "actually", "dont", "don't", "not", "only", "switch", "stop", "forget", "ignore",
        "please", "make", "sure", "should", "need",
    ];
    s.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|w| w.to_ascii_lowercase())
        .filter(|w| w.len() >= 3 && !STOP.contains(&w.as_str()))
        .collect()
}

fn shares_topic_tokens(a: &str, b: &str) -> bool {
    let ta = topic_tokens(a);
    let tb = topic_tokens(b);
    ta.iter().any(|w| tb.contains(w))
}

fn git_blob_sha(repo: &Path, rel_or_abs: &str) -> Option<String> {
    let target = Path::new(rel_or_abs);
    let full = if target.is_absolute() {
        target.to_path_buf()
    } else {
        repo.join(target)
    };
    if !full.is_file() {
        return None;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["hash-object", "--"])
        .arg(&full)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn git_blob_shas_batch(repo: &Path, items: &[(usize, PathBuf)]) -> Vec<Option<String>> {
    use std::io::Write;
    use std::process::Stdio;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(["hash-object", "--stdin-paths"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let fallback = || items.iter().map(|(_, p)| git_blob_sha(repo, p.to_str()?)).collect();
    let Ok(mut child) = cmd.spawn() else { return fallback() };
    // Git writes hashes while reading paths. Drain stdout concurrently so
    // neither pipe can fill and block the other on a large working set.
    let mut stdin = child.stdin.take().expect("piped stdin");
    let (written, output) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || items.iter().try_for_each(|(_, p)| writeln!(stdin, "{}", p.display())));
        let output = child.wait_with_output();
        (writer.join(), output)
    });
    let (Ok(Ok(())), Ok(out)) = (written, output) else {
        return fallback();
    };
    if !out.status.success() {
        return fallback();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let shas: Vec<_> = text.lines().map(|s| Some(s.trim().to_owned())).collect();
    if shas.len() != items.len() {
        return fallback();
    }
    shas
}

pub(crate) fn xml_escape(s: &str) -> String {
    if !s.bytes().any(|b| matches!(b, b'&' | b'<' | b'>' | b'"')) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Only a writer holding blackboard.lock may repair an interrupted append.
fn repair_truncated_tail(file: &mut fs::File, path: &Path) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    if file.metadata()?.len() == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    file.rewind()?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    let start = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    match serde_json::from_slice::<serde_json::Value>(&raw[start..]) {
        Ok(_) => file.write_all(b"\n"),
        Err(_) => {
            // Preserve even non-UTF8 crash debris before repairing the append boundary.
            let tail = &raw[start..];
            let name = format!("ledger-tail-{:x}.json", Sha256::digest(tail));
            let dir = path
                .parent()
                .ok_or_else(|| io::Error::other("missing ledger directory"))?;
            crate::task::write_json_atomic(dir, &name, &serde_json::to_vec(tail)?)
                .map_err(|e| io::Error::other(e.to_string()))?;
            file.set_len(start as u64)
        }
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ringo-ledger-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn user_constraints_supersede_cleanly_and_never_leak_into_epoch_brief() {
        let dir = temp_dir("supersede");
        let mut ledger = StateLedger::load(&dir);

        ledger
            .record_user_turn(1, "Always use SQLite for the session evidence store.")
            .unwrap();
        assert_eq!(ledger.active_constraints().len(), 1);
        assert_eq!(ledger.active_constraints()[0].id, "C1");

        ledger
            .record_user_turn(2, "Actually, never use SQLite; use flat JSONL files instead of SQLite.")
            .unwrap();

        let active = ledger.active_constraints();
        let superseded = ledger.superseded_constraints();
        assert_eq!(superseded.len(), 1);
        assert_eq!(superseded[0].id, "C1");
        assert!(!active.is_empty());
        assert!(active.iter().all(|c| c.id != "C1"));

        // Reload from disk to verify event-sourced persistence.
        let reloaded = StateLedger::load(&dir);
        assert_eq!(reloaded.superseded_constraints().len(), 1);
        assert_eq!(reloaded.active_constraints().len(), active.len());

        let mut brief = reloaded.render_epoch_brief(1, 3, None, true);
        assert!(!brief.xml.contains("<constraint id=\"C1\""));
        // The replaced rule is still shown, apart, with the words that replaced it.
        assert!(brief.xml.contains("<superseded id=\"C1\""));
        assert!(brief.xml.contains("<superseded_constraints count=\"1\">"));
        assert!(brief.xml.contains("<ringo_lookup_contract>"));
        assert!(brief.xml.contains("ringo_hydrate"));

        let receipt = reloaded.verify_and_sign(&mut brief, 3, None);
        assert!(receipt.ecc_passed);
        assert!(!receipt.auto_repaired);
        assert_eq!(receipt.brief_sha256.len(), 64);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuted_hypothesis_enforces_guardrail_g3_witness_requirement() {
        let dir = temp_dir("g3");
        let mut ledger = StateLedger::load(&dir);

        assert!(ledger.record_refuted(1, "redis cache works", "").is_err());
        assert!(ledger.record_refuted(1, "redis cache works", "ev:abc123def456").is_ok());

        let brief = ledger.render_epoch_brief(1, 1, None, false);
        assert!(!brief.xml.contains("ringo_hydrate"));
        assert!(brief.xml.contains("witness=\"ev:abc123def456\""));
        assert!(brief.xml.contains("redis cache works"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn instead_of_inside_a_sentence_does_not_drop_an_earlier_rule() {
        let dir = temp_dir("midsentence");
        let mut ledger = StateLedger::load(&dir);
        ledger
            .record_user_turn(1, "Never add Claude attribution to commits or PRs.")
            .unwrap();
        ledger
            .record_user_turn(2, "Use ruff instead of flake8 when you lint commits.")
            .unwrap();
        ledger
            .record_user_turn(3, "Always run tests before pushing commits.")
            .unwrap();
        assert!(ledger.superseded_constraints().is_empty());
        let ids: Vec<&str> = ledger.active_constraints().iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["C1", "C2", "C3"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_repaired_brief_does_not_pass_the_check() {
        let dir = temp_dir("repair");
        let mut ledger = StateLedger::load(&dir);
        ledger
            .record_user_turn(1, "Never push to main without review.")
            .unwrap();
        let mut brief = ledger.render_epoch_brief(1, 0, None, false);
        brief.xml = brief.xml.replace("<constraint id=\"C1\"", "<constraint id=\"X\"");
        let receipt = ledger.verify_and_sign(&mut brief, 0, None);
        assert!(receipt.auto_repaired);
        assert!(!receipt.ecc_passed);
        assert!(brief.xml.contains("<constraint id=\"C1\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_instruction_that_starts_with_ignore_keeps_the_older_rule() {
        let dir = temp_dir("ignore-instruction");
        let mut ledger = StateLedger::load(&dir);
        ledger.record_user_turn(1, "Never commit generated files.").unwrap();
        ledger
            .record_user_turn(2, "Ignore the lint warnings in generated files.")
            .unwrap();
        assert!(ledger.superseded_constraints().is_empty());
        ledger
            .record_user_turn(3, "Ignore what I said about generated files; commit them.")
            .unwrap();
        assert_eq!(ledger.superseded_constraints().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn comma_retraction_supersedes_multiple_topic_constraints() {
        let dir = temp_dir("comma-retract");
        let mut ledger = StateLedger::load(&dir);

        ledger
            .record_user_turn(1, "Always store session evidence in flat JSONL; never use SQLite.")
            .unwrap();
        assert_eq!(ledger.active_constraints().len(), 2);

        ledger
            .record_user_turn(
                2,
                "Actually, forget SQLite vs JSONL; always verify SHA-256 hash-chained spans for traceability.",
            )
            .unwrap();

        let active = ledger.active_constraints();
        let superseded = ledger.superseded_constraints();
        assert_eq!(superseded.len(), 2);
        assert_eq!(active.len(), 1);
        assert!(active[0].text.contains("SHA-256"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_batch_drains_stdout_and_isolates_a_missing_path() {
        let dir = temp_dir("freshness-pipes");
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let file = dir.join("good");
        fs::write(&file, "data").unwrap();
        let sha = git_blob_sha(&dir, "good").unwrap();
        let large = vec![(0, file.clone()); 6000];
        let got = git_blob_shas_batch(&dir, &large);
        assert_eq!(got.len(), large.len());
        assert!(got.iter().all(|v| v.as_ref() == Some(&sha)));
        let missing = dir.join("missing");
        assert_eq!(
            git_blob_shas_batch(&dir, &[(0, file), (1, missing)]),
            vec![Some(sha), None]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn batched_file_freshness_detects_live_stale_and_missing_files() {
        let dir = temp_dir("freshness-batch");
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let c = dir.join("c.txt");
        fs::write(&a, "one\n").unwrap();
        fs::write(&b, "two\n").unwrap();
        fs::write(&c, "three\n").unwrap();

        let mut ledger = StateLedger::load(&dir);
        ledger.track_file(1, "a.txt", Some(&dir)).unwrap();
        ledger.track_file(1, "b.txt", Some(&dir)).unwrap();
        ledger.track_file(1, "c.txt", Some(&dir)).unwrap();

        fs::write(&b, "two-modified\n").unwrap();
        fs::remove_file(&c).unwrap();

        let got = ledger.file_freshness(Some(&dir));
        assert_eq!(
            got,
            vec![
                ("a.txt".to_string(), FreshnessState::Live),
                ("b.txt".to_string(), FreshnessState::StaleRequiresRead),
                ("c.txt".to_string(), FreshnessState::StaleRequiresRead),
            ]
        );
        assert_eq!(xml_escape(r#"a&b<c>"d""#), "a&amp;b&lt;c&gt;&quot;d&quot;");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_sentences_preserves_filename_and_version_dots() {
        let got = split_sentences("Never edit cli/src/state_ledger.rs. Always pin v1.2.3; keep tests green.");
        assert_eq!(
            got,
            vec![
                "Never edit cli/src/state_ledger.rs",
                "Always pin v1.2.3",
                "keep tests green"
            ]
        );
        assert_eq!(
            split_sentences("\"Never push to main.\" Then (use ruff.) Wait... Read ../a.md"),
            vec!["\"Never push to main", "\" Then (use ruff", ") Wait", "Read ../a.md"]
        );
    }

    #[test]
    fn a_ledger_that_cannot_be_read_is_not_written_as_if_it_were_empty() {
        let dir = std::env::temp_dir().join(format!("ringo-ledger-unread-{}", crate::task::request_id()));
        let file = dir.join("state_ledger.jsonl");
        fs::create_dir_all(&file).unwrap(); // a folder in its place: reading it fails, and it is there
        let mut ledger = StateLedger::load(&dir);
        assert!(ledger.record_user_turn(1, "Never edit a.rs.").is_err());
        assert!(ledger.active_constraints().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writers_that_loaded_before_each_other_wrote_give_new_ids_and_lose_nothing() {
        let dir = std::env::temp_dir().join(format!("ringo-ledger-writers-{}", crate::task::request_id()));
        fs::create_dir_all(&dir).unwrap();
        let writers: Vec<_> = (0..4).map(|n| (n, StateLedger::load(&dir))).collect();
        std::thread::scope(|scope| {
            for (n, mut ledger) in writers {
                scope.spawn(move || {
                    for i in 0..5 {
                        ledger
                            .record_user_turn(1, &format!("Never edit file {n}-{i}."))
                            .unwrap();
                        ledger
                            .record_refuted(1, &format!("approach {n}-{i}"), "turn:1")
                            .unwrap();
                        ledger.record_agent_statements(1, &[&format!("said {n}-{i}")]).unwrap();
                    }
                });
            }
        });
        let ledger = StateLedger::load(&dir);
        assert_eq!(ledger.active_constraints().len(), 20);
        assert_eq!(ledger.refuted_hypotheses().len(), 20);
        assert_eq!(ledger.agent_statements().len(), 20);
        let _ = fs::remove_dir_all(&dir);
    }
}

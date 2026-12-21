//! Live MO-3 control plane: load a graph, dispatch isolated worktrees, verify workers, merge, and undo.
//!
//! These commands make zero model calls. A worker turn still starts only when the owner asks for one.

use crate::Agent;
use crate::blackboard_lock;
use crate::guardrails;
use crate::htn::{self, DispatchPlan, HtnGraph, NodeState, Spillover};
use crate::interface_digest;
use crate::receipt_routing::{self, ReceiptRecord};
use crate::state_ledger::{LedgerEvent, StateLedger};
use crate::task::{MergeUndoReceipt, WorktreeRef};
use crate::verify_gate::{self, GateVerdict};
use crate::worktree::WorktreeManager;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_SCAN_BYTES: u64 = 256 * 1024;

#[derive(Debug)]
pub struct Orchestrator {
    repo: PathBuf,
    task_dir: PathBuf,
    worktrees: WorktreeManager,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct VerifiedState {
    commits: BTreeMap<String, String>,
    merged: BTreeSet<String>,
    trusted_checks: BTreeSet<String>,
    /// Node ids merged by each merge commit, so undo forgets only that merge's nodes.
    #[serde(default)]
    merges: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct NodeStatus {
    pub id: String,
    pub state: NodeState,
    pub vendor: String,
    pub worktree: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct OrchestrateStatus {
    pub nodes: Vec<NodeStatus>,
    pub plan: DispatchPlanView,
}

#[derive(Clone, Debug, Serialize)]
pub struct DispatchPlanView {
    pub running: Vec<String>,
    pub serialized: Vec<String>,
    pub pending: Vec<String>,
    pub rebase: Vec<String>,
}

impl From<DispatchPlan> for DispatchPlanView {
    fn from(plan: DispatchPlan) -> Self {
        Self {
            running: plan.running,
            serialized: plan.serialized,
            pending: plan.pending,
            rebase: plan.rebase,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CompleteReport {
    pub node_id: String,
    pub verdict: GateVerdict,
    pub digest: String,
    pub hollow: Vec<String>,
    pub commit: Option<String>,
}

impl Orchestrator {
    pub fn open(repo: &Path, task_dir: &Path) -> Result<Self, String> {
        let worktrees = WorktreeManager::new(repo, task_dir)?;
        Ok(Self {
            repo: git_fs_path(&repo.canonicalize().map_err(|e| format!("{}: {e}", repo.display()))?),
            task_dir: worktrees.task_dir().to_path_buf(),
            worktrees,
        })
    }

    pub fn load_graph_file(&self, path: &Path) -> Result<HtnGraph, String> {
        let _locks = self.lock()?;
        let mut graph = htn::load_graph(path)?;
        if graph.nodes.is_empty() {
            return Err("graph has no nodes".into());
        }
        for node in &mut graph.nodes {
            if !matches!(node.state, NodeState::PendingDecomposition | NodeState::Ready) {
                return Err("imported graphs may only declare pending or ready nodes".into());
            }
            if node.worktree.is_some() {
                return Err("imported graphs cannot carry worktree paths".into());
            }
            node.state = NodeState::Ready;
            node.worktree = None;
        }
        htn::save_graph(&self.task_dir, &graph)?;
        self.save_verified(&VerifiedState::default())?;
        Ok(graph)
    }

    pub fn graph(&self) -> Result<HtnGraph, String> {
        htn::load_graph(&htn::graph_path(&self.task_dir))
    }

    pub fn plan(&self) -> Result<DispatchPlan, String> {
        Ok(htn::plan_dispatch(&self.ready_graph()?))
    }

    pub fn status(&self) -> Result<OrchestrateStatus, String> {
        let graph = self.graph()?;
        Ok(OrchestrateStatus {
            nodes: graph
                .nodes
                .iter()
                .map(|n| NodeStatus {
                    id: n.id.clone(),
                    state: n.state,
                    vendor: n.vendor.clone(),
                    worktree: n.worktree.clone(),
                })
                .collect(),
            plan: self.plan()?.into(),
        })
    }

    pub fn active_worktrees(&self) -> Result<Vec<WorktreeRef>, String> {
        self.worktrees.list_active()
    }

    /// Creates worktrees for the current dispatch plan and marks those nodes running.
    pub fn dispatch(&self) -> Result<Vec<WorktreeRef>, String> {
        let _locks = self.lock()?;
        let mut graph = self.ready_graph()?;
        let verified = self.load_verified()?;
        let plan = htn::plan_dispatch(&graph);
        let mut created = Vec::new();
        for id in &plan.running {
            let node = graph.node(id).ok_or("unknown node")?.clone();
            if node.depends_on.iter().any(|dep| !verified.merged.contains(dep)) {
                continue;
            }
            // Setup nodes run first; only non-setup work waits for every setup node to merge.
            if !node.setup
                && graph
                    .nodes
                    .iter()
                    .any(|n| n.setup && n.id != *id && !verified.merged.contains(&n.id))
            {
                continue;
            }
            let record = match self.worktrees.create(id) {
                Ok(record) => record,
                Err(why) if why.contains("already") => self.worktrees.record(id)?,
                Err(why) => return Err(why),
            };
            if let Some(node) = graph.node_mut(id) {
                node.state = NodeState::Running;
                node.worktree = Some(record.path.display().to_string());
            }
            created.push(record);
        }
        htn::save_graph(&self.task_dir, &graph)?;
        Ok(created)
    }

    pub fn worktree_for(&self, node_id: &str) -> Result<WorktreeRef, String> {
        self.worktrees.record(node_id)
    }

    /// Verifies one running worker, then records an immutable commit for merge.
    pub fn complete(&self, node_id: &str, trust_checks: bool) -> Result<CompleteReport, String> {
        let _locks = self.lock()?;
        let mut graph = self.graph()?;
        let node = graph.node(node_id).ok_or("unknown node")?.clone();
        if node.state != NodeState::Running {
            return Err(format!("{node_id} is not running"));
        }
        let tamper = self.worktrees.check_tamper(node_id, trust_checks)?;
        if tamper.verdict == GateVerdict::Blocked {
            if let Some(node) = graph.node_mut(node_id) {
                node.state = NodeState::Failed;
            }
            htn::save_graph(&self.task_dir, &graph)?;
            return Err(tamper.reason);
        }
        let record = self.worktrees.record(node_id)?;
        let changed = changed_paths(&record.path, &record.base_sha)?;
        if let Some(path) = changed.iter().find(|path| {
            node.readonly_globs.iter().any(|g| guardrails::path_matches(g, path))
                && !node.allowed_globs.iter().any(|g| guardrails::path_matches(g, path))
        }) {
            return self.fail_complete(&mut graph, node_id, format!("{path} is outside the worker scope"));
        }
        if let Some(path) = changed
            .iter()
            .find(|path| !node.allowed_globs.iter().any(|g| guardrails::path_matches(g, path)))
        {
            return self.fail_complete(&mut graph, node_id, format!("{path} is outside the worker scope"));
        }
        let full = worker_diff(&record.path, &record.base_sha, &changed)?;
        let hollow = verify_gate::scan_hollow_tests(&full);
        let digest = interface_digest::extract_digest(&full);
        if !hollow.is_empty() {
            if let Some(node) = graph.node_mut(node_id) {
                node.state = NodeState::Failed;
            }
            htn::save_graph(&self.task_dir, &graph)?;
            return Ok(CompleteReport {
                node_id: node_id.into(),
                verdict: GateVerdict::NeedsAttention,
                digest: digest.text,
                hollow: hollow.into_iter().map(|f| format!("{}: {}", f.path, f.kind)).collect(),
                commit: None,
            });
        }
        let commit = self.worktrees.commit_all(node_id, &format!("mo3 {node_id}"))?;
        let blackboard = self.task_dir.join("blackboard");
        fs::create_dir_all(&blackboard).map_err(|e| e.to_string())?;
        let mut ledger = StateLedger::load(&blackboard);
        ledger
            .append_event(LedgerEvent::AddInterfaceContract {
                id: format!("iface-{node_id}-{commit}"),
                text: digest.text.clone(),
                turn: 0,
            })
            .map_err(|e| e.to_string())?;
        ledger
            .append_event(LedgerEvent::AddConcurrentDiffDigest {
                digest: digest.text.clone(),
                turn: 0,
            })
            .map_err(|e| e.to_string())?;
        if let Some(node) = graph.node_mut(node_id) {
            node.state = NodeState::Verified;
        }
        htn::save_graph(&self.task_dir, &graph)?;
        let mut verified = self.load_verified()?;
        verified.commits.insert(node_id.into(), commit.clone());
        if trust_checks {
            verified.trusted_checks.insert(node_id.into());
        }
        self.save_verified(&verified)?;
        Ok(CompleteReport {
            node_id: node_id.into(),
            verdict: GateVerdict::Passed,
            digest: digest.text,
            hollow: Vec::new(),
            commit: Some(commit),
        })
    }

    pub fn merge(&self) -> Result<MergeUndoReceipt, String> {
        let ids = {
            let _locks = self.lock()?;
            let graph = self.graph()?;
            let verified = self.load_verified()?;
            let mut ids: Vec<String> = graph
                .nodes
                .iter()
                .filter(|n| n.state == NodeState::Verified && !verified.merged.contains(&n.id))
                .map(|n| n.id.clone())
                .collect();
            ids.sort();
            if ids.is_empty() {
                return Err("no verified workers to merge".into());
            }
            for id in &ids {
                let record = self.worktrees.record(id)?;
                let head = git_stdout(&record.path, &["rev-parse", "HEAD"])?;
                if verified.commits.get(id) != Some(&head) {
                    return Err(format!("{id} changed after verification"));
                }
            }
            (ids, verified.commits)
        };
        let (ids, commits) = ids;
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        // Merge exactly the verified commits: a worker that moved since is refused under the merge locks.
        let receipt = self.worktrees.merge_verified_commits(&refs, &commits)?;
        let _locks = self.lock()?;
        let mut verified = self.load_verified()?;
        verified.merges.insert(receipt.merge_commit_sha.clone(), ids.clone());
        verified.merged.extend(ids);
        self.save_verified(&verified)?;
        Ok(receipt)
    }

    pub fn undo(&self, receipt: &MergeUndoReceipt) -> Result<(), String> {
        self.worktrees.undo_last_merge(receipt)?;
        let _locks = self.lock()?;
        let mut verified = self.load_verified()?;
        match verified.merges.remove(&receipt.merge_commit_sha) {
            Some(ids) => {
                for id in ids {
                    verified.merged.remove(&id);
                }
            }
            // State written before merges were recorded: fall back to forgetting every merge.
            None => verified.merged.clear(),
        }
        self.save_verified(&verified)
    }

    pub fn prune(&self) -> Result<usize, String> {
        let _locks = self.lock()?;
        let graph = self.graph()?;
        let verified = self.load_verified()?;
        for node in &graph.nodes {
            let retire = matches!(node.state, NodeState::Failed | NodeState::Halted)
                || (node.state == NodeState::Verified && verified.merged.contains(&node.id));
            if retire {
                let _ = self.worktrees.retire(&node.id);
            }
        }
        self.worktrees.prune_orphans()
    }

    pub fn rate_limit(&self, node_id: &str, capped: &BTreeSet<String>) -> Result<Spillover, String> {
        let _locks = self.lock()?;
        let mut graph = self.graph()?;
        let node = graph.node(node_id).ok_or("unknown node")?.clone();
        let spill = htn::spillover_after_rate_limit(&node, capped);
        if let Some(node) = graph.node_mut(node_id) {
            match &spill {
                Spillover::Alternate { vendor, worktree } => {
                    node.vendor = vendor.clone();
                    node.worktree = worktree.clone();
                    node.state = NodeState::Ready;
                }
                Spillover::Pause { worktree } => {
                    node.worktree = worktree.clone();
                    node.state = NodeState::RateLimited;
                }
            }
        }
        htn::save_graph(&self.task_dir, &graph)?;
        Ok(spill)
    }

    pub fn pick_vendor(&self, receipts: &[ReceiptRecord], default: Agent, task_kind: &str) -> Agent {
        receipt_routing::select_auto_ducb(receipts, Some(&self.repo.to_string_lossy()), task_kind, default, 0.95).agent
    }

    fn ready_graph(&self) -> Result<HtnGraph, String> {
        let mut graph = self.graph()?;
        for node in &mut graph.nodes {
            if matches!(node.state, NodeState::Serialized | NodeState::NeedsRebase) {
                node.state = NodeState::Ready;
            }
        }
        Ok(graph)
    }

    fn fail_complete(&self, graph: &mut HtnGraph, node_id: &str, why: String) -> Result<CompleteReport, String> {
        if let Some(node) = graph.node_mut(node_id) {
            node.state = NodeState::Failed;
        }
        htn::save_graph(&self.task_dir, graph)?;
        Err(why)
    }

    fn lock(&self) -> Result<blackboard_lock::LockGuard, String> {
        blackboard_lock::acquire_task_lock(&self.task_dir).map_err(|e| e.to_string())
    }

    fn verified_path(&self) -> PathBuf {
        self.task_dir.join("htn/verified.json")
    }

    fn load_verified(&self) -> Result<VerifiedState, String> {
        match fs::read(self.verified_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(VerifiedState::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn save_verified(&self, state: &VerifiedState) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        crate::task::write_json_atomic(&self.task_dir.join("htn"), "verified.json", &bytes).map_err(|e| e.to_string())
    }
}

fn changed_paths(worktree: &Path, base: &str) -> Result<Vec<String>, String> {
    let mut paths = git_z(
        worktree,
        // --no-renames: a rename must also count its source path against the worker's scope.
        &["diff", "--name-only", "-z", "--no-ext-diff", "--no-renames", base],
    )?;
    paths.extend(git_z(worktree, &["ls-files", "-z", "--others", "--exclude-standard"])?);
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn worker_diff(worktree: &Path, base: &str, changed: &[String]) -> Result<String, String> {
    let mut full = git_stdout(worktree, &["diff", "--no-ext-diff", base])?;
    for path in changed {
        let file = worktree.join(path);
        let Ok(meta) = fs::symlink_metadata(&file) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_SCAN_BYTES {
            continue;
        }
        if git_stdout(worktree, &["ls-files", "--error-unmatch", path]).is_ok() {
            continue;
        }
        let text = fs::read_to_string(&file).map_err(|e| format!("{path}: {e}"))?;
        full.push_str(&format!("\n+++ b/{path}\n"));
        for line in text.lines() {
            full.push('+');
            full.push_str(line);
            full.push('\n');
        }
    }
    Ok(full)
}

fn git_fs_path(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(text) => PathBuf::from(crate::snapshot::git_path_text(text).as_ref()),
        None => path.to_path_buf(),
    }
}

fn git_z(repo: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(git_fs_path(repo))
        .args(["-c", "commit.gpgsign=false"]);
    for arg in args {
        cmd.arg(&*crate::snapshot::git_path_text(arg));
    }
    let out = cmd.output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect())
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(git_fs_path(repo))
        .args(["-c", "commit.gpgsign=false"]);
    for arg in args {
        cmd.arg(&*crate::snapshot::git_path_text(arg));
    }
    let out = cmd.output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// CLI entry: `ringo orchestrate [--repo PATH] --task-dir DIR COMMAND ...`
pub fn run_cli(args: &[String]) -> i32 {
    match run_cli_inner(args) {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(why) => {
            eprintln!("ringo orchestrate: {why}");
            2
        }
    }
}

fn run_cli_inner(args: &[String]) -> Result<String, String> {
    let mut repo = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut task_dir = None;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => {
                repo = PathBuf::from(args.get(i + 1).ok_or("--repo needs a path")?);
                i += 2;
            }
            "--task-dir" => {
                task_dir = Some(PathBuf::from(args.get(i + 1).ok_or("--task-dir needs a path")?));
                i += 2;
            }
            other => {
                rest.push(other.to_string());
                i += 1;
            }
        }
    }
    let task_dir = task_dir.ok_or(
        "usage: ringo orchestrate --task-dir DIR load|plan|dispatch|complete|merge|undo|prune|status|rate-limit ...",
    )?;
    let orch = Orchestrator::open(&repo, &task_dir)?;
    let cmd = rest.first().map(String::as_str).unwrap_or("status");
    match cmd {
        "load" => {
            let path = rest.get(1).ok_or("load needs a graph JSON path")?;
            let graph = orch.load_graph_file(Path::new(path))?;
            Ok(format!("loaded {} nodes\n", graph.nodes.len()))
        }
        "plan" => Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&DispatchPlanView::from(orch.plan()?)).unwrap()
        )),
        "dispatch" => {
            let created = orch.dispatch()?;
            let mut out = format!("dispatched {} workers\n", created.len());
            for record in created {
                out.push_str(&format!("  {} {}\n", record.node_id, record.path.display()));
            }
            Ok(out)
        }
        "complete" => {
            let node = rest.get(1).ok_or("complete needs a node id")?;
            let trust = rest.iter().any(|a| a == "--trust-checks");
            let report = orch.complete(node, trust)?;
            Ok(format!("{}\n", serde_json::to_string_pretty(&report).unwrap()))
        }
        "merge" => {
            let receipt = orch.merge()?;
            Ok(format!("{}\n", serde_json::to_string_pretty(&receipt).unwrap()))
        }
        "undo" => {
            let receipt = if let (Some(pre), Some(merge)) = (rest.get(1), rest.get(2)) {
                MergeUndoReceipt {
                    pre_merge_head_sha: pre.clone(),
                    merge_commit_sha: merge.clone(),
                }
            } else {
                let saved = fs::read(task_dir.join("htn/merge.json")).map_err(|e| e.to_string())?;
                let value: serde_json::Value = serde_json::from_slice(&saved).map_err(|e| e.to_string())?;
                serde_json::from_value(value.get("receipt").cloned().ok_or("merge receipt missing")?)
                    .map_err(|e| e.to_string())?
            };
            orch.undo(&receipt)?;
            Ok("undid last merge\n".into())
        }
        "prune" => Ok(format!("pruned {}\n", orch.prune()?)),
        "status" => Ok(format!("{}\n", serde_json::to_string_pretty(&orch.status()?).unwrap())),
        "rate-limit" => {
            let node = rest.get(1).ok_or("rate-limit needs a node id")?;
            let capped: BTreeSet<String> = rest.iter().skip(2).cloned().collect();
            Ok(format!("{:?}\n", orch.rate_limit(node, &capped)?))
        }
        other => Err(format!("unknown command {other}")),
    }
}

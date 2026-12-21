//! Live MO-3 control plane: load a graph, dispatch isolated worktrees, verify workers, merge, and undo.
//!
//! These commands make zero model calls. A worker turn still starts only when the owner asks for one.

use crate::Agent;
use crate::htn::{self, DispatchPlan, HtnGraph, NodeState, Spillover};
use crate::interface_digest;
use crate::receipt_routing::{self, ReceiptRecord};
use crate::state_ledger::{LedgerEvent, StateLedger};
use crate::task::{MergeUndoReceipt, WorktreeRef};
use crate::verify_gate::{self, GateVerdict};
use crate::worktree::WorktreeManager;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug)]
pub struct Orchestrator {
    repo: PathBuf,
    task_dir: PathBuf,
    worktrees: WorktreeManager,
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
}

impl Orchestrator {
    pub fn open(repo: &Path, task_dir: &Path) -> Result<Self, String> {
        Ok(Self {
            repo: repo.canonicalize().map_err(|e| format!("{}: {e}", repo.display()))?,
            task_dir: task_dir.to_path_buf(),
            worktrees: WorktreeManager::new(repo, task_dir)?,
        })
    }

    pub fn load_graph_file(&self, path: &Path) -> Result<HtnGraph, String> {
        let mut graph = htn::load_graph(path)?;
        if graph.nodes.is_empty() {
            return Err("graph has no nodes".into());
        }
        for node in &mut graph.nodes {
            if node.state == NodeState::PendingDecomposition && !node.setup {
                node.state = NodeState::Ready;
            }
            if node.setup && node.state == NodeState::PendingDecomposition {
                node.state = NodeState::Ready;
            }
        }
        htn::save_graph(&self.task_dir, &graph)?;
        Ok(graph)
    }

    pub fn graph(&self) -> Result<HtnGraph, String> {
        htn::load_graph(&htn::graph_path(&self.task_dir))
    }

    pub fn plan(&self) -> Result<DispatchPlan, String> {
        Ok(htn::plan_dispatch(&self.graph()?))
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

    /// Creates worktrees for the current dispatch plan and marks those nodes running.
    pub fn dispatch(&self) -> Result<Vec<WorktreeRef>, String> {
        let mut graph = self.graph()?;
        let plan = htn::plan_dispatch(&graph);
        let mut created = Vec::new();
        for id in &plan.running {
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
        for id in plan.serialized.iter().chain(plan.rebase.iter()) {
            if let Some(node) = graph.node_mut(id)
                && node.state == NodeState::Ready
            {
                node.state = if plan.rebase.contains(id) {
                    NodeState::NeedsRebase
                } else {
                    NodeState::Serialized
                };
            }
        }
        htn::save_graph(&self.task_dir, &graph)?;
        Ok(created)
    }

    pub fn worktree_for(&self, node_id: &str) -> Result<WorktreeRef, String> {
        self.worktrees.record(node_id)
    }

    /// Verifies one running worker from its worktree diff. Hollow tests fail the node.
    pub fn complete(&self, node_id: &str, trust_checks: bool) -> Result<CompleteReport, String> {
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
        let diff = git_stdout(&record.path, &["diff", "--no-ext-diff", &record.base_sha])?;
        let untracked = git_stdout(&record.path, &["ls-files", "--others", "--exclude-standard"])?;
        let mut full = diff;
        for path in untracked.lines().filter(|p| !p.is_empty()) {
            full.push_str(&format!("\n+++ b/{path}\n"));
            if let Ok(text) = fs::read_to_string(record.path.join(path)) {
                for line in text.lines() {
                    full.push('+');
                    full.push_str(line);
                    full.push('\n');
                }
            }
        }
        let hollow = verify_gate::scan_hollow_tests(&full);
        let digest = interface_digest::extract_digest(&full);
        let blackboard = self.task_dir.join("blackboard");
        let _ = fs::create_dir_all(&blackboard);
        let mut ledger = StateLedger::load(&blackboard);
        let _ = ledger.append_event(LedgerEvent::AddInterfaceContract {
            id: format!("iface-{node_id}"),
            text: digest.text.clone(),
            turn: 0,
        });
        let _ = ledger.append_event(LedgerEvent::AddConcurrentDiffDigest {
            digest: digest.text.clone(),
            turn: 0,
        });
        let failed = !hollow.is_empty();
        if let Some(node) = graph.node_mut(node_id) {
            node.state = if failed { NodeState::Failed } else { NodeState::Verified };
        }
        htn::save_graph(&self.task_dir, &graph)?;
        if failed {
            return Ok(CompleteReport {
                node_id: node_id.into(),
                verdict: GateVerdict::NeedsAttention,
                digest: digest.text,
                hollow: hollow.into_iter().map(|f| format!("{}: {}", f.path, f.kind)).collect(),
            });
        }
        Ok(CompleteReport {
            node_id: node_id.into(),
            verdict: GateVerdict::Passed,
            digest: digest.text,
            hollow: Vec::new(),
        })
    }

    pub fn merge(&self) -> Result<MergeUndoReceipt, String> {
        let graph = self.graph()?;
        let mut ids: Vec<&str> = graph
            .nodes
            .iter()
            .filter(|n| n.state == NodeState::Verified)
            .map(|n| n.id.as_str())
            .collect();
        ids.sort();
        if ids.is_empty() {
            return Err("no verified workers to merge".into());
        }
        for id in &ids {
            self.worktrees.commit_all(id, &format!("mo3 {id}"))?;
        }
        self.worktrees.merge_verified(&ids)
    }

    pub fn undo(&self, receipt: &MergeUndoReceipt) -> Result<(), String> {
        self.worktrees.undo_last_merge(receipt)
    }

    pub fn prune(&self) -> Result<usize, String> {
        let graph = self.graph()?;
        for node in &graph.nodes {
            if matches!(node.state, NodeState::Verified | NodeState::Failed | NodeState::Halted) {
                let _ = self.worktrees.retire(&node.id);
            }
        }
        self.worktrees.prune_orphans()
    }

    pub fn rate_limit(&self, node_id: &str, capped: &BTreeSet<String>) -> Result<Spillover, String> {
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
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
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

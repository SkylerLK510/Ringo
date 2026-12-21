//! Deterministic HTN scheduler for multi-worktree work.
//!
//! Rust decides fan-out, serialization, stagnation, and rate-limit spillover. No model calls.

use crate::interface_digest;
use crate::state_ledger::{LedgerEvent, StateLedger};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const DEFAULT_MAX_PARALLEL: usize = 2;
pub const MAX_PARALLEL_CAP: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    PendingDecomposition,
    Ready,
    Running,
    Verified,
    Failed,
    RateLimited,
    Serialized,
    NeedsRebase,
    Halted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Setup,
    Leaf,
    Dependent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HtnNode {
    pub id: String,
    pub allowed_globs: Vec<String>,
    pub readonly_globs: Vec<String>,
    pub depends_on: Vec<String>,
    pub setup: bool,
    pub state: NodeState,
    pub vendor: String,
    pub worktree: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HtnGraph {
    pub nodes: Vec<HtnNode>,
    pub max_parallel_worktrees: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchPlan {
    pub running: Vec<String>,
    pub serialized: Vec<String>,
    pub pending: Vec<String>,
    pub rebase: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StagnationAction {
    ContinueWarm,
    FreshContextPdr1 { vendor: String },
    Halt,
}

#[derive(Clone, Debug, Default)]
pub struct StagnationDetector {
    last_hash: Option<String>,
    consecutive: u32,
    last_vendor: String,
    pdr1_used: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Spillover {
    Alternate { vendor: String, worktree: Option<String> },
    Pause { worktree: Option<String> },
}

impl HtnGraph {
    pub fn new(nodes: Vec<HtnNode>, max_parallel_worktrees: usize) -> Self {
        let cap = max_parallel_worktrees.clamp(1, MAX_PARALLEL_CAP);
        Self {
            nodes,
            max_parallel_worktrees: cap,
        }
    }

    pub fn node(&self, id: &str) -> Option<&HtnNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn node_mut(&mut self, id: &str) -> Option<&mut HtnNode> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }
}

pub fn classify(node: &HtnNode) -> Tier {
    if node.setup {
        Tier::Setup
    } else if node.depends_on.is_empty() {
        Tier::Leaf
    } else {
        Tier::Dependent
    }
}

/// Plans the next concurrent dispatch without launching any process.
pub fn plan_dispatch(graph: &HtnGraph) -> DispatchPlan {
    let verified: BTreeSet<&str> = graph
        .nodes
        .iter()
        .filter(|n| n.state == NodeState::Verified)
        .map(|n| n.id.as_str())
        .collect();
    let setup_pending = graph.nodes.iter().any(|n| n.setup && n.state != NodeState::Verified);

    let mut ready = Vec::new();
    let mut pending = Vec::new();
    let mut serialized = Vec::new();
    let mut rebase = Vec::new();

    for node in &graph.nodes {
        if node.state != NodeState::Ready {
            continue;
        }
        if setup_pending && !node.setup {
            pending.push(node.id.clone());
            continue;
        }
        if node.depends_on.iter().any(|dep| !verified.contains(dep.as_str())) {
            pending.push(node.id.clone());
            continue;
        }
        ready.push(node);
    }

    let mut selected: Vec<_> = graph.nodes.iter().filter(|n| n.state == NodeState::Running).collect();
    let active = selected.len();
    for node in ready {
        if let Some(conflict) = selected.iter().find(|other| write_overlap(other, node)) {
            serialized.push(node.id.clone());
            let _ = conflict;
            continue;
        }
        if selected
            .iter()
            .any(|other| read_barrier(other, node) || read_barrier(node, other))
        {
            rebase.push(node.id.clone());
            serialized.push(node.id.clone());
            continue;
        }
        if selected.len() >= graph.max_parallel_worktrees.min(MAX_PARALLEL_CAP) {
            pending.push(node.id.clone());
            continue;
        }
        selected.push(node);
    }

    DispatchPlan {
        running: selected[active..].iter().map(|n| n.id.clone()).collect(),
        serialized,
        pending,
        rebase,
    }
}

pub fn write_overlap(a: &HtnNode, b: &HtnNode) -> bool {
    globs_overlap(&a.allowed_globs, &b.allowed_globs)
}

pub fn read_barrier(writer: &HtnNode, reader: &HtnNode) -> bool {
    globs_overlap(&writer.allowed_globs, &reader.readonly_globs)
}

pub fn globs_overlap(a: &[String], b: &[String]) -> bool {
    a.iter()
        .any(|left| b.iter().any(|right| glob_pair_overlap(left, right)))
}

fn glob_pair_overlap(a: &str, b: &str) -> bool {
    // Two wildcard sets may intersect even when neither pattern matches the other literally.
    let wildcard = |s: &str| s.contains(['*', '?', '[']);
    let prefix = |s: &str| s.find(['*', '?', '[']).unwrap_or(s.len());
    let (left, right) = (&a[..prefix(a)], &b[..prefix(b)]);
    (wildcard(a) && wildcard(b) && (left.starts_with(right) || right.starts_with(left)))
        || crate::guardrails::path_matches(a, b)
        || crate::guardrails::path_matches(b, a)
        || a.starts_with(&format!("{b}/"))
        || b.starts_with(&format!("{a}/"))
}

pub fn error_hash(output: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(output.as_bytes());
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

impl StagnationDetector {
    pub fn observe_failure(&mut self, vendor: &str, check_output: &str) -> (StagnationAction, String) {
        let hash = error_hash(check_output);
        if self.last_hash.as_deref() == Some(hash.as_str()) && self.last_vendor == vendor {
            self.consecutive += 1;
        } else {
            self.consecutive = 1;
            self.last_hash = Some(hash.clone());
            self.last_vendor = vendor.to_string();
        }
        if self.pdr1_used {
            return (StagnationAction::Halt, hash);
        }
        if self.consecutive >= 2 {
            self.pdr1_used = true;
            let Some(alternate) = alternate_vendor(vendor) else {
                return (StagnationAction::Halt, hash);
            };
            return (StagnationAction::FreshContextPdr1 { vendor: alternate }, hash);
        }
        (StagnationAction::ContinueWarm, hash)
    }

    pub fn observe_pdr1_failure(&mut self) -> StagnationAction {
        self.pdr1_used = true;
        StagnationAction::Halt
    }
}

pub fn alternate_vendor(vendor: &str) -> Option<String> {
    match vendor {
        "claude" => Some("codex".into()),
        "codex" => Some("claude".into()),
        _ => None,
    }
}

/// Records witness-linked stagnation evidence. Does not call a model.
pub fn record_stagnation(
    ledger: &mut StateLedger,
    turn: u32,
    claim: &str,
    witness: &str,
    distillate: &str,
) -> Result<(), String> {
    ledger.record_refuted(turn, claim, witness)?;
    ledger
        .append_event(LedgerEvent::AddRolloutDistillate {
            text: distillate.into(),
            witness_ref: witness.into(),
            turn,
        })
        .map_err(|e| e.to_string())
}

pub fn spillover_after_rate_limit(node: &HtnNode, capped: &BTreeSet<String>) -> Spillover {
    match alternate_vendor(&node.vendor).filter(|alt| !capped.contains(alt)) {
        Some(vendor) => Spillover::Alternate {
            vendor,
            worktree: node.worktree.clone(),
        },
        None => Spillover::Pause {
            worktree: node.worktree.clone(),
        },
    }
}

pub fn sanitize_broadcast(diff: &str) -> String {
    interface_digest::extract_digest(diff).text
}

pub fn graph_path(task_dir: &Path) -> std::path::PathBuf {
    task_dir.join("htn").join("graph.json")
}

pub fn load_graph(path: &Path) -> Result<HtnGraph, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn save_graph(task_dir: &Path, graph: &HtnGraph) -> Result<(), String> {
    let dir = task_dir.join("htn");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(graph).map_err(|e| e.to_string())?;
    crate::task::write_json_atomic(&dir, "graph.json", &bytes).map_err(|e| e.to_string())
}

pub fn index_nodes(graph: &HtnGraph) -> BTreeMap<String, HtnNode> {
    graph.nodes.iter().map(|n| (n.id.clone(), n.clone())).collect()
}

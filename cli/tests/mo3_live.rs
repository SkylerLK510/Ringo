//! Live MO-3 control-plane tests. Zero model calls: temp git repos and graph JSON only.

use ringo_cli::htn::{HtnGraph, HtnNode, NodeState};
use ringo_cli::orchestrate::Orchestrator;
use ringo_cli::verify_gate::GateVerdict;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ringo-mo3-live-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "ringo")
        .env("GIT_AUTHOR_EMAIL", "ringo@example.invalid")
        .env("GIT_COMMITTER_NAME", "ringo")
        .env("GIT_COMMITTER_EMAIL", "ringo@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(tag: &str) -> PathBuf {
    let repo = temp_dir(tag);
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "ringo"]);
    git(&repo, &["config", "user.email", "ringo@example.invalid"]);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src").join("lib.rs"), "pub fn seed() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-m", "init"]);
    repo.canonicalize().unwrap()
}

fn node(id: &str, allowed: &[&str]) -> HtnNode {
    HtnNode {
        id: id.into(),
        allowed_globs: allowed.iter().map(|s| (*s).to_string()).collect(),
        readonly_globs: Vec::new(),
        depends_on: Vec::new(),
        setup: false,
        state: NodeState::Ready,
        vendor: "claude".into(),
        worktree: None,
    }
}

#[test]
fn dispatch_complete_merge_and_undo_two_disjoint_workers() {
    let repo = init_repo("merge");
    let task_dir = temp_dir("task");
    let graph = HtnGraph::new(vec![node("api", &["src/api.rs"]), node("ui", &["src/ui.rs"])], 2);
    let graph_path = task_dir.join("in.json");
    fs::write(&graph_path, serde_json::to_vec_pretty(&graph).unwrap()).unwrap();

    let orch = Orchestrator::open(&repo, &task_dir).unwrap();
    orch.load_graph_file(&graph_path).unwrap();
    let created = orch.dispatch().unwrap();
    assert_eq!(created.len(), 2);

    for record in &created {
        let file = if record.node_id == "api" {
            "src/api.rs"
        } else {
            "src/ui.rs"
        };
        fs::create_dir_all(record.path.join("src")).unwrap();
        fs::write(record.path.join(file), format!("pub fn {}() {{}}\n", record.node_id)).unwrap();
        let report = orch.complete(&record.node_id, false).unwrap();
        assert_eq!(report.verdict, GateVerdict::Passed);
    }

    let receipt = orch.merge().unwrap();
    assert!(repo.join("src/api.rs").is_file());
    assert!(repo.join("src/ui.rs").is_file());
    orch.undo(&receipt).unwrap();
    assert!(!repo.join("src/api.rs").exists());
    assert!(!repo.join("src/ui.rs").exists());
}

#[test]
fn hollow_tests_fail_complete_and_keep_the_owner_clean() {
    let repo = init_repo("hollow");
    let task_dir = temp_dir("hollow-task");
    let graph = HtnGraph::new(vec![node("tests", &["tests/test_x.py"])], 1);
    let graph_path = task_dir.join("in.json");
    fs::write(&graph_path, serde_json::to_vec_pretty(&graph).unwrap()).unwrap();
    let orch = Orchestrator::open(&repo, &task_dir).unwrap();
    orch.load_graph_file(&graph_path).unwrap();
    let created = orch.dispatch().unwrap();
    fs::create_dir_all(created[0].path.join("tests")).unwrap();
    fs::write(
        created[0].path.join("tests/test_x.py"),
        "def test_x():\n    assert True\n",
    )
    .unwrap();
    let report = orch.complete("tests", false).unwrap();
    assert_eq!(report.verdict, GateVerdict::NeedsAttention);
    assert!(orch.merge().is_err());
    let status = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty());
}

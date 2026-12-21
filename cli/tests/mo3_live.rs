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

fn setup_node(id: &str, allowed: &[&str]) -> HtnNode {
    HtnNode {
        setup: true,
        ..node(id, allowed)
    }
}

fn open_graph(tag: &str, nodes: Vec<HtnNode>, width: usize) -> (PathBuf, Orchestrator) {
    let repo = init_repo(tag);
    let task_dir = temp_dir(&format!("{tag}-task"));
    let graph_path = task_dir.join("in.json");
    fs::write(
        &graph_path,
        serde_json::to_vec_pretty(&HtnGraph::new(nodes, width)).unwrap(),
    )
    .unwrap();
    let orch = Orchestrator::open(&repo, &task_dir).unwrap();
    orch.load_graph_file(&graph_path).unwrap();
    (repo, orch)
}

#[test]
fn two_independent_setup_nodes_both_dispatch() {
    let (_repo, orch) = open_graph(
        "two-setup",
        vec![
            setup_node("deps", &["Cargo.toml"]),
            setup_node("fixtures", &["fixtures/a.txt"]),
        ],
        2,
    );
    let created = orch.dispatch().unwrap();
    let mut ids: Vec<_> = created.iter().map(|r| r.node_id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, ["deps", "fixtures"]);
}

#[test]
fn undo_forgets_only_the_undone_merge() {
    let mut later = node("api", &["src/api.rs"]);
    later.depends_on = vec!["setup".into()];
    let (repo, orch) = open_graph("undo-one", vec![setup_node("setup", &["src/setup.rs"]), later], 2);

    let first = orch.dispatch().unwrap();
    assert_eq!(first.len(), 1);
    fs::write(first[0].path.join("src/setup.rs"), "pub fn setup() {}\n").unwrap();
    assert_eq!(orch.complete("setup", false).unwrap().verdict, GateVerdict::Passed);
    orch.merge().unwrap();

    let second = orch.dispatch().unwrap();
    assert_eq!(second.len(), 1);
    fs::write(second[0].path.join("src/api.rs"), "pub fn api() {}\n").unwrap();
    assert_eq!(orch.complete("api", false).unwrap().verdict, GateVerdict::Passed);
    let receipt = orch.merge().unwrap();
    orch.undo(&receipt).unwrap();
    assert!(repo.join("src/setup.rs").is_file(), "undo keeps the earlier merge");
    assert!(!repo.join("src/api.rs").exists());
    // The setup merge is still recorded, so only api is merged again.
    orch.merge().expect("re-merge only the undone worker");
    assert!(repo.join("src/api.rs").is_file());
}

#[test]
fn a_staged_rename_counts_its_source_against_scope() {
    let (_repo, orch) = open_graph("rename", vec![node("mover", &["src/new.rs"])], 1);
    let created = orch.dispatch().unwrap();
    git(&created[0].path, &["mv", "src/lib.rs", "src/new.rs"]);
    let outcome = orch.complete("mover", false);
    assert!(
        outcome
            .as_ref()
            .map_or(true, |report| report.verdict != GateVerdict::Passed),
        "moving an out-of-scope file must not pass: {outcome:?}"
    );
}

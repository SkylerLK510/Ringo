//! Regression and smoke tests for subtle-sabotage fixes in the Rust runtime (`rt::*`).

use ringo_cli::rt::{context, findings, harness, pipelines, workflow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

#[test]
fn context_noise_files_and_generated_kind_match_python() {
    assert!(context::is_noise("uv.lock"));
    assert!(context::is_noise("Pipfile.lock"));
    assert_eq!(
        context::generated_kind(
            "node_modules/pkg/index.js",
            Some("console.log(1)\n"),
            None,
            false,
            false
        ),
        Some("lock")
    );
    assert_eq!(
        context::generated_kind("tests/__snapshots__/view.snap", Some("snap\n"), None, false, false),
        Some("lock")
    );
}

#[test]
fn findings_rejects_prose_slashes_and_prefers_backticked_heading_anchor() {
    assert!(
        findings::locations("read/write and client/server fail", true, false)
            .unwrap()
            .is_empty()
    );
    let locs = findings::locations("see `src/app.py` and `dir/Makefile` and `ops/Dockerfile`", true, false).unwrap();
    let files: Vec<&str> = locs.iter().map(|(f, _, _)| f.as_str()).collect();
    assert_eq!(files, vec!["src/app.py", "dir/Makefile", "ops/Dockerfile"]);

    let parsed = findings::parse("### 1. Race in `src/cache.py:42` (self.lock)\n- Problem: unlocked.\n").unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0]["file"], "src/cache.py");
    assert_eq!(parsed[0]["start_line"], 42);
}

#[test]
#[cfg(unix)] // pipelines::validate is native-only: on Windows it returns rt::NATIVE_ONLY
fn pipelines_cut_repair_targets_and_word_boundary_fallback() {
    let (_, cuts) = pipelines::verdicts("a.1 CUT \"The call to \"foo\" fails.\" - unsupported\n");
    assert_eq!(cuts["a.1"], vec!["The call to \"foo\" fails."]);

    let dir = std::env::temp_dir().join(format!("ringo-sabotage-pl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.md"), "PROMPT a").unwrap();
    std::fs::write(dir.join("k.md"), "PROMPT k").unwrap();
    let plan = pipelines::validate(
        json!({
            "version": 1,
            "kind": "review",
            "role": "r",
            "passes": [
                {"id": "a", "prompt": "a.md", "reply": "findings"},
                {"id": "k", "prompt": "k.md", "reply": "verdicts"}
            ]
        }),
        &dir,
    )
    .unwrap();
    let mut replies: pipelines::Replies = HashMap::new();
    replies.insert(
        "a".into(),
        "### 1. First (`a.py:1`)\n- Problem: p1. (Side claim here.)\n\n### 2. Second (`a.py:2`)\n- Problem: p2.\n"
            .into(),
    );
    replies.insert(
        "k".into(),
        "a.1 KEEP - ok\na.1 CUT \"Side claim here.\" - extra\n".into(),
    );
    let need = pipelines::NeedVerdicts::new(vec!["a.2".into()], "no verdict");
    let req = pipelines::repair_request(&plan, &plan["passes"][1], &replies, &need);
    assert!(req.contains("Kept findings, for DUP targets:"), "{req}");
    assert!(req.contains("a.1: 1. First (`a.py:1`)"), "{req}");

    replies.insert(
        "k".into(),
        "a.1 KEEP - ok\na.1 CUT \"Side claim here.\" - extra\na.2 KEEP - ok\n".into(),
    );
    let (assembled, stats) = pipelines::assemble(&plan, &replies).unwrap();
    assert_eq!(stats["cuts_not_found"], 0);
    assert!(!assembled.contains("Side claim here."), "{assembled}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn harness_max_tokens_skips_probe() {
    let run = Arc::new(harness::Run::new_with_options(None, None, None, Some(&json!(10_000)), None).unwrap());
    let b = harness::Backend {
        name: "x".into(),
        argv: vec!["x".into()],
        style: "plain".into(),
        subscription_auth: None,
        api_key: None,
        lean: None,
        tools: None,
        uncached: false,
    };
    let out = harness::probe(&run, &b, "step", None, None).unwrap();
    assert_eq!(out.get("status").and_then(Value::as_str), Some("skipped"));
    assert_eq!(out.get("reason").and_then(Value::as_str), Some("a token cap is set"));
}

#[test]
fn workflow_fenced_json_and_symlinked_ancestor_smoke() {
    let fenced = "```json\n{\"rationale\": \"ok\", \"files\": {\"a.py\": \"x = 1\\n\"}}\n```";
    let parsed = workflow::parse_text_reply(fenced).unwrap();
    assert_eq!(parsed["files"]["a.py"], "x = 1\n");

    let fenced_plan = "```json\n{\"summary\": \"s\", \"steps\": [\"1\"], \"parts\": [{\"files\": [\"a.py\"], \"instructions\": \"do\"}], \"risks\": []}\n```";
    let plan = workflow::parse_plan(fenced_plan, &json!({"files": {"a.py": ""}}), 1).unwrap();
    assert_eq!(plan["summary"], "s");

    // Smoke test: run workflow under a symlinked parent directory (like macOS /tmp -> /private/tmp)
    // using JSON protocol with a fenced JSON writer reply.
    #[cfg(unix)]
    {
        let base = std::env::temp_dir().join(format!("ringo-sabotage-wf-{}", std::process::id()));
        let real_parent = base.join("real");
        let link_parent = base.join("link");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&real_parent).unwrap();
        std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();

        let spec_path = real_parent.join("spec.json");
        let out_dir = link_parent.join("run");
        std::fs::write(
            &spec_path,
            json!({
                "version": 1,
                "brief": "Write x = 1",
                "files": {"a.py": "x = 0\n"},
                "checks": [{"name": "ok", "argv": ["true"]}],
                "writer": "claude",
                "judge": "claude",
                "protocol": "json",
                "allow_execution": true
            })
            .to_string(),
        )
        .unwrap();

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        let fenced_owned = fenced.to_string();
        let fake_call = harness::CallFn::new(false, move |_b, _sys, _msg, _t, _m, _w| {
            let n = calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let usage = Some(json!({"input": 10, "cache_write": 0, "cache_read": 0, "output": 5, "cost_usd": 0.0}));
            if n == 0 {
                Ok((fenced_owned.clone(), usage))
            } else {
                Ok(("No defects found.".into(), usage))
            }
        });
        let identity = json!({"mode": "checkout", "id": "test", "root": ringo_cli::ringo_home()});
        let report = workflow::run(&spec_path, &out_dir, Some(&fake_call), &identity).unwrap();
        assert_eq!(report["status"], "ready_for_review", "{report}");
        assert_eq!(std::fs::read_to_string(out_dir.join("final/a.py")).unwrap(), "x = 1\n");
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[test]
fn multiline_heading_regex_cannot_panic_findings_parse() {
    // Found by tests/test_fuzz_properties.py: matching `\s*` across newlines made `findings::parse` panic.
    for text in ["##9\n\n.\n", "### 1\n\n(note)\n", "## 2\n: trailing\n"] {
        assert!(ringo_cli::rt::findings::parse(text).unwrap().is_empty(), "{text:?}");
        assert!(ringo_cli::rt::pipelines::findings("f", text).1.is_empty(), "{text:?}");
    }
    // but a no-break space, which models write, still makes a heading
    let spaced = "##\u{a0}1\u{202f}. Title\nLocation: a.py:3\n";
    assert_eq!(ringo_cli::rt::findings::parse(spaced).unwrap().len(), 1);
}

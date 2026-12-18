use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ringo_cli::{
    evidence::{EvidenceStore, Registration},
    gateway::MAX_RESPONSE_BYTES,
    task::{ArtifactRef, Task, TaskStore, TaskUpdate},
    task_assignment::{AssignmentStore, ContextPolicy},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    state: PathBuf,
    task: Task,
}

impl Fixture {
    fn new(source: &[u8]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "ringo-tool-lookup-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("repo")).unwrap();
        let root = root.canonicalize().unwrap();
        let repo = root.join("repo");
        let state = root.join("state");
        fs::write(repo.join("build.log"), source).unwrap();
        let store = TaskStore::new(&state, repo.clone(), false).unwrap();
        let task = store.create("lookup-task", "locate the diagnostic").unwrap();
        let task = store
            .update(
                &task.id,
                task.revision,
                "lookup-artifact",
                TaskUpdate::AddArtifact(ArtifactRef {
                    reference: "build.log".into(),
                    identity: None,
                }),
            )
            .unwrap();
        Self {
            root,
            repo,
            state,
            task,
        }
    }

    fn register(&self) -> Registration {
        EvidenceStore::new(&self.state, &self.task.repository)
            .unwrap()
            .register_task(&self.task)
            .unwrap()
            .pop()
            .unwrap()
    }

    fn call(&self, op: &str, mut params: Value) -> Value {
        if op != "discover" && op != "batch_read" && params.is_object() {
            params["task_id"] = json!(self.task.id);
        }
        let request = json!({ "protocol": 1, "request_id": "lookup", "op": op, "params": params });
        let mut child = Command::new(env!("CARGO_BIN_EXE_ringo"))
            .arg("tools")
            .arg("--state")
            .arg(&self.state)
            .arg("--repo")
            .arg(&self.repo)
            .env("RINGO_RELEASE_HOME", self.root.join("release"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout.len() < MAX_RESPONSE_BYTES, "{} bytes", out.stdout.len());
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn result(response: &Value) -> &Value {
    assert_eq!(response["ok"], json!(true), "{response}");
    &response["result"]
}

fn byte_field(object: &Value, key: &str) -> usize {
    object[key].as_u64().unwrap() as usize
}

fn excerpts(result: &Value, source: &[u8]) -> Vec<Vec<u8>> {
    let mut previous_end = None;
    result["excerpts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|excerpt| {
            let start = byte_field(excerpt, "start");
            let end = byte_field(excerpt, "end");
            assert!(previous_end.is_none_or(|previous| previous < start));
            previous_end = Some(end);
            let text = excerpt["content"].as_str().unwrap();
            let bytes = match excerpt["encoding"].as_str().unwrap() {
                "utf8" => text.as_bytes().to_vec(),
                "base64" => URL_SAFE_NO_PAD.decode(text).unwrap(),
                other => panic!("unexpected encoding {other}"),
            };
            assert_eq!(bytes, source[start..end]);
            let line_at = |byte: usize| 1 + source[..byte].iter().filter(|b| **b == b'\n').count();
            assert_eq!(excerpt["lines"], json!([line_at(start), line_at(end - 1)]));
            bytes
        })
        .collect()
}

#[test]
fn context_merges_the_same_source_bytes_and_retains_every_match() {
    let noise = "INFO queued test café::route\n".repeat(13_000);
    let diagnostic = "test café::route\nERROR ERROR\nERROR ERROR\nassertion failed: 雪 ≠ café\n";
    let tail = "done\n".repeat(10);
    let source = format!("{noise}{diagnostic}{tail}ERROR\ndone\n");
    let fixture = Fixture::new(source.as_bytes());
    let registration = fixture.register();
    let mut params = json!({ "evidence_id": registration.evidence_id, "query": "ERROR" });
    let plain = fixture.call("evidence_search", params.clone());
    assert!(result(&plain).get("excerpts").is_none());
    params["context_lines"] = json!(1);
    let response = fixture.call("evidence_search", params);
    let context = result(&response);
    assert_eq!(context["digest"], json!(registration.digest));
    assert_eq!(context["evidence_id"], json!(registration.evidence_id));
    assert_eq!(context["scanned"], json!({"from": 0, "to": source.len()}));
    assert_eq!(context["returned"], json!(5));
    assert_eq!(context["truncated"], json!(false));
    for (actual, baseline) in context["matches"]
        .as_array()
        .unwrap()
        .iter()
        .zip(result(&plain)["matches"].as_array().unwrap())
    {
        assert_eq!(
            actual,
            &json!({ "start": baseline["start"], "end": baseline["end"], "line": baseline["line"] })
        );
    }
    assert_eq!(
        excerpts(context, source.as_bytes()),
        [diagnostic.as_bytes(), b"done\nERROR\ndone\n"]
    );
    assert_eq!(context["excerpts"][0]["clipped"], json!(false));
}

#[test]
fn a_wire_limited_page_recovers_exact_hits_through_fresh_cli_processes() {
    let source = format!("{} ERROR {}\n", "雪".repeat(900), "🙂".repeat(900)).repeat(25);
    let fixture = Fixture::new(source.as_bytes());
    let registration = fixture.register();
    let mut params = json!({
        "evidence_id": registration.evidence_id, "query": "ERROR", "context_lines": 5, "max_matches": 50
    });
    let expected: Vec<usize> = source.match_indices("ERROR").map(|(start, _)| start).collect();
    let mut observed = Vec::new();
    loop {
        let response = fixture.call("evidence_search", params.clone());
        let page = result(&response);
        let snippets = excerpts(page, source.as_bytes());
        assert!(!snippets.is_empty());
        for snippet in snippets {
            assert!(std::str::from_utf8(&snippet).unwrap().contains("ERROR"));
            assert!(snippet.len() <= 2048);
        }
        for excerpt in page["excerpts"].as_array().unwrap() {
            assert_eq!(excerpt["clipped"], json!(true));
        }
        for hit in page["matches"].as_array().unwrap() {
            observed.push(byte_field(hit, "start"));
        }
        if page["truncated"] == json!(false) {
            break;
        }
        assert_eq!(byte_field(&page["scanned"], "to"), expected[observed.len()]);
        assert_ne!(params["cursor"], page["next_cursor"]);
        params["cursor"] = page["next_cursor"].clone();
    }
    assert_eq!(observed, expected);
    assert!(params["cursor"].is_string(), "the response budget required paging");
}

#[test]
fn context_reports_empty_ranges_and_refuses_malformed_or_stale_scope() {
    let original = b"heading\nERROR ERROR\nassertion old\n";
    let fixture = Fixture::new(original);
    let registration = fixture.register();
    let assignments = AssignmentStore::new(&fixture.state, &fixture.task.repository).unwrap();
    let assignment = assignments
        .prepare(&fixture.task, "codex", None, ContextPolicy::bounded())
        .unwrap()
        .unwrap();
    let params = json!({
        "evidence_id": registration.evidence_id, "query": "ERROR", "context_lines": 1,
        "assignment_id": assignment.manifest.assignment_id, "max_matches": 1
    });
    let first = fixture.call("evidence_search", params.clone());
    let cursor = result(&first)["next_cursor"].clone();
    assert_eq!(result(&first)["truncated"], json!(true));
    assert_eq!(excerpts(result(&first), original), [original.as_slice()]);
    for invalid in [json!(null), json!(true), json!(0), json!(6), json!("1"), json!(1.5)] {
        let mut bad = params.clone();
        bad["context_lines"] = invalid;
        assert_eq!(
            fixture.call("evidence_search", bad)["error"]["code"],
            json!("invalid_request")
        );
    }
    let mut absent = params.clone();
    absent["query"] = json!("does not occur");
    let empty = fixture.call("evidence_search", absent);
    let empty = result(&empty);
    assert_eq!(empty["excerpts"], json!([]));
    assert_eq!(empty["scanned"], json!({ "from": 0, "to": original.len() }));
    assert!(empty["absence"].as_str().unwrap().contains("immutable snapshot"));
    let changed = b"heading\nERROR\nassertion new\n";
    fs::write(fixture.repo.join("build.log"), changed).unwrap();
    let replacement = fixture.register();
    assert_ne!(registration.evidence_id, replacement.evidence_id);
    let mut next = params.clone();
    next["cursor"] = cursor;
    let old = fixture.call("evidence_search", next.clone());
    assert_eq!(excerpts(result(&old), original), [original.as_slice()]);
    assert_eq!(result(&old)["returned"], json!(1));
    assert_eq!(result(&old)["truncated"], json!(false));
    next["evidence_id"] = json!(replacement.evidence_id);
    let denied = fixture.call("evidence_search", next.clone());
    assert_eq!(denied["error"]["code"], json!("unknown_evidence"));
    next.as_object_mut().unwrap().remove("assignment_id");
    let stale = fixture.call("evidence_search", next);
    assert_eq!(stale["error"]["code"], json!("stale_cursor"));
    let fresh = fixture.call(
        "evidence_search",
        json!({
            "evidence_id": replacement.evidence_id, "query": "ERROR", "context_lines": 1
        }),
    );
    assert_eq!(excerpts(result(&fresh), changed), [changed.as_slice()]);
}

#[test]
fn clipped_binary_matches_preserve_exact_excerpt_bytes() {
    let source = [b"header\n".as_slice(), &[128; 4200], b"\ntail\n"].concat();
    let fixture = Fixture::new(&source);
    let registration = fixture.register();
    let response = fixture.call(
        "evidence_search",
        json!({
            "evidence_id": registration.evidence_id, "query": r"(?-u:\x80+)",
            "mode": "regex", "context_lines": 1
        }),
    );
    let result = result(&response);
    assert_eq!(result["matches"][0], json!({ "start": 7, "end": 4207, "line": 2 }));
    assert_eq!(result["excerpts"][0]["clipped"], json!(true));
    assert_eq!(result["excerpts"][0]["encoding"], json!("base64"));
    assert_eq!(excerpts(result, &source), [vec![128; 2048]]);
}

#[test]
fn context_keeps_complete_lines_when_one_side_uses_more_than_half_the_window() {
    let wide_line = "a".repeat(1100);
    for source in [format!("{wide_line}\nERROR\nx\n"), format!("x\nERROR\n{wide_line}\n")] {
        let fixture = Fixture::new(source.as_bytes());
        let response = fixture.call(
            "evidence_search",
            json!({
                "evidence_id": fixture.register().evidence_id, "query": "ERROR", "context_lines": 1
            }),
        );
        let result = result(&response);
        assert_eq!(result["excerpts"][0]["clipped"], json!(false));
        assert_eq!(excerpts(result, source.as_bytes()), [source.as_bytes()]);
    }
}

#[test]
fn standalone_continuation_bytes_survive_complete_and_clipped_context_windows() {
    let complete = b"\x80\nERROR\nx\n";
    let mut clipped = [vec![b'a'; 2500], b"\nERROR\nx\n".into()].concat();
    let cap_offset = clipped.len() - 2048;
    clipped[cap_offset] = 0x80;
    for (source, start) in [(complete.as_slice(), 0), (clipped.as_slice(), cap_offset)] {
        let fixture = Fixture::new(source);
        let response = fixture.call(
            "evidence_search",
            json!({
                "evidence_id": fixture.register().evidence_id, "query": "ERROR", "context_lines": 1
            }),
        );
        let result = result(&response);
        assert_eq!(result["excerpts"][0]["encoding"], json!("base64"));
        assert_eq!(result["excerpts"][0]["clipped"], json!(start > 0));
        assert_eq!(excerpts(result, source), [source[start..].to_vec()]);
    }
}

#[test]
fn selected_task_reads_confirm_corrections_and_recover_after_cache_loss() {
    let fixture = Fixture::new(b"registered evidence");
    fixture.register();
    let original = fixture.call("select_read", json!({}));
    assert_eq!(original, fixture.call("task_read", json!({})));
    assert!(result(&original).get("validator").is_none());

    let keep = json!({ "include_validator": true });
    let full = fixture.call("select_read", keep.clone());
    assert_eq!(full, fixture.call("task_read", keep.clone()));
    let conditional = json!({ "if_none_match": result(&full)["validator"] });
    let receipt = fixture.call("select_read", conditional.clone());
    assert_eq!(receipt, fixture.call("task_read", conditional.clone()));
    assert_eq!(result(&receipt)["unchanged"], json!(true));
    assert!(result(&receipt).get("objective").is_none());
    assert_eq!(fixture.call("select_read", keep.clone()), full);

    let store = TaskStore::new(&fixture.state, fixture.repo.clone(), false).unwrap();
    let corrected = store
        .update(
            &fixture.task.id,
            fixture.task.revision,
            "owner-correction",
            TaskUpdate::AddConstraint("Use corrected output".into()),
        )
        .unwrap();
    let new = fixture.call("select_read", conditional.clone());
    assert_eq!(new, fixture.call("task_read", conditional.clone()));
    assert_eq!(new["task_revision"], json!(corrected.revision));
    assert_eq!(result(&new)["constraints"][0]["text"], json!("Use corrected output"));
    assert_ne!(result(&new)["validator"], result(&full)["validator"]);
    assert_eq!(fixture.call("select_read", keep), new);

    let stale = json!({ "task_revision": fixture.task.revision, "if_none_match": conditional["if_none_match"] });
    let denied = fixture.call("select_read", stale.clone());
    assert_eq!(denied, fixture.call("task_read", stale));
    assert_eq!(denied["error"]["code"], json!("stale_task_revision"));
}

#[test]
fn selected_evidence_reads_use_explicit_positions_and_preserve_scope() {
    let source = b"before\nERROR\nafter\n";
    let fixture = Fixture::new(source);
    let registration = fixture.register();
    let assignments = AssignmentStore::new(&fixture.state, &fixture.task.repository).unwrap();
    let assignment = assignments
        .prepare(&fixture.task, "codex", None, ContextPolicy::bounded())
        .unwrap()
        .unwrap();
    let mut params = json!({
        "evidence_id": registration.evidence_id, "offset": 7, "max_bytes": 4,
        "assignment_id": assignment.manifest.assignment_id
    });
    let page = fixture.call("select_read", params.clone());
    assert_eq!(page, fixture.call("evidence_read", params.clone()));
    assert_eq!(result(&page)["content"], json!("ERRO"));
    params.as_object_mut().unwrap().remove("offset");
    params["cursor"] = result(&page)["next_cursor"].clone();
    let continuation = fixture.call("select_read", params.clone());
    assert_eq!(continuation, fixture.call("evidence_read", params.clone()));
    assert_eq!(result(&continuation)["content"], json!("R\naf"));

    fs::write(fixture.repo.join("build.log"), b"changed\nERROR\n").unwrap();
    params["evidence_id"] = json!(fixture.register().evidence_id);
    let denied = fixture.call("select_read", params.clone());
    assert_eq!(denied, fixture.call("evidence_read", params.clone()));
    assert_eq!(denied["error"]["code"], json!("unknown_evidence"));
    let mut search = params.clone();
    search.as_object_mut().unwrap().remove("max_bytes");
    search.as_object_mut().unwrap().remove("cursor");
    search["pattern"] = json!("ERROR");
    let denied = fixture.call("select_read", search);
    assert_eq!(denied["op"], json!("evidence_search"));
    assert_eq!(denied["error"]["code"], json!("unknown_evidence"));

    params.as_object_mut().unwrap().remove("assignment_id");
    let stale = fixture.call("select_read", params.clone());
    assert_eq!(stale, fixture.call("evidence_read", params));
    assert_eq!(stale["error"]["code"], json!("stale_cursor"));
}

#[test]
fn selected_searches_keep_exact_matches_context_and_paging() {
    let source = "test café\nERROR\nassertion failed: 雪\n".repeat(45);
    let fixture = Fixture::new(source.as_bytes());
    let id = fixture.register().evidence_id;
    let first = fixture.call("select_read", json!({ "evidence_id": id, "pattern": "ERROR" }));
    assert_eq!(
        first,
        fixture.call(
            "evidence_search",
            json!({ "evidence_id": id, "query": "ERROR", "max_matches": 1 })
        )
    );
    assert!(result(&first).get("excerpts").is_none());
    let diagnostic = fixture.call(
        "select_read",
        json!({ "evidence_id": id, "pattern": "ERROR", "match": "diagnostic" }),
    );
    assert_eq!(
        diagnostic,
        fixture.call(
            "evidence_search",
            json!({ "evidence_id": id, "query": "ERROR", "max_matches": 1, "context_lines": 1 })
        )
    );
    let context = excerpts(result(&diagnostic), source.as_bytes());
    assert_eq!(context, ["test café\nERROR\nassertion failed: 雪\n".as_bytes()]);
    let classified = fixture.call(
        "select_read",
        json!({
            "evidence_id": id, "cursor": result(&diagnostic)["next_cursor"]
        }),
    );
    assert_eq!(classified["error"]["code"], json!("stale_cursor"));

    let mut selected = json!({ "evidence_id": id, "pattern": "ERR.R", "mode": "regex", "match": "all" });
    let mut direct = json!({ "evidence_id": id, "query": "ERR.R", "mode": "regex" });
    let mut starts = Vec::new();
    while starts.len() < 45 {
        let response = fixture.call("select_read", selected.clone());
        assert_eq!(response, fixture.call("evidence_search", direct.clone()));
        let page = result(&response);
        starts.extend(
            page["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| byte_field(m, "start")),
        );
        if page["truncated"] == json!(false) {
            break;
        }
        selected["cursor"] = page["next_cursor"].clone();
        direct["cursor"] = page["next_cursor"].clone();
    }
    assert_eq!(
        starts,
        source
            .match_indices("ERROR")
            .map(|(start, _)| start)
            .collect::<Vec<_>>()
    );
    assert!(selected["cursor"].is_string());
    selected["pattern"] = json!("error");
    assert_eq!(
        fixture.call("select_read", selected)["error"]["code"],
        json!("stale_cursor")
    );

    let absent = fixture.call("select_read", json!({ "evidence_id": id, "pattern": "no match" }));
    assert_eq!(
        absent,
        fixture.call(
            "evidence_search",
            json!({ "evidence_id": id, "query": "no match", "max_matches": 1 })
        )
    );
    assert_eq!(result(&absent)["scanned"], json!({ "from": 0, "to": source.len() }));
    assert!(
        result(&absent)["absence"]
            .as_str()
            .unwrap()
            .contains("immutable snapshot")
    );
}

#[test]
fn selected_exhaustive_pages_reference_only_exact_excerpts_on_that_page() {
    let mut source = b"ERROR ERROR\nERROR ERROR\n\xff ERROR ERROR\nERROR ERROR ".to_vec();
    source.extend(std::iter::repeat_n(b'x', 700));
    source.extend_from_slice(b" ERROR\n");
    source.extend(std::iter::repeat_n(b"ERROR ".as_slice(), 47).flatten());
    let fixture = Fixture::new(&source);
    let id = fixture.register().evidence_id;
    let mut selected = json!({ "evidence_id": id, "pattern": "ERROR", "match": "all" });
    let mut direct = json!({ "evidence_id": id, "query": "ERROR" });
    let mut returned = 0;
    for page_index in 0..3 {
        let mut page = fixture.call("select_read", selected.clone());
        let explicit = fixture.call("evidence_search", direct.clone());
        let hits = result(&page)["matches"].as_array().unwrap();
        assert!(hits[0].get("excerpt_ref").is_none());
        if page_index == 0 {
            assert_eq!(hits[1]["excerpt_ref"], json!(0));
            assert!(hits[2].get("excerpt_ref").is_none(), "same text at a different span");
            assert_eq!(hits[3]["excerpt_ref"], json!(2));
            assert_eq!(hits[4]["encoding"], json!("base64"));
            assert_eq!(hits[5]["excerpt_ref"], json!(4));
            assert_eq!(hits[6]["excerpt_truncated"], json!(true));
            assert_eq!(hits[7]["excerpt_ref"], json!(6));
            assert_eq!(hits[8]["excerpt_truncated"], json!(true));
            assert!(hits[8].get("excerpt_ref").is_none(), "different clipped span");
        }
        let mut expanded = Vec::with_capacity(hits.len());
        for (index, hit) in hits.iter().enumerate() {
            let mut full = hit.as_object().unwrap().clone();
            if let Some(reference) = full.remove("excerpt_ref") {
                let origin = reference.as_u64().unwrap() as usize;
                assert!(origin < index);
                assert!(
                    hits[origin].get("excerpt_ref").is_none(),
                    "references point to full hits"
                );
                for field in [
                    "excerpt_start",
                    "excerpt_end",
                    "excerpt_lines",
                    "excerpt_truncated",
                    "encoding",
                    "excerpt",
                ] {
                    assert!(full.insert(field.into(), hits[origin][field].clone()).is_none());
                }
            }
            expanded.push(Value::Object(full));
        }
        assert!(serde_json::to_vec(&page).unwrap().len() < serde_json::to_vec(&explicit).unwrap().len());
        returned += expanded.len();
        page["result"]["matches"] = json!(expanded);
        assert_eq!(page, explicit);
        if result(&page)["truncated"] == json!(false) {
            assert_eq!(page_index, 2);
            assert_eq!(returned, 56);
            return;
        }
        selected["cursor"] = result(&page)["next_cursor"].clone();
        direct["cursor"] = selected["cursor"].clone();
    }
    panic!("expected every match in three pages");
}

#[test]
fn selected_reads_require_unambiguous_intent_and_opt_in_discovery() {
    let fixture = Fixture::new(b"sample");
    let legacy = fixture.call("discover", json!({}));
    let legacy_tools = result(&legacy)["tools"].as_array().unwrap();
    assert!(legacy_tools.iter().all(|tool| tool["name"] != "select_read"));
    let explicit = fixture.call("discover", json!({ "only": "select_read" }));
    let tools = result(&explicit)["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], json!("select_read"));
    assert_eq!(result(&legacy)["limits"], result(&explicit)["limits"]);
    let size = |response| serde_json::to_vec(response).unwrap().len();
    assert!(size(&explicit) < size(&legacy));
    for params in [
        json!({ "only": "evidence_search" }),
        json!({ "only": null }),
        json!({ "only": "select_read", "extra": true }),
    ] {
        let refused = fixture.call("discover", params);
        assert_eq!(refused["error"]["code"], json!("invalid_request"));
    }

    let id = fixture.register().evidence_id;
    for params in [
        json!(null),
        json!({ "evidence_id": id }),
        json!({ "evidence_id": id, "offset": 0, "pattern": "x" }),
        json!({ "evidence_id": id, "offset": 0, "cursor": "x" }),
        json!({ "evidence_id": id, "offset": 0, "if_none_match": null }),
        json!({ "evidence_id": id, "offset": 0, "match": "diagnostic" }),
        json!({ "evidence_id": id, "pattern": "x", "match": null }),
        json!({ "evidence_id": id, "pattern": "x", "query": "y" }),
        json!({ "assignment_id": null }),
        json!({ "shell": "cat build.log" }),
    ] {
        let response = fixture.call("select_read", params.clone());
        assert_eq!(response["op"], json!("select_read"), "{params}: {response}");
        assert_eq!(
            response["error"]["code"],
            json!("invalid_request"),
            "{params}: {response}"
        );
        assert!(response.get("result").is_none());
    }
    let batch = fixture.call(
        "batch_read",
        json!({ "steps": [
        { "tool": "select_read", "params": { "task_id": fixture.task.id } },
        { "tool": "task_read", "params": { "task_id": fixture.task.id } }
    ] }),
    );
    let batch = result(&batch);
    assert_eq!(batch["results"][0]["status"], json!("ok"));
    assert_eq!(batch["results"][0]["tool"], json!("select_read"));
    assert_eq!(batch["results"][1]["status"], json!("ok"));
    assert_eq!(batch["results"][0]["result"], batch["results"][1]["result"]);
    assert_eq!(batch["complete"], json!(true));
}

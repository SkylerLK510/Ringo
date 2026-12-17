//! Translate one opt-in host intent into the parameters of an existing, independently authorized read.

use super::GatewayError;
use serde_json::{Map, Value, json};

pub(super) const OP: &str = "select_read";

pub(super) fn discovery() -> Value {
    json!({
        "name": OP,
        "summary": "choose one read: task state, evidence offset or cursor, or a pattern with match: first|diagnostic|all",
        "params": ["task_id", "task_revision?", "include_validator?", "if_none_match?", "evidence_id?",
                   "assignment_id?", "offset?", "max_bytes?", "cursor?", "pattern?", "mode?", "ignore_case?", "match?"]
    })
}

/// A pattern selects search. Otherwise an evidence position selects read, and a task by itself selects state.
/// Reject fields belonging to another route even when their value is null. Existing operations validate values
/// and keep their own authorization and cursor rules. The second return value opts into excerpt sharing.
pub(super) fn route(params: &mut Value) -> Result<(&'static str, bool), GatewayError> {
    let params = params
        .as_object_mut()
        .ok_or_else(|| GatewayError::invalid("select_read params must be an object"))?;
    if let Some(pattern) = params.remove("pattern") {
        only(
            params,
            &["evidence_id", "assignment_id", "mode", "ignore_case", "match", "cursor"],
            "search",
        )?;
        let kind = params.remove("match").unwrap_or_else(|| json!("first"));
        let kind = kind.as_str();
        match kind {
            Some("first") => {
                params.insert("max_matches".into(), json!(1));
            }
            Some("diagnostic") => {
                params.insert("max_matches".into(), json!(1));
                params.insert("context_lines".into(), json!(1));
            }
            Some("all") => {}
            _ => {
                return Err(GatewayError::invalid(
                    "match must be \"first\", \"diagnostic\" or \"all\"",
                ));
            }
        }
        params.insert("query".into(), pattern);
        return Ok(("evidence_search", kind == Some("all")));
    }

    match (params.contains_key("offset"), params.contains_key("cursor")) {
        (true, true) => Err(GatewayError::invalid(
            "a cursor already carries its offset; pass either cursor or offset, not both",
        )),
        (true, false) | (false, true) => {
            only(
                params,
                &["evidence_id", "assignment_id", "offset", "cursor", "max_bytes"],
                "evidence read",
            )?;
            Ok(("evidence_read", false))
        }
        (false, false) if params.contains_key("evidence_id") => Err(GatewayError::invalid(
            "select_read requires an offset, cursor or pattern with evidence_id",
        )),
        (false, false) => {
            only(params, &["include_validator", "if_none_match"], "task state")?;
            Ok(("task_read", false))
        }
    }
}

/// After an exhaustive search has built a page, replace exact duplicate excerpts with indexes into that same page.
/// The original payload bounds the work, and the search has already decided which hits and cursor to return.
pub(super) fn share_excerpts(result: &mut Value) {
    const EXCERPT_FIELDS: [&str; 6] = [
        "excerpt_start",
        "excerpt_end",
        "excerpt_lines",
        "excerpt_truncated",
        "encoding",
        "excerpt",
    ];
    let Some(matches) = result.get_mut("matches").and_then(Value::as_array_mut) else {
        return;
    };
    for index in 1..matches.len() {
        let (earlier, current) = matches.split_at_mut(index);
        let hit = &mut current[0];
        let Some(origin) = earlier.iter().position(|candidate| {
            EXCERPT_FIELDS
                .iter()
                .all(|field| hit.get(field).is_some_and(|value| candidate.get(field) == Some(value)))
        }) else {
            continue;
        };
        let mut compact = hit.clone();
        let fields = compact
            .as_object_mut()
            .expect("a hit with named excerpt fields is an object");
        for field in EXCERPT_FIELDS {
            fields.remove(field);
        }
        fields.insert("excerpt_ref".into(), json!(origin));
        if let (Ok(full), Ok(short)) = (serde_json::to_vec(&hit), serde_json::to_vec(&compact))
            && short.len() < full.len()
        {
            *hit = compact;
        }
    }
}

fn only(params: &Map<String, Value>, fields: &[&str], intent: &str) -> Result<(), GatewayError> {
    if let Some(field) = params
        .keys()
        .find(|key| !matches!(key.as_str(), "task_id" | "task_revision") && !fields.contains(&key.as_str()))
    {
        return Err(GatewayError::invalid(format!(
            "{field:?} is not supported for select_read {intent}"
        )));
    }
    Ok(())
}

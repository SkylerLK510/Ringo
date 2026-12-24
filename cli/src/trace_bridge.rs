//! Traceability v2 SHA-256 span bridge for subscription-backed and plain agent turns.
//!
//! Extracted from `Session::record_turn_trace` so `cli/src/lib.rs` delegates span chain
//! serialization to a focused module. `Adapter::Local` emits per-round live spans directly;
//! subscription-backed adapters (Claude, Codex, Agy/Gemini) and plain agents emit their
//! structured turn manifest, compaction, thought, tool-call, model-call, and turn-end spans here.

use crate::parse;
use crate::trace;
use crate::{Agent, Job};
use std::collections::BTreeMap;
use std::path::Path;

/// Emits unified Traceability v2 SHA-256 spans for a completed non-live-tracing agent turn.
pub(crate) fn emit_subscription_turn_spans(
    session_dir: &Path,
    agent: Agent,
    job: &Job,
    trace_entry: &trace::TurnTrace,
    compacted_by_provider: bool,
) {
    if agent.spec().adapter.capabilities().emits_live_trace_spans {
        return;
    }
    let adapter_name = agent.spec().adapter.protocol().id();
    let in_tok = job.tokens.input.saturating_add(job.live.input);
    let cache_tok = job.tokens.cache_read.saturating_add(job.live.cache_read);
    let out_tok = job.tokens.output.saturating_add(job.live.output);
    let used_total = in_tok.saturating_add(cache_tok).saturating_add(out_tok);
    let usage_known = job.counted || used_total > 0;
    let duration_ms = job.started.elapsed().as_millis() as u64;
    let model_tag = job.model.clone().unwrap_or_else(|| agent.name().to_string());

    let mut flags = BTreeMap::new();
    flags.insert("adapter".into(), adapter_name.into());
    flags.insert("auth_mode".into(), "subscription".into());
    flags.insert("lane".into(), trace_entry.lane.clone());
    flags.insert("started_fresh".into(), trace_entry.started_fresh.to_string());
    if let Some(tid) = &trace_entry.thread_id {
        flags.insert("thread_id".into(), tid.clone());
    }

    let mut chain = trace::TraceChain::open(session_dir);
    let manifest_span = chain
        .record_with_extras(
            None,
            &trace_entry.uid,
            0,
            trace::SpanKind::SessionManifest,
            agent.name(),
            Some(&model_tag),
            &format!("subscription manifest ({adapter_name}:{model_tag})"),
            Vec::new(),
            None,
            None,
            None,
            None,
            trace::SpanExtras {
                provenance: Some(trace::RuntimeProvenance {
                    model_tag: model_tag.clone(),
                    model_digest: None,
                    adapter_sha256: None,
                    system_prompt_sha256: trace::sha256_hex(
                        format!("subscription:{adapter_name}:{model_tag}").as_bytes(),
                    ),
                    endpoint: Some(format!("subscription:{adapter_name}")),
                    temperature: None,
                    seed: None,
                    num_ctx: None,
                    max_tokens: None,
                    active_flags: flags,
                }),
                features_activated: vec![format!("subscription_{adapter_name}")],
                ..Default::default()
            },
        )
        .ok();
    let manifest_id = manifest_span.as_ref().map(|s| s.span_id.clone());

    let turn_span = chain
        .record(
            manifest_id,
            &trace_entry.uid,
            0,
            trace::SpanKind::TurnStart,
            agent.name(),
            Some(&model_tag),
            &trace_entry.owner_intent,
            Vec::new(),
            None,
            None,
            None,
            None,
        )
        .ok();
    let turn_span_id = turn_span.as_ref().map(|s| s.span_id.clone());

    if compacted_by_provider || trace_entry.split_reason.is_some() {
        let mut cfeats = Vec::new();
        if compacted_by_provider {
            cfeats.push("provider_compacted".into());
        }
        if let Some(reason) = &trace_entry.split_reason {
            cfeats.push(format!("split_{reason}"));
        }
        let _ = chain.record_with_extras(
            turn_span_id.clone(),
            &trace_entry.uid,
            0,
            trace::SpanKind::CompactionDecision,
            agent.name(),
            Some(&model_tag),
            &format!(
                "compactions={} split={}",
                job.compactions,
                trace_entry.split_reason.as_deref().unwrap_or("none")
            ),
            Vec::new(),
            None,
            None,
            None,
            None,
            trace::SpanExtras {
                features_activated: cfeats,
                ..Default::default()
            },
        );
    }

    for thought in &trace_entry.thoughts {
        let label = if thought.summary.is_empty() {
            "thought".to_string()
        } else {
            parse::short(&thought.summary, 180)
        };
        let mut feats = vec!["subscription_thought".to_string()];
        if thought.summary.is_empty() {
            feats.push("no_reasoning_text".into());
        }
        let thought_known = trace_entry.reasoning_source != Some(trace::ReasoningSource::Estimate);
        let tokens = thought.tokens.map(|n| trace::SpanTokens {
            reasoning: Some(n),
            usage_known: Some(thought_known),
            ..Default::default()
        });
        let _ = chain.record_with_extras(
            turn_span_id.clone(),
            &trace_entry.uid,
            thought.duration_ms,
            trace::SpanKind::Thought,
            agent.name(),
            Some(&model_tag),
            &label,
            Vec::new(),
            None,
            None,
            None,
            tokens,
            trace::SpanExtras {
                features_activated: feats,
                ..Default::default()
            },
        );
    }

    for step in job.steps.iter().take(32) {
        let _ = chain.record(
            turn_span_id.clone(),
            &trace_entry.uid,
            0,
            trace::SpanKind::ToolCall,
            agent.name(),
            Some(&model_tag),
            step,
            Vec::new(),
            None,
            None,
            None,
            None,
        );
    }

    let mut call_feats = Vec::new();
    if let Some(source) = trace_entry.reasoning_source {
        call_feats.push(match source {
            trace::ReasoningSource::Provider => "reasoning_provider".into(),
            trace::ReasoningSource::Estimate => "reasoning_estimate".into(),
        });
    }
    let _ = chain.record_with_extras(
        turn_span_id.clone(),
        &trace_entry.uid,
        duration_ms,
        trace::SpanKind::ModelCall,
        agent.name(),
        Some(&model_tag),
        &format!("{adapter_name} subscription turn ({})", trace_entry.status),
        Vec::new(),
        None,
        None,
        None,
        Some(trace::SpanTokens {
            input: in_tok,
            cache_read: cache_tok,
            output: out_tok,
            context: in_tok.saturating_add(cache_tok),
            reasoning: trace_entry.reasoning_tokens,
            is_rollup: false,
            usage_known: Some(usage_known),
        }),
        trace::SpanExtras {
            features_activated: call_feats,
            ..Default::default()
        },
    );

    let mut end_feats = Vec::new();
    if !trace_entry.files_changed.is_empty() {
        end_feats.push("files_changed".into());
    }
    if !trace_entry.subagents.is_empty() {
        end_feats.push("subagents_used".into());
    }
    if trace_entry.thoughts_omitted > 0 {
        end_feats.push("thoughts_omitted".into());
    }
    let _ = chain.record_with_extras(
        turn_span_id,
        &trace_entry.uid,
        duration_ms,
        trace::SpanKind::TurnEnd,
        agent.name(),
        Some(&model_tag),
        &format!(
            "{} ({} steps, {} failed)",
            trace_entry.status, trace_entry.steps_total, trace_entry.steps_failed
        ),
        Vec::new(),
        None,
        None,
        None,
        Some(trace::SpanTokens {
            input: in_tok,
            cache_read: cache_tok,
            output: out_tok,
            context: in_tok.saturating_add(cache_tok),
            reasoning: trace_entry.reasoning_tokens,
            is_rollup: true,
            usage_known: Some(usage_known),
        }),
        trace::SpanExtras {
            features_activated: end_feats,
            ..Default::default()
        },
    );
}

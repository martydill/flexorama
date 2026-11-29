//! Time-travel endpoints for the web UI: browse recorded steps, inspect
//! exactly what the model saw, restore files, fork and replay.
//!
//! Declared as a child module of `web` so it can use the web server's
//! private helpers.

use super::{stream_agent_run, StreamAction, WebState};
use crate::anthropic::Message;
use crate::trace::{
    self, decode_message, has_untracked_side_effects, tool_calls_in, FileKind, ForkRequest,
    StepRecord, ToolDefinition,
};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

fn error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, message.to_string()).into_response()
}

fn internal(e: impl std::fmt::Display) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, e)
}

const PREVIEW_CHARS: usize = 160;

fn preview(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > PREVIEW_CHARS {
        format!("{}…", flat.chars().take(PREVIEW_CHARS).collect::<String>())
    } else {
        flat
    }
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter(|b| b.block_type == "text")
        .filter_map(|b| b.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Serialize)]
struct ToolCallSummary {
    id: String,
    name: String,
}

#[derive(Serialize)]
struct StepSummary {
    id: String,
    step_index: i64,
    turn_id: String,
    turn_number: usize,
    iteration: i64,
    created_at: String,
    model: String,
    provider: String,
    message_count: usize,
    input_tokens: i64,
    output_tokens: i64,
    duration_ms: i64,
    error: Option<String>,
    has_response: bool,
    user_preview: Option<String>,
    response_preview: Option<String>,
    tool_calls: Vec<ToolCallSummary>,
    files_changed: usize,
    untracked_side_effects: bool,
    forks: Vec<String>,
}

#[derive(Serialize)]
struct TraceOverview {
    conversation_id: String,
    lineage: Option<trace::Lineage>,
    forks: Vec<trace::ForkInfo>,
    steps: Vec<StepSummary>,
    total_input_tokens: i64,
    total_output_tokens: i64,
}

pub(super) async fn get_conversation_trace(
    State(state): State<WebState>,
    Path(id): Path<String>,
) -> Response {
    let db = &state.database;
    let steps = match db.trace_list_steps(&id).await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let file_changes = match db.trace_file_changes(&id).await {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let lineage = db.conversation_lineage(&id).await.unwrap_or(None);
    let forks = db.conversation_forks(&id).await.unwrap_or_default();

    // Load just the blobs needed for previews: each turn's opening message
    // and every response.
    let mut wanted: Vec<String> = Vec::new();
    let mut turn_first: HashMap<&str, &StepRecord> = HashMap::new();
    for step in &steps {
        turn_first.entry(step.turn_id.as_str()).or_insert(step);
        if let Some(h) = &step.response_hash {
            wanted.push(h.clone());
        }
    }
    // A turn's label is the newest user text message in its first step's
    // input. Look back a bounded distance (a fork may open on tool results).
    const LABEL_LOOKBACK: usize = 24;
    for step in turn_first.values() {
        wanted.extend(
            step.message_hashes
                .iter()
                .rev()
                .take(LABEL_LOOKBACK)
                .cloned(),
        );
    }
    let blobs = match db.get_blobs(&wanted).await {
        Ok(b) => b,
        Err(e) => return internal(e),
    };
    let decode = |hash: &str| blobs.get(hash).and_then(|b| decode_message(b).ok());

    let mut files_per_step: HashMap<&str, usize> = HashMap::new();
    for change in &file_changes {
        if let Some(step_id) = &change.step_id {
            *files_per_step.entry(step_id.as_str()).or_default() += 1;
        }
    }
    let mut forks_per_step: HashMap<&str, Vec<String>> = HashMap::new();
    for fork in &forks {
        if let Some(step_id) = &fork.forked_from_step_id {
            forks_per_step
                .entry(step_id.as_str())
                .or_default()
                .push(fork.conversation_id.clone());
        }
    }

    let mut turn_numbers: HashMap<&str, usize> = HashMap::new();
    let mut summaries = Vec::with_capacity(steps.len());
    for step in &steps {
        let next = turn_numbers.len() + 1;
        let turn_number = *turn_numbers.entry(step.turn_id.as_str()).or_insert(next);
        let user_preview = turn_first.get(step.turn_id.as_str()).and_then(|first| {
            let opens_turn = first
                .message_hashes
                .last()
                .and_then(|h| decode(h))
                .map(|m| m.role == "user" && !message_text(&m).is_empty())
                .unwrap_or(false);
            let label = first
                .message_hashes
                .iter()
                .rev()
                .take(LABEL_LOOKBACK)
                .filter_map(|h| decode(h))
                .find(|m| m.role == "user" && !message_text(m).is_empty())
                .map(|m| preview(&message_text(&m)))?;
            Some(if opens_turn {
                label
            } else {
                format!("(continuing) {}", label)
            })
        });
        let response = step.response_hash.as_deref().and_then(decode);
        let tool_calls: Vec<ToolCallSummary> = response
            .as_ref()
            .map(tool_calls_in)
            .unwrap_or_default()
            .into_iter()
            .map(|c| ToolCallSummary {
                id: c.id,
                name: c.name,
            })
            .collect();
        summaries.push(StepSummary {
            id: step.id.clone(),
            step_index: step.step_index,
            turn_id: step.turn_id.clone(),
            turn_number,
            iteration: step.iteration,
            created_at: step.created_at.to_rfc3339(),
            model: step.model.clone(),
            provider: step.provider.clone(),
            message_count: step.message_hashes.len(),
            input_tokens: step.input_tokens,
            output_tokens: step.output_tokens,
            duration_ms: step.duration_ms,
            error: step.error.clone(),
            has_response: step.response_hash.is_some(),
            user_preview,
            response_preview: response
                .as_ref()
                .map(|m| preview(&message_text(m)))
                .filter(|p| !p.is_empty()),
            untracked_side_effects: tool_calls
                .iter()
                .any(|c| has_untracked_side_effects(&c.name)),
            tool_calls,
            files_changed: files_per_step.get(step.id.as_str()).copied().unwrap_or(0),
            forks: forks_per_step.remove(step.id.as_str()).unwrap_or_default(),
        });
    }

    Json(TraceOverview {
        conversation_id: id,
        lineage,
        forks,
        total_input_tokens: steps.iter().map(|s| s.input_tokens).sum(),
        total_output_tokens: steps.iter().map(|s| s.output_tokens).sum(),
        steps: summaries,
    })
    .into_response()
}

/// Messages as JSON for display. Image data is dropped (it can be megabytes
/// and is not editable); its size is reported instead.
fn display_message(message: &Message) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or(Value::Null);
    if let Some(blocks) = value.get_mut("content").and_then(|c| c.as_array_mut()) {
        for block in blocks {
            if let Some(source) = block.get_mut("source").and_then(|s| s.as_object_mut()) {
                let size = source
                    .get("data")
                    .and_then(|d| d.as_str())
                    .map(|d| d.len())
                    .unwrap_or(0);
                source.remove("data");
                source.insert("omitted_bytes".into(), Value::from(size));
            }
        }
    }
    value
}

#[derive(Serialize)]
struct FileChangeDto {
    path: String,
    tool_name: String,
    tool_use_id: String,
    before_kind: FileKind,
    after_kind: FileKind,
    diff: Option<String>,
}

#[derive(Serialize)]
struct StepDetail {
    step: StepRecord,
    system_prompt: Option<String>,
    base_system_prompt: Option<String>,
    tools: Vec<ToolDefinition>,
    messages: Vec<Value>,
    response: Option<Value>,
    file_changes: Vec<FileChangeDto>,
    untracked_side_effects: bool,
}

pub(super) async fn get_trace_step(
    State(state): State<WebState>,
    Path(step_id): Path<String>,
) -> Response {
    let db = &state.database;
    let step = match db.trace_get_step(&step_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return error(StatusCode::NOT_FOUND, "Step not found"),
        Err(e) => return internal(e),
    };

    let mut hashes = step.message_hashes.clone();
    hashes.push(step.tools_hash.clone());
    hashes.extend(step.system_prompt_hash.clone());
    hashes.extend(step.base_system_prompt_hash.clone());
    hashes.extend(step.response_hash.clone());
    let blobs = match db.get_blobs(&hashes).await {
        Ok(b) => b,
        Err(e) => return internal(e),
    };

    let mut messages = Vec::with_capacity(step.message_hashes.len());
    for hash in &step.message_hashes {
        match blobs.get(hash).map(|b| decode_message(b)) {
            Some(Ok(m)) => messages.push(display_message(&m)),
            Some(Err(e)) => return internal(format!("Corrupt message {}: {}", hash, e)),
            None => return internal(format!("Missing message blob {}", hash)),
        }
    }
    let response = step
        .response_hash
        .as_ref()
        .and_then(|h| blobs.get(h))
        .and_then(|b| decode_message(b).ok());
    let tools: Vec<ToolDefinition> = blobs
        .get(&step.tools_hash)
        .and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or_default();

    let changes = match db.trace_file_changes(&step.conversation_id).await {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let mut file_changes = Vec::new();
    for change in changes
        .into_iter()
        .filter(|c| c.step_id.as_deref() == Some(step.id.as_str()))
    {
        let text = |kind: FileKind| matches!(kind, FileKind::Text | FileKind::Absent);
        let diff = if text(change.before_kind) && text(change.after_kind) {
            let load = |h: &Option<String>| {
                let h = h.clone();
                async move {
                    match h {
                        Some(h) => db.get_blob(&h).await.ok().flatten(),
                        None => None,
                    }
                }
            };
            let before = load(&change.before_hash).await;
            let after = load(&change.after_hash).await;
            Some(trace::text_diff(
                &change.path,
                before.as_deref(),
                after.as_deref(),
            ))
        } else {
            None
        };
        file_changes.push(FileChangeDto {
            path: change.path,
            tool_name: change.tool_name,
            tool_use_id: change.tool_use_id,
            before_kind: change.before_kind,
            after_kind: change.after_kind,
            diff,
        });
    }

    let untracked_side_effects = response
        .as_ref()
        .map(|r| {
            tool_calls_in(r)
                .iter()
                .any(|c| has_untracked_side_effects(&c.name))
        })
        .unwrap_or(false);

    Json(StepDetail {
        system_prompt: step
            .system_prompt_hash
            .as_ref()
            .and_then(|h| blobs.get(h).cloned()),
        base_system_prompt: step
            .base_system_prompt_hash
            .as_ref()
            .and_then(|h| blobs.get(h).cloned()),
        tools,
        messages,
        response: response.as_ref().map(display_message),
        file_changes,
        untracked_side_effects,
        step,
    })
    .into_response()
}

#[derive(Serialize)]
struct RestorePlanDto {
    actions: Vec<trace::RestoreAction>,
    conflicts: usize,
    changes: usize,
}

async fn restore_plan_for(
    state: &WebState,
    step_id: &str,
) -> Result<Vec<trace::RestoreAction>, Response> {
    let step = match state.database.trace_get_step(step_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return Err(error(StatusCode::NOT_FOUND, "Step not found")),
        Err(e) => return Err(internal(e)),
    };
    trace::plan_restore(&state.database, &step.conversation_id, step.step_index)
        .await
        .map_err(internal)
}

pub(super) async fn get_restore_plan(
    State(state): State<WebState>,
    Path(step_id): Path<String>,
) -> Response {
    match restore_plan_for(&state, &step_id).await {
        Ok(actions) => Json(RestorePlanDto {
            conflicts: actions.iter().filter(|a| a.conflict).count(),
            changes: actions
                .iter()
                .filter(|a| a.op != trace::RestoreOp::Unchanged)
                .count(),
            actions,
        })
        .into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize, Default)]
pub(super) struct RestoreRequest {
    #[serde(default)]
    force: bool,
}

pub(super) async fn restore_files(
    State(state): State<WebState>,
    Path(step_id): Path<String>,
    Json(request): Json<RestoreRequest>,
) -> Response {
    let actions = match restore_plan_for(&state, &step_id).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    match trace::apply_restore(&state.database, &actions, request.force).await {
        Ok(outcomes) => Json(outcomes).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}

#[derive(Deserialize)]
pub(super) struct ForkPayload {
    #[serde(flatten)]
    fork: ForkRequest,
    #[serde(default)]
    restore_files: bool,
    #[serde(default)]
    force: bool,
}

#[derive(Serialize)]
struct ForkResponse {
    conversation_id: String,
    restored: Vec<trace::RestoreOutcome>,
    replay_start: trace::ReplayStart,
}

pub(super) async fn fork_step(
    State(state): State<WebState>,
    Path(step_id): Path<String>,
    Json(payload): Json<ForkPayload>,
) -> Response {
    let db = &state.database;
    let fork_state = match trace::build_fork_state(db, &step_id, &payload.fork).await {
        Ok(s) => s,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };

    // Restore before creating the fork so a conflict leaves nothing behind.
    let restored = if payload.restore_files {
        let plan = match trace::plan_restore(
            db,
            &fork_state.source_step.conversation_id,
            fork_state.source_step.step_index,
        )
        .await
        {
            Ok(p) => p,
            Err(e) => return internal(e),
        };
        match trace::apply_restore(db, &plan, payload.force).await {
            Ok(o) => o,
            Err(e) => return error(StatusCode::CONFLICT, e),
        }
    } else {
        Vec::new()
    };

    let subagent = db
        .get_conversation(&fork_state.source_step.conversation_id)
        .await
        .ok()
        .flatten()
        .and_then(|c| c.subagent);
    match trace::create_fork_conversation(db, &fork_state, subagent.as_deref()).await {
        Ok(conversation_id) => Json(ForkResponse {
            conversation_id,
            restored,
            replay_start: trace::replay_start(&fork_state.messages),
        })
        .into_response(),
        Err(e) => internal(e),
    }
}

pub(super) async fn replay_conversation_stream(
    State(state): State<WebState>,
    Path(id): Path<String>,
) -> Response {
    stream_agent_run(state, id, StreamAction::Replay)
}

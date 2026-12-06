//! `projection.applyDelta.v1` and `projection.checkpointDelta.v1` (R55-AV27):
//! history-bounded projection and checkpoint folding.
//!
//! Full `projection.apply.v2` and `projection.checkpoint.v1` serialize and
//! replay the entire `base.history` array on every call, making interpreted
//! WASM cost grow linearly with history length. Both delta operations accept
//! only `base.relevantHistory` (the subset of `base.history` whose `timerId`
//! or `id` matches `base.canonicalTimer?.id` or any `pending.commands[*].timerId`),
//! fail closed if `pending.taskOperations` contains any `rename` edge, and
//! return `historyDelta` for the caller to merge over untouched base history
//! sorted by `(endedAt DESC, timerId ASC)`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::checkpoint::{FoldedIds, check_unique_pending_ids, checkpoint};
use super::{
    ProjectionApplyInput, ProjectionBase, ProjectionPending, WinningOperationIds, project,
    validate_base_durations, validate_projection_input, validate_queue_shape,
};
use crate::CoreError;
use crate::sync_projection::{Task, TaskOperation, validate_task_log};
use crate::timer::{CanonicalTimer, HistoryItem, Outcome, replay_public};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectionDeltaInput {
    base: ProjectionDeltaBase,
    pending: ProjectionPending,
    now: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectionDeltaBase {
    #[serde(default)]
    canonical_timer: Option<CanonicalTimer>,
    #[serde(default)]
    relevant_history: Vec<HistoryItem>,
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(deserialize_with = "crate::sync_projection::deserialize_duration_map")]
    durations_ms: BTreeMap<String, i64>,
    auto_start_breaks: bool,
    #[serde(default)]
    selected_task_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectionDeltaOutput {
    canonical_timer: Option<CanonicalTimer>,
    history_delta: Vec<HistoryItem>,
    tasks: Vec<Task>,
    durations_ms: BTreeMap<String, i64>,
    auto_start_breaks: bool,
    selected_task_id: Option<String>,
    timer_outcomes: BTreeMap<String, Outcome>,
    winning_operation_ids: WinningOperationIds,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckpointDeltaBase {
    canonical_timer: Option<CanonicalTimer>,
    tasks: Vec<Task>,
    durations_ms: BTreeMap<String, i64>,
    auto_start_breaks: bool,
    selected_task_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckpointDeltaOutput {
    checkpoint: CheckpointDeltaBase,
    history_delta: Vec<HistoryItem>,
    folded: FoldedIds,
}

pub(crate) fn apply_delta_json(input: &str) -> Result<String, CoreError> {
    let apply_input = parse_delta_input(input, "projection.applyDelta.v1", "projection.apply.v2")?;
    let output = project(apply_input, replay_public)?;
    Ok(serde_json::to_string(&ProjectionDeltaOutput {
        canonical_timer: output.canonical_timer,
        history_delta: output.history,
        tasks: output.tasks,
        durations_ms: output.durations_ms,
        auto_start_breaks: output.auto_start_breaks,
        selected_task_id: output.selected_task_id,
        timer_outcomes: output.timer_outcomes,
        winning_operation_ids: output.winning_operation_ids,
    })?)
}

pub(crate) fn checkpoint_delta_json(input: &str) -> Result<String, CoreError> {
    let apply_input = parse_delta_input(
        input,
        "projection.checkpointDelta.v1",
        "projection.checkpoint.v1",
    )?;
    check_unique_pending_ids(&apply_input.pending)?;
    let output = checkpoint(apply_input.base, &apply_input.pending)?;
    let cp = output.checkpoint;
    Ok(serde_json::to_string(&CheckpointDeltaOutput {
        checkpoint: CheckpointDeltaBase {
            canonical_timer: cp.canonical_timer,
            tasks: cp.tasks,
            durations_ms: cp.durations_ms,
            auto_start_breaks: cp.auto_start_breaks,
            selected_task_id: cp.selected_task_id,
        },
        history_delta: cp.history,
        folded: output.folded,
    })?)
}

fn parse_delta_input(
    input: &str,
    operation: &str,
    fallback: &str,
) -> Result<ProjectionApplyInput, CoreError> {
    let value = crate::strict_json::parse(input)?;
    validate_delta_shape(&value)?;
    let parsed: ProjectionDeltaInput = serde_json::from_value(value)?;
    reject_pending_renames(&parsed.pending.task_operations, operation, fallback)?;
    let apply_input = ProjectionApplyInput {
        base: ProjectionBase {
            canonical_timer: parsed.base.canonical_timer,
            history: parsed.base.relevant_history,
            tasks: parsed.base.tasks,
            durations_ms: parsed.base.durations_ms,
            auto_start_breaks: parsed.base.auto_start_breaks,
            selected_task_id: parsed.base.selected_task_id,
        },
        pending: parsed.pending,
        now: parsed.now,
    };
    validate_base_durations(&apply_input.base.durations_ms)?;
    validate_projection_input(&apply_input)?;
    Ok(apply_input)
}

fn validate_delta_shape(value: &serde_json::Value) -> Result<(), CoreError> {
    let root = crate::strict_json::object(value, "projection")?;
    let base = crate::strict_json::object_field(root, "base", "base")?;
    let pending = crate::strict_json::object_field(root, "pending", "pending")?;
    let timer =
        crate::strict_json::nullable_object_field(base, "canonicalTimer", "base.canonicalTimer")?;
    if let Some(timer) = timer {
        crate::strict_json::nullable_object_field(
            timer,
            "lastIntent",
            "base.canonicalTimer.lastIntent",
        )?;
    }
    crate::strict_json::object_array_field(base, "relevantHistory", "base.relevantHistory", false)?;
    crate::strict_json::object_array_field(base, "tasks", "base.tasks", false)?;
    crate::strict_json::object_field(base, "durationsMs", "base.durationsMs")?;
    validate_queue_shape(pending, "pending")
}

fn reject_pending_renames(
    task_operations: &[TaskOperation],
    operation: &str,
    fallback: &str,
) -> Result<(), CoreError> {
    validate_task_log(task_operations)?;
    if !crate::history_carry::rename_edges(task_operations)?.is_empty() {
        return Err(CoreError::InvalidInput(format!(
            "{operation} does not accept pending task renames; use {fallback}"
        )));
    }
    Ok(())
}

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::CoreError;
use crate::sync_projection::{
    AutoStartOperation, DurationOperation, SelectedTaskOperation, Task, TaskOperation,
    deserialize_duration_map, is_canonical_task_identity, is_valid_duration_map, replay_auto_start,
    replay_durations, replay_selected_task, replay_tasks, validate_duration_fields,
    validate_operation_clock, validate_selected_task_fields, validate_task_operation_fields,
};
use crate::timer::{CanonicalTimer, HistoryItem, Outcome, WireCommand, replay_public};

pub(crate) mod checkpoint;
pub(crate) mod delta;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectionApplyInput {
    base: ProjectionBase,
    pending: ProjectionPending,
    now: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectionBase {
    #[serde(default)]
    canonical_timer: Option<CanonicalTimer>,
    #[serde(default)]
    history: Vec<HistoryItem>,
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(deserialize_with = "deserialize_duration_map")]
    durations_ms: BTreeMap<String, i64>,
    auto_start_breaks: bool,
    #[serde(default)]
    selected_task_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectionPending {
    #[serde(default)]
    commands: Vec<WireCommand>,
    #[serde(default)]
    task_operations: Vec<TaskOperation>,
    #[serde(default)]
    duration_operations: Vec<DurationOperation>,
    #[serde(default)]
    auto_start_operations: Vec<AutoStartOperation>,
    #[serde(default)]
    selected_task_operations: Vec<SelectedTaskOperation>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectionApplyOutput {
    canonical_timer: Option<CanonicalTimer>,
    history: Vec<HistoryItem>,
    tasks: Vec<Task>,
    durations_ms: BTreeMap<String, i64>,
    auto_start_breaks: bool,
    selected_task_id: Option<String>,
    timer_outcomes: BTreeMap<String, Outcome>,
    winning_operation_ids: WinningOperationIds,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WinningOperationIds {
    tasks: BTreeMap<String, String>,
    durations: BTreeMap<String, String>,
    auto_start: Option<String>,
    selected_task: Option<String>,
}

pub(crate) fn apply_v2_json(input: &str) -> Result<String, CoreError> {
    apply_json(input, replay_public)
}

pub(crate) fn apply_workspace_json(input: &str) -> Result<String, CoreError> {
    let value = crate::strict_json::parse(input)?;
    crate::timer::workspace::validate_native_device(&value)?;
    Ok(apply_workspace_value(value)?.to_string())
}

pub(crate) fn apply_workspace_value(
    input: serde_json::Value,
) -> Result<serde_json::Value, CoreError> {
    crate::timer::workspace::validate_native_device(&input)?;
    apply_value(input, crate::timer::workspace::replay)
}

pub(crate) fn apply_observed_workspace_json(
    input: &str,
    observation: &crate::timer::workspace::observation::Observation<'_>,
) -> Result<String, CoreError> {
    let value = crate::strict_json::parse(input)?;
    crate::timer::workspace::validate_native_device(&value)?;
    Ok(apply_observed_value(value, observation)?.to_string())
}

pub(crate) fn apply_observed_value(
    input: serde_json::Value,
    observation: &crate::timer::workspace::observation::Observation<'_>,
) -> Result<serde_json::Value, CoreError> {
    crate::timer::workspace::validate_native_device(&input)?;
    apply_value(input, |timer, history, commands, now| {
        crate::timer::workspace::observation::replay(timer, history, commands, now, observation)
    })
}

pub(crate) fn apply_monotonic_value(
    input: serde_json::Value,
    observed: &crate::timer::workspace::retarget_observation::RunningTimer,
) -> Result<serde_json::Value, CoreError> {
    crate::timer::workspace::validate_native_device(&input)?;
    apply_value(input, |timer, history, commands, now| {
        crate::timer::workspace::retarget_observation::replay(
            timer, history, commands, now, observed,
        )
    })
}

pub(crate) fn apply_selected_workspace_value(
    input: serde_json::Value,
    selected: serde_json::Value,
    observed: Option<&crate::timer::workspace::retarget_observation::RunningTimer>,
) -> Result<serde_json::Value, CoreError> {
    crate::timer::workspace::validate_native_device(&input)?;
    validate_projection_shape(&input)?;
    // Consume the raw history before replay. Only the compact typed base is
    // duplicated; retained output is dropped without another JSON history tree.
    let input: ProjectionApplyInput = serde_json::from_value(input)?;
    validate_base_durations(&input.base.durations_ms)?;
    validate_projection_input(&input)?;
    let base = input.base.clone();
    let now = input.now.clone();
    let replay = |timer, history, commands, now: &str| match observed {
        Some(observed) => crate::timer::workspace::retarget_observation::replay(
            timer, history, commands, now, observed,
        ),
        None => crate::timer::workspace::replay(timer, history, commands, now),
    };
    project(input, replay)?;
    let pending = crate::strict_json::object(&selected, "pending")?;
    validate_queue_shape(pending, "pending")?;
    let input = ProjectionApplyInput {
        base,
        pending: serde_json::from_value(selected)?,
        now,
    };
    validate_projection_input(&input)?;
    Ok(serde_json::to_value(project(input, replay)?)?)
}

fn apply_value(
    input: serde_json::Value,
    replay_timer: impl FnOnce(
        Option<CanonicalTimer>,
        Vec<HistoryItem>,
        Vec<WireCommand>,
        &str,
    ) -> Result<crate::timer::TimerReductionOutput, CoreError>,
) -> Result<serde_json::Value, CoreError> {
    validate_projection_shape(&input)?;
    let input: ProjectionApplyInput = serde_json::from_value(input)?;
    validate_base_durations(&input.base.durations_ms)?;
    validate_projection_input(&input)?;
    Ok(serde_json::to_value(project(input, replay_timer)?)?)
}

fn apply_json(
    input: &str,
    replay_timer: impl FnOnce(
        Option<CanonicalTimer>,
        Vec<HistoryItem>,
        Vec<WireCommand>,
        &str,
    ) -> Result<crate::timer::TimerReductionOutput, CoreError>,
) -> Result<String, CoreError> {
    let value = crate::strict_json::parse(input)?;
    Ok(apply_value(value, replay_timer)?.to_string())
}

fn project(
    input: ProjectionApplyInput,
    replay_timer: impl FnOnce(
        Option<CanonicalTimer>,
        Vec<HistoryItem>,
        Vec<WireCommand>,
        &str,
    ) -> Result<crate::timer::TimerReductionOutput, CoreError>,
) -> Result<ProjectionApplyOutput, CoreError> {
    let timer = replay_carried_timer(
        input.base.canonical_timer,
        input.base.history,
        input.pending.commands,
        &input.pending.task_operations,
        &input.now,
        replay_timer,
    )?;
    let tasks = replay_tasks(input.base.tasks, input.pending.task_operations)?;
    let durations = replay_durations(
        Some(input.base.durations_ms),
        input.pending.duration_operations,
    )?;
    let auto_start = replay_auto_start(
        input.base.auto_start_breaks,
        input.pending.auto_start_operations,
    )?;
    let active_task_ids = tasks.tasks.iter().map(|task| task.id.clone()).collect();
    let selected_task = replay_selected_task(
        input.base.selected_task_id,
        input.pending.selected_task_operations,
        active_task_ids,
    )?;

    Ok(ProjectionApplyOutput {
        canonical_timer: timer.canonical_timer,
        history: timer.history,
        tasks: tasks.tasks,
        durations_ms: durations.durations_ms,
        auto_start_breaks: auto_start.auto_start_breaks,
        selected_task_id: selected_task.selected_task_id,
        timer_outcomes: timer.outcomes,
        winning_operation_ids: WinningOperationIds {
            tasks: tasks.winning_operation_ids,
            durations: durations.winning_operation_ids,
            auto_start: auto_start.winning_operation_id,
            selected_task: selected_task.winning_operation_id,
        },
    })
}

/// Replay the timer domain, then move the finished history that the pending
/// renames cover. Base edges are already applied by whoever produced the
/// base, so pending edges apply after them. This equals one pass over the
/// full log only when no pending edge is in the base and every pending edge
/// sorts after every base edge. Otherwise the result is a local preview that
/// the next full pass replaces; see `tests/history_carry/reused_base.rs`.
pub(crate) fn replay_carried_timer(
    canonical_timer: Option<CanonicalTimer>,
    history: Vec<HistoryItem>,
    commands: Vec<WireCommand>,
    task_operations: &[TaskOperation],
    now: &str,
    replay_timer: impl FnOnce(
        Option<CanonicalTimer>,
        Vec<HistoryItem>,
        Vec<WireCommand>,
        &str,
    ) -> Result<crate::timer::TimerReductionOutput, CoreError>,
) -> Result<crate::timer::TimerReductionOutput, CoreError> {
    let mut timer = replay_timer(canonical_timer, history, commands, now)?;
    // Same checks and wording as the task replay that follows.
    crate::sync_projection::validate_task_log(task_operations)?;
    let rename_edges = crate::history_carry::rename_edges(task_operations)?;
    crate::history_carry::carry(
        &rename_edges,
        &crate::history_carry::session_starts(&timer.sessions)?,
        &mut timer.history,
        timer.canonical_timer.as_mut(),
    )?;
    Ok(timer)
}

fn validate_projection_shape(value: &serde_json::Value) -> Result<(), CoreError> {
    let root = crate::strict_json::object(value, "projection")?;
    let base = crate::strict_json::object_field(root, "base", "base")?;
    let pending = crate::strict_json::object_field(root, "pending", "pending")?;
    validate_projection_base_shape(base)?;
    validate_queue_shape(pending, "pending")
}

fn validate_projection_base_shape(
    base: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), CoreError> {
    let timer =
        crate::strict_json::nullable_object_field(base, "canonicalTimer", "base.canonicalTimer")?;
    if let Some(timer) = timer {
        crate::strict_json::nullable_object_field(
            timer,
            "lastIntent",
            "base.canonicalTimer.lastIntent",
        )?;
    }
    crate::strict_json::object_array_field(base, "history", "base.history", false)?;
    crate::strict_json::object_array_field(base, "tasks", "base.tasks", false)?;
    crate::strict_json::object_field(base, "durationsMs", "base.durationsMs")?;
    Ok(())
}

fn validate_queue_shape(
    queues: &serde_json::Map<String, serde_json::Value>,
    path: &str,
) -> Result<(), CoreError> {
    for field in [
        "commands",
        "taskOperations",
        "durationOperations",
        "autoStartOperations",
        "selectedTaskOperations",
    ] {
        crate::strict_json::object_array_field(queues, field, &format!("{path}.{field}"), false)?;
    }
    Ok(())
}

fn validate_projection_input(input: &ProjectionApplyInput) -> Result<(), CoreError> {
    validate_base_tasks(&input.base.tasks)?;
    validate_base_selected_task(&input.base.selected_task_id, &input.base.tasks)?;
    validate_task_operations(&input.pending.task_operations)?;
    validate_duration_operations(&input.pending.duration_operations)?;
    validate_auto_start_operations(&input.pending.auto_start_operations)?;
    validate_selected_task_operations(&input.pending.selected_task_operations)
}

fn validate_base_tasks(tasks: &[Task]) -> Result<(), CoreError> {
    let mut task_ids = BTreeSet::new();
    for task in tasks {
        if !is_canonical_task_identity(&task.id, &task.title)? || !task_ids.insert(&task.id) {
            return Err(CoreError::InvalidInput(
                "invalid base task identity or title".into(),
            ));
        }
    }
    Ok(())
}

fn validate_base_selected_task(
    selected_task_id: &Option<String>,
    tasks: &[Task],
) -> Result<(), CoreError> {
    if let Some(task_id) = selected_task_id {
        if task_id.is_empty() || !tasks.iter().any(|task| &task.id == task_id) {
            return Err(CoreError::InvalidInput(
                "invalid base selected task identity".into(),
            ));
        }
    }
    Ok(())
}

fn validate_task_operations(operations: &[TaskOperation]) -> Result<(), CoreError> {
    for operation in operations {
        validate_operation_clock(&operation.clock)?;
        validate_task_operation_fields(operation)?;
    }
    Ok(())
}

fn validate_duration_operations(operations: &[DurationOperation]) -> Result<(), CoreError> {
    for operation in operations {
        validate_operation_clock(&operation.clock)?;
        validate_duration_fields(operation)?;
    }
    Ok(())
}

fn validate_auto_start_operations(operations: &[AutoStartOperation]) -> Result<(), CoreError> {
    for operation in operations {
        validate_operation_clock(&operation.clock)?;
    }
    Ok(())
}

fn validate_selected_task_operations(
    operations: &[SelectedTaskOperation],
) -> Result<(), CoreError> {
    for operation in operations {
        validate_operation_clock(&operation.clock)?;
        validate_selected_task_fields(operation)?;
    }
    Ok(())
}

fn validate_base_durations(durations: &BTreeMap<String, i64>) -> Result<(), CoreError> {
    if !is_valid_duration_map(durations) {
        return Err(CoreError::InvalidInput("invalid base durations".into()));
    }
    Ok(())
}

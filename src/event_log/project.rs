use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, SecondsFormat, Utc};

use crate::CoreError;
use crate::sync_projection::Task;
use crate::task::TitleOrderKey;
use crate::timer::{CanonicalTimer, HistoryItem, Intent};

use super::model::{
    EventLogSnapshot, ProjectedTaskCompletion, ProjectedTaskPlan, ReduceOutput, SnapshotSession,
};
use super::reducer::{REQUIRES_ARCHIVED_HISTORY, ReducedLog, effective_task_version};
use super::task_renames::{TaskEdit, TaskRenames, edits};

pub(crate) fn project_reduced(reduced: ReducedLog) -> Result<ReduceOutput, CoreError> {
    let state = &reduced.state;
    let tasks = project_tasks(state);
    let active_task_ids: BTreeSet<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
    let canonical_timer = project_current_timer(state)?;
    let history = project_history(state)?;
    let task_completions = project_completions(state, &active_task_ids);
    let task_plans = project_plans(state, &active_task_ids);
    let durations_ms = state
        .durations
        .iter()
        .map(|(phase, item)| (phase.clone(), item.duration_ms))
        .collect();
    let renames = TaskRenames::of(state);
    let selected_task_id = state
        .selected_task
        .task_id
        .as_deref()
        .map(|id| renames.resolve(id, &state.selected_task.version))
        .filter(|id| active_task_ids.contains(id))
        .map(str::to_owned);

    // Segment IDs start with their month, so the map already lists them in time order.
    let history_segments = state.history_segments.values().cloned().collect();
    let history_required_event_ids = reduced
        .outcomes
        .iter()
        .filter(|(_, outcome)| outcome.reason == Some(REQUIRES_ARCHIVED_HISTORY))
        .map(|(id, _)| id.clone())
        .collect();

    Ok(ReduceOutput {
        fingerprint: None,
        canonical_timer,
        history,
        history_segments,
        tasks,
        task_completions,
        task_plans,
        durations_ms,
        auto_start_breaks: state.auto_start.enabled,
        selected_task_id,
        vector_clock: reduced.vector_clock,
        max_at_ms: reduced.max_at_ms,
        outcomes: reduced.outcomes,
        history_required_event_ids,
        history_required_segment_ids: Vec::new(),
    })
}

fn project_tasks(state: &EventLogSnapshot) -> Vec<Task> {
    let mut keyed: Vec<(TitleOrderKey, Task)> = state
        .tasks
        .iter()
        .filter(|(_, item)| !item.deleted)
        .map(|(id, item)| {
            (
                TitleOrderKey::new(&item.title),
                Task {
                    id: id.clone(),
                    title: item.title.clone(),
                },
            )
        })
        .collect();
    keyed.sort_by(|(left_key, left), (right_key, right)| {
        left_key
            .cmp(right_key)
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.id.cmp(&right.id))
    });
    keyed.into_iter().map(|(_, task)| task).collect()
}

fn project_current_timer(state: &EventLogSnapshot) -> Result<Option<CanonicalTimer>, CoreError> {
    let Some(current_id) = &state.current_timer_id else {
        return Ok(None);
    };
    let Some(session) = state.sessions.get(current_id) else {
        return Ok(None);
    };
    Ok(Some(canonical_timer_from_session(session, state)?))
}

fn canonical_timer_from_session(
    session: &SnapshotSession,
    state: &EventLogSnapshot,
) -> Result<CanonicalTimer, CoreError> {
    let task_id = session_task_id(session, &TaskRenames::of(state));
    let last_intent = session
        .last_intent_type
        .as_ref()
        .filter(|_| !session.last_version.is_empty())
        .map(|kind| {
            Ok::<_, CoreError>(Intent {
                command_id: session.last_version.id.clone(),
                device_id: Some(session.last_version.device_id.clone()),
                kind: kind.clone(),
                occurred_at: format_ms(session.last_version.at_ms)?,
                native_extensions: BTreeMap::new(),
            })
        })
        .transpose()?;
    Ok(CanonicalTimer {
        id: session.timer_id.clone(),
        task_id,
        phase: session.phase.clone(),
        status: session.status.clone(),
        planned_duration_ms: session.planned_duration_ms,
        elapsed_at_anchor_ms: session
            .elapsed_at_anchor_ms
            .clamp(0, session.elapsed_limit_ms()),
        anchor_at: format_ms(session.anchor_at_ms)?,
        started_at: Some(format_ms(session.started_at_ms)?),
        open_ended: session.open_ended,
        started_by_device_id: session.started_by_device_id.clone(),
        last_intent,
    })
}

fn project_history(state: &EventLogSnapshot) -> Result<Vec<HistoryItem>, CoreError> {
    let mut terminal: Vec<&SnapshotSession> = state
        .sessions
        .values()
        .filter(|session| {
            matches!(
                session.status.as_str(),
                "completed" | "cancelled" | "superseded"
            )
        })
        .collect();
    terminal.sort_by(|left, right| {
        left.ended_at_ms
            .unwrap_or(left.anchor_at_ms)
            .cmp(&right.ended_at_ms.unwrap_or(right.anchor_at_ms))
            .then_with(|| left.timer_id.cmp(&right.timer_id))
    });
    terminal
        .into_iter()
        .map(|session| history_item_from_session(session, state))
        .collect()
}

fn history_item_from_session(
    session: &SnapshotSession,
    state: &EventLogSnapshot,
) -> Result<HistoryItem, CoreError> {
    let end_ms = session.ended_at_ms.unwrap_or(session.anchor_at_ms);
    let ended_at = format_ms(end_ms)?;
    let completed_at = (session.status == "completed").then(|| ended_at.clone());
    let task_id = session_task_id(session, &TaskRenames::of(state));
    Ok(HistoryItem {
        id: session.timer_id.clone(),
        timer_id: session.timer_id.clone(),
        task_id,
        command_id: session.terminal_event_id.clone(),
        phase: session.phase.clone(),
        status: session.status.clone(),
        planned_duration_ms: session.planned_duration_ms,
        completed_at,
        ended_at: Some(ended_at),
        elapsed_ms: Some(
            session
                .elapsed_at_anchor_ms
                .clamp(0, session.elapsed_limit_ms()),
        ),
        started_at: Some(format_ms(session.started_at_ms)?),
        open_ended: session.open_ended,
    })
}

/// The task a session belongs to after the renames made since it was assigned.
fn session_task_id(session: &SnapshotSession, renames: &TaskRenames<'_>) -> Option<String> {
    let task_id = session.task_id.as_deref()?;
    let assigned = effective_task_version(session);
    Some(renames.resolve(task_id, &assigned).to_owned())
}

/// The newest edit of each live task, after every edit has moved along the renames.
fn newest_edits<'a, E: TaskEdit>(
    items: &'a BTreeMap<String, E>,
    renames: &TaskRenames<'a>,
    active_task_ids: &BTreeSet<&str>,
) -> BTreeMap<&'a str, &'a E> {
    let mut by_task: BTreeMap<&str, &E> = BTreeMap::new();
    for (task_id, newest) in items {
        for edit in edits(newest) {
            let resolved = renames.resolve(task_id, edit.version());
            if !active_task_ids.contains(resolved) {
                continue;
            }
            let current = by_task.entry(resolved).or_insert(edit);
            if edit.version() > current.version() {
                *current = edit;
            }
        }
    }
    by_task
}

fn project_completions(
    state: &EventLogSnapshot,
    active_task_ids: &BTreeSet<&str>,
) -> Vec<ProjectedTaskCompletion> {
    newest_edits(&state.completions, &TaskRenames::of(state), active_task_ids)
        .into_iter()
        .map(|(task_id, item)| ProjectedTaskCompletion {
            task_id: task_id.to_owned(),
            done: item.done,
            edit_id: item.version.id.clone(),
            updated_at_ms: item.version.at_ms,
        })
        .collect()
}

fn project_plans(
    state: &EventLogSnapshot,
    active_task_ids: &BTreeSet<&str>,
) -> Vec<ProjectedTaskPlan> {
    newest_edits(&state.plans, &TaskRenames::of(state), active_task_ids)
        .into_iter()
        .map(|(task_id, item)| ProjectedTaskPlan {
            task_id: task_id.to_owned(),
            day: item.day.clone(),
            rank: item.rank,
            estimate: item.estimate,
            edit_id: item.version.id.clone(),
            updated_at_ms: item.version.at_ms,
        })
        .collect()
}

pub(crate) fn format_ms(ms: i64) -> Result<String, CoreError> {
    let timestamp = DateTime::<Utc>::from_timestamp_millis(ms)
        .ok_or_else(|| CoreError::InvalidTimestamp(ms.to_string()))?;
    Ok(timestamp.to_rfc3339_opts(SecondsFormat::Millis, true))
}

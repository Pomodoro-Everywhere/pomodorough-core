use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, SecondsFormat, Utc};

use crate::CoreError;
use crate::sync_projection::Task;
use crate::task::TitleOrderKey;
use crate::timer::{CanonicalTimer, HistoryItem, Intent};

use super::model::{
    EventLogSnapshot, ProjectedTaskCompletion, ProjectedTaskPlan, ReduceOutput, SnapshotSession,
    VersionKey,
};
use super::reducer::{REQUIRES_ARCHIVED_HISTORY, ReducedLog, resolve_rename_target};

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
    let selected_task_id = state
        .selected_task
        .task_id
        .as_deref()
        .map(|id| resolve_rename_target(&state.renames, id))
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
    let task_id = session
        .task_id
        .as_deref()
        .map(|id| resolve_rename_target(&state.renames, id).to_owned());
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
    let task_id = session
        .task_id
        .as_deref()
        .map(|id| resolve_rename_target(&state.renames, id).to_owned());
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

fn project_completions(
    state: &EventLogSnapshot,
    active_task_ids: &BTreeSet<&str>,
) -> Vec<ProjectedTaskCompletion> {
    let mut by_task: BTreeMap<String, (&VersionKey, ProjectedTaskCompletion)> = BTreeMap::new();
    for (task_id, item) in &state.completions {
        let resolved = resolve_rename_target(&state.renames, task_id);
        if !active_task_ids.contains(resolved) {
            continue;
        }
        let replace = by_task
            .get(resolved)
            .is_none_or(|(existing_ver, _)| item.version > **existing_ver);
        if replace {
            by_task.insert(
                resolved.to_owned(),
                (
                    &item.version,
                    ProjectedTaskCompletion {
                        task_id: resolved.to_owned(),
                        done: item.done,
                        edit_id: item.version.id.clone(),
                        updated_at_ms: item.version.at_ms,
                    },
                ),
            );
        }
    }
    by_task.into_values().map(|(_, item)| item).collect()
}

fn project_plans(
    state: &EventLogSnapshot,
    active_task_ids: &BTreeSet<&str>,
) -> Vec<ProjectedTaskPlan> {
    let mut by_task: BTreeMap<String, (&VersionKey, ProjectedTaskPlan)> = BTreeMap::new();
    for (task_id, item) in &state.plans {
        let resolved = resolve_rename_target(&state.renames, task_id);
        if !active_task_ids.contains(resolved) {
            continue;
        }
        let replace = by_task
            .get(resolved)
            .is_none_or(|(existing_ver, _)| item.version > **existing_ver);
        if replace {
            by_task.insert(
                resolved.to_owned(),
                (
                    &item.version,
                    ProjectedTaskPlan {
                        task_id: resolved.to_owned(),
                        day: item.day.clone(),
                        rank: item.rank,
                        estimate: item.estimate,
                        edit_id: item.version.id.clone(),
                        updated_at_ms: item.version.at_ms,
                    },
                ),
            );
        }
    }
    by_task.into_values().map(|(_, item)| item).collect()
}

pub(crate) fn format_ms(ms: i64) -> Result<String, CoreError> {
    let timestamp = DateTime::<Utc>::from_timestamp_millis(ms)
        .ok_or_else(|| CoreError::InvalidTimestamp(ms.to_string()))?;
    Ok(timestamp.to_rfc3339_opts(SecondsFormat::Millis, true))
}

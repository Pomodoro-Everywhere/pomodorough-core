//! History carryover on task rename (R54-C04).
//!
//! Task identity hashes the title, so a rename gives the task a new ID. A
//! `rename` task operation records the edge from the old ID to the new one.
//! Each edge moves the finished history that started at or before the rename
//! from the old ID to the new ID. Edges apply in reducer order
//! `(hlcWallMs, hlcCounter, deviceId, id)`, so every device and the server
//! reach the same result from the same operation log, whatever order the
//! operations arrived in.
//!
//! A row's start is the reducer session `startedAt` for its timer, whatever
//! the row's status. A row without a session falls back to its end time
//! (`completedAt` when completed, `endedAt` otherwise). The end is never
//! before the start, so a missing session can only move fewer rows.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::CoreError;
use crate::strict_json::shape::{Field, Shape};
use crate::sync_projection::{
    TaskOperation, operation_clock_key, renamed_task_id, validate_standalone_timestamps,
    validate_task_log,
};
use crate::task::displaced_names::displaced_names;
use crate::timer::{CanonicalTimer, HistoryItem, WireSession, parse_time};

/// One rename: rows of `from` that started at or before `at` move to `to`.
#[derive(Debug)]
pub(crate) struct RenameEdge {
    from: String,
    to: String,
    /// The last delete of each name before this rename. 0 when there is none.
    from_generation: usize,
    to_generation: usize,
    at: DateTime<Utc>,
    /// Set when `from` is a name that this rename replaced. These bounds then
    /// apply and not `at`. The edge also moves a live timer, because the
    /// planner cannot retarget one from a name it never saw.
    displaced: Option<DisplacedBounds>,
}

#[derive(Debug)]
struct DisplacedBounds {
    /// The task got the name `from`. What was there before is not its history.
    since: DateTime<Utc>,
    /// `from` became a task again. A focus that still ran then stays, because
    /// a merge may have retargeted it to `from` from another task. `None` when
    /// `from` is no task any more.
    until: Option<DateTime<Utc>>,
}

/// When a row or timer was with its current task.
#[derive(Clone, Copy)]
struct Stay {
    start: DateTime<Utc>,
    /// A focus that ran through a rename was retargeted, so only its end tells
    /// whether a displaced name collected it.
    end: DateTime<Utc>,
    /// The rename that moved it to its current name, if any.
    joined: Option<DateTime<Utc>>,
    /// The last delete of that name before it moved there.
    generation: usize,
    /// It came from a displaced name. A device that knew only that name can use
    /// it after the task's later renames, so their time bounds do not apply.
    from_displaced: bool,
}

/// Start time of each reducer session, keyed by timer ID.
pub(crate) type SessionStarts = BTreeMap<String, DateTime<Utc>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CarryHistoryInput {
    canonical_timer: Option<CanonicalTimer>,
    history: Vec<HistoryItem>,
    sessions: Vec<WireSession>,
    task_operations: Vec<TaskOperation>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CarryHistoryOutput {
    canonical_timer: Option<CanonicalTimer>,
    history: Vec<HistoryItem>,
}

/// `task.carryHistory.v1`: apply every rename in a complete task operation
/// log to the history and canonical timer of a full timer reduction.
pub(crate) fn carry_history_json(input: &str) -> Result<String, CoreError> {
    let value = strict_carry_input(input)?;
    let input: CarryHistoryInput = serde_json::from_value(value)?;
    validate_task_log(&input.task_operations)?;
    validate_standalone_timestamps(input.task_operations.iter().map(|op| &op.clock))?;
    crate::timer::workspace::validate_pair(input.canonical_timer.as_ref(), &input.history)?;
    require_uncarried(
        input.canonical_timer.as_ref(),
        &input.history,
        &input.sessions,
    )?;
    let edges = full_log_edges(&input.task_operations)?;
    let starts = session_starts(&input.sessions)?;
    let mut output = CarryHistoryOutput {
        canonical_timer: input.canonical_timer,
        history: input.history,
    };
    carry(
        &edges,
        &starts,
        &mut output.history,
        output.canonical_timer.as_mut(),
    )?;
    Ok(serde_json::to_string(&output)?)
}

fn strict_carry_input(input: &str) -> Result<serde_json::Value, CoreError> {
    let value = crate::strict_json::parse(input)?;
    let root = crate::strict_json::object(&value, "carry input")?;
    if !root.contains_key("canonicalTimer") {
        return Err(CoreError::InvalidInput(
            "canonicalTimer must be a JSON object or null".into(),
        ));
    }
    crate::strict_json::nullable_object_field(root, "canonicalTimer", "canonicalTimer")?;
    for field in ["history", "sessions", "taskOperations"] {
        crate::strict_json::object_array_field(root, field, field, true)?;
    }
    crate::strict_json::shape::validate(&value, &CARRY_OBJECTS, "")?;
    Ok(value)
}

/// Serde would otherwise read a timer's or session's last intent from a
/// positional JSON array.
const CARRY_OBJECTS: Shape = Shape::Fields(&[
    Field::optional(
        "canonicalTimer",
        Shape::Nullable(&crate::timer::TIMER_OBJECTS),
    ),
    Field::optional("sessions", Shape::Array(&crate::timer::TIMER_OBJECTS)),
]);

/// Carrying is not idempotent, so the input must be uncarried reducer output.
/// Reducer sessions keep the raw task, so a row or terminal timer whose
/// `taskId` differs from its own session was carried already (or was edited
/// after the reduction) and fails closed. A row without a session cannot be
/// checked.
fn require_uncarried(
    canonical_timer: Option<&CanonicalTimer>,
    history: &[HistoryItem],
    sessions: &[WireSession],
) -> Result<(), CoreError> {
    let session_tasks = sessions
        .iter()
        .map(|session| (session.timer_id.as_str(), &session.task_id))
        .collect::<BTreeMap<_, _>>();
    let rows = history.iter().map(|row| (&row.timer_id, &row.task_id));
    let timer = canonical_timer.map(|timer| (&timer.id, &timer.task_id));
    for (timer_id, task_id) in rows.chain(timer) {
        if session_tasks
            .get(timer_id.as_str())
            .is_some_and(|session_task| *session_task != task_id)
        {
            return Err(CoreError::InvalidInput(format!(
                "history for timer {timer_id} disagrees with its session taskId; \
                 pass uncarried reducer output"
            )));
        }
    }
    Ok(())
}

/// The rename edges of a complete log. A rename that replaced another device's
/// name for the task also moves what that name collected.
fn full_log_edges(operations: &[TaskOperation]) -> Result<Vec<RenameEdge>, CoreError> {
    let mut displaced = displaced_names(operations)?.into_iter().peekable();
    let mut edges = Vec::new();
    let mut generations = BTreeMap::new();
    let mut ordered = operations.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|op| operation_clock_key(&op.clock));
    for (index, rename) in ordered.into_iter().enumerate() {
        if rename.kind == "delete" {
            generations.insert(&rename.task_id, index + 1);
        }
        if rename.kind != "rename" {
            continue;
        }
        let mut edge = rename_edge(rename)?;
        edge.from_generation = *generations.get(&edge.from).unwrap_or(&0);
        edge.to_generation = *generations.get(&edge.to).unwrap_or(&0);
        let to_generation = edge.to_generation;
        edges.push(edge);
        if let Some(name) = displaced.next_if(|name| name.rename_id == rename.clock.id) {
            edges.push(RenameEdge {
                from_generation: *generations.get(&name.task_id).unwrap_or(&0),
                to_generation,
                from: name.task_id,
                to: name.to,
                at: parse_time(&rename.clock.occurred_at)?,
                displaced: Some(DisplacedBounds {
                    since: parse_time(&name.since)?,
                    until: name.recreated_at.as_deref().map(parse_time).transpose()?,
                }),
            });
        }
    }
    Ok(edges)
}

fn ordered_renames(operations: &[TaskOperation]) -> Vec<&TaskOperation> {
    let mut renames = operations
        .iter()
        .filter(|operation| operation.kind == "rename")
        .collect::<Vec<_>>();
    renames.sort_by(|left, right| {
        operation_clock_key(&left.clock).cmp(&operation_clock_key(&right.clock))
    });
    renames
}

/// The rename edges of a validated task log, in reducer order.
pub(crate) fn rename_edges(operations: &[TaskOperation]) -> Result<Vec<RenameEdge>, CoreError> {
    ordered_renames(operations)
        .into_iter()
        .map(rename_edge)
        .collect()
}

fn rename_edge(operation: &TaskOperation) -> Result<RenameEdge, CoreError> {
    Ok(RenameEdge {
        from: operation.task_id.clone(),
        to: renamed_task_id(operation)?,
        from_generation: 0,
        to_generation: 0,
        at: parse_time(&operation.clock.occurred_at)?,
        displaced: None,
    })
}

/// Start time of each session. A timer ID may appear only once.
pub(crate) fn session_starts(sessions: &[WireSession]) -> Result<SessionStarts, CoreError> {
    let mut starts = SessionStarts::new();
    for session in sessions {
        let start = parse_time(&session.started_at)?;
        if starts.insert(session.timer_id.clone(), start).is_some() {
            return Err(CoreError::InvalidInput("duplicate session timerId".into()));
        }
    }
    Ok(starts)
}

/// Move history rows and a terminal canonical timer along the rename edges.
/// Only `taskId` changes; every other field and the row order stay the same.
pub(crate) fn carry(
    edges: &[RenameEdge],
    starts: &SessionStarts,
    history: &mut [HistoryItem],
    canonical_timer: Option<&mut CanonicalTimer>,
) -> Result<(), CoreError> {
    if edges.is_empty() {
        return Ok(());
    }
    let mut row_stays = history
        .iter()
        .map(|row| row_stay(row, starts))
        .collect::<Result<Vec<_>, _>>()?;
    let mut timer_stay = match &canonical_timer {
        Some(timer) => Some(timer_stay(timer, history, &row_stays, starts)?),
        None => None,
    };
    let timer_ended = canonical_timer.as_deref().is_some_and(has_ended);
    let mut timer_task = canonical_timer;
    for edge in edges {
        for (row, stay) in history.iter_mut().zip(&mut row_stays) {
            move_along(&mut row.task_id, stay, edge);
        }
        if let (Some(timer), Some(stay)) = (timer_task.as_deref_mut(), &mut timer_stay) {
            if timer_ended || edge.displaced.is_some() || edge.lifts_time_bound(*stay) {
                move_along(&mut timer.task_id, stay, edge);
            }
        }
    }
    Ok(())
}

fn move_along(task_id: &mut Option<String>, stay: &mut Stay, edge: &RenameEdge) {
    if task_id.as_deref() == Some(edge.from.as_str()) && edge.covers(*stay) {
        *task_id = Some(edge.to.clone());
        stay.from_displaced = edge.displaced.is_some() || edge.lifts_time_bound(*stay);
        stay.joined = Some(edge.at);
        stay.generation = edge.to_generation;
    }
}

impl RenameEdge {
    fn covers(&self, stay: Stay) -> bool {
        match &self.displaced {
            None => stay.start <= self.at || self.lifts_time_bound(stay),
            Some(bounds) => {
                let moved_here = stay.joined.is_some();
                (!moved_here || self.same_task(stay)) && bounds.cover(stay)
            }
        }
    }

    /// Late rows of a displaced name follow every later rename of their task.
    fn lifts_time_bound(&self, stay: Stay) -> bool {
        stay.from_displaced && self.same_task(stay)
    }

    /// `from` was not deleted since the row moved to it. After a delete, the
    /// title can name another task.
    fn same_task(&self, stay: Stay) -> bool {
        stay.generation == self.from_generation
    }
}

impl DisplacedBounds {
    /// What a rename brought to the name belongs to the task, however late it
    /// ended. Only what was recorded on the name can belong to a later task.
    fn cover(&self, stay: Stay) -> bool {
        stay.joined.is_some_and(|joined| joined >= self.since)
            || stay.end >= self.since && self.until.is_none_or(|until| stay.end < until)
    }
}

fn row_stay(row: &HistoryItem, starts: &SessionStarts) -> Result<Stay, CoreError> {
    let end = if row.status == "completed" {
        row.completed_at.as_deref()
    } else {
        row.ended_at.as_deref()
    };
    let end = end.map(parse_time).transpose()?;
    let start = starts.get(&row.timer_id).copied().or(end);
    let start =
        start.ok_or_else(|| CoreError::InvalidInput("history row has no end time".into()))?;
    Ok(Stay {
        start,
        end: end.unwrap_or(start),
        joined: None,
        generation: 0,
        from_displaced: false,
    })
}

/// A live timer follows the planner's retarget command instead of an edge.
fn has_ended(timer: &CanonicalTimer) -> bool {
    matches!(
        timer.status.as_str(),
        "completed" | "cancelled" | "superseded"
    )
}

/// The canonical timer equals its own history row when one exists, so the timer
/// and its row always move together.
fn timer_stay(
    timer: &CanonicalTimer,
    history: &[HistoryItem],
    row_stays: &[Stay],
    starts: &SessionStarts,
) -> Result<Stay, CoreError> {
    if let Some(index) = history.iter().position(|row| row.timer_id == timer.id) {
        return Ok(row_stays[index]);
    }
    let anchor = parse_time(&timer.anchor_at)?;
    Ok(Stay {
        start: starts.get(&timer.id).copied().unwrap_or(anchor),
        end: if has_ended(timer) {
            anchor
        } else {
            DateTime::<Utc>::MAX_UTC
        },
        joined: None,
        generation: 0,
        from_displaced: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timer::format_time;

    fn edge(from: &str, to: &str, at: &str) -> RenameEdge {
        RenameEdge {
            from: from.into(),
            to: to.into(),
            from_generation: 0,
            to_generation: 0,
            at: parse_time(at).unwrap(),
            displaced: None,
        }
    }

    #[test]
    fn edge_bound_is_inclusive_and_formats_round_trip() {
        let at = "2026-11-12T10:00:00Z";
        let mut task = Some("a".to_owned());
        let start = parse_time(at).unwrap();
        let mut stay = Stay {
            start,
            end: start,
            joined: None,
            generation: 0,
            from_displaced: false,
        };
        move_along(&mut task, &mut stay, &edge("a", "b", at));
        assert_eq!(task.as_deref(), Some("b"));
        assert_eq!(format_time(&parse_time(at).unwrap()), at);
    }
}

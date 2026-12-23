//! How long the break after a focus is.
//!
//! An open-ended focus can run past its plan. The break then grows with the
//! work: a 50-minute focus on a 25-minute plan doubles the 5-minute break. The
//! longer of the two break settings is the most it can reach, and a focus that
//! ends early never shortens it.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{HistoryItem, parse_time, validate_history};
use crate::CoreError;
use crate::strict_json::shape::{Field, Shape};

const MINUTE_MS: i64 = 60_000;
const REQUEST: Shape = Shape::Record(&[
    Field::required(
        "breakPhase",
        Shape::StringEnum(&["short_break", "long_break"]),
    ),
    Field::required("durationsMs", Shape::Object),
    Field::required("history", Shape::Array(&Shape::Object)),
]);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    break_phase: String,
    durations_ms: BTreeMap<String, i64>,
    history: Vec<HistoryItem>,
}

pub(crate) fn plan_v1_json(raw: &str) -> Result<String, CoreError> {
    let input: Request = crate::strict_json::decode_record(raw, &REQUEST)?;
    if !crate::sync_projection::is_valid_duration_map(&input.durations_ms) {
        return Err(CoreError::InvalidInput("invalid durationsMs".into()));
    }
    validate_history(&input.history)?;
    let duration = next(&input.break_phase, &input.durations_ms, &input.history)?;
    Ok(json!({"schemaVersion": 1, "durationMs": duration}).to_string())
}

/// The length of a break that starts now. The newest break or completed focus
/// decides: once a break ran, the focus before it no longer counts.
pub(crate) fn next(
    phase: &str,
    durations_ms: &BTreeMap<String, i64>,
    history: &[HistoryItem],
) -> Result<i64, CoreError> {
    let mut newest: Option<(DateTime<Utc>, &HistoryItem)> = None;
    for row in history {
        if row.phase == "focus" && row.status != "completed" {
            continue;
        }
        let ended = row.completed_at.as_ref().or(row.ended_at.as_ref());
        let ended = parse_time(ended.ok_or(CoreError::MissingProjection("history.endedAt"))?)?;
        let newer = newest.as_ref().is_none_or(|(time, other)| {
            (ended, row.phase != "focus") > (*time, other.phase != "focus")
        });
        if newer {
            newest = Some((ended, row));
        }
    }
    let focus = newest
        .map(|(_, row)| row)
        .filter(|row| row.phase == "focus");
    Ok(after(phase, durations_ms, focus))
}

/// The length of the break after exactly this focus.
pub(crate) fn after(
    phase: &str,
    durations_ms: &BTreeMap<String, i64>,
    focus: Option<&HistoryItem>,
) -> i64 {
    let due = durations_ms[phase];
    let longest = durations_ms["short_break"].max(durations_ms["long_break"]);
    match focus {
        Some(row) => scaled(
            due,
            longest,
            row.planned_duration_ms,
            row.counted_elapsed_ms(),
        ),
        None => due,
    }
}

/// The length of a session that starts now in this workspace.
pub(crate) fn for_workspace(phase: &str, workspace: &Value) -> Result<i64, CoreError> {
    let durations = BTreeMap::<String, i64>::deserialize(&workspace["durationsMs"])?;
    if phase == "focus" {
        return Ok(durations[phase]);
    }
    let history = Vec::<HistoryItem>::deserialize(&workspace["history"])?;
    next(phase, &durations, &history)
}

/// `after` for a workspace, which keeps rows and durations as raw JSON.
pub(crate) fn after_row(phase: &str, durations_ms: &Value, row: &Value) -> Result<i64, CoreError> {
    let durations = BTreeMap::<String, i64>::deserialize(durations_ms)?;
    let row = HistoryItem::deserialize(row)?;
    Ok(after(phase, &durations, Some(&row)))
}

fn scaled(due_ms: i64, longest_ms: i64, planned_ms: i64, elapsed_ms: i64) -> i64 {
    if elapsed_ms <= planned_ms {
        return due_ms;
    }
    let whole_minutes = (due_ms * elapsed_ms / planned_ms + MINUTE_MS / 2) / MINUTE_MS;
    (whole_minutes * MINUTE_MS).clamp(due_ms, longest_ms)
}

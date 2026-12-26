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

use super::{CanonicalTimer, HistoryItem, parse_time, validate_history};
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

/// When a row ended, whether it was a break, and its ID.
type Age<'a> = (DateTime<Utc>, bool, &'a str);

/// The planned and the real length of the focus before a break.
#[derive(Clone, Copy)]
pub(crate) struct Worked {
    planned_ms: i64,
    elapsed_ms: i64,
}

impl From<&HistoryItem> for Worked {
    fn from(row: &HistoryItem) -> Self {
        Self {
            planned_ms: row.planned_duration_ms,
            elapsed_ms: row.counted_elapsed_ms(),
        }
    }
}

/// A completed timer that has no history row yet.
impl From<&CanonicalTimer> for Worked {
    fn from(timer: &CanonicalTimer) -> Self {
        Self {
            planned_ms: timer.planned_duration_ms,
            elapsed_ms: timer.elapsed_at_anchor_ms,
        }
    }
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
/// decides: once a break ran, the focus before it no longer counts. Rows that
/// ended together are ordered by ID, because no reader may depend on the order
/// of the history.
pub(crate) fn next(
    phase: &str,
    durations_ms: &BTreeMap<String, i64>,
    history: &[HistoryItem],
) -> Result<i64, CoreError> {
    let mut newest: Option<(Age<'_>, &HistoryItem)> = None;
    for row in history {
        if row.phase == "focus" && row.status != "completed" {
            continue;
        }
        let ended = parse_time(row.recorded_end()?)?;
        let age = (ended, row.phase != "focus", row.id.as_str());
        if newest.is_none_or(|(other, _)| age > other) {
            newest = Some((age, row));
        }
    }
    let focus = newest
        .map(|(_, row)| row)
        .filter(|row| row.phase == "focus")
        .map(Worked::from);
    Ok(after(phase, durations_ms, focus))
}

/// The length of the break after exactly this focus.
pub(crate) fn after(
    phase: &str,
    durations_ms: &BTreeMap<String, i64>,
    focus: Option<Worked>,
) -> i64 {
    let due = durations_ms[phase];
    let longest = durations_ms["short_break"].max(durations_ms["long_break"]);
    match focus {
        Some(worked) => scaled(due, longest, worked),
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
    Ok(after(phase, &durations, Some(Worked::from(&row))))
}

fn scaled(due_ms: i64, longest_ms: i64, worked: Worked) -> i64 {
    let Worked {
        planned_ms,
        elapsed_ms,
    } = worked;
    if elapsed_ms <= planned_ms {
        return due_ms;
    }
    let whole_minutes = (due_ms * elapsed_ms / planned_ms + MINUTE_MS / 2) / MINUTE_MS;
    (whole_minutes * MINUTE_MS).clamp(due_ms, longest_ms)
}

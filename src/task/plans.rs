//! The day plan: which day a task is planned for, its place in that day and how
//! many focus sessions it should take. The last writer wins per active task.
use super::edits::{Batch, SAFE_MAX, TaskEdit, invalid_timestamp, normalize_ids};
use crate::CoreError;
use crate::strict_json::shape::{Field, Shape};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

pub(super) const MAX_ESTIMATE: u8 = 12;
pub(super) const PLAN: Shape = Shape::Record(&[
    Field::required("taskId", Shape::String),
    Field::required("day", Shape::Nullable(&Shape::String)),
    Field::required("rank", Shape::Integer),
    Field::required("estimate", Shape::Nullable(&Shape::Integer)),
    Field::required("editId", Shape::String),
    Field::required("updatedAtMs", Shape::Integer),
]);
const REQUEST: Shape = Shape::Record(&[
    Field::required("taskIds", Shape::Array(&Shape::String)),
    Field::required("plans", Shape::Array(&PLAN)),
    Field::required("changes", Shape::Array(&PLAN)),
    Field::required("nowMs", Shape::Integer),
]);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    task_ids: Vec<String>,
    plans: Vec<Plan>,
    changes: Vec<Plan>,
    now_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Plan {
    pub(super) task_id: String,
    /// The user's calendar date, `YYYY-MM-DD`. Dates compare as text.
    pub(super) day: Option<String>,
    /// The order inside the day, lowest first. Zero without a day.
    pub(super) rank: i64,
    pub(super) estimate: Option<u8>,
    pub(super) edit_id: String,
    pub(super) updated_at_ms: i64,
}

impl TaskEdit for Plan {
    const KIND: &'static str = "plan";

    fn task_id(&self) -> &str {
        &self.task_id
    }

    fn key(&self) -> (i64, &str) {
        (self.updated_at_ms, &self.edit_id)
    }

    fn normalize(&mut self) -> Result<(), CoreError> {
        normalize_ids(&mut self.task_id, &mut self.edit_id)?;
        if let Some(day) = &self.day {
            validate_day(day)?;
        }
        let rank_without_day = self.day.is_none() && self.rank != 0;
        if !(-SAFE_MAX..=SAFE_MAX).contains(&self.rank) || rank_without_day {
            return Err(CoreError::InvalidInput("invalid plan rank".into()));
        }
        if self
            .estimate
            .is_some_and(|n| !(1..=MAX_ESTIMATE).contains(&n))
        {
            return Err(CoreError::InvalidInput("invalid plan estimate".into()));
        }
        // Only the plan a client kept before it was shared has no edit time.
        let says_nothing = self.day.is_none() && self.estimate.is_none();
        if !(0..=SAFE_MAX).contains(&self.updated_at_ms)
            || (self.updated_at_ms == 0 && says_nothing)
        {
            return Err(invalid_timestamp::<Self>());
        }
        Ok(())
    }
}

/// Accepts one spelling of each date, so that days compare as text.
pub(super) fn validate_day(day: &str) -> Result<(), CoreError> {
    let is_date = day.len() == 10
        && NaiveDate::parse_from_str(day, "%Y-%m-%d")
            .is_ok_and(|date| date.format("%Y-%m-%d").to_string() == day);
    if is_date {
        Ok(())
    } else {
        Err(CoreError::InvalidInput("invalid plan day".into()))
    }
}

pub(crate) fn reduce_json(raw: &str) -> Result<String, CoreError> {
    let input: Request = crate::strict_json::decode_record(raw, &REQUEST)?;
    let winners = Batch {
        task_ids: input.task_ids,
        stored: input.plans,
        changes: input.changes,
        now_ms: input.now_ms,
    }
    .merge()?;
    Ok(serde_json::to_string(&winners)?)
}

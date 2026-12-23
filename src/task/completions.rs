//! Last-writer-wins completion flags for an account's active tasks.
//! Keep reopens as tombstones so a delayed offline edit cannot resurrect a flag.
use super::edits::{Batch, SAFE_MAX, TaskEdit, invalid_timestamp, normalize_ids};
use crate::CoreError;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    task_ids: Vec<String>,
    completions: Vec<Edit>,
    changes: Vec<Edit>,
    now_ms: i64,
}

#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Edit {
    task_id: String,
    done: bool,
    edit_id: String,
    updated_at_ms: i64,
}

impl TaskEdit for Edit {
    const KIND: &'static str = "completion";

    fn task_id(&self) -> &str {
        &self.task_id
    }

    fn key(&self) -> (i64, &str) {
        (self.updated_at_ms, &self.edit_id)
    }

    fn normalize(&mut self) -> Result<(), CoreError> {
        normalize_ids(&mut self.task_id, &mut self.edit_id)?;
        let is_reopen_without_time = self.updated_at_ms == 0 && !self.done;
        if !(0..=SAFE_MAX).contains(&self.updated_at_ms) || is_reopen_without_time {
            return Err(invalid_timestamp::<Self>());
        }
        Ok(())
    }
}

fn parse_request(raw: &str) -> Result<Request, CoreError> {
    let value = crate::strict_json::parse(raw)?;
    let root = crate::strict_json::object(&value, "task completions")?;
    crate::strict_json::array_field(root, "taskIds", "taskIds", true)?;
    crate::strict_json::object_array_field(root, "completions", "completions", true)?;
    crate::strict_json::object_array_field(root, "changes", "changes", true)?;
    Ok(serde_json::from_value(value)?)
}

pub(crate) fn reduce_json(raw: &str) -> Result<String, CoreError> {
    let input = parse_request(raw)?;
    let winners = Batch {
        task_ids: input.task_ids,
        stored: input.completions,
        changes: input.changes,
        now_ms: input.now_ms,
    }
    .merge()?;
    Ok(serde_json::to_string(&winners)?)
}

#[cfg(test)]
mod tests;

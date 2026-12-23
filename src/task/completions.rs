//! Last-writer-wins completion flags for an account's active tasks.
//! Keep reopens as tombstones so a delayed offline edit cannot resurrect a flag.
use std::collections::{BTreeMap, BTreeSet};

use crate::{CoreError, workspace_intent::validate_uuid};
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

impl Edit {
    fn normalize(&mut self, horizon: i64) -> Result<(), CoreError> {
        self.task_id.make_ascii_lowercase();
        self.edit_id.make_ascii_lowercase();
        validate_uuid(&self.task_id, Some(b'8'))?;
        validate_uuid(&self.edit_id, Some(b'4'))?;
        if !(0..=horizon).contains(&self.updated_at_ms) || (self.updated_at_ms == 0 && !self.done) {
            return Err(CoreError::InvalidInput(
                "invalid completion timestamp".into(),
            ));
        }
        Ok(())
    }

    fn key(&self) -> (i64, &str) {
        (self.updated_at_ms, &self.edit_id)
    }
}

const SAFE_MAX: i64 = 9_007_199_254_740_991;
const CLOCK_SKEW_MS: i64 = 300_000;

fn parse_request(raw: &str) -> Result<Request, CoreError> {
    let value = crate::strict_json::parse(raw)?;
    let root = crate::strict_json::object(&value, "task completions")?;
    crate::strict_json::array_field(root, "taskIds", "taskIds", true)?;
    crate::strict_json::object_array_field(root, "completions", "completions", true)?;
    crate::strict_json::object_array_field(root, "changes", "changes", true)?;
    Ok(serde_json::from_value(value)?)
}

fn active_task_ids(task_ids: Vec<String>) -> Result<BTreeSet<String>, CoreError> {
    let mut active = BTreeSet::new();
    for mut id in task_ids {
        id.make_ascii_lowercase();
        validate_uuid(&id, Some(b'8'))?;
        active.insert(id);
    }
    Ok(active)
}

fn load_stored_completions(
    completions: Vec<Edit>,
    active: &BTreeSet<String>,
) -> Result<BTreeMap<String, Edit>, CoreError> {
    let mut seen = BTreeSet::new();
    let mut winners = BTreeMap::new();
    for mut edit in completions {
        // Clock rollback must not invalidate previously committed state.
        edit.normalize(SAFE_MAX)?;
        if !seen.insert(edit.task_id.clone()) {
            return Err(CoreError::InvalidInput(
                "duplicate stored completion".into(),
            ));
        }
        if active.contains(&edit.task_id) {
            winners.insert(edit.task_id.clone(), edit);
        }
    }
    Ok(winners)
}

fn apply_completion_change(
    mut edit: Edit,
    active: &BTreeSet<String>,
    horizon: i64,
    submitted: &mut BTreeSet<String>,
    winners: &mut BTreeMap<String, Edit>,
) -> Result<(), CoreError> {
    edit.normalize(SAFE_MAX)?;
    if !submitted.insert(edit.task_id.clone()) {
        return Err(CoreError::InvalidInput(
            "duplicate completion change".into(),
        ));
    }
    let previous = winners.get(&edit.task_id);
    if previous == Some(&edit) {
        return Ok(());
    }
    if previous.is_some_and(|existing| existing.edit_id == edit.edit_id) {
        return Err(CoreError::InvalidInput(
            "conflicting completion retry".into(),
        ));
    }
    if edit.updated_at_ms > horizon {
        return Err(CoreError::InvalidInput(
            "invalid completion timestamp".into(),
        ));
    }
    if !active.contains(&edit.task_id) {
        return Ok(());
    }
    if previous.is_some_and(|existing| edit.key() <= existing.key()) {
        return Ok(());
    }
    winners.insert(edit.task_id.clone(), edit);
    Ok(())
}

pub(crate) fn reduce_json(raw: &str) -> Result<String, CoreError> {
    let input = parse_request(raw)?;
    if input.changes.len() > 256 || !(1..=SAFE_MAX).contains(&input.now_ms) {
        return Err(CoreError::InvalidInput("invalid completion batch".into()));
    }
    let active = active_task_ids(input.task_ids)?;
    let mut winners = load_stored_completions(input.completions, &active)?;
    let horizon = (input.now_ms + CLOCK_SKEW_MS).min(SAFE_MAX);
    let mut submitted = BTreeSet::new();
    for edit in input.changes {
        apply_completion_change(edit, &active, horizon, &mut submitted, &mut winners)?;
    }
    Ok(serde_json::to_string(
        &winners.into_values().collect::<Vec<_>>(),
    )?)
}

#[cfg(test)]
mod tests;

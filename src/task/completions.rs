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

pub(crate) fn reduce_json(raw: &str) -> Result<String, CoreError> {
    let input: Request = serde_json::from_value(crate::strict_json::parse(raw)?)?;
    if input.changes.len() > 256 || !(1..=SAFE_MAX).contains(&input.now_ms) {
        return Err(CoreError::InvalidInput("invalid completion batch".into()));
    }
    let active: BTreeSet<_> = input.task_ids.into_iter().collect();
    for id in &active {
        validate_uuid(id, Some(b'8'))?;
    }
    let mut winners = BTreeMap::new();
    for mut edit in input.completions {
        // Clock rollback must not invalidate previously committed state.
        edit.normalize(SAFE_MAX)?;
        if active.contains(&edit.task_id) && winners.insert(edit.task_id.clone(), edit).is_some() {
            return Err(CoreError::InvalidInput(
                "duplicate stored completion".into(),
            ));
        }
    }
    let mut submitted = BTreeSet::new();
    for mut edit in input.changes {
        edit.normalize((input.now_ms + CLOCK_SKEW_MS).min(SAFE_MAX))?;
        if !submitted.insert(edit.task_id.clone()) {
            return Err(CoreError::InvalidInput(
                "duplicate completion change".into(),
            ));
        }
        if !active.contains(&edit.task_id) {
            continue;
        }
        if let Some(previous) = winners.get(&edit.task_id) {
            if previous.edit_id == edit.edit_id && previous != &edit {
                return Err(CoreError::InvalidInput(
                    "conflicting completion retry".into(),
                ));
            }
            if edit.key() <= previous.key() {
                continue;
            }
        }
        winners.insert(edit.task_id.clone(), edit);
    }
    Ok(serde_json::to_string(
        &winners.into_values().collect::<Vec<_>>(),
    )?)
}

#[cfg(test)]
mod tests;

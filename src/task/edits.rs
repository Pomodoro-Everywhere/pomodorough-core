//! Last-writer-wins merge of one kind of per-task edit, for an account's
//! active tasks. `completions` and `plans` differ only in what an edit says.
use std::collections::{BTreeMap, BTreeSet};

use crate::{CoreError, workspace_intent::validate_uuid};

pub(super) const SAFE_MAX: i64 = 9_007_199_254_740_991;
const CLOCK_SKEW_MS: i64 = 300_000;
const MAX_CHANGES: usize = 256;

pub(super) trait TaskEdit: PartialEq {
    /// Names the edit in error messages.
    const KIND: &'static str;

    fn task_id(&self) -> &str;
    /// The greatest key wins: the edit time, then the lowercase edit UUID.
    fn key(&self) -> (i64, &str);
    /// Lowercases the UUIDs and rejects a value no client may store.
    fn normalize(&mut self) -> Result<(), CoreError>;
}

pub(super) struct Batch<T> {
    pub(super) task_ids: Vec<String>,
    pub(super) stored: Vec<T>,
    pub(super) changes: Vec<T>,
    pub(super) now_ms: i64,
}

impl<T: TaskEdit> Batch<T> {
    /// The winning edit of every active task, in task UUID order.
    pub(super) fn merge(self) -> Result<Vec<T>, CoreError> {
        if self.changes.len() > MAX_CHANGES || !(1..=SAFE_MAX).contains(&self.now_ms) {
            return Err(CoreError::InvalidInput(format!(
                "invalid {} batch",
                T::KIND
            )));
        }
        let active = active_task_ids(self.task_ids)?;
        let mut winners = load_stored(self.stored)?;
        let horizon = (self.now_ms + CLOCK_SKEW_MS).min(SAFE_MAX);
        let mut submitted = BTreeSet::new();
        for edit in self.changes {
            apply_change(edit, &active, horizon, &mut submitted, &mut winners)?;
        }
        winners.retain(|task_id, _| active.contains(task_id));
        Ok(winners.into_values().collect())
    }
}

/// Lowercases and checks the UUIDs every edit has.
pub(super) fn normalize_ids(task_id: &mut str, edit_id: &mut str) -> Result<(), CoreError> {
    task_id.make_ascii_lowercase();
    edit_id.make_ascii_lowercase();
    validate_uuid(task_id, Some(b'8'))?;
    validate_uuid(edit_id, Some(b'4'))
}

pub(super) fn active_task_ids(task_ids: Vec<String>) -> Result<BTreeSet<String>, CoreError> {
    let active: BTreeSet<String> = task_ids
        .into_iter()
        .map(|id| id.to_ascii_lowercase())
        .collect();
    for id in &active {
        validate_uuid(id, Some(b'8'))?;
    }
    Ok(active)
}

pub(super) fn load_stored<T: TaskEdit>(edits: Vec<T>) -> Result<BTreeMap<String, T>, CoreError> {
    let mut stored = BTreeMap::new();
    for mut edit in edits {
        // Clock rollback must not invalidate previously committed state, so
        // stored edits are not compared with the clock.
        edit.normalize()?;
        if stored.insert(edit.task_id().to_owned(), edit).is_some() {
            return Err(CoreError::InvalidInput(format!(
                "duplicate stored {}",
                T::KIND
            )));
        }
    }
    Ok(stored)
}

fn apply_change<T: TaskEdit>(
    mut edit: T,
    active: &BTreeSet<String>,
    horizon: i64,
    submitted: &mut BTreeSet<String>,
    winners: &mut BTreeMap<String, T>,
) -> Result<(), CoreError> {
    edit.normalize()?;
    if !submitted.insert(edit.task_id().to_owned()) {
        return Err(CoreError::InvalidInput(format!(
            "duplicate {} change",
            T::KIND
        )));
    }
    let is_active = active.contains(edit.task_id());
    let previous = winners.get(edit.task_id());
    if previous == Some(&edit) {
        return Ok(());
    }
    let (updated_at_ms, edit_id) = edit.key();
    if is_active && previous.is_some_and(|existing| existing.key().1 == edit_id) {
        return Err(CoreError::InvalidInput(format!(
            "conflicting {} retry",
            T::KIND
        )));
    }
    if updated_at_ms > horizon {
        return Err(invalid_timestamp::<T>());
    }
    if !is_active || previous.is_some_and(|existing| edit.key() <= existing.key()) {
        return Ok(());
    }
    winners.insert(edit.task_id().to_owned(), edit);
    Ok(())
}

pub(super) fn invalid_timestamp<T: TaskEdit>() -> CoreError {
    CoreError::InvalidInput(format!("invalid {} timestamp", T::KIND))
}

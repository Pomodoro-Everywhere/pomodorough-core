//! Task edits stay under the task ID they were recorded for. A projection moves
//! them along the renames, so the order in which events arrive cannot matter.

use std::collections::{BTreeMap, BTreeSet};

use super::model::{
    EventLogSnapshot, SnapshotCompletion, SnapshotPlan, SnapshotRename, SnapshotTask, VersionKey,
};

/// Newest edits kept for each task, for a rename that arrives after them.
const KEPT_EDITS: usize = 3;

/// The newest edit of one task, with the earlier ones that a rename can still move.
pub(super) trait TaskEdit: Sized {
    fn version(&self) -> &VersionKey;
    fn earlier(&self) -> &[Self];
    fn earlier_mut(&mut self) -> &mut Vec<Self>;
}

macro_rules! impl_task_edit {
    ($($edit:ty),*) => {$(
        impl TaskEdit for $edit {
            fn version(&self) -> &VersionKey {
                &self.version
            }
            fn earlier(&self) -> &[Self] {
                &self.earlier
            }
            fn earlier_mut(&mut self) -> &mut Vec<Self> {
                &mut self.earlier
            }
        }
    )*};
}

impl_task_edit!(SnapshotRename, SnapshotCompletion, SnapshotPlan);

/// Every retained edit of one task, newest first.
pub(super) fn edits<E: TaskEdit>(newest: &E) -> impl DoubleEndedIterator<Item = &E> {
    std::iter::once(newest).chain(newest.earlier())
}

/// Whether the edits of every task run from newest to oldest in one flat list.
pub(super) fn in_order<E: TaskEdit>(items: &BTreeMap<String, E>) -> bool {
    items.values().all(|newest| {
        let all: Vec<_> = edits(newest).collect();
        let flat = newest
            .earlier()
            .iter()
            .all(|edit| edit.earlier().is_empty());
        flat && all
            .windows(2)
            .all(|pair| pair[0].version() > pair[1].version())
    })
}

/// Adds an edit and every earlier edit it carries.
pub(super) fn add_edit<E: TaskEdit>(items: &mut BTreeMap<String, E>, task_id: String, mut edit: E) {
    let mut all = Vec::new();
    if let Some(mut stored) = items.remove(&task_id) {
        all.append(stored.earlier_mut());
        all.push(stored);
    }
    all.append(edit.earlier_mut());
    all.push(edit);
    all.sort_by(|left, right| right.version().cmp(left.version()));
    all.dedup_by(|left, right| left.version() == right.version());
    let mut newest = all.remove(0);
    *newest.earlier_mut() = all;
    items.insert(task_id, newest);
}

pub(super) fn merge_edits<E: TaskEdit>(
    mut left: BTreeMap<String, E>,
    right: BTreeMap<String, E>,
) -> BTreeMap<String, E> {
    for (task_id, edit) in right {
        add_edit(&mut left, task_id, edit);
    }
    left
}

pub(super) fn prune_all_edits(state: &mut EventLogSnapshot) {
    let edited = state.completions.keys().chain(state.plans.keys());
    let task_ids: BTreeSet<String> = edited.cloned().collect();
    for task_id in &task_ids {
        prune_edits(state, task_id);
    }
}

/// Drops the edits that no known rename moves, except the newest few.
pub(super) fn prune_edits(state: &mut EventLogSnapshot, task_id: &str) {
    let renames: Vec<&VersionKey> = state
        .renames
        .get(task_id)
        .map(|newest| edits(newest).map(TaskEdit::version).collect())
        .unwrap_or_default();
    if let Some(completion) = state.completions.get_mut(task_id) {
        prune(completion, &renames);
    }
    if let Some(plan) = state.plans.get_mut(task_id) {
        prune(plan, &renames);
    }
}

fn prune<E: TaskEdit>(newest: &mut E, renames: &[&VersionKey]) {
    if newest.earlier().len() < KEPT_EDITS {
        return;
    }
    let versions: Vec<_> = edits(newest).map(|edit| edit.version().clone()).collect();
    let moved: BTreeSet<_> = renames
        .iter()
        .filter_map(|rename| versions.iter().find(|version| version < rename))
        .collect();
    let recent = &versions[KEPT_EDITS - 1];
    newest
        .earlier_mut()
        .retain(|edit| edit.version() >= recent || moved.contains(edit.version()));
}

/// The renames and live tasks that decide which task an edit belongs to now.
pub(super) struct TaskRenames<'a> {
    renames: &'a BTreeMap<String, SnapshotRename>,
    tasks: &'a BTreeMap<String, SnapshotTask>,
}

impl<'a> TaskRenames<'a> {
    pub(super) fn of(state: &'a EventLogSnapshot) -> Self {
        Self {
            renames: &state.renames,
            tasks: &state.tasks,
        }
    }

    /// Follows the renames made after the edit. An offline device can also edit a
    /// task that was already renamed, so a task that is gone passes its edits on.
    pub(super) fn resolve(&self, task_id: &'a str, edited: &VersionKey) -> &'a str {
        let mut current = task_id;
        let mut after = edited;
        let mut visited = BTreeSet::new();
        while let Some(newest) = self.renames.get(current) {
            visited.insert(current);
            let next = edits(newest).rev().find(|rename| rename.version > *after);
            let gone = self.tasks.get(current).is_none_or(|task| task.deleted);
            let rename = match next {
                Some(rename) => rename,
                None if gone && !visited.contains(newest.target_task_id.as_str()) => newest,
                None => break,
            };
            after = &rename.version;
            current = &rename.target_task_id;
        }
        current
    }
}

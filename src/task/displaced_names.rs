//! Names a task got from a rename that a later rename replaced.
//!
//! Two devices can rename one task before they see each other. Each plan
//! upserts its own title, so both titles would stay as separate tasks. The
//! later rename in reducer order wins: the task leaves the earlier name and
//! goes to the later one.
//!
//! The earlier name goes only when it exists for that rename alone. A title
//! that was already a task, or that somebody adds again, stays. A device knows
//! its own renames, so two renames from one device are never concurrent.
//!
//! This needs the complete task operation log. A pending queue does not hold
//! the operations of other devices.

use std::collections::{BTreeMap, BTreeSet};

use crate::CoreError;
use crate::sync_projection::{TaskOperation, operation_clock_key, renamed_task_id};

/// `task_id` stopped being a name of its task when `rename_id` moved the task
/// to `to`.
#[derive(Debug, PartialEq)]
pub(crate) struct DisplacedName {
    pub(crate) task_id: String,
    pub(crate) to: String,
    pub(crate) rename_id: String,
    /// `occurredAt` of the rename that gave the task this name. The title can
    /// have older history from a task that is gone.
    pub(crate) since: String,
    /// `occurredAt` of the operation that made `task_id` a task again.
    pub(crate) recreated_at: Option<String>,
}

/// The title a task has now, for one of its earlier titles.
#[derive(Clone)]
struct Name<'a> {
    task_id: String,
    /// `occurredAt` of the rename that gave this title.
    since: &'a str,
    /// The devices whose renames led here.
    device_ids: BTreeSet<&'a str>,
    /// Those renames added the title, and it holds no other task.
    added: bool,
}

#[derive(Default)]
struct Names<'a> {
    /// The only upsert of each live task. `None` after a second one.
    live: BTreeMap<String, Option<&'a TaskOperation>>,
    renamed: BTreeMap<String, Name<'a>>,
    displaced: Vec<DisplacedName>,
}

/// Every displaced name in a validated, complete task log, in reducer order.
pub(crate) fn displaced_names(
    operations: &[TaskOperation],
) -> Result<Vec<DisplacedName>, CoreError> {
    let mut ordered = operations.iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        operation_clock_key(&left.clock).cmp(&operation_clock_key(&right.clock))
    });
    let mut names = Names::default();
    for operation in ordered {
        match operation.kind.as_str() {
            "upsert" => names.upsert(operation),
            "rename" => names.rename(operation)?,
            _ => names.delete(&operation.task_id),
        }
    }
    Ok(names.displaced)
}

impl<'a> Names<'a> {
    fn upsert(&mut self, operation: &'a TaskOperation) {
        self.renamed.remove(&operation.task_id);
        self.bring_back(&operation.task_id, operation);
        let already_live = self.live.contains_key(&operation.task_id);
        self.live.insert(
            operation.task_id.clone(),
            (!already_live).then_some(operation),
        );
        if already_live {
            self.keep_title(&operation.task_id);
        }
    }

    /// Ends the displacement of a title that `operation` uses for a task again.
    fn bring_back(&mut self, task_id: &str, operation: &TaskOperation) -> bool {
        let displaced = self
            .displaced
            .iter_mut()
            .rfind(|name| name.task_id == task_id && name.recreated_at.is_none());
        let Some(name) = displaced else { return false };
        name.recreated_at = Some(operation.clock.occurred_at.clone());
        true
    }

    /// The task is gone, so a new task with this title is a different one.
    fn delete(&mut self, task_id: &str) {
        self.live.remove(task_id);
        self.renamed.retain(|_, name| name.task_id != task_id);
    }

    /// The title holds something besides the renamed task, so it must stay.
    fn keep_title(&mut self, task_id: &str) {
        self.renamed
            .values_mut()
            .filter(|name| name.task_id == task_id)
            .for_each(|name| name.added = false);
    }

    fn rename(&mut self, operation: &'a TaskOperation) -> Result<(), CoreError> {
        let to = renamed_task_id(operation)?;
        let added = self
            .live
            .get(&to)
            .copied()
            .flatten()
            .is_some_and(|upsert| same_plan(upsert, operation));
        if !added {
            self.keep_title(&to);
            // A merge into a title that its device still saw as a task.
            if self.bring_back(&to, operation) {
                self.live.insert(to.clone(), None);
            }
        }
        let already_renamed = self.live.remove(&operation.task_id).is_none();
        let earlier = self
            .earlier_name(operation)
            .filter(|earlier| already_renamed && earlier.task_id != to);
        if let Some(earlier) = earlier {
            self.live.remove(&earlier.task_id);
            self.follow(&earlier.task_id, &to, operation, added);
            self.displaced.push(DisplacedName {
                since: earlier.since.to_owned(),
                task_id: earlier.task_id,
                to: to.clone(),
                rename_id: operation.clock.id.clone(),
                recreated_at: None,
            });
        }
        self.follow(&operation.task_id, &to, operation, added);
        Ok(())
    }

    /// Earlier titles of the task `from` move with it to `to`.
    fn follow(&mut self, from: &str, to: &str, operation: &'a TaskOperation, added: bool) {
        for earlier in self.renamed.values_mut() {
            if earlier.task_id == from {
                to.clone_into(&mut earlier.task_id);
                earlier.since = &operation.clock.occurred_at;
                earlier.device_ids.insert(&operation.clock.device_id);
                earlier.added &= added;
            }
        }
        self.renamed
            .insert(from.to_owned(), name(to, operation, added));
    }

    /// The live title that only other devices' renames gave this task.
    fn earlier_name(&self, operation: &TaskOperation) -> Option<Name<'a>> {
        let name = self.renamed.get(&operation.task_id)?;
        let concurrent = !name.device_ids.contains(operation.clock.device_id.as_str());
        (name.added && concurrent && self.live.contains_key(&name.task_id)).then(|| name.clone())
    }
}

fn name<'a>(to: &str, operation: &'a TaskOperation, added: bool) -> Name<'a> {
    Name {
        task_id: to.to_owned(),
        since: &operation.clock.occurred_at,
        device_ids: BTreeSet::from([operation.clock.device_id.as_str()]),
        added,
    }
}

/// A rename plan writes the upsert of its new title at the same time, on the
/// same device.
fn same_plan(upsert: &TaskOperation, rename: &TaskOperation) -> bool {
    upsert.clock.device_id == rename.clock.device_id
        && upsert.clock.occurred_at == rename.clock.occurred_at
}

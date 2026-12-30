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

use std::collections::BTreeMap;

use crate::CoreError;
use crate::sync_projection::{TaskOperation, operation_clock_key, renamed_task_id};

/// `task_id` stopped being a name of its task when `rename_id` moved the task
/// to `to`.
#[derive(Debug, PartialEq)]
pub(crate) struct DisplacedName {
    pub(crate) task_id: String,
    pub(crate) to: String,
    pub(crate) rename_id: String,
    /// `occurredAt` of the upsert that made `task_id` a task again.
    pub(crate) recreated_at: Option<String>,
}

/// Where a rename moved a task.
struct Name<'a> {
    task_id: String,
    device_id: &'a str,
    /// The rename's own plan added this title, and nobody else did.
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
            _ => {
                names.live.remove(&operation.task_id);
            }
        }
    }
    Ok(names.displaced)
}

impl<'a> Names<'a> {
    fn upsert(&mut self, operation: &'a TaskOperation) {
        self.renamed.remove(&operation.task_id);
        let recreated = self
            .displaced
            .iter_mut()
            .rfind(|name| name.task_id == operation.task_id && name.recreated_at.is_none());
        if let Some(name) = recreated {
            name.recreated_at = Some(operation.clock.occurred_at.clone());
        }
        let already_live = self.live.contains_key(&operation.task_id);
        self.live.insert(
            operation.task_id.clone(),
            (!already_live).then_some(operation),
        );
        if already_live {
            // Somebody wants this title for itself, so it is not only a name.
            self.renamed
                .values_mut()
                .filter(|name| name.task_id == operation.task_id)
                .for_each(|name| name.added = false);
        }
    }

    fn rename(&mut self, operation: &'a TaskOperation) -> Result<(), CoreError> {
        let to = renamed_task_id(operation)?;
        let added = self
            .live
            .get(&to)
            .copied()
            .flatten()
            .is_some_and(|upsert| same_plan(upsert, operation));
        if self.live.remove(&operation.task_id).is_none()
            && let Some(earlier) = self.earlier_name(operation)
            && earlier != to
        {
            self.live.remove(&earlier);
            self.renamed
                .insert(earlier.clone(), name(&to, operation, added));
            self.displaced.push(DisplacedName {
                task_id: earlier,
                to: to.clone(),
                rename_id: operation.clock.id.clone(),
                recreated_at: None,
            });
        }
        self.renamed
            .insert(operation.task_id.clone(), name(&to, operation, added));
        Ok(())
    }

    /// The live title that another device's renames gave this task.
    fn earlier_name(&self, operation: &TaskOperation) -> Option<String> {
        let mut task_id = operation.task_id.as_str();
        // Each step uses one rename, so a loop of names ends too.
        for _ in 0..self.renamed.len() {
            let name = self.renamed.get(task_id)?;
            if !name.added || name.device_id == operation.clock.device_id {
                return None;
            }
            if self.live.contains_key(&name.task_id) {
                return Some(name.task_id.clone());
            }
            task_id = &name.task_id;
        }
        None
    }
}

fn name<'a>(to: &str, operation: &'a TaskOperation, added: bool) -> Name<'a> {
    Name {
        task_id: to.to_owned(),
        device_id: &operation.clock.device_id,
        added,
    }
}

/// A rename plan writes the upsert of its new title at the same time, on the
/// same device.
fn same_plan(upsert: &TaskOperation, rename: &TaskOperation) -> bool {
    upsert.clock.device_id == rename.clock.device_id
        && upsert.clock.occurred_at == rename.clock.occurred_at
}

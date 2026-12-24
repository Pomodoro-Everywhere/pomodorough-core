//! What one user action changes in the day plan, and the lists to show.
//!
//! Every client shows the same two lists and queues the same edits. The action
//! itself never leaves the device: only the edits do, and `task.plans.v1`
//! merges them.
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::edits::{SAFE_MAX, load_stored};
use super::plans::{MAX_ESTIMATE, Plan, validate_day};
use crate::CoreError;
use crate::workspace_intent::validate_uuid;

mod order;
mod request;

use order::Place;
use request::{Action, AdoptedEstimate, Change, ListedTask, Position};

const EDIT_NAMESPACE: &[u8] = b"pomodorough.plan-edit.v1\0";
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    schema_version: u8,
    today: Vec<TodayRow>,
    later: Vec<LaterRow>,
    plans: Vec<Plan>,
    edits: Vec<Plan>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TodayRow {
    task_id: String,
    estimate: Option<u8>,
    /// Planned for an earlier day and still open.
    carried: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaterRow {
    task_id: String,
    estimate: Option<u8>,
    /// A day after today, when another device planned it for one.
    day: Option<String>,
}

/// The plan of every task by ID, with the edits made so far.
struct Board {
    today: String,
    tasks: Vec<ListedTask>,
    plans: BTreeMap<String, Plan>,
    edited: Vec<String>,
}

pub(crate) fn plan_day_json(raw: &str) -> Result<String, CoreError> {
    let input = request::decode(raw)?;
    let mut board = Board::load(input.today, input.tasks, input.plans)?;
    if let Some(change) = &input.change {
        board.apply(change)?;
    }
    Ok(serde_json::to_string(&board.answer())?)
}

impl Board {
    fn load(
        today: String,
        mut tasks: Vec<ListedTask>,
        plans: Vec<Plan>,
    ) -> Result<Self, CoreError> {
        validate_day(&today)?;
        let mut listed = BTreeSet::new();
        for task in &mut tasks {
            task.id = task_id(&task.id)?;
            if !listed.insert(task.id.clone()) {
                return Err(invalid("duplicate plan task"));
            }
        }
        Ok(Self {
            today,
            tasks,
            plans: load_stored(plans)?,
            edited: Vec::new(),
        })
    }

    fn apply(&mut self, change: &Change) -> Result<(), CoreError> {
        validate_uuid(&change.change_id.to_ascii_lowercase(), Some(b'4'))?;
        if !(1..=SAFE_MAX).contains(&change.now_ms) {
            return Err(invalid("invalid plan change time"));
        }
        match &change.action {
            Action::Plan {
                task_id,
                position,
                anchor_task_id,
            } => self.plan(change, task_id, *position, anchor_task_id.as_deref()),
            Action::Unplan { task_id } => {
                let mut plan = self.plan_of(task_id)?;
                (plan.day, plan.rank) = (None, 0);
                self.edit(change, plan)
            }
            Action::Estimate { task_id, estimate } => {
                let mut plan = self.plan_of(task_id)?;
                plan.estimate = valid_estimate(*estimate)?;
                self.edit(change, plan)
            }
            Action::Rename {
                task_id,
                new_task_id,
            } => self.rename(change, task_id, new_task_id),
            Action::Adopt { planned, estimates } => self.adopt(change, planned, estimates),
        }
    }

    fn plan(
        &mut self,
        change: &Change,
        id: &str,
        position: Position,
        anchor: Option<&str>,
    ) -> Result<(), CoreError> {
        let plan = self.plan_of(id)?;
        let order = self.today_order();
        let index = target_index(&order, &plan.task_id, position, anchor)?;
        for (task_id, rank) in order::insert(&order, &plan.task_id, index, &self.today) {
            let mut plan = self.plan_of(&task_id)?;
            (plan.day, plan.rank) = (Some(self.today.clone()), rank);
            self.edit(change, plan)?;
        }
        Ok(())
    }

    /// A rename gives the task a new ID, so its plan moves to that ID. A task
    /// that has a day or an estimate keeps its own. Nothing stays behind: a task
    /// that gets the old name later must not find an old plan there.
    fn rename(&mut self, change: &Change, from: &str, to: &str) -> Result<(), CoreError> {
        let mut renamed = self.plan_of(to)?;
        let Some(mut old) = self.plans.get(&task_id(from)?).cloned() else {
            return Ok(());
        };
        if old.task_id == renamed.task_id {
            return Ok(());
        }
        if renamed.day.is_none() && renamed.estimate.is_none() {
            (renamed.day, renamed.rank) = (old.day.clone(), old.rank);
            renamed.estimate = old.estimate;
        }
        (old.day, old.rank, old.estimate) = (None, 0, None);
        self.edit(change, renamed)?;
        self.edit(change, old)
    }

    /// Takes over the plan a client kept for itself before plans were shared.
    /// These edits have no time, so any shared plan wins over them.
    fn adopt(
        &mut self,
        change: &Change,
        planned: &[String],
        estimates: &[AdoptedEstimate],
    ) -> Result<(), CoreError> {
        let mut adopted: BTreeMap<String, Plan> = BTreeMap::new();
        for (index, id) in planned.iter().enumerate() {
            let mut plan = self.plan_of(id)?;
            (plan.day, plan.rank) = (Some(self.today.clone()), order::nth_rank(index));
            adopted.entry(plan.task_id.clone()).or_insert(plan);
        }
        for estimated in estimates {
            let plan = self.plan_of(&estimated.task_id)?;
            let plan = adopted.entry(plan.task_id.clone()).or_insert(plan);
            plan.estimate = valid_estimate(Some(estimated.estimate))?;
        }
        for (task_id, mut plan) in adopted {
            if !self.plans.contains_key(&task_id) {
                plan.edit_id = edit_id(&change.change_id, &task_id);
                self.edited.push(task_id.clone());
                self.plans.insert(task_id, plan);
            }
        }
        Ok(())
    }

    /// The plan of a listed task, or an empty one.
    fn plan_of(&self, id: &str) -> Result<Plan, CoreError> {
        let task_id = task_id(id)?;
        if !self.tasks.iter().any(|task| task.id == task_id) {
            return Err(invalid("unknown plan task"));
        }
        Ok(self.plans.get(&task_id).cloned().unwrap_or(Plan {
            task_id,
            day: None,
            rank: 0,
            estimate: None,
            edit_id: String::new(),
            updated_at_ms: 0,
        }))
    }

    /// Stores a plan that differs from the current one as a newer edit.
    fn edit(&mut self, change: &Change, mut plan: Plan) -> Result<(), CoreError> {
        let previous = self.plans.get(&plan.task_id);
        let is_unchanged = match previous {
            Some(previous) => *previous == plan,
            None => plan.day.is_none() && plan.estimate.is_none(),
        };
        if is_unchanged {
            return Ok(());
        }
        // The user saw the previous plan, so this one is later whatever the
        // clock says.
        plan.updated_at_ms = previous.map_or(change.now_ms, |old| {
            change.now_ms.max(old.updated_at_ms + 1)
        });
        if plan.updated_at_ms > SAFE_MAX {
            return Err(invalid("invalid plan change time"));
        }
        plan.edit_id = edit_id(&change.change_id, &plan.task_id);
        self.edited.push(plan.task_id.clone());
        self.plans.insert(plan.task_id.clone(), plan);
        Ok(())
    }

    /// Open tasks planned up to today: earlier days first, then today.
    fn today_order(&self) -> Vec<Place> {
        let mut order: Vec<Place> = self
            .tasks
            .iter()
            .filter(|task| !task.done)
            .filter_map(|task| Place::on_or_before(self.plans.get(&task.id)?, &self.today))
            .collect();
        order.sort();
        order
    }

    fn answer(&self) -> Answer {
        let today = self.today_order();
        let is_today = |id: &str| today.iter().any(|place| place.task_id == id);
        let later = self
            .tasks
            .iter()
            .filter(|task| !task.done && !is_today(&task.id))
            .map(|task| {
                let plan = self.plans.get(&task.id);
                LaterRow {
                    task_id: task.id.clone(),
                    estimate: plan.and_then(|plan| plan.estimate),
                    day: plan.and_then(|plan| plan.day.clone()),
                }
            })
            .collect();
        let edited = |plan: &&Plan| self.edited.contains(&plan.task_id);
        Answer {
            schema_version: 1,
            later,
            edits: self.plans.values().filter(edited).cloned().collect(),
            plans: self.plans.values().cloned().collect(),
            today: today
                .iter()
                .map(|place| TodayRow {
                    task_id: place.task_id.clone(),
                    estimate: self.plans[&place.task_id].estimate,
                    carried: place.day != self.today,
                })
                .collect(),
        }
    }
}

/// Where the task goes in the order without it.
fn target_index(
    order: &[Place],
    moved: &str,
    position: Position,
    anchor: Option<&str>,
) -> Result<usize, CoreError> {
    let others: Vec<&Place> = order
        .iter()
        .filter(|place| place.task_id != moved)
        .collect();
    let Some(anchor) = anchor else {
        return match position {
            Position::First => Ok(0),
            Position::Last => Ok(others.len()),
            Position::Before | Position::After => Err(invalid("missing plan anchor")),
        };
    };
    let anchor = task_id(anchor)?;
    let index = others
        .iter()
        .position(|place| place.task_id == anchor)
        .ok_or_else(|| invalid("unknown plan anchor"))?;
    match position {
        Position::Before => Ok(index),
        Position::After => Ok(index + 1),
        Position::First | Position::Last => Err(invalid("unexpected plan anchor")),
    }
}

fn valid_estimate(estimate: Option<u8>) -> Result<Option<u8>, CoreError> {
    if estimate.is_some_and(|sessions| !(1..=MAX_ESTIMATE).contains(&sessions)) {
        return Err(invalid("invalid plan estimate"));
    }
    Ok(estimate)
}

fn task_id(id: &str) -> Result<String, CoreError> {
    let id = id.to_ascii_lowercase();
    validate_uuid(&id, Some(b'8'))?;
    Ok(id)
}

/// One change can edit several tasks. Each edit needs its own ID, and a retry
/// of the same change must give the same IDs.
fn edit_id(change_id: &str, task_id: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(EDIT_NAMESPACE);
    hash.update(change_id.to_ascii_lowercase());
    hash.update(task_id);
    super::uuid_from_digest(&hash.finalize(), 4)
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidInput(message.into())
}

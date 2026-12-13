//! `projection.checkpoint.v1` (R55-AV18): fold the oldest part of a local
//! queue into a new projection base.
//!
//! A device that never syncs keeps every pending item, and every
//! `projection.apply.v2` call replays all of them, so each tap costs more than
//! the last. This operation picks a clock boundary, replays the items at or
//! before it onto the base, and returns that state as a new base together with
//! the IDs it folded. The caller keeps every item for upload and bootstrap,
//! and passes only the items not listed in `folded` to later projections.
//!
//! Contract. Let `retained` be the pending items not listed in `folded`, and
//! let `S` be later items such that
//!
//! - (P) every item of `S` sorts after every folded item in its domain, and
//!   every timer command and task operation in `S` has an `occurredAt` no
//!   earlier than any folded timer command or task operation, and
//! - (P2) every timer command in `S` names the checkpoint's canonical timer or
//!   a timer that no session has used.
//!
//! Then `projection.apply.v2` over `{checkpoint, retained + S}` returns the
//! same canonical timer, history, tasks, durations, auto-start and selected
//! task as over `{base, pending + S}`, the same outcome for every command in
//! `retained + S`, and the same winning operation ID for every key that
//! `retained + S` touches. The checks in `timer_rests` and `fold_selection`
//! keep a boundary only where that holds; with no such boundary the base is
//! returned unchanged and nothing is folded.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{
    ProjectionApplyInput, ProjectionBase, ProjectionPending, replay_carried_timer,
    validate_base_durations, validate_projection_input, validate_projection_shape,
};
use crate::CoreError;
use crate::SelectedTaskField;
use crate::sync_projection::{
    OperationClock, SelectedTaskOperation, TaskOperation, check_unique_operation_ids,
    operation_clock_key, replay_auto_start, replay_durations, replay_selected_task, replay_tasks,
};
use crate::timer::{
    CanonicalTimer, HistoryItem, TimerReductionOutput, WireCommand, check_unique_command_ids,
    parse_time, replay_public, validate_public_state,
};

/// Each boundary costs one replay of the items before it, so a call tries at
/// most this many before it gives up and folds nothing.
const MAX_BOUNDARIES: usize = 4;

/// Timer commands after which the timer is running, paused or idle, so the
/// state can be written as a base.
const RESTING_COMMANDS: [&str; 4] = ["start", "pause", "resume", "clear"];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CheckpointOutput {
    pub(super) checkpoint: ProjectionBase,
    pub(super) folded: FoldedIds,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FoldedIds {
    commands: Vec<String>,
    task_operations: Vec<String>,
    duration_operations: Vec<String>,
    auto_start_operations: Vec<String>,
    selected_task_operations: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Domain {
    Command,
    Task,
    Duration,
    AutoStart,
    Selected,
}

/// One pending item in reducer clock order.
struct ClockItem<'a> {
    key: (i64, i64, &'a str, &'a str),
    domain: Domain,
    index: usize,
    /// `occurredAt` of a timer command or task operation: the times that
    /// decide deadline completion and rename carry.
    timed: Option<(DateTime<Utc>, &'a str)>,
    command_kind: Option<&'a str>,
}

/// The timer and history a fold writes into the checkpoint.
type FoldedTimer = (Option<CanonicalTimer>, Vec<HistoryItem>);

/// The selected task a fold writes, plus a folded operation that stays queued.
type FoldedSelection = (Option<String>, Option<usize>);

/// The items before one boundary, per domain, plus the checkpoint time.
struct Cut<'a> {
    folded: BTreeSet<(Domain, usize)>,
    at: Option<(DateTime<Utc>, &'a str)>,
}

pub(crate) fn checkpoint_json(input: &str) -> Result<String, CoreError> {
    let value = crate::strict_json::parse(input)?;
    validate_projection_shape(&value)?;
    let input: ProjectionApplyInput = serde_json::from_value(value)?;
    validate_base_durations(&input.base.durations_ms)?;
    validate_projection_input(&input)?;
    let output = checkpoint(input.base, &input.pending, &input.now)?;
    Ok(serde_json::to_string(&output)?)
}

/// IDs must be unique across the whole queue, not only within each fold.
fn check_unique_pending_ids(pending: &ProjectionPending) -> Result<(), CoreError> {
    check_unique_command_ids(pending.commands.iter().map(|command| command.id.as_str()))?;
    let tasks = pending
        .task_operations
        .iter()
        .map(|op| op.clock.id.as_str());
    check_unique_operation_ids("taskOperations", tasks)?;
    let durations = pending
        .duration_operations
        .iter()
        .map(|op| op.clock.id.as_str());
    check_unique_operation_ids("durationOperations", durations)?;
    let auto_start = pending
        .auto_start_operations
        .iter()
        .map(|op| op.clock.id.as_str());
    check_unique_operation_ids("autoStartOperations", auto_start)?;
    let selected = pending
        .selected_task_operations
        .iter()
        .map(|op| op.clock.id.as_str());
    check_unique_operation_ids("selectedTaskOperations", selected)
}

pub(super) fn checkpoint(
    base: ProjectionBase,
    pending: &ProjectionPending,
    now: &str,
) -> Result<CheckpointOutput, CoreError> {
    check_unique_pending_ids(pending)?;
    validate_public_state(&base.canonical_timer, &base.history)?;
    parse_time(now)?;
    let items = clock_items(pending)?;
    // The first boundary folds everything, so its replay also validates every
    // command before any smaller boundary is tried.
    for boundary in candidate_boundaries(&items) {
        let cut = cut_at(&items, boundary);
        if let Some(output) = fold(&base, pending, &cut)? {
            return Ok(output);
        }
    }
    Ok(CheckpointOutput {
        checkpoint: base,
        folded: FoldedIds::default(),
    })
}

fn clock_items(pending: &ProjectionPending) -> Result<Vec<ClockItem<'_>>, CoreError> {
    let mut items = timed_items(pending)?;
    let untimed = [
        (
            Domain::Duration,
            clocks(&pending.duration_operations, |op| &op.clock),
        ),
        (
            Domain::AutoStart,
            clocks(&pending.auto_start_operations, |op| &op.clock),
        ),
        (
            Domain::Selected,
            clocks(&pending.selected_task_operations, |op| &op.clock),
        ),
    ];
    for (domain, clocks) in untimed {
        for (index, clock) in clocks.into_iter().enumerate() {
            items.push(ClockItem {
                key: operation_clock_key(clock),
                domain,
                index,
                timed: None,
                command_kind: None,
            });
        }
    }
    items.sort_by(|left, right| {
        (left.key, left.domain, left.index).cmp(&(right.key, right.domain, right.index))
    });
    Ok(items)
}

fn clocks<T>(operations: &[T], clock: fn(&T) -> &OperationClock) -> Vec<&OperationClock> {
    operations.iter().map(clock).collect()
}

/// Timer commands and task operations: the items whose `occurredAt` the
/// timer replay reads.
fn timed_items(pending: &ProjectionPending) -> Result<Vec<ClockItem<'_>>, CoreError> {
    let mut items = Vec::new();
    for (index, command) in pending.commands.iter().enumerate() {
        let occurred_at = command.occurred_at.as_str();
        items.push(ClockItem {
            key: (
                command.hlc_wall_ms,
                command.hlc_counter,
                command.device_id.as_str(),
                command.id.as_str(),
            ),
            domain: Domain::Command,
            index,
            timed: Some((parse_time(occurred_at)?, occurred_at)),
            command_kind: Some(command.kind.as_str()),
        });
    }
    for (index, operation) in pending.task_operations.iter().enumerate() {
        let occurred_at = operation.clock.occurred_at.as_str();
        items.push(ClockItem {
            key: operation_clock_key(&operation.clock),
            domain: Domain::Task,
            index,
            timed: Some((parse_time(occurred_at)?, occurred_at)),
            command_kind: None,
        });
    }
    Ok(items)
}

/// Boundaries to try, newest first. A boundary `b` folds `items[..b]`. Apart
/// from folding everything, a boundary sits just before a timer command whose
/// predecessor leaves the timer resting, and only where no kept timer command
/// or task operation happened before a folded one.
fn candidate_boundaries(items: &[ClockItem<'_>]) -> Vec<usize> {
    let mut latest = Vec::with_capacity(items.len() + 1);
    let mut running = None;
    latest.push(None);
    for item in items {
        running = running.max(item.timed.map(|(time, _)| time));
        latest.push(running);
    }
    let mut earliest = vec![None; items.len() + 1];
    for (position, item) in items.iter().enumerate().rev() {
        let later = earliest[position + 1];
        earliest[position] = match (item.timed.map(|(time, _)| time), later) {
            (Some(time), Some(later)) => Some(std::cmp::min(time, later)),
            (time, later) => time.or(later),
        };
    }
    let mut boundaries = Vec::new();
    let mut resting = true;
    for (position, item) in items.iter().enumerate() {
        let Some(kind) = item.command_kind else {
            continue;
        };
        if position > 0 && resting {
            boundaries.push(position);
        }
        resting = RESTING_COMMANDS.contains(&kind);
    }
    boundaries.push(items.len());
    boundaries
        .into_iter()
        .rev()
        .filter(|&boundary| match (latest[boundary], earliest[boundary]) {
            (Some(folded), Some(kept)) => folded <= kept,
            _ => true,
        })
        .take(MAX_BOUNDARIES)
        .collect()
}

fn cut_at<'a>(items: &[ClockItem<'a>], boundary: usize) -> Cut<'a> {
    let folded = items[..boundary]
        .iter()
        .map(|item| (item.domain, item.index))
        .collect();
    let at = items[..boundary]
        .iter()
        .filter_map(|item| item.timed)
        .max_by_key(|(time, _)| *time);
    Cut { folded, at }
}

impl Cut<'_> {
    /// Indices of the folded items of one domain, in input order.
    fn picks(&self, domain: Domain, len: usize) -> Vec<usize> {
        (0..len)
            .filter(|index| self.folded.contains(&(domain, *index)))
            .collect()
    }
}

fn pick<T: Clone>(items: &[T], indices: &[usize]) -> Vec<T> {
    indices.iter().map(|&index| items[index].clone()).collect()
}

/// Folded indices per domain, in `ProjectionPending` field order.
struct Picks {
    commands: Vec<usize>,
    task_operations: Vec<usize>,
    duration_operations: Vec<usize>,
    auto_start_operations: Vec<usize>,
    selected_task_operations: Vec<usize>,
}

impl Picks {
    fn new(pending: &ProjectionPending, cut: &Cut<'_>) -> Self {
        Self {
            commands: cut.picks(Domain::Command, pending.commands.len()),
            task_operations: cut.picks(Domain::Task, pending.task_operations.len()),
            duration_operations: cut.picks(Domain::Duration, pending.duration_operations.len()),
            auto_start_operations: cut
                .picks(Domain::AutoStart, pending.auto_start_operations.len()),
            selected_task_operations: cut
                .picks(Domain::Selected, pending.selected_task_operations.len()),
        }
    }

    fn ids(&self, pending: &ProjectionPending, kept_selection: Option<usize>) -> FoldedIds {
        let ids = |indices: &[usize], id: &dyn Fn(usize) -> String| {
            indices.iter().map(|&index| id(index)).collect()
        };
        let selected = self
            .selected_task_operations
            .iter()
            .copied()
            .filter(|&index| Some(index) != kept_selection)
            .collect::<Vec<_>>();
        FoldedIds {
            commands: ids(&self.commands, &|i| pending.commands[i].id.clone()),
            task_operations: ids(&self.task_operations, &|i| {
                pending.task_operations[i].clock.id.clone()
            }),
            duration_operations: ids(&self.duration_operations, &|i| {
                pending.duration_operations[i].clock.id.clone()
            }),
            auto_start_operations: ids(&self.auto_start_operations, &|i| {
                pending.auto_start_operations[i].clock.id.clone()
            }),
            selected_task_operations: ids(&selected, &|i| {
                pending.selected_task_operations[i].clock.id.clone()
            }),
        }
    }
}

fn fold(
    base: &ProjectionBase,
    pending: &ProjectionPending,
    cut: &Cut<'_>,
) -> Result<Option<CheckpointOutput>, CoreError> {
    let picks = Picks::new(pending, cut);
    let kept_timers = pending
        .commands
        .iter()
        .enumerate()
        .filter(|(index, _)| !cut.folded.contains(&(Domain::Command, *index)))
        .map(|(_, command)| command.timer_id.as_str())
        .collect::<BTreeSet<_>>();
    let task_operations = pick(&pending.task_operations, &picks.task_operations);
    let commands = pick(&pending.commands, &picks.commands);
    let Some((canonical_timer, history)) =
        fold_timer(base, commands, &task_operations, cut, &kept_timers)?
    else {
        return Ok(None);
    };
    let tasks = replay_tasks(base.tasks.clone(), task_operations)?.tasks;
    let active = tasks.iter().map(|task| task.id.clone()).collect();
    let selected = picks
        .selected_task_operations
        .iter()
        .map(|&index| (index, pending.selected_task_operations[index].clone()))
        .collect();
    let Some((selected_task_id, kept_selection)) =
        fold_selection(&base.selected_task_id, selected, active)?
    else {
        return Ok(None);
    };
    let durations = pick(&pending.duration_operations, &picks.duration_operations);
    let auto_start = pick(&pending.auto_start_operations, &picks.auto_start_operations);
    let checkpoint = ProjectionBase {
        canonical_timer,
        history,
        tasks,
        durations_ms: replay_durations(Some(base.durations_ms.clone()), durations)?.durations_ms,
        auto_start_breaks: replay_auto_start(base.auto_start_breaks, auto_start)?.auto_start_breaks,
        selected_task_id,
    };
    let folded = picks.ids(pending, kept_selection);
    Ok(Some(CheckpointOutput { checkpoint, folded }))
}

/// The timer and history at the boundary, or `None` when that state cannot be
/// written as a base without changing a later projection.
fn fold_timer(
    base: &ProjectionBase,
    commands: Vec<WireCommand>,
    task_operations: &[TaskOperation],
    cut: &Cut<'_>,
    kept_timers: &BTreeSet<&str>,
) -> Result<Option<FoldedTimer>, CoreError> {
    // Nothing that moves the timer or its history is folded; `checkpoint`
    // already validated `base.canonical_timer`, `base.history`, and overlap.
    let Some((_, at_text)) = cut.at else {
        return Ok(Some((base.canonical_timer.clone(), base.history.clone())));
    };
    // Replaying to the boundary time completes a timer whose deadline passed
    // there, exactly as the next later command would.
    let timer = replay_carried_timer(
        base.canonical_timer.clone(),
        base.history.clone(),
        commands,
        task_operations,
        at_text,
        replay_public,
    )?;
    if !timer_rests(&timer, base, task_operations, kept_timers)? {
        return Ok(None);
    }
    Ok(Some((timer.canonical_timer, timer.history)))
}

/// A base keeps less than the reducer state: a history row forgets its start,
/// and a canonical timer forgets its start and every session that is not
/// current. The state is kept only where nothing later can read what is lost.
fn timer_rests(
    timer: &TimerReductionOutput,
    base: &ProjectionBase,
    task_operations: &[TaskOperation],
    kept_timers: &BTreeSet<&str>,
) -> Result<bool, CoreError> {
    let canonical = timer.canonical_timer.as_ref();
    let canonical_id = canonical.map(|timer| timer.id.as_str());
    // A terminal canonical timer overlaps its own history row, and only the
    // current session can end by deadline or be superseded.
    let resting =
        canonical.is_none_or(|timer| matches!(timer.status.as_str(), "running" | "paused"))
            && timer.sessions.iter().all(|session| {
                !session.is_active() || Some(session.timer_id.as_str()) == canonical_id
            });
    // A kept command for a finished session would revive the lossy copy.
    let revives = timer
        .history
        .iter()
        .any(|row| kept_timers.contains(row.timer_id.as_str()));
    if !resting || revives {
        return Ok(false);
    }
    match canonical {
        Some(canonical) => canonical_rests(timer, canonical, base, task_operations),
        None => Ok(true),
    }
}

fn canonical_rests(
    timer: &TimerReductionOutput,
    canonical: &CanonicalTimer,
    base: &ProjectionBase,
    task_operations: &[TaskOperation],
) -> Result<bool, CoreError> {
    let revived_from_base = base
        .history
        .iter()
        .any(|row| row.timer_id == canonical.id || row.id == canonical.id);
    // A revived base row would sit in both the history and the timer.
    if revived_from_base {
        return Ok(false);
    }
    let Some(session) = timer
        .sessions
        .iter()
        .find(|session| session.timer_id == canonical.id)
    else {
        return Ok(false);
    };
    let started = parse_time(&session.started_at)?;
    // A folded rename at or after the start would move this timer's row once
    // it ends; the checkpoint no longer carries that rename.
    for operation in task_operations.iter().filter(|op| op.kind == "rename") {
        if parse_time(&operation.clock.occurred_at)? >= started {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The selected task at the boundary, plus the index of a folded operation
/// that must stay queued. The full replay filters the winning selection by the
/// final task list, but a base may only name a task that exists at the
/// boundary. A winner that names a missing task therefore stays queued and
/// keeps deciding; a base selection that the folded tasks removed, with no
/// folded operation to keep, cannot be written and blocks the boundary.
fn fold_selection(
    base_selected: &Option<String>,
    operations: Vec<(usize, SelectedTaskOperation)>,
    active: BTreeSet<String>,
) -> Result<Option<FoldedSelection>, CoreError> {
    let winner = operations.iter().max_by(|left, right| {
        operation_clock_key(&left.1.clock).cmp(&operation_clock_key(&right.1.clock))
    });
    match winner.map(|(index, operation)| (*index, &operation.task_id)) {
        Some((index, SelectedTaskField::Selected(task_id))) if !active.contains(task_id) => {
            return Ok(Some((None, Some(index))));
        }
        None if base_selected
            .as_ref()
            .is_some_and(|task_id| !active.contains(task_id)) =>
        {
            return Ok(None);
        }
        _ => {}
    }
    let operations = operations
        .into_iter()
        .map(|(_, operation)| operation)
        .collect();
    let selected = replay_selected_task(base_selected.clone(), operations, active)?;
    Ok(Some((selected.selected_task_id, None)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(domain: Domain, minute: i64, kind: Option<&'static str>) -> ClockItem<'static> {
        let time = DateTime::from_timestamp(minute * 60, 0).unwrap();
        ClockItem {
            key: (minute, 0, "d", "i"),
            domain,
            index: 0,
            timed: (kind.is_some() || domain == Domain::Task).then_some((time, "t")),
            command_kind: kind,
        }
    }

    #[test]
    fn boundaries_sit_before_commands_that_follow_a_resting_timer() {
        let items = [
            item(Domain::Command, 1, Some("start")),
            item(Domain::Command, 2, Some("finish")),
            item(Domain::Command, 3, Some("clear")),
            item(Domain::Duration, 4, None),
            item(Domain::Command, 5, Some("start")),
            item(Domain::Command, 6, Some("finish")),
        ];
        // Before both finishes (each follows a start) and before the second
        // start (it follows the clear), never before the clear (it follows a
        // finish), and folding everything comes first.
        assert_eq!(candidate_boundaries(&items), vec![6, 5, 4, 1]);
    }

    #[test]
    fn boundaries_never_keep_an_earlier_timed_item() {
        let mut items = vec![
            item(Domain::Command, 1, Some("start")),
            item(Domain::Command, 2, Some("pause")),
            item(Domain::Command, 3, Some("resume")),
        ];
        // The pause happened after the resume by occurredAt, although its
        // clock sorts first, so the boundary between them is dropped.
        items[1].timed = Some((DateTime::from_timestamp(10 * 60, 0).unwrap(), "t"));
        assert_eq!(candidate_boundaries(&items), vec![3, 1]);
    }

    #[test]
    fn at_most_four_boundaries_are_tried() {
        let items = (0..20)
            .map(|minute| item(Domain::Command, minute, Some("pause")))
            .collect::<Vec<_>>();
        assert_eq!(candidate_boundaries(&items), vec![20, 19, 18, 17]);
    }
}

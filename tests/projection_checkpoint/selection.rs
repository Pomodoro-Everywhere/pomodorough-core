//! Selected-task folds: the full replay filters the winning selection by the
//! final task list, which a base cannot express directly.
use super::*;

const TASKS: usize = 1;
const SELECTED: usize = 4;

fn with_task(title: &str) -> Value {
    let mut base = empty_base();
    base["tasks"] = json!([{"id": task_id(title), "title": title}]);
    base
}

#[test]
fn a_selection_of_a_live_task_folds() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("upsert", "Read", ""));
    pending.push(SELECTED, device.wait(MINUTE).select(Some("Read")));
    pending.push(SELECTED, device.wait(MINUTE).select(None));
    pending.push(SELECTED, device.wait(MINUTE).select(Some("Read")));
    let mut later = Queues::default();
    later.push(TASKS, device.wait(MINUTE).task("delete", "Read", ""));
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 4);
    assert_eq!(output["checkpoint"]["selectedTaskId"], task_id("Read"));
}

#[test]
fn a_winning_selection_of_a_deleted_task_stays_queued() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("upsert", "Read", ""));
    pending.push(SELECTED, device.wait(MINUTE).select(Some("Read")));
    pending.push(TASKS, device.wait(MINUTE).task("delete", "Read", ""));
    // Restoring the task restores the selection in the full replay, because
    // the winning selection still names it.
    let mut later = Queues::default();
    later.push(TASKS, device.wait(MINUTE).task("upsert", "Read", ""));
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    let winner = &pending.0[SELECTED][0]["id"];
    assert_eq!(output["folded"]["selectedTaskOperations"], json!([]));
    assert_eq!(
        output["folded"]["taskOperations"].as_array().unwrap().len(),
        2
    );
    assert!(output["checkpoint"]["selectedTaskId"].is_null());
    let kept = pending.without(&output["folded"]).then(&later);
    let part = apply(&output["checkpoint"], &kept, device.wall);
    assert_eq!(part["winningOperationIds"]["selectedTask"], *winner);
    assert_eq!(part["selectedTaskId"], task_id("Read"));
}

#[test]
fn an_older_selection_of_a_deleted_task_folds_away() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("upsert", "Read", ""));
    pending.push(SELECTED, device.wait(MINUTE).select(Some("Read")));
    pending.push(TASKS, device.wait(MINUTE).task("delete", "Read", ""));
    pending.push(SELECTED, device.wait(MINUTE).select(None));
    let mut later = Queues::default();
    later.push(TASKS, device.wait(MINUTE).task("upsert", "Read", ""));
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 4);
}

#[test]
fn a_base_selection_the_fold_deletes_blocks_the_fold() {
    let mut device = Device::new("device-a");
    let mut base = with_task("Read");
    base["selectedTaskId"] = json!(task_id("Read"));
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("delete", "Read", ""));
    let mut later = Queues::default();
    later.push(TASKS, device.wait(MINUTE).task("upsert", "Read", ""));
    let output = assert_contract(&base, &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 0);
    assert_eq!(output["checkpoint"], base);
}

#[test]
fn a_base_selection_that_survives_the_fold_is_kept() {
    let mut device = Device::new("device-a");
    let mut base = with_task("Read");
    base["selectedTaskId"] = json!(task_id("Read"));
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("upsert", "Write", ""));
    pending.push(TASKS, device.wait(MINUTE).task("rename", "Write", "Draft"));
    let output = assert_contract(&base, &pending, &Queues::default(), device.wall);
    assert_eq!(folded_count(&output), 2);
    assert_eq!(output["checkpoint"]["selectedTaskId"], task_id("Read"));
}

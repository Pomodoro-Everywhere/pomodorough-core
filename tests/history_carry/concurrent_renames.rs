//! Two devices rename one task before they see each other. The task keeps the
//! later name only, and its whole history follows.
use super::*;
use std::collections::BTreeMap;

/// The operations of one `renameTask` plan that adds the new title.
fn rename_plan(device: &str, from: &str, to: &str, minutes: i64) -> [Value; 2] {
    let mut added = upsert(&format!("u-{device}-{from}-{to}"), to, minutes);
    added["deviceId"] = json!(device);
    added["hlcCounter"] = json!(0);
    let mut renamed = rename(
        &format!("r-{device}-{from}-{to}"),
        device,
        from,
        to,
        minutes,
    );
    renamed["hlcCounter"] = json!(1);
    [added, renamed]
}

fn delete(op_id: &str, title: &str, minutes: i64) -> Value {
    let mut deleted = upsert(op_id, title, minutes);
    deleted["type"] = json!("delete");
    deleted.as_object_mut().unwrap().remove("title");
    deleted
}

fn log(parts: &[&[Value]]) -> Vec<Value> {
    parts.iter().flat_map(|part| part.iter().cloned()).collect()
}

/// `A -> B` on device-a at 10 and `A -> C` on device-c at 20.
fn two_renames() -> Vec<Value> {
    log(&[
        &[upsert("u-a", "A", 0)],
        &rename_plan("device-a", "A", "B", 10),
        &rename_plan("device-c", "A", "C", 20),
    ])
}

fn titles(log: &[Value]) -> Vec<String> {
    let reduced = call("task.reduce.v1", &json!({"operations": log})).unwrap();
    let mut titles = reduced["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["title"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    titles.sort();
    titles
}

#[test]
fn the_later_of_two_concurrent_renames_names_the_task() {
    let mut operations = two_renames();
    assert_eq!(titles(&operations), ["C"]);
    operations.reverse();
    assert_eq!(titles(&operations), ["C"], "arrival order does not matter");
}

/// Every one of these timers, and no other, on the task `title`.
fn all_on(timers: &[&str], title: &str) -> BTreeMap<String, String> {
    timers
        .iter()
        .map(|timer| ((*timer).to_owned(), id(title)))
        .collect()
}

#[test]
fn all_history_follows_the_later_concurrent_rename() {
    let mut commands = finished("before-both", "A", 0, 5).to_vec();
    commands.extend(finished("between", "A", 12, 15));
    commands.extend(finished("on-b", "B", 16, 18));
    commands.extend(finished("on-b-later", "B", 30, 35));
    let carried = carry(&reduce(commands), two_renames()).unwrap();
    assert_eq!(
        tasks_by_timer(&carried["history"]),
        all_on(&["before-both", "between", "on-b", "on-b-later"], "C")
    );
    assert_eq!(carried["canonicalTimer"]["taskId"], id("C"));
}

#[test]
fn a_running_focus_on_the_displaced_name_follows_the_task() {
    let running = assigned(command("device-b", 1, "live", "start", 100), "B");
    let reduced = reduce(vec![running]);
    assert_eq!(reduced["canonicalTimer"]["status"], "running");
    let carried = carry(&reduced, two_renames()).unwrap();
    assert_eq!(carried["canonicalTimer"]["taskId"], id("C"));
}

#[test]
fn a_chain_of_renames_is_displaced_at_its_last_name() {
    let operations = log(&[
        &[upsert("u-a", "A", 0)],
        &rename_plan("device-a", "A", "B", 10),
        &rename_plan("device-a", "B", "D", 15),
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&operations), ["C"]);
    let reduced = reduce(finished("early", "A", 0, 5).to_vec());
    let carried = carry(&reduced, operations).unwrap();
    assert_eq!(tasks_by_timer(&carried["history"])["early"], id("C"));
}

#[test]
fn three_concurrent_renames_leave_one_task() {
    let mut operations = two_renames();
    operations.extend(rename_plan("device-d", "A", "D", 25));
    assert_eq!(titles(&operations), ["D"]);
}

#[test]
fn a_later_rename_onto_a_live_task_merges_the_displaced_name() {
    let operations = log(&[
        &[upsert("u-a", "A", 0), upsert("u-c", "C", 1)],
        &rename_plan("device-a", "A", "B", 10),
        &[rename("r-c", "device-c", "A", "C", 20)],
    ]);
    assert_eq!(titles(&operations), ["C"]);
}

#[test]
fn names_that_other_tasks_need_stay() {
    let recreated = log(&[
        &[upsert("u-a", "A", 0)],
        &rename_plan("device-a", "A", "B", 10),
        &[upsert("u-a2", "A", 15)],
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&recreated), ["B", "C"], "A was a new task");
    let merged = log(&[
        &[upsert("u-a", "A", 0), upsert("u-b", "B", 1)],
        &[rename("r-b", "device-a", "A", "B", 10)],
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&merged), ["B", "C"], "B was a task before");
    let merged_later = log(&[
        &[upsert("u-a", "A", 0), upsert("u-x", "X", 1)],
        &rename_plan("device-a", "A", "B", 10),
        &[upsert("u-b", "B", 15)],
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&merged_later), ["B", "C", "X"], "B was added again");
    let one_device = log(&[
        &[upsert("u-a", "A", 0)],
        &rename_plan("device-a", "A", "B", 10),
        &rename_plan("device-a", "A", "C", 20),
    ]);
    assert_eq!(
        titles(&one_device),
        ["B", "C"],
        "a device knows its renames"
    );
}

#[test]
fn a_displaced_name_that_is_added_again_keeps_its_new_rows() {
    let mut operations = two_renames();
    operations.push(upsert("u-b2", "B", 40));
    assert_eq!(titles(&operations), ["B", "C"]);
    let mut commands = finished("old", "B", 16, 18).to_vec();
    commands.extend(finished("new", "B", 50, 55));
    let carried = carry(&reduce(commands), operations).unwrap();
    let tasks = tasks_by_timer(&carried["history"]);
    assert_eq!(tasks["old"], id("C"));
    assert_eq!(tasks["new"], id("B"));
}

#[test]
fn a_name_that_became_another_task_stays() {
    let recreated = log(&[
        &[upsert("u-a", "A", 0)],
        &rename_plan("device-a", "A", "B", 10),
        &[delete("d-b", "B", 12), upsert("u-b", "B", 15)],
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&recreated), ["B", "C"], "B was deleted and added");
    let reused = log(&[
        &[upsert("u-a", "A", 0)],
        &rename_plan("device-a", "A", "B", 10),
        &rename_plan("device-a", "B", "D", 12),
        &[upsert("u-b", "B", 15)],
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&reused), ["B", "C"], "the task had moved on to D");
}

#[test]
fn a_name_that_took_in_another_task_stays() {
    let operations = log(&[
        &[upsert("u-a", "A", 0), upsert("u-x", "X", 1)],
        &rename_plan("device-a", "A", "B", 10),
        &[rename("r-x", "device-a", "X", "B", 15)],
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&operations), ["B", "C"]);
    let reduced = reduce(finished("on-x", "X", 2, 5).to_vec());
    let carried = carry(&reduced, operations).unwrap();
    assert_eq!(tasks_by_timer(&carried["history"])["on-x"], id("B"));
}

#[test]
fn a_rename_back_to_the_first_name_is_displaced_too() {
    let operations = log(&[
        &[upsert("u-z", "Z", 0)],
        &rename_plan("device-a", "Z", "A", 5),
        &rename_plan("device-a", "A", "B", 10),
        &rename_plan("device-a", "B", "A", 15),
        &rename_plan("device-c", "Z", "C", 20),
    ]);
    assert_eq!(titles(&operations), ["C"]);
}

#[test]
fn a_merge_into_a_displaced_name_brings_it_back() {
    let mut operations = log(&[&[upsert("u-x", "X", 1)], &two_renames()]);
    // Device-a has not seen C yet, so its merge plan adds no title.
    operations.push(rename("r-x", "device-a", "X", "B", 25));
    assert_eq!(titles(&operations), ["B", "C"]);
    let mut commands = finished("on-x", "X", 2, 5).to_vec();
    commands.extend(finished("on-b", "B", 16, 18));
    commands.extend(finished("on-b-later", "B", 30, 35));
    let carried = carry(&reduce(commands), operations).unwrap();
    let tasks = tasks_by_timer(&carried["history"]);
    assert_eq!(tasks["on-x"], id("B"));
    assert_eq!(tasks["on-b"], id("C"));
    assert_eq!(tasks["on-b-later"], id("B"));
}

#[test]
fn history_of_a_deleted_task_does_not_follow_a_displaced_name() {
    let operations = log(&[
        &[upsert("u-a", "A", 0), upsert("u-b", "B", 1)],
        &[delete("d-b", "B", 8)],
        &rename_plan("device-a", "A", "B", 10),
        &rename_plan("device-c", "A", "C", 20),
    ]);
    assert_eq!(titles(&operations), ["C"]);
    let mut commands = finished("deleted-b", "B", 2, 5).to_vec();
    commands.extend(finished("on-a", "A", 6, 7));
    commands.extend(finished("on-b", "B", 16, 18));
    let carried = carry(&reduce(commands), operations).unwrap();
    let tasks = tasks_by_timer(&carried["history"]);
    assert_eq!(tasks["deleted-b"], id("B"));
    assert_eq!(tasks["on-a"], id("C"));
    assert_eq!(tasks["on-b"], id("C"));
}

#[test]
fn history_follows_a_name_that_is_displaced_twice() {
    let mut operations = two_renames();
    operations.extend(rename_plan("device-d", "A", "D", 25));
    let mut commands = finished("on-a", "A", 2, 5).to_vec();
    commands.extend(finished("on-b", "B", 16, 18));
    commands.extend(finished("on-c", "C", 22, 24));
    let carried = carry(&reduce(commands), operations).unwrap();
    assert_eq!(
        tasks_by_timer(&carried["history"]),
        all_on(&["on-a", "on-b", "on-c"], "D")
    );
}

#[test]
fn a_focus_that_ran_through_the_first_rename_follows_the_task() {
    // The first rename's plan moved the running focus from A to B.
    let mut commands = vec![
        assigned(command("device-a", 1, "live", "start", 5), "A"),
        assigned(command("device-a", 2, "live", "retarget", 10), "B"),
    ];
    commands[1]["id"] = json!("live-retarget");
    let running = carry(&reduce(commands.clone()), two_renames()).unwrap();
    assert_eq!(running["canonicalTimer"]["taskId"], id("C"));
    commands.push(command("device-a", 3, "live", "finish", 15));
    let ended = carry(&reduce(commands), two_renames()).unwrap();
    assert_eq!(tasks_by_timer(&ended["history"])["live"], id("C"));
    assert_eq!(ended["canonicalTimer"]["taskId"], id("C"));
}

#[test]
fn a_focus_that_a_merge_brought_to_the_displaced_name_stays_there() {
    let mut operations = log(&[&[upsert("u-x", "X", 1)], &two_renames()]);
    operations.push(rename("r-x", "device-a", "X", "B", 105));
    let mut commands = vec![
        assigned(command("device-a", 1, "live", "start", 100), "X"),
        assigned(command("device-a", 2, "live", "retarget", 105), "B"),
    ];
    let running = carry(&reduce(commands.clone()), operations.clone()).unwrap();
    assert_eq!(running["canonicalTimer"]["status"], "running");
    assert_eq!(running["canonicalTimer"]["taskId"], id("B"));
    commands.push(command("device-a", 3, "live", "finish", 110));
    let ended = carry(&reduce(commands), operations).unwrap();
    assert_eq!(ended["canonicalTimer"]["taskId"], id("B"));
    assert_eq!(tasks_by_timer(&ended["history"])["live"], id("B"));
}

#[test]
fn late_history_of_a_displaced_name_follows_later_renames() {
    let mut operations = two_renames();
    operations.extend(rename_plan("device-c", "C", "D", 25));
    operations.extend(rename_plan("device-c", "D", "E", 27));
    assert_eq!(titles(&operations), ["E"]);
    let mut commands = finished("on-b", "B", 16, 18).to_vec();
    commands.extend(finished("on-b-late", "B", 30, 35));
    commands.extend(finished("on-c-late", "C", 40, 45));
    let carried = carry(&reduce(commands), operations).unwrap();
    let tasks = tasks_by_timer(&carried["history"]);
    assert_eq!(tasks["on-b"], id("E"));
    assert_eq!(tasks["on-b-late"], id("E"));
    // Not from a displaced name, so the time bound of its rename applies.
    assert_eq!(tasks["on-c-late"], id("C"));
}

#[test]
fn a_running_focus_on_a_displaced_name_follows_later_renames() {
    let mut operations = two_renames();
    operations.extend(rename_plan("device-c", "C", "D", 25));
    let start = |task| vec![assigned(command("device-a", 1, "live", "start", 100), task)];
    let running = carry(&reduce(start("B")), operations.clone()).unwrap();
    assert_eq!(running["canonicalTimer"]["status"], "running");
    assert_eq!(running["canonicalTimer"]["taskId"], id("D"));
    let on_c = carry(&reduce(start("C")), operations).unwrap();
    assert_eq!(on_c["canonicalTimer"]["taskId"], id("C"));
}

#[test]
fn a_displaced_name_that_the_task_gets_back_keeps_its_late_history() {
    let mut operations = two_renames();
    operations.extend(rename_plan("device-c", "C", "B", 25));
    assert_eq!(titles(&operations), ["B"]);
    let mut commands = finished("on-b-late", "B", 30, 35).to_vec();
    commands.push(assigned(command("device-a", 9, "live", "start", 100), "B"));
    let carried = carry(&reduce(commands), operations).unwrap();
    assert_eq!(tasks_by_timer(&carried["history"])["on-b-late"], id("B"));
    assert_eq!(carried["canonicalTimer"]["taskId"], id("B"));
}

#[test]
fn a_name_in_between_that_is_added_again_takes_nothing_from_the_task() {
    let mut operations = two_renames();
    operations.extend(rename_plan("device-d", "A", "D", 25));
    operations.push(upsert("u-c2", "C", 40));
    assert_eq!(titles(&operations), ["C", "D"]);
    // Neither B nor A had these focuses on C when it was added again.
    let mut commands = finished("on-b", "B", 50, 55).to_vec();
    commands.extend(finished("through-a", "A", 6, 45));
    commands.extend(finished("on-new-c", "C", 60, 65));
    commands.push(assigned(command("device-a", 9, "live", "start", 100), "B"));
    let carried = carry(&reduce(commands), operations).unwrap();
    let tasks = tasks_by_timer(&carried["history"]);
    assert_eq!(tasks["on-b"], id("D"));
    assert_eq!(tasks["through-a"], id("D"));
    assert_eq!(tasks["on-new-c"], id("C"));
    assert_eq!(carried["canonicalTimer"]["taskId"], id("D"));
}

/// `C` is deleted at 30, `X -> C` at 40, then `source -> D` at 45.
fn reused_after_delete(source: &str) -> Vec<Value> {
    log(&[
        &two_renames(),
        &[upsert("u-x", "X", 1), delete("delete-c", "C", 30)],
        &rename_plan("device-c", "X", "C", 40),
        &rename_plan("device-d", source, "D", 45),
    ])
}

#[test]
fn late_displaced_history_stops_at_a_delete() {
    let mut commands = finished("late", "B", 50, 51).to_vec();
    commands.push(assigned(command("device-a", 9, "live", "start", 100), "B"));
    let reduced = reduce(commands);
    for source in ["X", "C"] {
        let mut operations = reused_after_delete(source);
        for _ in 0..2 {
            assert_eq!(titles(&operations), ["D"]);
            let carried = carry(&reduced, operations.clone()).unwrap();
            assert_eq!(tasks_by_timer(&carried["history"])["late"], id("C"));
            assert_eq!(carried["canonicalTimer"]["taskId"], id("C"));
            operations.reverse();
        }
    }
}

/// The clock of the device that renames `D -> E` is behind, so the rename is
/// later in reducer order but its time is before the focus.
#[test]
fn displaced_history_that_crossed_a_delete_keeps_the_usual_time_bound() {
    let mut operations = reused_after_delete("C");
    for mut operation in rename_plan("device-d", "D", "E", 50) {
        operation["occurredAt"] = json!(at(34));
        operations.push(operation);
    }
    let mut commands = finished("on-b", "B", 35, 36).to_vec();
    commands.extend(finished("on-c", "C", 37, 38));
    let carried = carry(&reduce(commands), operations).unwrap();
    assert_eq!(
        tasks_by_timer(&carried["history"]),
        all_on(&["on-b", "on-c"], "D")
    );
}

#[test]
fn a_delete_does_not_split_the_history_of_a_displaced_task() {
    let mut commands = finished("on-a", "A", 2, 5).to_vec();
    commands.extend(finished("on-b", "B", 16, 18));
    commands.extend(finished("on-c", "C", 22, 24));
    let reduced = reduce(commands);
    // A reused title keeps its earlier rows, so they all follow its rename.
    for (source, expected) in [("C", "D"), ("X", "C")] {
        let carried = carry(&reduced, reused_after_delete(source)).unwrap();
        let rows = all_on(&["on-a", "on-b", "on-c"], expected);
        assert_eq!(tasks_by_timer(&carried["history"]), rows, "{source} -> D");
    }
}

#[test]
fn a_delete_does_not_split_history_without_displaced_names() {
    let operations = log(&[
        &[upsert("u-a", "A", 0), upsert("u-x", "X", 1)],
        &rename_plan("device-a", "A", "C", 10),
        &[delete("delete-c", "C", 30)],
        &rename_plan("device-a", "X", "C", 40),
        &rename_plan("device-a", "C", "D", 45),
    ]);
    let mut commands = finished("on-a", "A", 2, 5).to_vec();
    commands.extend(finished("on-c", "C", 15, 18));
    let carried = carry(&reduce(commands), operations).unwrap();
    assert_eq!(
        tasks_by_timer(&carried["history"]),
        all_on(&["on-a", "on-c"], "D")
    );
}

#[test]
fn a_paused_focus_does_not_follow_a_reused_title() {
    let commands = vec![
        assigned(command("device-a", 1, "live", "start", 35), "B"),
        command("device-a", 2, "live", "pause", 36),
    ];
    let carried = carry(&reduce(commands), reused_after_delete("C")).unwrap();
    assert_eq!(carried["canonicalTimer"]["status"], "paused");
    assert_eq!(carried["canonicalTimer"]["taskId"], id("C"));
}

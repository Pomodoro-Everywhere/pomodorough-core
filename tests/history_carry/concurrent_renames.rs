//! Two devices rename one task before they see each other. The task keeps the
//! later name only, and its whole history follows.
use super::*;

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

#[test]
fn all_history_follows_the_later_concurrent_rename() {
    let mut commands = finished("before-both", "A", 0, 5).to_vec();
    commands.extend(finished("between", "A", 12, 15));
    commands.extend(finished("on-b", "B", 16, 18));
    commands.extend(finished("on-b-later", "B", 30, 35));
    let carried = carry(&reduce(commands), two_renames()).unwrap();
    for (timer, task) in tasks_by_timer(&carried["history"]) {
        assert_eq!(task, id("C"), "{timer}");
    }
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
    let mut deleted = upsert("d-b", "B", 12);
    deleted["kind"] = json!("delete");
    let recreated = log(&[
        &[upsert("u-a", "A", 0)],
        &rename_plan("device-a", "A", "B", 10),
        &[deleted, upsert("u-b", "B", 15)],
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

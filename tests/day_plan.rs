//! What a drag, a menu choice or a typed `+ milk` changes in the day plan.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const TODAY: &str = "2026-12-23";
const YESTERDAY: &str = "2026-12-22";
const NOW: i64 = 1_800_000_000_000;
const STEP: i64 = 1 << 20;

fn call(input: &Value) -> Result<Value, String> {
    dispatch_json("task.planDay.v1", &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

/// Tasks are named by one letter; the letter is the last digit of the ID.
fn id(name: char) -> String {
    format!("12345678-1234-8234-8234-{:012x}", name as u32)
}

fn name(id: &Value) -> char {
    let hex = &id.as_str().unwrap()[24..];
    char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap()
}

fn plan(task: char, day: &str, rank: i64) -> Value {
    json!({"taskId": id(task), "day": day, "rank": rank, "estimate": null,
        "editId": "12345678-1234-4234-8234-000000000001", "updatedAtMs": 5})
}

/// Tasks a to f, of which `plans` are planned.
fn board(plans: &[Value]) -> Value {
    let tasks: Vec<Value> = "abcdef"
        .chars()
        .map(|task| json!({"id": id(task), "done": false}))
        .collect();
    json!({"today": TODAY, "tasks": tasks, "plans": plans, "change": null})
}

fn change(input: &Value, action: Value) -> Value {
    let mut input = input.clone();
    input["change"] = json!({"changeId": "12345678-1234-4234-8234-0000000000ff",
        "nowMs": NOW, "action": action});
    input
}

fn put(input: &Value, task: char, position: &str, anchor: Option<char>) -> Value {
    change(
        input,
        json!({"type": "plan", "taskId": id(task), "position": position,
            "anchorTaskId": anchor.map(id)}),
    )
}

fn names(rows: &Value) -> String {
    let rows = rows.as_array().unwrap();
    rows.iter().map(|row| name(&row["taskId"])).collect()
}

/// Today's tasks, and the tasks whose plan changed.
fn outcome(input: &Value) -> (String, String) {
    let answer = call(input).unwrap();
    (names(&answer["today"]), names(&answer["edits"]))
}

#[test]
fn lists_carried_tasks_first_then_today_then_the_rest() {
    let mut input = board(&[
        plan('a', TODAY, 9),
        plan('b', TODAY, -1),
        plan('c', YESTERDAY, 100),
        plan('d', "2026-12-24", 0),
        plan('e', TODAY, 0),
    ]);
    input["plans"][0]["estimate"] = json!(3);
    input["tasks"][4]["done"] = json!(true);
    let answer = call(&input).unwrap();
    assert_eq!(answer["schemaVersion"], 1);
    assert_eq!(
        answer["today"],
        json!([
            {"taskId": id('c'), "estimate": null, "carried": true},
            {"taskId": id('b'), "estimate": null, "carried": false},
            {"taskId": id('a'), "estimate": 3, "carried": false},
        ])
    );
    assert_eq!(
        answer["later"],
        json!([
            {"taskId": id('d'), "estimate": null, "day": "2026-12-24"},
            {"taskId": id('f'), "estimate": null, "day": null},
        ])
    );
    assert_eq!(answer["edits"], json!([]));
    assert_eq!(answer["plans"], input["plans"]);
}

#[test]
fn moving_a_task_edits_only_that_task() {
    let input = board(&[
        plan('a', TODAY, 0),
        plan('b', TODAY, STEP),
        plan('c', TODAY, 2 * STEP),
    ]);
    let edited = |task: char| task.to_string();
    for (task, position, anchor, today) in [
        ('d', "first", None, "dabc"),
        ('d', "last", None, "abcd"),
        ('d', "before", Some('b'), "adbc"),
        ('d', "after", Some('b'), "abdc"),
        ('a', "last", None, "bca"),
        ('a', "after", Some('b'), "bac"),
        ('c', "first", None, "cab"),
        ('c', "before", Some('b'), "acb"),
    ] {
        let moved = put(&input, task, position, anchor);
        assert_eq!(outcome(&moved), (today.into(), edited(task)), "{moved}");
    }
    for (task, position, anchor) in [
        ('a', "first", None),
        ('a', "before", Some('b')),
        ('b', "after", Some('a')),
        ('c', "last", None),
    ] {
        let still = put(&input, task, position, anchor);
        assert_eq!(outcome(&still), ("abc".into(), String::new()), "{still}");
    }
}

#[test]
fn a_task_above_carried_tasks_brings_those_below_it_to_today() {
    let input = board(&[
        plan('a', YESTERDAY, 0),
        plan('b', YESTERDAY, 1),
        plan('c', TODAY, 0),
    ]);
    for (task, position, anchor, today, edits) in [
        ('d', "first", None, "dabc", "abd"),
        ('d', "after", Some('a'), "adbc", "bd"),
        ('d', "after", Some('b'), "abdc", "d"),
        ('b', "first", None, "bac", "ab"),
        ('a', "last", None, "bca", "a"),
        ('a', "first", None, "abc", ""),
    ] {
        let moved = put(&input, task, position, anchor);
        assert_eq!(outcome(&moved), (today.into(), edits.into()), "{moved}");
    }
    let answer = call(&put(&input, 'd', "after", Some('a'))).unwrap();
    let carried: Vec<&Value> = (0..4).map(|n| &answer["today"][n]["carried"]).collect();
    assert_eq!(carried, [true, false, false, false]);
}

#[test]
fn ranks_are_renumbered_only_when_no_room_is_left() {
    let tight = board(&[
        plan('a', TODAY, 0),
        plan('b', TODAY, 1),
        plan('c', TODAY, 3 * STEP),
    ]);
    let answer = call(&put(&tight, 'd', "after", Some('a'))).unwrap();
    assert_eq!(names(&answer["today"]), "adbc");
    // `a` and `c` already have the rank of their new place.
    assert_eq!(names(&answer["edits"]), "bd");

    let same_rank = board(&[plan('a', TODAY, 7), plan('b', TODAY, 7)]);
    assert_eq!(
        outcome(&put(&same_rank, 'c', "before", Some('b'))),
        ("acb".into(), "abc".into())
    );
    let limit = 9_007_199_254_740_991_i64;
    for (rank, position) in [(limit, "last"), (-limit, "first")] {
        let full = board(&[plan('a', TODAY, rank)]);
        let expected = if position == "last" { "ab" } else { "ba" };
        assert_eq!(
            outcome(&put(&full, 'b', position, None)),
            (expected.into(), "ab".into())
        );
    }
}

/// Moves tasks at random and compares the order with a plain list.
#[test]
fn random_moves_agree_with_moving_items_in_a_list() {
    let mut expected: Vec<char> = Vec::new();
    let mut input = board(&[]);
    let mut state = 7_u32;
    for _ in 0..600 {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let task = "abcdef".chars().nth((state >> 16) as usize % 6).unwrap();
        expected.retain(|other| *other != task);
        // Mostly the same gap, which uses up the room between two ranks.
        let index = ((state >> 20) as usize % 3).min(expected.len());
        let anchor = expected.get(index).copied();
        let position = if anchor.is_some() { "before" } else { "last" };
        let answer = call(&put(&input, task, position, anchor)).unwrap();
        expected.insert(index, task);
        assert_eq!(names(&answer["today"]), expected.iter().collect::<String>());
        input["plans"] = answer["plans"].clone();
    }
}

#[test]
fn unplanning_keeps_the_estimate_and_both_edit_one_plan() {
    let input = board(&[plan('a', TODAY, 4)]);
    let estimated = call(&change(
        &input,
        json!({"type": "estimate", "taskId": id('a'), "estimate": 12}),
    ))
    .unwrap();
    assert_eq!(estimated["edits"][0]["rank"], 4);
    assert_eq!(estimated["today"][0]["estimate"], 12);

    let mut input = input;
    input["plans"] = estimated["plans"].clone();
    let unplan = json!({"type": "unplan", "taskId": id('a')});
    let unplanned = call(&change(&input, unplan.clone())).unwrap();
    assert_eq!(unplanned["today"], json!([]));
    assert_eq!(unplanned["edits"][0]["day"], Value::Null);
    assert_eq!(unplanned["edits"][0]["rank"], 0);
    assert_eq!(unplanned["edits"][0]["estimate"], 12);

    input["plans"] = unplanned["plans"].clone();
    for nothing in [
        unplan,
        json!({"type": "unplan", "taskId": id('b')}),
        json!({"type": "estimate", "taskId": id('b'), "estimate": null}),
        json!({"type": "estimate", "taskId": id('a'), "estimate": 12}),
    ] {
        let answer = call(&change(&input, nothing)).unwrap();
        assert_eq!(answer["edits"], json!([]));
    }
}

#[test]
fn a_change_is_later_than_the_plan_it_replaces_and_a_retry_repeats_it() {
    let mut input = board(&[plan('a', YESTERDAY, 0)]);
    let moved = put(&input, 'b', "first", None);
    let answer = call(&moved).unwrap();
    let (a, b) = (&answer["edits"][0], &answer["edits"][1]);
    assert_eq!(
        (&a["updatedAtMs"], &b["updatedAtMs"]),
        (&json!(NOW), &json!(NOW))
    );
    assert_ne!(a["editId"], b["editId"]);
    assert_eq!(call(&moved).unwrap(), answer);
    // The edits are valid input for the merge on the server.
    let merge = json!({"taskIds": [id('a'), id('b')], "plans": input["plans"],
        "changes": answer["edits"], "nowMs": NOW});
    let merged = dispatch_json("task.plans.v1", &merge.to_string()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&merged).unwrap(),
        answer["plans"]
    );

    // Another device's clock was ahead.
    input["plans"][0]["updatedAtMs"] = json!(NOW + 60_000);
    let answer = call(&put(&input, 'b', "first", None)).unwrap();
    assert_eq!(answer["edits"][0]["updatedAtMs"], NOW + 60_001);
}

#[test]
fn a_renamed_task_keeps_its_plan_unless_the_new_name_has_one() {
    let mut old = plan('z', TODAY, 4);
    old["estimate"] = json!(2);
    let rename = json!({"type": "rename", "taskId": id('z'), "newTaskId": id('a')});
    let answer = call(&change(&board(&[old.clone()]), rename.clone())).unwrap();
    assert_eq!(names(&answer["edits"]), "az");
    assert_eq!(
        (&answer["edits"][0]["rank"], &answer["edits"][0]["estimate"]),
        (&json!(4), &json!(2))
    );
    assert_eq!(names(&answer["today"]), "a");
    assert_cleared(&answer["edits"][1]);

    let taken = board(&[plan('a', YESTERDAY, 1), old]);
    let answer = call(&change(&taken, rename.clone())).unwrap();
    assert_eq!(names(&answer["edits"]), "z");
    assert_cleared(&answer["edits"][0]);
    assert_eq!(answer["plans"][0], taken["plans"][0]);
    let unplanned = call(&change(&board(&[]), rename)).unwrap();
    assert_eq!(unplanned["edits"], json!([]));
}

fn assert_cleared(plan: &Value) {
    assert_eq!(
        (&plan["day"], &plan["rank"], &plan["estimate"]),
        (&Value::Null, &json!(0), &Value::Null)
    );
}

fn rename(from: char, to: char) -> Value {
    json!({"type": "rename", "taskId": id(from), "newTaskId": id(to)})
}

/// The board with the plans of the answer, where task `from` is now `to`.
fn renamed(input: &Value, answer: &Value, from: char, to: char) -> Value {
    let mut input = input.clone();
    input["plans"] = answer["plans"].clone();
    for task in input["tasks"].as_array_mut().unwrap() {
        if task["id"] == id(from) {
            task["id"] = json!(id(to));
        }
    }
    input
}

#[test]
fn a_task_renamed_back_has_its_latest_plan() {
    let mut old = plan('a', TODAY, 4);
    old["estimate"] = json!(2);
    let input = board(&[old]);
    let there = renamed(&input, &json!({"plans": input["plans"]}), 'a', 'z');
    let answer = call(&change(&there, rename('a', 'z'))).unwrap();
    let there = renamed(&there, &answer, 'z', 'z');
    let estimate = json!({"type": "estimate", "taskId": id('z'), "estimate": 7});
    let answer = call(&change(&there, estimate)).unwrap();
    let back = renamed(&there, &answer, 'z', 'a');
    let answer = call(&change(&back, rename('z', 'a'))).unwrap();
    assert_eq!(
        answer["today"],
        json!([{"taskId": id('a'), "estimate": 7, "carried": false}])
    );
}

#[test]
fn a_rename_that_keeps_the_id_keeps_the_plan() {
    let input = board(&[plan('a', TODAY, 4)]);
    let mut same = rename('a', 'a');
    same["newTaskId"] = json!(id('a').to_uppercase());
    let answer = call(&change(&input, same)).unwrap();
    assert_eq!(answer["edits"], json!([]));
    assert_eq!(answer["plans"], input["plans"]);
}

/// The merge compares edits with its own clock, so a device may be behind.
#[test]
fn an_edit_from_a_slow_clock_is_merged_at_the_time_of_the_server() {
    let ahead = NOW + 240_000;
    let mut input = board(&[plan('a', TODAY, 0)]);
    input["plans"][0]["updatedAtMs"] = json!(ahead);
    let mut slow = change(&input, json!({"type": "unplan", "taskId": id('a')}));
    slow["change"]["nowMs"] = json!(NOW - 3_600_000);
    let answer = call(&slow).unwrap();
    assert_eq!(answer["edits"][0]["updatedAtMs"], ahead + 1);
    let merge = json!({"taskIds": [id('a')], "plans": input["plans"],
        "changes": answer["edits"], "nowMs": NOW});
    let merged = dispatch_json("task.plans.v1", &merge.to_string()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&merged).unwrap(),
        answer["plans"]
    );
}

#[test]
fn adopts_the_plan_a_device_kept_for_itself_below_any_shared_plan() {
    let input = board(&[plan('c', YESTERDAY, 0)]);
    let adopt = json!({"type": "adopt", "planned": [id('b'), id('c'), id('a'), id('b')],
        "estimates": [{"taskId": id('a'), "estimate": 2}, {"taskId": id('d'), "estimate": 5}]});
    let answer = call(&change(&input, adopt)).unwrap();
    assert_eq!(names(&answer["today"]), "cba");
    assert_eq!(names(&answer["edits"]), "abd");
    for edit in answer["edits"].as_array().unwrap() {
        assert_eq!(edit["updatedAtMs"], 0);
    }
    assert_eq!(answer["today"][2]["estimate"], 2);
    assert_eq!(answer["later"][0]["taskId"], id('d'));
    assert_eq!(answer["later"][0]["estimate"], 5);
    let nothing = json!({"type": "adopt", "planned": [], "estimates": []});
    let answer = call(&change(&input, nothing)).unwrap();
    assert_eq!(answer["edits"], json!([]));
}

#[test]
fn rejects_changes_that_name_nothing_or_fit_nowhere() {
    let input = board(&[plan('a', TODAY, 0)]);
    let anchored = |position: &str, anchor: Value| json!({"type": "plan", "taskId": id('b'), "position": position, "anchorTaskId": anchor});
    for (action, message) in [
        (anchored("before", Value::Null), "missing plan anchor"),
        (anchored("after", json!(id('c'))), "unknown plan anchor"),
        (anchored("before", json!(id('b'))), "unknown plan anchor"),
        (anchored("first", json!(id('a'))), "unexpected plan anchor"),
        (anchored("middle", Value::Null), "position"),
        (
            json!({"type": "unplan", "taskId": id('z')}),
            "unknown plan task",
        ),
        (json!({"type": "unplan", "taskId": "bad"}), "UUID"),
        (
            json!({"type": "estimate", "taskId": id('a'), "estimate": 13}),
            "invalid plan estimate",
        ),
        (
            json!({"type": "estimate", "taskId": id('a'), "estimate": 0}),
            "invalid plan estimate",
        ),
        (
            json!({"type": "rename", "taskId": id('a'), "newTaskId": id('z')}),
            "unknown plan task",
        ),
        (json!({"type": "delete", "taskId": id('a')}), "type"),
        (json!({"type": "unplan"}), "taskId"),
        (json!({"type": "unplan", "taskId": id('a'), "x": 1}), "x"),
    ] {
        let error = call(&change(&input, action.clone())).unwrap_err();
        assert!(error.contains(message), "{action}: {error}");
    }
    let mut cases = Vec::new();
    for (path, value) in [
        ("/today", json!("2026-02-30")),
        ("/tasks/0/id", json!("bad")),
        ("/plans/0/rank", json!(0.5)),
        ("/change/nowMs", json!(0)),
        ("/change/changeId", json!(id('a'))),
    ] {
        let mut input = put(&input, 'b', "last", None);
        *input.pointer_mut(path).unwrap() = value;
        cases.push(input);
    }
    for twin in [id('b'), id('b').to_uppercase()] {
        let mut input = input.clone();
        input["tasks"][0]["id"] = json!(twin);
        cases.push(input);
    }
    for input in cases {
        assert!(call(&input).is_err(), "{input}");
    }
}

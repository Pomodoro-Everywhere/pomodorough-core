use super::reduce_json;
use serde_json::{Value, json};

const TASK: &str = "12345678-1234-8234-8234-123456789abc";

fn edit(ms: i64, done: bool, id: u8) -> Value {
    json!({"taskId": TASK, "updatedAtMs": ms, "done": done,
           "editId": format!("12345678-1234-4234-8234-{id:012x}")})
}

fn request(stored: &Value, changes: &Value) -> Value {
    json!({"taskIds": [TASK], "completions": stored, "changes": changes, "nowMs": 1000})
}

fn apply(stored: &Value, change: &Value) -> Value {
    let input = request(stored, &json!([change]));
    serde_json::from_str(&reduce_json(&input.to_string()).unwrap()).unwrap()
}

#[test]
fn offline_replay_and_legacy_migration_converge_in_any_order() {
    let edits = [
        edit(0, true, 4),
        edit(10, true, 3),
        edit(20, true, 1),
        edit(20, false, 2),
    ];
    for first in &edits {
        let mut result = apply(&json!([]), first);
        for other in edits.iter().rev().chain(&edits) {
            result = apply(&result, other);
        }
        assert_eq!(result, json!([edits[3]]));
    }
}

#[test]
fn removed_tasks_are_pruned_and_case_is_canonicalized() {
    let mut incoming = edit(0, true, 1);
    incoming["taskId"] = json!(TASK.to_uppercase());
    let result = apply(&json!([]), &incoming);
    assert_eq!(result, json!([edit(0, true, 1)]));
    let mut input = request(&result, &json!([incoming]));
    input["taskIds"] = json!([]);
    assert_eq!(reduce_json(&input.to_string()).unwrap(), "[]");
}

#[test]
fn discard_no_state_on_bad_or_ambiguous_input() {
    let saved = edit(100, true, 1);
    let stored = json!([saved]);
    let mut cases = vec![
        request(&stored, &json!([edit(0, false, 2)])),
        request(&stored, &json!([edit(-1, true, 2)])),
        request(&stored, &json!([edit(301001, true, 2)])),
        request(&stored, &json!([edit(100, false, 1)])),
        request(&stored, &json!([saved, saved])),
        request(&json!([saved, saved]), &json!([])),
        request(&stored, &json!(vec![saved.clone(); 257])),
    ];
    for (key, value) in [
        ("taskId", json!("bad")),
        ("editId", json!(TASK)),
        ("done", Value::Null),
        ("extra", json!(1)),
    ] {
        let mut input = request(&stored, &json!([saved]));
        input["changes"][0][key] = value;
        cases.push(input);
    }
    for (key, value) in [("nowMs", json!(0)), ("taskIds", json!(["bad"]))] {
        let mut input = request(&stored, &json!([]));
        input[key] = value;
        cases.push(input);
    }
    for input in cases {
        assert!(reduce_json(&input.to_string()).is_err(), "{input}");
    }
}

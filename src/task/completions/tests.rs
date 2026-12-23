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

#[test]
fn rejects_non_object_roots_and_positional_array_edits() {
    for raw in ["[[],[],[],1000]", "[]", "null", "123", "\"x\"", "true"] {
        let error = reduce_json(raw).unwrap_err().to_string();
        assert!(
            error.contains("task completions must be a JSON object"),
            "{error}"
        );
    }
    let positional = json!([TASK, true, "12345678-1234-4234-8234-000000000001", 10]);
    for field in ["completions", "changes"] {
        let mut input = request(&json!([]), &json!([]));
        input[field] = json!([positional]);
        let error = reduce_json(&input.to_string()).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{field}[] must be a JSON object")),
            "{error}"
        );
    }
}

#[test]
fn canonicalizes_uppercase_task_ids_and_edit_ids() {
    let mut change = edit(10, true, 0xab);
    change["taskId"] = json!(TASK.to_uppercase());
    change["editId"] = json!(change["editId"].as_str().unwrap().to_uppercase());
    let input = json!({
        "taskIds": [TASK.to_uppercase()],
        "completions": [],
        "changes": [change],
        "nowMs": 1000
    });
    let output: Value = serde_json::from_str(&reduce_json(&input.to_string()).unwrap()).unwrap();
    assert_eq!(output, json!([edit(10, true, 0xab)]));
}

#[test]
fn rejects_duplicate_stored_completions_even_for_inactive_tasks() {
    let saved = edit(100, true, 1);
    let input = json!({
        "taskIds": [],
        "completions": [saved, saved],
        "changes": [],
        "nowMs": 1000
    });
    let error = reduce_json(&input.to_string()).unwrap_err().to_string();
    assert!(error.contains("duplicate stored completion"), "{error}");
}

#[test]
fn clock_rollback_allows_idempotent_retry_and_rejects_conflicts_or_new_future_edits() {
    let committed = edit(500_000, true, 1);
    let mut upper_retry = committed.clone();
    upper_retry["taskId"] = json!(TASK.to_uppercase());
    upper_retry["editId"] = json!(committed["editId"].as_str().unwrap().to_uppercase());
    let retried = apply(&json!([committed]), &upper_retry);
    assert_eq!(retried, json!([committed]));

    let conflict = request(&json!([committed]), &json!([edit(500_000, false, 1)]));
    let error = reduce_json(&conflict.to_string()).unwrap_err().to_string();
    assert!(error.contains("conflicting completion retry"), "{error}");

    let new_future = request(&json!([committed]), &json!([edit(500_001, true, 2)]));
    let error = reduce_json(&new_future.to_string())
        .unwrap_err()
        .to_string();
    assert!(error.contains("invalid completion timestamp"), "{error}");

    let inactive_retry = json!({
        "taskIds": [],
        "completions": [committed],
        "changes": [upper_retry],
        "nowMs": 1000
    });
    assert_eq!(reduce_json(&inactive_retry.to_string()).unwrap(), "[]");

    let precedence = json!({
        "taskIds": ["z", "12345678-1234-4234-8234-123456789abc"],
        "completions": [],
        "changes": [],
        "nowMs": 1000
    });
    let error = reduce_json(&precedence.to_string())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("invalid allocated UUID version or variant"),
        "{error}"
    );
}

#[test]
fn reopen_tombstone_multi_task_order_and_exact_boundaries_succeed() {
    let reopen = apply(&json!([]), &edit(10, false, 1));
    assert_eq!(reopen, json!([edit(10, false, 1)]));

    let high_task = "ffffffff-1234-8234-8234-123456789abc";
    let low_task = "00000001-1234-8234-8234-123456789abc";
    let input = json!({
        "taskIds": [high_task, low_task],
        "completions": [],
        "changes": [
            {"taskId": high_task, "done": true, "editId": "12345678-1234-4234-8234-000000000001", "updatedAtMs": 301_000},
            {"taskId": low_task, "done": false, "editId": "12345678-1234-4234-8234-000000000002", "updatedAtMs": 1}
        ],
        "nowMs": 1000
    });
    let ordered: Value = serde_json::from_str(&reduce_json(&input.to_string()).unwrap()).unwrap();
    assert_eq!(ordered[0]["taskId"], low_task);
    assert_eq!(ordered[1]["taskId"], high_task);

    let mut max_batch = Vec::new();
    let mut ids = Vec::new();
    for i in 0..256_u16 {
        let tid = format!("12345678-1234-8234-8234-{i:012x}");
        ids.push(tid.clone());
        max_batch.push(json!({
            "taskId": tid, "done": true, "updatedAtMs": 9_007_199_254_740_991_i64,
            "editId": format!("12345678-1234-4234-8234-{i:012x}")
        }));
    }
    let full = json!({
        "taskIds": ids, "completions": [], "changes": max_batch, "nowMs": 9_007_199_254_740_991_i64
    });
    let out: Value = serde_json::from_str(&reduce_json(&full.to_string()).unwrap()).unwrap();
    assert_eq!(out.as_array().unwrap().len(), 256);
}

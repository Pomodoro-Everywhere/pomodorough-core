//! How plan edits from several devices merge into one day plan.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const TASK: &str = "12345678-1234-8234-8234-123456789abc";
const OTHER: &str = "00000001-1234-8234-8234-123456789abc";
const SAFE_MAX: i64 = 9_007_199_254_740_991;

fn edit(ms: i64, day: Option<&str>, rank: i64, id: u8) -> Value {
    json!({"taskId": TASK, "day": day, "rank": rank, "estimate": null,
        "editId": format!("12345678-1234-4234-8234-{id:012x}"), "updatedAtMs": ms})
}

fn request(stored: &Value, changes: &Value) -> Value {
    json!({"taskIds": [TASK], "plans": stored, "changes": changes, "nowMs": 1000})
}

fn call(input: &Value) -> Result<Value, String> {
    dispatch_json("task.plans.v1", &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

fn with(edit: &Value, key: &str, value: Value) -> Value {
    let mut edit = edit.clone();
    edit[key] = value;
    edit
}

#[test]
fn edits_converge_in_any_order_and_a_cleared_day_stays_cleared() {
    let edits = [
        edit(0, Some("2026-12-23"), 5, 4),
        edit(10, Some("2026-12-23"), 0, 3),
        edit(20, Some("2026-12-24"), -7, 1),
        edit(20, None, 0, 2),
    ];
    for first in &edits {
        let mut result = call(&request(&json!([]), &json!([first]))).unwrap();
        for other in edits.iter().rev().chain(&edits) {
            result = call(&request(&result, &json!([other]))).unwrap();
        }
        assert_eq!(result, json!([edits[3]]));
    }
}

#[test]
fn plans_of_removed_tasks_go_and_the_rest_is_in_task_order() {
    let stored = json!([edit(1, Some("2026-12-23"), 0, 1)]);
    let other = with(
        &edit(2, Some("2026-12-23"), 1, 2),
        "taskId",
        json!(OTHER.to_uppercase()),
    );
    let mut input = request(&stored, &json!([other]));
    input["taskIds"] = json!([TASK, OTHER]);
    let both = call(&input).unwrap();
    assert_eq!(both[0], with(&other, "taskId", json!(OTHER)));
    assert_eq!(both[1], stored[0]);

    input["taskIds"] = json!([OTHER]);
    assert_eq!(
        call(&input).unwrap(),
        json!([with(&other, "taskId", json!(OTHER))])
    );
}

#[test]
fn a_retry_is_accepted_and_a_reused_edit_id_is_not() {
    let committed = edit(500_000, Some("2026-12-23"), 0, 1);
    let stored = json!([committed]);
    assert_eq!(
        call(&request(&stored, &json!([committed]))).unwrap(),
        stored
    );

    let reused = request(&stored, &json!([edit(500_000, Some("2026-12-23"), 1, 1)]));
    assert!(
        call(&reused)
            .unwrap_err()
            .contains("conflicting plan retry")
    );
    let future = request(&stored, &json!([edit(500_001, None, 0, 2)]));
    assert!(
        call(&future)
            .unwrap_err()
            .contains("invalid plan timestamp")
    );
    let twice = request(&stored, &json!([committed, committed]));
    assert!(call(&twice).unwrap_err().contains("duplicate plan change"));
    let stored_twice = request(&json!([committed, committed]), &json!([]));
    assert!(
        call(&stored_twice)
            .unwrap_err()
            .contains("duplicate stored plan")
    );
}

#[test]
fn accepts_the_limits_of_every_field() {
    let plan = edit(301_000, Some("2028-02-29"), SAFE_MAX, 1);
    for change in [
        with(&plan, "estimate", json!(1)),
        with(&plan, "estimate", json!(12)),
        with(&plan, "rank", json!(-SAFE_MAX)),
        // An adopted estimate has neither a day nor an edit time.
        with(&edit(0, None, 0, 1), "estimate", json!(3)),
    ] {
        let merged = call(&request(&json!([]), &json!([change]))).unwrap();
        assert_eq!(merged, json!([change]));
    }
}

#[test]
fn rejects_values_no_client_may_store() {
    let plan = edit(10, Some("2026-12-23"), 0, 1);
    let mut cases = vec![
        (edit(0, None, 0, 1), "invalid plan timestamp"),
        (edit(-1, Some("2026-12-23"), 0, 1), "invalid plan timestamp"),
        (
            edit(301_001, Some("2026-12-23"), 0, 1),
            "invalid plan timestamp",
        ),
        (edit(10, None, 1, 1), "invalid plan rank"),
        (
            with(&plan, "rank", json!(SAFE_MAX + 1)),
            "invalid plan rank",
        ),
        (with(&plan, "rank", json!(i64::MIN)), "invalid plan rank"),
        (with(&plan, "rank", json!(0.5)), "rank"),
        (with(&plan, "rank", Value::Null), "rank"),
        (with(&plan, "estimate", json!(0)), "invalid plan estimate"),
        (with(&plan, "estimate", json!(13)), "invalid plan estimate"),
        (with(&plan, "estimate", json!(256)), "256"),
        (with(&plan, "editId", json!(TASK)), "UUID"),
        (with(&plan, "taskId", json!("bad")), "UUID"),
        (with(&plan, "extra", json!(1)), "extra"),
    ];
    for day in [
        "2026-02-29",
        "2026-13-01",
        "2026-1-01",
        "2026-12-23T",
        " 2026-12-2",
        "+2026-12-1",
        "",
    ] {
        cases.push((with(&plan, "day", json!(day)), "invalid plan day"));
    }
    for (change, message) in cases {
        let stored = request(&json!([]), &json!([change]));
        let error = call(&stored).unwrap_err();
        assert!(error.contains(message), "{change}: {error}");
    }
}

#[test]
fn rejects_a_malformed_batch() {
    let changes: Vec<Value> = (0..257).map(|_| edit(1, None, 0, 1)).collect();
    let mut cases = vec![request(&json!([]), &json!(changes))];
    for (key, value) in [
        ("nowMs", json!(0)),
        ("nowMs", json!(SAFE_MAX + 1)),
        ("nowMs", json!("1")),
        ("taskIds", json!(["bad"])),
        ("taskIds", json!([1])),
        ("plans", Value::Null),
        ("changes", json!({})),
        ("changes", json!([[TASK]])),
        ("extra", json!(1)),
    ] {
        let mut input = request(&json!([]), &json!([]));
        input[key] = value;
        cases.push(input);
    }
    for key in ["taskIds", "plans", "changes", "nowMs"] {
        let mut input = request(&json!([]), &json!([]));
        input.as_object_mut().unwrap().remove(key);
        cases.push(input);
    }
    for input in cases {
        assert!(call(&input).is_err(), "{input}");
    }
    assert!(call(&json!([])).is_err());
}

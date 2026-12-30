use pomodorough_core::{dispatch_json, reduce_projection_fixture_case_json};
use serde_json::Value;

const FIXTURE: &[u8] = include_bytes!("../fixtures/convergence-v1.json");

#[test]
fn operation_projection_matches_fixture_for_every_arrival_order() {
    let fixture: Value = serde_json::from_slice(FIXTURE).unwrap();
    for case in fixture["projectionCases"].as_array().unwrap() {
        let tasks = case["taskOperations"].as_array().unwrap();
        let durations = case["durationOperations"].as_array().unwrap();
        let auto_start = case["autoStartOperations"].as_array().unwrap();

        for task_order in permutations(tasks) {
            for duration_order in permutations(durations) {
                for auto_start_order in permutations(auto_start) {
                    let input = serde_json::json!({
                        "taskOperations": task_order,
                        "durationOperations": duration_order,
                        "autoStartOperations": auto_start_order,
                    });
                    let actual: Value = serde_json::from_str(
                        &reduce_projection_fixture_case_json(&input.to_string()).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(actual, case["expected"], "case {}", case["name"]);
                }
            }
        }
    }
}

/// Fixtures do not say which operations belong to one rename plan, so a rename
/// never takes away a task that its own upsert may not have made.
#[test]
fn a_rename_into_an_older_task_keeps_that_task_after_a_concurrent_rename() {
    for added_b_ms in [1, 10] {
        let input = serde_json::json!({
            "taskOperations": [
                operation("add-a", "device-a", 0, 0, "upsert", "Alpha", "Alpha"),
                operation("add-b", "device-a", added_b_ms, 0, "upsert", "Beta", "Beta"),
                operation("a-to-b", "device-a", 10, 1, "rename", "Alpha", "Beta"),
                operation("add-c", "device-c", 20, 0, "upsert", "Gamma", "Gamma"),
                operation("a-to-c", "device-c", 20, 1, "rename", "Alpha", "Gamma"),
            ],
            "durationOperations": [],
            "autoStartOperations": [
                {"id": "auto", "deviceId": "device-a", "wallMs": 0, "counter": 1, "enabled": true},
            ],
        });
        let output = reduce_projection_fixture_case_json(&input.to_string()).unwrap();
        let actual: Value = serde_json::from_str(&output).unwrap();
        let mut titles = actual["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["title"].as_str().unwrap())
            .collect::<Vec<_>>();
        titles.sort_unstable();
        assert_eq!(titles, ["Beta", "Gamma"], "Beta added at {added_b_ms} ms");
    }
}

fn operation(
    id: &str,
    device_id: &str,
    wall_ms: i64,
    counter: i64,
    kind: &str,
    task: &str,
    title: &str,
) -> Value {
    serde_json::json!({
        "id": id,
        "deviceId": device_id,
        "wallMs": wall_ms,
        "counter": counter,
        "taskId": task_id(task),
        "type": kind,
        "title": title,
    })
}

fn task_id(title: &str) -> String {
    let input = serde_json::json!({ "title": title }).to_string();
    let output = dispatch_json("task.identity.v1", &input).unwrap();
    let identity: Value = serde_json::from_str(&output).unwrap();
    identity["id"].as_str().unwrap().to_owned()
}

fn permutations(values: &[Value]) -> Vec<Vec<Value>> {
    if values.is_empty() {
        return vec![vec![]];
    }
    let mut result = Vec::new();
    for index in 0..values.len() {
        let mut rest = values.to_vec();
        let value = rest.remove(index);
        for mut suffix in permutations(&rest) {
            let mut order = vec![value.clone()];
            order.append(&mut suffix);
            result.push(order);
        }
    }
    result
}

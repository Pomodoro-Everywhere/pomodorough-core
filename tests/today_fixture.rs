//! Pins `fixtures/today-v1.json`: open focus, break length, typed start, day
//! plan and landscape. The server and every client decode the same cases.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[test]
fn every_operation_of_the_today_screen_has_the_pinned_answer() {
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/today-v1.json")).unwrap();
    assert_eq!(fixture["schemaVersion"], 1);
    let mut covered = BTreeSet::new();
    for case in fixture["cases"].as_array().unwrap() {
        let operation = case["operation"].as_str().unwrap();
        let (name, input) = (&case["name"], case["input"].to_string());
        match dispatch_json(operation, &input) {
            Ok(output) => {
                let output: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(output, case["output"], "{name}");
            }
            Err(error) => assert_eq!(json!(error.to_string()), case["error"], "{name}"),
        }
        covered.insert((operation, case.get("error").is_some()));
    }
    let operations = [
        "history.landscape.v1",
        "start.parse.v1",
        "task.planDay.v1",
        "task.plans.v1",
        "timer.breakLength.v1",
        "timer.reduce.v1",
    ];
    let both = operations.map(|operation| [(operation, false), (operation, true)]);
    assert_eq!(covered, both.into_iter().flatten().collect());
}

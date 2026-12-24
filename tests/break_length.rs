//! The break after an open-ended focus grows with the work that was done.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const MINUTE_MS: i64 = 60_000;

fn focus(ended: &str, planned_min: i64, elapsed_min: i64) -> Value {
    json!({"id": ended, "timerId": ended, "phase": "focus", "status": "completed",
        "plannedDurationMs": planned_min * MINUTE_MS, "elapsedMs": elapsed_min * MINUTE_MS,
        "openEnded": true, "completedAt": ended})
}

fn request(phase: &str, history: &[Value]) -> Value {
    json!({"breakPhase": phase, "history": history, "durationsMs": {
        "focus": 25 * MINUTE_MS, "short_break": 5 * MINUTE_MS, "long_break": 15 * MINUTE_MS}})
}

fn call(input: &Value) -> Result<Value, String> {
    dispatch_json("timer.breakLength.v1", &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

fn minutes(phase: &str, history: &[Value]) -> f64 {
    let output = call(&request(phase, history)).unwrap();
    assert_eq!(output["schemaVersion"], 1);
    output["durationMs"].as_i64().unwrap() as f64 / MINUTE_MS as f64
}

#[test]
fn the_break_grows_with_the_focus_up_to_the_longer_setting() {
    for (elapsed, expected) in [
        (10, 5.0),
        (25, 5.0),
        (27, 5.0),
        (28, 6.0),
        (35, 7.0),
        (50, 10.0),
        (75, 15.0),
        (240, 15.0),
    ] {
        let history = [focus("2026-07-15T10:00:00Z", 25, elapsed)];
        assert_eq!(minutes("short_break", &history), expected, "{elapsed}");
        assert_eq!(minutes("long_break", &history), 15.0, "{elapsed}");
    }
    assert_eq!(minutes("short_break", &[]), 5.0);
}

#[test]
fn the_longer_setting_caps_a_long_break_that_is_shorter() {
    let mut input = request("long_break", &[focus("2026-07-15T10:00:00Z", 25, 100)]);
    input["durationsMs"]["short_break"] = json!(20 * MINUTE_MS);
    input["durationsMs"]["long_break"] = json!(10 * MINUTE_MS);
    assert_eq!(call(&input).unwrap()["durationMs"], 20 * MINUTE_MS);
}

#[test]
fn only_the_newest_focus_that_had_no_break_counts() {
    let long = focus("2026-07-15T10:00:00Z", 25, 50);
    let plain = focus("2026-07-15T11:00:00Z", 25, 25);
    let ended = |phase: &str, status: &str, key: &str, at: &str| {
        let mut row = json!({"id": phase, "timerId": phase, "phase": phase, "status": status,
            "plannedDurationMs": 25 * MINUTE_MS, "elapsedMs": 1_000});
        row[key] = json!(at);
        row
    };
    let later = "2026-07-15T10:30:00Z";
    let rest = ended("short_break", "completed", "completedAt", later);
    let skipped = ended("short_break", "cancelled", "endedAt", later);
    let cancelled = ended("focus", "cancelled", "endedAt", later);
    let same_time = ended(
        "short_break",
        "completed",
        "completedAt",
        "2026-07-15T10:00:00Z",
    );
    for (rows, expected) in [
        (vec![long.clone(), cancelled], 10.0),
        (vec![plain.clone(), long.clone()], 5.0),
        (vec![rest, long.clone()], 5.0),
        (vec![long.clone(), skipped], 5.0),
        (vec![long, same_time], 5.0),
    ] {
        assert_eq!(minutes("short_break", &rows), expected, "{rows:?}");
    }
}

#[test]
fn equal_end_times_do_not_depend_on_the_order_of_the_rows() {
    let at = "2026-07-15T10:00:00Z";
    let mut long = focus(at, 25, 50);
    (long["id"], long["timerId"]) = (json!("a"), json!("a"));
    let mut plain = focus(at, 25, 25);
    (plain["id"], plain["timerId"]) = (json!("b"), json!("b"));
    let rows = [long, plain];
    let reversed = [rows[1].clone(), rows[0].clone()];
    assert_eq!(
        minutes("short_break", &rows),
        minutes("short_break", &reversed)
    );
}

#[test]
fn a_cancelled_break_counts_when_it_ended() {
    let long = focus("2026-07-15T10:00:00Z", 25, 50);
    let earlier = json!({"id": "rest", "timerId": "rest", "phase": "short_break",
        "status": "cancelled", "plannedDurationMs": 5 * MINUTE_MS, "elapsedMs": MINUTE_MS,
        "endedAt": "2026-07-15T09:00:00Z", "completedAt": "2026-07-15T11:00:00Z"});
    assert_eq!(minutes("short_break", &[long, earlier]), 10.0);
}

#[test]
fn invalid_requests_are_rejected() {
    let valid = request("short_break", &[]);
    for (key, value) in [
        ("breakPhase", json!("focus")),
        ("breakPhase", json!(null)),
        ("durationsMs", json!({"focus": 1_500_000})),
        (
            "durationsMs",
            json!({"focus": 1_500_000, "short_break": 0, "long_break": 900_000}),
        ),
        ("history", json!([{"id": "row"}])),
        ("history", json!({})),
        ("extra", json!(1)),
    ] {
        let mut input = valid.clone();
        input[key] = value.clone();
        assert!(call(&input).is_err(), "{key}: {value}");
    }
    for key in ["breakPhase", "durationsMs", "history"] {
        let mut input = valid.clone();
        input.as_object_mut().unwrap().remove(key);
        assert!(call(&input).is_err(), "missing {key}");
    }
    let duplicate = r#"{"breakPhase":"short_break","breakPhase":"long_break","history":[],
        "durationsMs":{"focus":1500000,"short_break":300000,"long_break":900000}}"#;
    assert!(dispatch_json("timer.breakLength.v1", duplicate).is_err());
}

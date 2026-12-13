//! R56-C01: `projection.checkpoint.v1` and `projection.checkpointDelta.v1`
//! validate `now`, `base.canonicalTimer`, `base.history`/`base.relevantHistory`,
//! and timer/history overlap with the same fail-closed invariants as
//! `projection.apply.v2`, even when pending commands and taskOperations are empty.

use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const VALID_NOW: &str = "2026-07-25T10:15:00Z";

fn valid_timer() -> Value {
    json!({
        "id": "timer-1",
        "phase": "focus",
        "status": "running",
        "plannedDurationMs": 1_500_000,
        "elapsedAtAnchorMs": 0,
        "anchorAt": "2026-07-25T10:00:00Z",
        "lastIntent": {
            "type": "start",
            "commandId": "cmd-start-1",
            "occurredAt": "2026-07-25T10:00:00Z"
        }
    })
}

fn valid_history_row(id: &str, timer_id: &str) -> Value {
    json!({
        "id": id,
        "timerId": timer_id,
        "commandId": "cmd-fin-0",
        "phase": "focus",
        "status": "completed",
        "plannedDurationMs": 1_500_000,
        "completedAt": "2026-07-25T09:00:00Z",
        "endedAt": "2026-07-25T09:00:00Z",
        "elapsedMs": 1_500_000
    })
}

fn base(canonical_timer: Value, history: Vec<Value>) -> Value {
    json!({
        "canonicalTimer": canonical_timer,
        "history": history,
        "tasks": [],
        "durationsMs": {
            "focus": 1_500_000,
            "short_break": 300_000,
            "long_break": 900_000
        },
        "autoStartBreaks": false,
        "selectedTaskId": null
    })
}

fn empty_pending() -> Value {
    json!({
        "commands": [],
        "taskOperations": [],
        "durationOperations": [],
        "autoStartOperations": [],
        "selectedTaskOperations": []
    })
}

fn settings_only_pending() -> Value {
    json!({
        "commands": [],
        "taskOperations": [],
        "durationOperations": [{
            "id": "dur-1",
            "deviceId": "dev-1",
            "phase": "focus",
            "durationMs": 1_800_000,
            "occurredAt": "2026-07-25T10:05:00Z",
            "hlcWallMs": 1_785_000_300_000_i64,
            "hlcCounter": 0
        }],
        "autoStartOperations": [{
            "id": "auto-1",
            "deviceId": "dev-1",
            "enabled": true,
            "occurredAt": "2026-07-25T10:05:00Z",
            "hlcWallMs": 1_785_000_300_000_i64,
            "hlcCounter": 1
        }],
        "selectedTaskOperations": [{
            "id": "sel-1",
            "deviceId": "dev-1",
            "taskId": null,
            "occurredAt": "2026-07-25T10:05:00Z",
            "hlcWallMs": 1_785_000_300_000_i64,
            "hlcCounter": 2
        }]
    })
}

fn command_pending() -> Value {
    json!({
        "commands": [{
            "id": "cmd-1",
            "type": "start",
            "timerId": "timer-2",
            "phase": "focus",
            "plannedDurationMs": 1_500_000,
            "observedElapsedMs": 0,
            "occurredAt": "2026-07-25T10:05:00Z",
            "deviceId": "dev-1",
            "deviceSequence": 1,
            "hlcWallMs": 1_785_000_300_000_i64,
            "hlcCounter": 0
        }],
        "taskOperations": [],
        "durationOperations": [],
        "autoStartOperations": [],
        "selectedTaskOperations": []
    })
}

fn full_request(base: &Value, pending: &Value, now: &str) -> String {
    json!({ "base": base, "pending": pending, "now": now }).to_string()
}

fn delta_request(base: &Value, pending: &Value, now: &str) -> String {
    let mut delta_base = base.clone();
    let history = delta_base
        .as_object_mut()
        .unwrap()
        .remove("history")
        .unwrap();
    delta_base["relevantHistory"] = history;
    json!({ "base": delta_base, "pending": pending, "now": now }).to_string()
}

fn assert_same_error(label: &str, base: &Value, pending: &Value, now: &str) {
    let full = full_request(base, pending, now);
    let delta = delta_request(base, pending, now);
    let expected = dispatch_json("projection.apply.v2", &full)
        .unwrap_err()
        .to_string();
    let apply_delta_err = dispatch_json("projection.applyDelta.v1", &delta)
        .unwrap_err()
        .to_string();
    let checkpoint_err = dispatch_json("projection.checkpoint.v1", &full)
        .unwrap_err()
        .to_string();
    let checkpoint_delta_err = dispatch_json("projection.checkpointDelta.v1", &delta)
        .unwrap_err()
        .to_string();
    assert_eq!(apply_delta_err, expected, "{label}: applyDelta");
    assert_eq!(checkpoint_err, expected, "{label}: checkpoint");
    assert_eq!(checkpoint_delta_err, expected, "{label}: checkpointDelta");
}

fn patch(mut value: Value, overrides: Value) -> Value {
    for (key, field) in overrides.as_object().unwrap() {
        if field.is_null() {
            value.as_object_mut().unwrap().remove(key);
        } else {
            value[key] = field.clone();
        }
    }
    value
}

#[test]
fn checkpoint_operations_reject_invalid_now_across_queue_shapes() {
    let valid_base = base(valid_timer(), vec![valid_history_row("h-0", "h-0")]);
    let queues = [
        ("empty", empty_pending()),
        ("settings-only", settings_only_pending()),
        ("with-command", command_pending()),
    ];
    for bad_now in ["NOT-A-DATE", "", "9999-12-31T23:59:59-00:01"] {
        for (queue_name, pending) in &queues {
            assert_same_error(
                &format!("now={bad_now:?} queue={queue_name}"),
                &valid_base,
                pending,
                bad_now,
            );
        }
    }
}

#[test]
fn checkpoint_operations_reject_corrupt_base_canonical_timer() {
    let corrupt_timers = [
        ("empty id", patch(valid_timer(), json!({"id": ""}))),
        ("bad phase", patch(valid_timer(), json!({"phase": "nap"}))),
        (
            "bad status",
            patch(valid_timer(), json!({"status": "bogus"})),
        ),
        (
            "bad duration",
            patch(valid_timer(), json!({"plannedDurationMs": 1})),
        ),
        (
            "elapsed > plan",
            patch(valid_timer(), json!({"elapsedAtAnchorMs": 1_500_001})),
        ),
        (
            "bad anchorAt",
            patch(valid_timer(), json!({"anchorAt": "NOT-A-DATE"})),
        ),
        (
            "bad lastIntent time",
            patch(
                valid_timer(),
                json!({"lastIntent": {
                    "type": "start",
                    "commandId": "cmd-1",
                    "occurredAt": "NOT-A-DATE"
                }}),
            ),
        ),
    ];
    let queues = [
        ("empty", empty_pending()),
        ("settings-only", settings_only_pending()),
    ];
    for (case, timer) in corrupt_timers {
        let bad_base = base(timer, vec![]);
        for (queue_name, pending) in &queues {
            assert_same_error(
                &format!("timer={case} queue={queue_name}"),
                &bad_base,
                pending,
                VALID_NOW,
            );
        }
    }
}

#[test]
fn checkpoint_operations_reject_corrupt_base_history() {
    let row = || valid_history_row("h-1", "t-1");
    let corrupt_histories = [
        ("empty id", vec![patch(row(), json!({"id": ""}))]),
        ("empty timerId", vec![patch(row(), json!({"timerId": ""}))]),
        ("duplicate id", vec![row(), valid_history_row("h-1", "t-2")]),
        (
            "duplicate timerId",
            vec![row(), valid_history_row("h-2", "t-1")],
        ),
        (
            "bad status",
            vec![patch(row(), json!({"status": "running"}))],
        ),
        ("bad phase", vec![patch(row(), json!({"phase": "nap"}))]),
        (
            "bad duration",
            vec![patch(row(), json!({"plannedDurationMs": 1}))],
        ),
        (
            "elapsed > plan",
            vec![patch(row(), json!({"elapsedMs": 1_500_001}))],
        ),
        (
            "completed missing completedAt",
            vec![patch(row(), json!({"completedAt": null}))],
        ),
        (
            "cancelled missing endedAt",
            vec![patch(
                row(),
                json!({"status": "cancelled", "completedAt": null, "endedAt": null}),
            )],
        ),
        (
            "bad endedAt",
            vec![patch(row(), json!({"endedAt": "NOT-A-DATE"}))],
        ),
    ];
    let queues = [
        ("empty", empty_pending()),
        ("settings-only", settings_only_pending()),
    ];
    for (case, history) in corrupt_histories {
        let bad_base = base(Value::Null, history);
        for (queue_name, pending) in &queues {
            assert_same_error(
                &format!("history={case} queue={queue_name}"),
                &bad_base,
                pending,
                VALID_NOW,
            );
        }
    }
}

#[test]
fn checkpoint_operations_reject_illegal_timer_history_overlap() {
    let cancelled_timer = json!({
        "id": "timer-1",
        "phase": "focus",
        "status": "cancelled",
        "plannedDurationMs": 1_500_000,
        "elapsedAtAnchorMs": 10_000,
        "anchorAt": "2026-07-25T10:00:00Z",
        "lastIntent": {
            "type": "cancel",
            "commandId": "cmd-cancel-1",
            "occurredAt": "2026-07-25T10:00:00Z"
        }
    });
    let cancelled_row = json!({
        "id": "timer-1",
        "timerId": "timer-1",
        "commandId": "cmd-cancel-1",
        "phase": "focus",
        "status": "cancelled",
        "plannedDurationMs": 1_500_000,
        "endedAt": "2026-07-25T10:00:00Z",
        "elapsedMs": 10_000
    });
    let bad_device_timer = patch(
        cancelled_timer.clone(),
        json!({"lastIntent": {
            "type": "cancel",
            "commandId": "cmd-cancel-1",
            "occurredAt": "2026-07-25T10:00:00Z",
            "deviceId": ""
        }}),
    );
    let cases = [
        (
            "running timer overlaps timerId",
            valid_timer(),
            vec![valid_history_row("h-1", "timer-1")],
        ),
        (
            "paused timer overlaps history id",
            patch(valid_timer(), json!({"status": "paused"})),
            vec![valid_history_row("timer-1", "other-timer")],
        ),
        (
            "terminal pair mismatched elapsed",
            cancelled_timer,
            vec![patch(cancelled_row.clone(), json!({"elapsedMs": 9_999}))],
        ),
        (
            "overlapping pair invalid native deviceId",
            bad_device_timer,
            vec![cancelled_row],
        ),
    ];
    let queues = [
        ("empty", empty_pending()),
        ("settings-only", settings_only_pending()),
    ];
    for (case, timer, history) in cases {
        let bad_base = base(timer, history);
        for (queue_name, pending) in &queues {
            assert_same_error(
                &format!("overlap={case} queue={queue_name}"),
                &bad_base,
                pending,
                VALID_NOW,
            );
        }
    }
}

#[test]
fn checkpoint_operations_accept_valid_inputs_and_valid_terminal_pair() {
    let valid_base = base(valid_timer(), vec![valid_history_row("h-0", "h-0")]);
    let terminal_timer = json!({
        "id": "timer-1",
        "phase": "focus",
        "status": "cancelled",
        "plannedDurationMs": 1_500_000,
        "elapsedAtAnchorMs": 10_000,
        "anchorAt": "2026-07-25T10:00:00Z",
        "lastIntent": {
            "type": "cancel",
            "commandId": "cmd-cancel-1",
            "occurredAt": "2026-07-25T10:00:00Z"
        }
    });
    let terminal_row = json!({
        "id": "timer-1",
        "timerId": "timer-1",
        "commandId": "cmd-cancel-1",
        "phase": "focus",
        "status": "cancelled",
        "plannedDurationMs": 1_500_000,
        "endedAt": "2026-07-25T10:00:00Z"
    });
    let terminal_base = base(terminal_timer, vec![terminal_row]);
    for test_base in [&valid_base, &terminal_base] {
        for pending in [empty_pending(), settings_only_pending()] {
            let full = full_request(test_base, &pending, VALID_NOW);
            let delta = delta_request(test_base, &pending, VALID_NOW);
            dispatch_json("projection.apply.v2", &full).unwrap();
            let cp: Value =
                serde_json::from_str(&dispatch_json("projection.checkpoint.v1", &full).unwrap())
                    .unwrap();
            let cp_delta: Value = serde_json::from_str(
                &dispatch_json("projection.checkpointDelta.v1", &delta).unwrap(),
            )
            .unwrap();
            assert_eq!(cp["folded"], cp_delta["folded"]);
            assert_eq!(
                cp["checkpoint"]["canonicalTimer"],
                test_base["canonicalTimer"]
            );
            assert_eq!(cp_delta["historyDelta"], test_base["history"]);
        }
    }
}

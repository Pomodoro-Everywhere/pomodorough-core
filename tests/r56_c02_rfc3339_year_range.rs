//! R56-C02: enforce RFC 3339 four-digit UTC year bounds (0000..=9999) across
//! sync reducers, projection apply, history carry, and reconciliation.

use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const OVERFLOW_UTC: &str = "9999-12-31T23:59:59-01:00";
const UNDERFLOW_UTC: &str = "0000-01-01T00:00:00+01:00";
const OUT_OF_RANGE: [&str; 2] = [OVERFLOW_UTC, UNDERFLOW_UTC];
const VALID_BOUNDARIES: [&str; 4] = [
    "0000-01-01T00:00:00Z",
    "9999-12-31T23:59:59Z",
    "0000-01-01T01:00:00+01:00",
    "9999-12-31T22:59:59-01:00",
];
const SERVER_WALL_MS: i64 = 1_784_548_800_000;

type PayloadBuilder = fn(&str) -> Value;

fn call(operation: &str, input: &Value) -> Result<Value, String> {
    dispatch_json(operation, &input.to_string())
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .map_err(|error| error.to_string())
}

fn canonical_task_id(title: &str) -> String {
    call("task.identity.v1", &json!({ "title": title })).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn clock(id: &str, occurred_at: &str) -> Value {
    json!({
        "id": id,
        "deviceId": "device-a",
        "occurredAt": occurred_at,
        "hlcWallMs": 1_000,
        "hlcCounter": 0
    })
}

fn task_upsert(occurred_at: &str) -> Value {
    let mut op = clock("op-task-upsert", occurred_at);
    op["taskId"] = json!(canonical_task_id("Focus"));
    op["type"] = json!("upsert");
    op["title"] = json!("Focus");
    op
}

fn task_delete(occurred_at: &str) -> Value {
    let mut op = clock("op-task-delete", occurred_at);
    op["taskId"] = json!(canonical_task_id("Focus"));
    op["type"] = json!("delete");
    op["title"] = json!("");
    op
}

fn duration_op(occurred_at: &str) -> Value {
    let mut op = clock("op-duration", occurred_at);
    op["phase"] = json!("focus");
    op["durationMs"] = json!(1_800_000);
    op
}

fn auto_start_op(occurred_at: &str) -> Value {
    let mut op = clock("op-auto-start", occurred_at);
    op["enabled"] = json!(true);
    op
}

fn selected_task_op(occurred_at: &str) -> Value {
    let mut op = clock("op-selected-task", occurred_at);
    op["taskId"] = Value::Null;
    op
}

fn empty_queues() -> Value {
    json!({
        "commands": [],
        "taskOperations": [],
        "durationOperations": [],
        "autoStartOperations": [],
        "selectedTaskOperations": []
    })
}

fn projection_input(field: &str, operation: Value) -> Value {
    let mut pending = empty_queues();
    pending[field] = json!([operation]);
    json!({
        "base": {
            "canonicalTimer": null,
            "history": [],
            "tasks": [],
            "durationsMs": {
                "focus": 1_500_000,
                "short_break": 300_000,
                "long_break": 900_000
            },
            "autoStartBreaks": false,
            "selectedTaskId": null
        },
        "pending": pending,
        "now": "2026-07-20T12:00:00Z"
    })
}

fn canonical_response(server_time: &str, server_hlc_wall_ms: i64) -> Value {
    json!({
        "acknowledgements": [],
        "taskAcknowledgements": [],
        "durationAcknowledgements": [],
        "autoStartAcknowledgements": [],
        "selectedTaskAcknowledgements": [],
        "revision": 1,
        "canonicalTimer": null,
        "history": [],
        "tasks": [],
        "durationsMs": {
            "focus": 1_500_000,
            "short_break": 300_000,
            "long_break": 900_000
        },
        "autoStartBreaks": false,
        "selectedTaskId": null,
        "serverTime": server_time,
        "serverHlcWallMs": server_hlc_wall_ms,
        "serverHlcCounter": 0
    })
}

#[test]
fn standalone_reducers_enforce_rfc3339_year_bounds() {
    let cases: [(&str, PayloadBuilder); 5] = [
        (
            "task.reduce.v1",
            |at| json!({"operations": [task_upsert(at)]}),
        ),
        (
            "task.reduce.v1",
            |at| json!({"operations": [task_delete(at)]}),
        ),
        (
            "duration.reduce.v1",
            |at| json!({"operations": [duration_op(at)]}),
        ),
        (
            "autoStart.reduce.v1",
            |at| json!({"operations": [auto_start_op(at)]}),
        ),
        (
            "selectedTask.reduce.v1",
            |at| json!({"operations": [selected_task_op(at)], "activeTaskIds": []}),
        ),
    ];
    for (reducer, build) in cases {
        for stamp in OUT_OF_RANGE {
            let error = call(reducer, &build(stamp)).unwrap_err();
            assert_eq!(
                error,
                format!("invalid RFC 3339 timestamp: {stamp}"),
                "{reducer}"
            );
        }
        for stamp in VALID_BOUNDARIES {
            call(reducer, &build(stamp))
                .unwrap_or_else(|err| panic!("{reducer} rejected valid boundary {stamp}: {err}"));
        }
    }
}

#[test]
fn projection_apply_v2_enforces_rfc3339_year_bounds_for_all_operation_queues() {
    let cases: [(&str, PayloadBuilder); 5] = [
        ("taskOperations", task_upsert),
        ("taskOperations", task_delete),
        ("durationOperations", duration_op),
        ("autoStartOperations", auto_start_op),
        ("selectedTaskOperations", selected_task_op),
    ];
    for (field, build) in cases {
        for stamp in OUT_OF_RANGE {
            let error = call(
                "projection.apply.v2",
                &projection_input(field, build(stamp)),
            )
            .unwrap_err();
            assert_eq!(
                error, "invalid shared-core input: invalid operation clock",
                "{field} {stamp}"
            );
        }
        for stamp in VALID_BOUNDARIES {
            call(
                "projection.apply.v2",
                &projection_input(field, build(stamp)),
            )
            .unwrap_or_else(|err| {
                panic!("projection.apply.v2 {field} rejected valid boundary {stamp}: {err}")
            });
        }
    }
}

#[test]
fn task_carry_history_enforces_rfc3339_year_bounds_for_non_rename_ops() {
    let build = |at: &str| {
        json!({
            "canonicalTimer": null,
            "history": [],
            "sessions": [],
            "taskOperations": [task_delete(at)]
        })
    };
    for stamp in OUT_OF_RANGE {
        let error = call("task.carryHistory.v1", &build(stamp)).unwrap_err();
        assert_eq!(error, "invalid shared-core input: invalid operation clock");
    }
    for stamp in VALID_BOUNDARIES {
        call("task.carryHistory.v1", &build(stamp)).unwrap_or_else(|err| {
            panic!("task.carryHistory.v1 rejected valid boundary {stamp}: {err}")
        });
    }
}

#[test]
fn reconcile_rejects_out_of_range_server_time_and_queue_occurrences() {
    let response_cases = [
        (OVERFLOW_UTC, 253_402_304_399_000_i64),
        (UNDERFLOW_UTC, 1_000_i64),
    ];
    for (server_time, wall_ms) in response_cases {
        let input = json!({
            "local": empty_queues(),
            "sent": empty_queues(),
            "response": canonical_response(server_time, wall_ms)
        });
        let error = call("reconcile.rebase.v1", &input).unwrap_err();
        assert_eq!(error, format!("invalid RFC 3339 timestamp: {server_time}"));
    }

    let queue_cases: [(&str, PayloadBuilder); 4] = [
        ("taskOperations", task_delete),
        ("durationOperations", duration_op),
        ("autoStartOperations", auto_start_op),
        ("selectedTaskOperations", selected_task_op),
    ];
    for (field, build) in queue_cases {
        for stamp in OUT_OF_RANGE {
            let mut local = empty_queues();
            local[field] = json!([build(stamp)]);
            let input = json!({
                "local": local,
                "sent": empty_queues(),
                "response": canonical_response("2026-07-20T12:00:10Z", SERVER_WALL_MS + 10_000)
            });
            let error = call("reconcile.rebase.v1", &input).unwrap_err();
            assert_eq!(
                error,
                format!("invalid RFC 3339 timestamp: {stamp}"),
                "{field}"
            );
        }
    }
}

#[test]
fn reconcile_rejects_rebased_occurrence_overflowing_year_9999() {
    let mut local = empty_queues();
    local["autoStartOperations"] = json!([auto_start_op("2026-07-20T12:00:01Z")]);
    // 9999-12-31T23:59:59Z is 253_402_300_799_000 ms; +1000 ms enters year 10000.
    let input = json!({
        "local": local,
        "sent": empty_queues(),
        "response": canonical_response("9999-12-31T23:59:59Z", 253_402_300_800_000)
    });
    let error = call("reconcile.rebase.v1", &input).unwrap_err();
    assert_eq!(
        error,
        "invalid shared-core input: invalid rebased operation time"
    );
}

#[test]
fn reconcile_rejects_out_of_range_generated_break_dependency_bounds() {
    let start = json!({
        "id": "cmd-finish",
        "deviceId": "device-a",
        "deviceSequence": 1,
        "timerId": "timer-1",
        "type": "finish",
        "phase": "focus",
        "plannedDurationMs": 60_000,
        "occurredAt": "2026-07-20T12:00:00Z",
        "hlcWallMs": SERVER_WALL_MS,
        "hlcCounter": 0,
        "observedElapsedMs": 60_000
    });
    let break_start = json!({
        "id": "cmd-break",
        "deviceId": "device-a",
        "deviceSequence": 2,
        "timerId": "timer-2",
        "type": "start",
        "phase": "short_break",
        "plannedDurationMs": 300_000,
        "occurredAt": "2026-07-20T12:00:01Z",
        "hlcWallMs": SERVER_WALL_MS + 1_000,
        "hlcCounter": 0,
        "observedElapsedMs": 0
    });
    for (day_start, day_end, bad) in [
        (UNDERFLOW_UTC, "0000-01-01T12:00:00Z", UNDERFLOW_UTC),
        ("9999-12-31T12:00:00Z", OVERFLOW_UTC, OVERFLOW_UTC),
    ] {
        let mut local = empty_queues();
        local["commands"] = json!([start, break_start]);
        let input = json!({
            "local": local,
            "sent": empty_queues(),
            "response": canonical_response("2026-07-20T12:00:10Z", SERVER_WALL_MS + 10_000),
            "timerDependencies": [{
                "operationId": "cmd-break",
                "dependsOnOperationId": "cmd-finish",
                "generatedBreak": true,
                "sourceDayStart": day_start,
                "sourceDayEnd": day_end
            }]
        });
        let error = call("reconcile.rebase.v1", &input).unwrap_err();
        assert_eq!(error, format!("invalid RFC 3339 timestamp: {bad}"));
    }
}

#[test]
fn reconcile_accepts_valid_rfc3339_year_boundaries() {
    let input = json!({
        "local": empty_queues(),
        "sent": empty_queues(),
        "response": canonical_response("9999-12-31T23:59:59Z", 253_402_300_799_000)
    });
    call("reconcile.rebase.v1", &input).unwrap();

    for stamp in VALID_BOUNDARIES {
        let mut local = empty_queues();
        local["taskOperations"] = json!([task_delete(stamp)]);
        let input = json!({
            "local": local,
            "sent": empty_queues(),
            "response": canonical_response("2026-07-20T12:00:10Z", SERVER_WALL_MS + 10_000)
        });
        call("reconcile.rebase.v1", &input)
            .unwrap_or_else(|err| panic!("reconcile rejected valid boundary {stamp}: {err}"));
    }
}

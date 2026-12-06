use std::collections::BTreeSet;

use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

fn sample_history(count: usize) -> Vec<Value> {
    (0..count)
        .map(|i| {
            let minute = i % 60;
            let hour = (i / 60) % 24;
            let day = 1 + (i / 1440);
            let ended = format!("2026-07-{day:02}T{hour:02}:{minute:02}:00Z");
            json!({
                "id": format!("hist-{i:04}"),
                "timerId": format!("hist-{i:04}"),
                "commandId": format!("cmd-fin-{i:04}"),
                "phase": "focus",
                "status": "completed",
                "plannedDurationMs": 1_500_000,
                "completedAt": ended,
                "endedAt": ended,
                "elapsedMs": 1_500_000,
            })
        })
        .collect()
}

fn default_base(canonical_timer: Value, history: Vec<Value>, tasks: Vec<Value>) -> Value {
    json!({
        "canonicalTimer": canonical_timer,
        "history": history,
        "tasks": tasks,
        "durationsMs": { "focus": 1_500_000, "short_break": 300_000, "long_break": 900_000 },
        "autoStartBreaks": false,
        "selectedTaskId": null,
    })
}

fn relevant_keys(base: &Value, pending: &Value) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if let Some(id) = base["canonicalTimer"]["id"].as_str() {
        keys.insert(id.to_owned());
    }
    if let Some(commands) = pending["commands"].as_array() {
        for cmd in commands {
            if let Some(id) = cmd["timerId"].as_str() {
                keys.insert(id.to_owned());
            }
        }
    }
    keys
}

fn partition_history(history: &[Value], keys: &BTreeSet<String>) -> (Vec<Value>, Vec<Value>) {
    let mut relevant = Vec::new();
    let mut untouched = Vec::new();
    for item in history {
        let tid = item["timerId"].as_str().unwrap_or("");
        let hid = item["id"].as_str().unwrap_or("");
        if keys.contains(tid) || keys.contains(hid) {
            relevant.push(item.clone());
        } else {
            untouched.push(item.clone());
        }
    }
    (relevant, untouched)
}

fn merge_history(mut untouched: Vec<Value>, delta: &[Value]) -> Vec<Value> {
    untouched.extend(delta.iter().cloned());
    untouched.sort_by(|left, right| {
        let left_end = left["endedAt"].as_str().unwrap_or("");
        let right_end = right["endedAt"].as_str().unwrap_or("");
        let left_tid = left["timerId"].as_str().unwrap_or("");
        let right_tid = right["timerId"].as_str().unwrap_or("");
        right_end
            .cmp(left_end)
            .then_with(|| left_tid.cmp(right_tid))
    });
    untouched
}

fn delta_input(base: &Value, relevant: Vec<Value>, pending: &Value, now: &str) -> Value {
    json!({
        "base": {
            "canonicalTimer": base["canonicalTimer"],
            "relevantHistory": relevant,
            "tasks": base["tasks"],
            "durationsMs": base["durationsMs"],
            "autoStartBreaks": base["autoStartBreaks"],
            "selectedTaskId": base["selectedTaskId"],
        },
        "pending": pending,
        "now": now,
    })
}

fn assert_apply_parity(base: Value, pending: Value, now: &str) -> Value {
    let full_req = json!({ "base": base, "pending": pending, "now": now });
    let full: Value =
        serde_json::from_str(&dispatch_json("projection.apply.v2", &full_req.to_string()).unwrap())
            .unwrap();
    let keys = relevant_keys(&full_req["base"], &full_req["pending"]);
    let (relevant, untouched) =
        partition_history(full_req["base"]["history"].as_array().unwrap(), &keys);
    let d_req = delta_input(&full_req["base"], relevant, &full_req["pending"], now);
    let mut delta: Value = serde_json::from_str(
        &dispatch_json("projection.applyDelta.v1", &d_req.to_string()).unwrap(),
    )
    .unwrap();
    let history_delta = delta
        .as_object_mut()
        .unwrap()
        .remove("historyDelta")
        .unwrap();
    let merged = merge_history(untouched, history_delta.as_array().unwrap());
    delta
        .as_object_mut()
        .unwrap()
        .insert("history".into(), Value::Array(merged));
    assert_eq!(delta, full);
    full
}

fn assert_checkpoint_parity(base: Value, pending: Value, now: &str) -> Value {
    let full_req = json!({ "base": base, "pending": pending, "now": now });
    let full: Value = serde_json::from_str(
        &dispatch_json("projection.checkpoint.v1", &full_req.to_string()).unwrap(),
    )
    .unwrap();
    let keys = relevant_keys(&full_req["base"], &full_req["pending"]);
    let (relevant, untouched) =
        partition_history(full_req["base"]["history"].as_array().unwrap(), &keys);
    let d_req = delta_input(&full_req["base"], relevant, &full_req["pending"], now);
    let mut delta: Value = serde_json::from_str(
        &dispatch_json("projection.checkpointDelta.v1", &d_req.to_string()).unwrap(),
    )
    .unwrap();
    let history_delta = delta
        .as_object_mut()
        .unwrap()
        .remove("historyDelta")
        .unwrap();
    let merged = merge_history(untouched, history_delta.as_array().unwrap());
    delta["checkpoint"]
        .as_object_mut()
        .unwrap()
        .insert("history".into(), Value::Array(merged));
    assert_eq!(delta, full);
    full
}

fn timer_cmd(id: &str, kind: &str, timer_id: &str, wall_ms: i64, seq: i64, at: &str) -> Value {
    json!({
        "id": id,
        "type": kind,
        "timerId": timer_id,
        "phase": "focus",
        "plannedDurationMs": 1_500_000,
        "observedElapsedMs": 0,
        "occurredAt": at,
        "deviceId": "dev-1",
        "deviceSequence": seq,
        "hlcWallMs": wall_ms,
        "hlcCounter": 0,
    })
}

#[test]
fn apply_delta_matches_apply_v2_across_500_history_items() {
    let base = default_base(Value::Null, sample_history(500), vec![]);
    let pending = json!({
        "commands": [
            timer_cmd("c1", "start", "t-live", 1_785_000_000_000, 1, "2026-07-25T10:00:00Z"),
            timer_cmd("c2", "finish", "t-live", 1_785_000_600_000, 2, "2026-07-25T10:10:00Z"),
            timer_cmd("c3", "clear", "t-live", 1_785_000_601_000, 3, "2026-07-25T10:10:01Z"),
            timer_cmd("c4", "start", "t-next", 1_785_000_602_000, 4, "2026-07-25T10:10:02Z"),
        ],
        "taskOperations": [],
        "durationOperations": [],
        "autoStartOperations": [],
        "selectedTaskOperations": [],
    });
    let out = assert_apply_parity(base, pending, "2026-07-25T10:11:00Z");
    assert_eq!(out["history"].as_array().unwrap().len(), 501);
    assert_eq!(out["canonicalTimer"]["id"], "t-next");
}

#[test]
fn apply_delta_rejects_legacy_history_id_collision_identically() {
    let mut history = sample_history(50);
    history.push(json!({
        "id": "legacy-collision-id",
        "timerId": "legacy-original-timer",
        "commandId": "cmd-legacy",
        "phase": "focus",
        "status": "completed",
        "plannedDurationMs": 1_500_000,
        "completedAt": "2026-07-20T09:00:00Z",
        "endedAt": "2026-07-20T09:00:00Z",
        "elapsedMs": 1_500_000,
    }));
    let base = default_base(Value::Null, history, vec![]);
    let pending = json!({
        "commands": [
            timer_cmd("c1", "start", "legacy-collision-id", 1_785_000_000_000, 1, "2026-07-25T10:00:00Z"),
        ],
        "taskOperations": [],
        "durationOperations": [],
        "autoStartOperations": [],
        "selectedTaskOperations": [],
    });
    let out = assert_apply_parity(base, pending, "2026-07-25T10:01:00Z");
    assert_eq!(out["timerOutcomes"]["c1"]["outcome"], "rejected");
}

#[test]
fn checkpoint_delta_matches_checkpoint_v1_across_500_history_items() {
    let base = default_base(Value::Null, sample_history(500), vec![]);
    let pending = json!({
        "commands": [
            timer_cmd("c1", "start", "t-1", 1_785_000_000_000, 1, "2026-07-25T10:00:00Z"),
            timer_cmd("c2", "finish", "t-1", 1_785_000_600_000, 2, "2026-07-25T10:10:00Z"),
            timer_cmd("c3", "clear", "t-1", 1_785_000_601_000, 3, "2026-07-25T10:10:01Z"),
            timer_cmd("c4", "start", "t-2", 1_785_000_602_000, 4, "2026-07-25T10:10:02Z"),
        ],
        "taskOperations": [],
        "durationOperations": [],
        "autoStartOperations": [],
        "selectedTaskOperations": [],
    });
    let out = assert_checkpoint_parity(base, pending, "2026-07-25T10:11:00Z");
    assert_eq!(out["folded"]["commands"].as_array().unwrap().len(), 4);
    assert_eq!(out["checkpoint"]["history"].as_array().unwrap().len(), 501);
}

#[test]
fn delta_operations_fail_closed_on_pending_task_rename() {
    let task_a: Value =
        serde_json::from_str(&dispatch_json("task.identity.v1", r#"{"title":"Alpha"}"#).unwrap())
            .unwrap();
    let task_b: Value =
        serde_json::from_str(&dispatch_json("task.identity.v1", r#"{"title":"Beta"}"#).unwrap())
            .unwrap();
    let req = json!({
        "base": {
            "canonicalTimer": null,
            "relevantHistory": [],
            "tasks": [{"id": task_a["id"], "title": task_a["title"]}],
            "durationsMs": { "focus": 1_500_000, "short_break": 300_000, "long_break": 900_000 },
            "autoStartBreaks": false,
            "selectedTaskId": null,
        },
        "pending": {
            "commands": [],
            "taskOperations": [{
                "id": "op-ren-1",
                "type": "rename",
                "taskId": task_a["id"],
                "title": task_b["title"],
                "occurredAt": "2026-07-25T10:00:00Z",
                "deviceId": "dev-1",
                "hlcWallMs": 1_785_000_000_000_i64,
                "hlcCounter": 0,
            }],
            "durationOperations": [],
            "autoStartOperations": [],
            "selectedTaskOperations": [],
        },
        "now": "2026-07-25T10:01:00Z",
    });
    for op in ["projection.applyDelta.v1", "projection.checkpointDelta.v1"] {
        let err = dispatch_json(op, &req.to_string()).unwrap_err().to_string();
        assert!(
            err.contains("does not accept pending task renames"),
            "{op}: {err}"
        );
    }
}

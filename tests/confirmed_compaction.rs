use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const START_MS: i64 = 1_766_728_800_000;

fn call(op: &str, input: Value) -> Value {
    let raw = dispatch_json(op, &input.to_string()).unwrap_or_else(|e| panic!("{op} failed: {e}"));
    serde_json::from_str(&raw).expect("core output is valid json")
}

/// One confirmed duration edit per sequence number.
fn confirmed_event(seq: i64) -> Value {
    json!({
        "id": format!("remote-{seq}"),
        "deviceId": "dev-remote",
        "originSeq": seq,
        "atMs": START_MS + seq * 1_000,
        "seq": seq,
        "action": { "type": "pref.duration", "phase": "focus", "durationMs": 60_000 * (1 + seq % 50) }
    })
}

fn state_with_log(last_seq: i64) -> Value {
    let synced: serde_json::Map<String, Value> = (1..=last_seq)
        .map(|seq| (format!("remote-{seq}"), confirmed_event(seq)))
        .collect();
    json!({
        "deviceId": "dev-local",
        "logEpoch": 1,
        "lastSeq": last_seq,
        "nextOriginSeq": 1,
        "maxAtMs": START_MS + last_seq * 1_000,
        "snapshot": null,
        "syncedEvents": synced,
        "pendingEvents": {},
        "rejectedEvents": [],
        "peerCursors": {}
    })
}

fn idle_response(head_seq: i64, compacted_seq: Option<i64>) -> Value {
    let mut response = json!({
        "serverTimeMs": START_MS + 1_000_000,
        "logEpoch": 1,
        "reset": false,
        "headSeq": head_seq,
        "baseSeq": head_seq,
        "hasMore": false,
        "snapshot": null,
        "acks": [],
        "events": []
    });
    if let Some(seq) = compacted_seq {
        response["compactedSeq"] = json!(seq);
    }
    response
}

fn apply(state: &Value, response: Value) -> Value {
    call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": state, "response": response }),
    )
}

fn synced_seqs(state: &Value) -> Vec<i64> {
    let mut seqs: Vec<i64> = state["syncedEvents"]
        .as_object()
        .unwrap()
        .values()
        .map(|event| event["seq"].as_i64().unwrap_or(0))
        .collect();
    seqs.sort_unstable();
    seqs
}

fn fingerprint(state: &Value) -> Value {
    let events: Vec<Value> = state["syncedEvents"]
        .as_object()
        .unwrap()
        .values()
        .cloned()
        .collect();
    call(
        "eventLog.reduce.v1",
        json!({
            "includeFingerprint": true,
            "snapshot": state["snapshot"],
            "events": events,
            "nowMs": START_MS + 2_000_000
        }),
    )["fingerprint"]
        .clone()
}

#[test]
fn folds_the_prefix_the_server_compacted_and_keeps_the_projection() {
    let state = state_with_log(12);
    let before = fingerprint(&state);
    let mut response = idle_response(12, Some(9));
    response["fingerprint"] = before.clone();
    let out = apply(&state, response);

    assert_eq!(synced_seqs(&out["state"]), vec![10, 11, 12]);
    assert_eq!(out["state"]["snapshot"]["vectorClock"]["dev-remote"], 9);
    assert_eq!(out["state"]["snapshot"]["compactedUpToSeq"], 9);
    assert_eq!(out["state"]["lastSeq"], 12);
    assert!(out["outcome"].get("fingerprintMismatch").is_none());
    assert_eq!(fingerprint(&out["state"]), before);

    let again = apply(&out["state"], idle_response(12, Some(9)));
    assert_eq!(
        again["state"], out["state"],
        "a repeated cut changes nothing"
    );
}

#[test]
fn keeps_the_full_log_without_a_cut_or_before_the_prefix_arrived() {
    let state = state_with_log(12);
    for compacted_seq in [None, Some(0), Some(13)] {
        let out = apply(&state, idle_response(12, compacted_seq));
        assert_eq!(synced_seqs(&out["state"]).len(), 12, "{compacted_seq:?}");
        assert!(out["state"]["snapshot"].is_null(), "{compacted_seq:?}");
    }
}

#[test]
fn never_folds_pending_or_unconfirmed_edits() {
    let mut state = state_with_log(12);
    let mut unconfirmed = confirmed_event(13);
    unconfirmed["deviceId"] = json!("dev-peer");
    unconfirmed["originSeq"] = json!(1);
    unconfirmed.as_object_mut().unwrap().remove("seq");
    state["syncedEvents"]["remote-13"] = unconfirmed;
    let recorded = call(
        "eventLog.engine.recordAction.v1",
        json!({
            "state": state,
            "action": { "type": "pref.autoStart", "enabled": true },
            "nowMs": START_MS + 500_000,
            "eventId": "local-1"
        }),
    );
    let out = apply(&recorded["state"], idle_response(12, Some(12)));

    assert_eq!(synced_seqs(&out["state"]), vec![0], "only the peer edit");
    assert!(out["state"]["pendingEvents"].get("local-1").is_some());
    let clock = out["state"]["snapshot"]["vectorClock"].as_object().unwrap();
    assert_eq!(clock.len(), 1);
    assert_eq!(clock["dev-remote"], 12);
}

#[test]
fn stops_folding_at_a_gap_in_a_device_sequence() {
    let mut state = state_with_log(12);
    state["syncedEvents"]
        .as_object_mut()
        .unwrap()
        .remove("remote-5");
    let out = apply(&state, idle_response(12, Some(9)));

    assert_eq!(out["state"]["snapshot"]["vectorClock"]["dev-remote"], 4);
    assert_eq!(synced_seqs(&out["state"]), vec![6, 7, 8, 9, 10, 11, 12]);
}

#[test]
fn refuses_a_cut_outside_the_safe_integer_range() {
    let state = state_with_log(1);
    for cut in [-1_i64, 9_007_199_254_740_992] {
        let mut response = idle_response(1, Some(cut));
        // A replaced log can carry any base, so the cursor does not bound the cut.
        response["reset"] = json!(true);
        response["baseSeq"] = json!(cut);
        response["events"] = json!([confirmed_event(1)]);
        let input = json!({ "state": state, "response": response });
        let error = dispatch_json("eventLog.engine.applySyncResponse.v1", &input.to_string())
            .expect_err("the cut would corrupt the saved snapshot");
        assert!(
            error.to_string().contains("invalid compactedSeq"),
            "{error}"
        );
    }
}

#[test]
fn drops_repeated_rows_that_the_local_snapshot_covers() {
    let state = state_with_log(12);
    let folded = apply(&state, idle_response(12, Some(9)));
    let mut repeated = idle_response(12, Some(9));
    repeated["events"] = (1..=12).map(confirmed_event).collect();
    let out = apply(&folded["state"], repeated);

    assert_eq!(out["state"], folded["state"]);
}

/// A valid snapshot whose clock entries fill it to exactly `size` bytes.
fn snapshot_of_size(size: usize) -> Value {
    let mut base = call(
        "eventLog.compact.v1",
        json!({ "snapshot": null, "events": [], "compactedUpToSeq": 0, "nowMs": START_MS }),
    )["snapshot"]
        .take();
    let entries = (size - base.to_string().len() - 1_200) / 133;
    let mut clock: serde_json::Map<String, Value> = (0..entries)
        .map(|index| (format!("{index:0128}"), json!(1)))
        .collect();
    clock.insert("dev-remote".into(), json!(1));
    base["vectorClock"] = Value::Object(clock.clone());
    while size - base.to_string().len() > 0 {
        let rest = size - base.to_string().len();
        // Leave room for one more entry, because an entry needs at least seven bytes.
        let length = if rest > 134 + 7 { 100 } else { rest - 5 };
        let name = format!("p{:0width$}", clock.len(), width = length - 1);
        clock.insert(name, json!(1));
        base["vectorClock"] = Value::Object(clock.clone());
    }
    assert_eq!(base.to_string().len(), size);
    base
}

#[test]
fn keeps_the_log_after_one_attempt_when_the_prefix_exceeds_the_size_budget() {
    let mut state = state_with_log(40);
    state["syncedEvents"]
        .as_object_mut()
        .unwrap()
        .remove("remote-1");
    // The large edits sort after a small one, so a shorter prefix would still fit.
    for number in 1..=6 {
        let title = format!("{number}{}", "x".repeat(199));
        let task = call("task.identity.v1", json!({ "title": title }));
        let id = format!("z-large-{number}");
        state["syncedEvents"][&id] = json!({
            "id": id, "deviceId": id, "originSeq": 1, "seq": 40 + number,
            "atMs": START_MS + 41_000,
            "action": { "type": "task.upsert", "taskId": task["id"], "title": title }
        });
    }
    state["lastSeq"] = json!(46);
    let budget = 8 * 1024 * 1024 - 1024;
    state["snapshot"] = snapshot_of_size(budget - 1_200);
    let out = apply(&state, idle_response(46, Some(46)));

    // Folding a shorter prefix again and again costs one full serialization per try.
    assert_eq!(out["state"]["snapshot"], state["snapshot"]);
    assert_eq!(out["state"]["syncedEvents"], state["syncedEvents"]);
}

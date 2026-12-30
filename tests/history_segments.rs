use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const DAY_MS: i64 = 86_400_000;
const REQUIRES_HISTORY: &str = "requires archived history";
const JAN_2025_MS: i64 = 1_735_689_600_000; // 2025-01-01T00:00:00Z

fn call(op: &str, input: Value) -> Value {
    let raw = dispatch_json(op, &input.to_string()).expect(op);
    serde_json::from_str(&raw).expect("valid json")
}

fn call_err(op: &str, input: Value) -> String {
    dispatch_json(op, &input.to_string())
        .expect_err(op)
        .to_string()
}

fn start_event(id: &str, seq: i64, at_ms: i64, timer_id: &str, task_id: Option<&str>) -> Value {
    json!({
        "id": id,
        "deviceId": "dev-a-001",
        "originSeq": seq,
        "atMs": at_ms,
        "action": {
            "type": "timer.start",
            "timerId": timer_id,
            "phase": "focus",
            "plannedDurationMs": 1_500_000,
            "taskId": task_id
        }
    })
}

fn finish_event(id: &str, seq: i64, at_ms: i64, timer_id: &str) -> Value {
    json!({
        "id": id,
        "deviceId": "dev-a-001",
        "originSeq": seq,
        "atMs": at_ms,
        "action": { "type": "timer.finish", "timerId": timer_id }
    })
}

fn break_event(id: &str, seq: i64, at_ms: i64, timer_id: &str, after: &str) -> Value {
    json!({
        "id": id,
        "deviceId": "dev-a-001",
        "originSeq": seq,
        "atMs": at_ms,
        "action": {
            "type": "timer.start",
            "timerId": timer_id,
            "phase": "short_break",
            "plannedDurationMs": 300_000,
            "afterTimerId": after
        }
    })
}

fn compact(events: Vec<Value>, now_ms: i64, seal_before_ms: Option<i64>) -> Value {
    call(
        "eventLog.compact.v1",
        json!({
            "compactedUpToSeq": events.len(), "events": events,
            "nowMs": now_ms, "sealHistoryBeforeMs": seal_before_ms
        }),
    )
}

fn device_event(id: &str, device_id: &str, seq: i64, at_ms: i64, action: Value) -> Value {
    json!({ "id": id, "deviceId": device_id, "originSeq": seq, "atMs": at_ms, "action": action })
}

fn merge_both_ways(left: &Value, right: &Value) -> Value {
    let merged = call(
        "eventLog.mergeSnapshots.v1",
        json!({ "left": left, "right": right }),
    );
    let reversed = call(
        "eventLog.mergeSnapshots.v1",
        json!({ "left": right, "right": left }),
    );
    assert_eq!(merged, reversed);
    merged["snapshot"].clone()
}

fn emitted_segments(output: &Value) -> Vec<Value> {
    let items = output["emittedSegments"].as_array().into_iter().flatten();
    items.map(|item| item["segment"].clone()).collect()
}

fn segment_count(output: &Value) -> usize {
    output["snapshot"]["historySegments"]
        .as_object()
        .unwrap()
        .len()
}

/// Core holds events that can reach sealed history until the caller supplies the segments.
fn assert_history_required(snapshot: &Value, events: &[Value], now_ms: i64, held: &[&str]) {
    let input = json!({
        "snapshot": snapshot, "events": events, "nowMs": now_ms, "includeFingerprint": true
    });
    let reduced = call("eventLog.reduce.v1", input);
    assert_eq!(reduced["historyRequiredEventIds"], json!(held));
    assert!(reduced["fingerprint"].is_null());
    for id in held {
        assert_eq!(reduced["outcomes"][*id]["reason"], REQUIRES_HISTORY);
    }
}

/// Joins two sealed checkpoints with their segments and returns the archived rows by timer.
fn merged_archive(left: &Value, right: &Value) -> Vec<Value> {
    let segments = [emitted_segments(left), emitted_segments(right)].concat();
    let merge = |left: &Value, right: &Value| {
        let input = json!({
            "left": left["snapshot"], "right": right["snapshot"], "segments": segments
        });
        call("eventLog.mergeSnapshots.v1", input)
    };
    let merged = merge(left, right);
    assert_eq!(merged["snapshot"], merge(right, left)["snapshot"]);
    let refs = merged["snapshot"]["historySegments"].as_object().unwrap();
    let stored = [left, right, &merged].map(|output| output["emittedSegments"].as_array().cloned());
    let stored = stored.into_iter().flatten().flatten();
    let current: std::collections::BTreeMap<String, Value> = stored
        .map(|item| {
            (
                item["segmentId"].as_str().unwrap().to_owned(),
                item["segment"].clone(),
            )
        })
        .filter(|(id, _)| refs.contains_key(id))
        .collect();
    let segments: Vec<_> = current.into_values().collect();
    let input = json!({ "segments": segments, "snapshot": merged["snapshot"] });
    let projected = call("eventLog.projectSegments.v1", input);
    projected["history"].as_array().unwrap().clone()
}

/// Separate checkpoints of one timer cannot be shown side by side; they have to be merged.
fn assert_double_archive_refused(left: &Value, right: &Value) {
    let segments = [emitted_segments(left), emitted_segments(right)].concat();
    let err = call_err(
        "eventLog.projectSegments.v1",
        json!({ "segments": segments }),
    );
    assert!(
        err.contains("archived more than once"),
        "unexpected err: {err}"
    );
}

fn row<'a>(rows: &'a [Value], timer_id: &str) -> &'a Value {
    rows.iter()
        .find(|row| row["timerId"] == timer_id)
        .expect("archived row")
}

fn assert_concurrent_merge_refused(left: &Value, right: &Value) {
    for (left, right) in [(left, right), (right, left)] {
        let err = call_err(
            "eventLog.mergeSnapshots.v1",
            json!({ "left": left, "right": right }),
        );
        assert!(err.contains("concurrent events"), "unexpected err: {err}");
    }
}

fn timestamp_ms(value: &Value) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap())
        .unwrap()
        .timestamp_millis()
}

fn session_facts(row: &Value) -> Value {
    json!({
        "timerId": row["timerId"], "phase": row["phase"], "status": row["status"],
        "endedAtMs": timestamp_ms(&row["completedAt"]), "elapsedMs": row["elapsedMs"]
    })
}

#[test]
fn sealing_breaks_snapshot_ceiling_and_preserves_exact_history() {
    let mut snapshot = Value::Null;
    let mut all_segments = Vec::new();
    let mut seq = 1i64;
    let mut base_ms = JAN_2025_MS;
    let mut expected = Vec::with_capacity(10_000);
    // 10,000 sessions across 20 months (~500/month) exceeds the 8 MiB unsegmented limit.
    for month in 0..20 {
        let mut batch = Vec::with_capacity(1000);
        for i in 0..500 {
            let start_ms = base_ms + i * 3_600_000;
            let tid = format!("t-{month:02}-{i:03}");
            batch.push(start_event(
                &format!("ev-s-{seq}"),
                seq,
                start_ms,
                &tid,
                None,
            ));
            seq += 1;
            batch.push(finish_event(
                &format!("ev-f-{seq}"),
                seq,
                start_ms + 1_500_000,
                &tid,
            ));
            seq += 1;
            expected.push(json!({
                "timerId": tid, "phase": "focus", "status": "completed",
                "endedAtMs": start_ms + 1_500_000, "elapsedMs": 1_500_000
            }));
        }
        let cutoff = base_ms.saturating_sub(30 * DAY_MS).max(1);
        let out = call(
            "eventLog.compact.v1",
            json!({
                "snapshot": snapshot,
                "events": batch,
                "compactedUpToSeq": seq - 1,
                "nowMs": base_ms + 31 * DAY_MS,
                "sealHistoryBeforeMs": cutoff
            }),
        );
        assert!(out.get("uncompactedEventIds").is_none());
        snapshot = out["snapshot"].clone();
        if let Some(emitted) = out["emittedSegments"].as_array() {
            for item in emitted {
                all_segments.push(item["segment"].clone());
            }
        }
        base_ms += 31 * DAY_MS;
    }

    let snap_bytes = serde_json::to_vec(&snapshot).unwrap().len();
    assert!(
        snap_bytes < 1_500_000,
        "bounded snapshot was {snap_bytes} bytes"
    );
    assert_eq!(snapshot["version"], 3);

    let reduced = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": snapshot, "events": [], "nowMs": base_ms, "includeFingerprint": true }),
    );
    let expected_refs = reduced["historySegments"].clone();
    let projected = call(
        "eventLog.projectSegments.v1",
        json!({
            "segments": all_segments,
            "expectedRefs": expected_refs,
            "snapshot": snapshot
        }),
    );
    let rows: Vec<&Value> = [&projected, &reduced]
        .iter()
        .flat_map(|output| output["history"].as_array().unwrap())
        .collect();
    assert_eq!(rows.len(), 10_000);
    let mut actual: Vec<Value> = rows.into_iter().map(session_facts).collect();
    actual.sort_by_key(|facts| facts["endedAtMs"].as_i64());
    assert_eq!(actual, expected);
}

#[test]
fn sealing_preserves_current_paused_and_boundary_crossing_dependent_breaks() {
    let old_ms = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let events = vec![
        // Closed focus + closed dependent break -> both sealed.
        start_event("ev-00001", 1, old_ms, "t-closed", None),
        finish_event("ev-00002", 2, old_ms + 1_500_000, "t-closed"),
        break_event("ev-00003", 3, old_ms + 1_500_000, "b-closed", "t-closed"),
        finish_event("ev-00004", 4, old_ms + 1_800_000, "b-closed"),
        // Parent before cutoff, child break after cutoff -> neither sealed.
        start_event("ev-00005", 5, cutoff - 1_600_000, "t-edge", None),
        finish_event("ev-00006", 6, cutoff - 100_000, "t-edge"),
        break_event("ev-00007", 7, cutoff - 100_000, "b-edge", "t-edge"),
        finish_event("ev-00008", 8, cutoff + 200_000, "b-edge"),
        // Active paused session (current timer) -> never sealed.
        start_event("ev-00009", 9, cutoff + 500_000, "t-paused", None),
        json!({
            "id": "ev-00010", "deviceId": "dev-a-001", "originSeq": 10,
            "atMs": cutoff + 600_000,
            "action": { "type": "timer.pause", "timerId": "t-paused", "observedElapsedMs": 100_000 }
        }),
    ];
    let compacted = call(
        "eventLog.compact.v1",
        json!({
            "events": events,
            "compactedUpToSeq": 10,
            "nowMs": cutoff + DAY_MS,
            "sealHistoryBeforeMs": cutoff
        }),
    );
    let snap = &compacted["snapshot"];
    assert!(snap["sessions"].get("t-closed").is_none());
    assert!(snap["sessions"].get("b-closed").is_none());
    assert!(snap["sessions"].get("t-edge").is_some());
    assert!(snap["sessions"].get("t-paused").is_some());
    // Closed dependent break events were pruned; edge break events remain.
    let deps = snap["dependentEvents"].as_object().unwrap();
    assert!(!deps.contains_key("ev-00003") && !deps.contains_key("ev-00004"));
    assert!(deps.contains_key("ev-00007") && deps.contains_key("ev-00008"));

    let emitted = compacted["emittedSegments"].as_array().unwrap();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0]["sessionCount"], 2);
}

#[test]
fn late_offline_events_and_task_renames_behave_deterministically() {
    let old_ms = JAN_2025_MS + 2 * DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let task_a = call("task.identity.v1", json!({ "title": "Alpha" }))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let task_b = call("task.identity.v1", json!({ "title": "Beta" }))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let events = vec![
        json!({
            "id": "ev-00001", "deviceId": "dev-a-001", "originSeq": 1, "atMs": old_ms,
            "action": { "type": "task.upsert", "taskId": task_a, "title": "Alpha" }
        }),
        start_event("ev-00002", 2, old_ms + 1000, "t-jan-1", Some(&task_a)),
        finish_event("ev-00003", 3, old_ms + 1_501_000, "t-jan-1"),
        // Keep a recent current timer so t-jan-1 is not currentTimerId.
        start_event("ev-00004", 4, cutoff + 1000, "t-recent", Some(&task_a)),
        finish_event("ev-00005", 5, cutoff + 1_501_000, "t-recent"),
    ];
    let c1 = call(
        "eventLog.compact.v1",
        json!({ "events": events, "compactedUpToSeq": 5, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff }),
    );
    let seg1 = c1["emittedSegments"][0]["segment"].clone();
    let seg1_id = c1["emittedSegments"][0]["segmentId"]
        .as_str()
        .unwrap()
        .to_owned();

    // The late retarget and the late January session both reach sealed history. The task rename
    // does not: projection resolves archived task IDs.
    let late = vec![
        json!({
            "id": "ev-late-1", "deviceId": "dev-c-003", "originSeq": 1, "atMs": old_ms + 2_000_000,
            "action": { "type": "timer.retarget", "timerId": "t-jan-1", "taskId": null }
        }),
        json!({
            "id": "ev-late-2", "deviceId": "dev-b-002", "originSeq": 1, "atMs": old_ms + 3_000_000,
            "action": {
                "type": "timer.start", "timerId": "t-jan-late", "phase": "focus",
                "plannedDurationMs": 1_500_000, "taskId": task_a
            }
        }),
        json!({
            "id": "ev-late-3", "deviceId": "dev-b-002", "originSeq": 2, "atMs": old_ms + 4_500_000,
            "action": { "type": "timer.finish", "timerId": "t-jan-late" }
        }),
        json!({
            "id": "ev-ren-1", "deviceId": "dev-a-001", "originSeq": 6, "atMs": cutoff + 2 * DAY_MS,
            "action": { "type": "task.rename", "taskId": task_a, "newTaskId": task_b, "title": "Beta" }
        }),
    ];
    let now_ms = cutoff + 3 * DAY_MS;
    // The late finish waits for its own held start.
    let held = ["ev-late-1", "ev-late-2"];
    assert_history_required(&c1["snapshot"], &late, now_ms, &held);
    let reduced = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": c1["snapshot"], "segments": [seg1], "events": late, "nowMs": now_ms }),
    );
    assert_eq!(reduced["outcomes"]["ev-late-1"]["status"], "ignored");
    assert_eq!(reduced["outcomes"]["ev-late-2"]["status"], "applied");
    assert_eq!(reduced["outcomes"]["ev-late-3"]["status"], "applied");

    // Compacting the late session adds a January segment and leaves the first one alone.
    let c2 = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": c1["snapshot"], "segments": [seg1], "events": late[1..],
            "compactedUpToSeq": 9, "nowMs": now_ms, "sealHistoryBeforeMs": cutoff
        }),
    );
    assert_eq!(c2["uncompactedEventIds"], Value::Null);
    let emitted2 = c2["emittedSegments"].as_array().unwrap();
    assert_eq!(emitted2.len(), 1);
    let seg2 = emitted2[0]["segment"].clone();
    assert_ne!(emitted2[0]["segmentId"].as_str().unwrap(), seg1_id);
    assert_eq!(segment_count(&c2), 2);

    let projected = call(
        "eventLog.projectSegments.v1",
        json!({
            "segments": [seg1, seg2],
            "expectedRefs": call("eventLog.reduce.v1", json!({
                "snapshot": c2["snapshot"], "events": [], "nowMs": cutoff + 3 * DAY_MS
            }))["historySegments"],
            "snapshot": c2["snapshot"]
        }),
    );
    let items = projected["history"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| item["taskId"] == task_b));
}

/// Compaction keeps a retarget of a finished timer, sealed or not. The timer it names must then
/// stay out of the segments, or the next replay would need them again.
#[test]
fn a_retarget_of_a_sealed_timer_waits_as_it_does_in_an_unsealed_log() {
    let old_ms = JAN_2025_MS + 2 * DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let now_ms = cutoff + 3 * DAY_MS;
    let events = json!([
        start_event("ev-00001", 1, old_ms, "t-jan-1", None),
        finish_event("ev-00002", 2, old_ms + 1_500_000, "t-jan-1"),
        start_event("ev-00003", 3, cutoff + 1000, "t-recent", None),
        finish_event("ev-00004", 4, cutoff + 1_501_000, "t-recent"),
    ]);
    let compact = |seal: Value| {
        call(
            "eventLog.compact.v1",
            json!({
                "events": events, "compactedUpToSeq": 4, "nowMs": now_ms,
                "sealHistoryBeforeMs": seal
            }),
        )
    };
    let (sealed, unsealed) = (compact(json!(cutoff)), compact(Value::Null));
    let segment = &sealed["emittedSegments"][0]["segment"];
    assert!(segment.is_object());
    let retarget = json!([{
        "id": "ev-late-1", "deviceId": "dev-b-002", "originSeq": 1, "atMs": old_ms + 2_000_000,
        "action": { "type": "timer.retarget", "timerId": "t-jan-1", "taskId": null }
    }]);
    let resealed = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": sealed["snapshot"], "segments": [segment], "events": retarget,
            "compactedUpToSeq": 5, "nowMs": now_ms, "sealHistoryBeforeMs": cutoff
        }),
    );
    let plain = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": unsealed["snapshot"], "events": retarget,
            "compactedUpToSeq": 5, "nowMs": now_ms
        }),
    );
    assert_eq!(resealed["uncompactedEventIds"], json!(["ev-late-1"]));
    assert_eq!(
        resealed["uncompactedEventIds"],
        plain["uncompactedEventIds"]
    );
    assert_eq!(
        resealed["snapshot"]["sessions"],
        plain["snapshot"]["sessions"]
    );
    assert_eq!(
        resealed["snapshot"]["vectorClock"],
        plain["snapshot"]["vectorClock"]
    );

    let reduced = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": resealed["snapshot"], "events": retarget, "nowMs": now_ms }),
    );
    assert_eq!(
        reduced["outcomes"]["ev-late-1"]["reason"],
        "timer is not the active focus timer"
    );
}

#[test]
fn concurrent_sealed_merge_and_tampered_segments_fail_closed() {
    let old_ms = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let left = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start_event("ev-l-001", 1, old_ms, "t-left", None),
                finish_event("ev-l-002", 2, old_ms + 1_500_000, "t-left"),
                start_event("ev-l-003", 3, cutoff + 1000, "t-live-l", None),
            ],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let right = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                json!({
                    "id": "ev-r-001", "deviceId": "dev-b-002", "originSeq": 1, "atMs": old_ms + 5_000_000,
                    "action": { "type": "timer.start", "timerId": "t-right", "phase": "focus", "plannedDurationMs": 1_500_000 }
                }),
                json!({
                    "id": "ev-r-002", "deviceId": "dev-b-002", "originSeq": 2, "atMs": old_ms + 6_500_000,
                    "action": { "type": "timer.finish", "timerId": "t-right" }
                }),
                json!({
                    "id": "ev-r-003", "deviceId": "dev-b-002", "originSeq": 3, "atMs": cutoff + 2000,
                    "action": { "type": "timer.start", "timerId": "t-live-r", "phase": "focus", "plannedDurationMs": 1_500_000 }
                }),
            ],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    // Neither peer has seen the other's sealed sessions, so no join can be proven complete.
    assert_concurrent_merge_refused(&left["snapshot"], &right["snapshot"]);

    // Tamper with segment body -> projectSegments fails closed against expectedRefs.
    let mut tampered = left["emittedSegments"][0]["segment"].clone();
    tampered["sessions"][0]["elapsedMs"] = json!(1);
    let err = call_err(
        "eventLog.projectSegments.v1",
        json!({
            "segments": [tampered],
            "expectedRefs": [left["snapshot"]["historySegments"].as_object().unwrap().values().next().unwrap()]
        }),
    );
    assert!(err.contains("expected refs"), "{err}");

    // Version 2 snapshot with historySegments fails validation.
    let mut bad_snap = left["snapshot"].clone();
    bad_snap["version"] = json!(2);
    let err = call_err(
        "eventLog.reduce.v1",
        json!({ "snapshot": bad_snap, "events": [], "nowMs": cutoff + DAY_MS }),
    );
    assert!(err.contains("version 3"), "{err}");
}

#[test]
fn large_single_month_chunks_deterministically_at_2000_sessions() {
    let mut events = Vec::with_capacity(4204);
    let mut seq = 1i64;
    for i in 0..2100 {
        let start = JAN_2025_MS + i * 10_000;
        let tid = format!("t-big-{i:04}");
        events.push(start_event(&format!("ev-b-{seq}"), seq, start, &tid, None));
        seq += 1;
        events.push(finish_event(
            &format!("ev-b-{seq}"),
            seq,
            start + 1_500_000,
            &tid,
        ));
        seq += 1;
    }
    let cutoff = JAN_2025_MS + 40 * DAY_MS;
    events.push(start_event(
        &format!("ev-b-{seq}"),
        seq,
        cutoff + 1000,
        "t-keep",
        None,
    ));
    let out = call(
        "eventLog.compact.v1",
        json!({ "events": events, "compactedUpToSeq": seq, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff }),
    );
    let emitted = out["emittedSegments"].as_array().unwrap();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0]["sessionCount"], 2000);
    assert_eq!(emitted[1]["sessionCount"], 100);
}

#[test]
fn pre_cutoff_cancel_arriving_before_start_converges_after_sealing() {
    let old_ms = JAN_2025_MS + 2 * DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let base = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start_event("ev-base-1", 1, old_ms, "t-base", None),
                finish_event("ev-base-2", 2, old_ms + 1_500_000, "t-base"),
                start_event("ev-base-3", 3, cutoff + 1000, "t-live", None),
            ],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );

    // Device C uploads cancel for offline timer t-x before Device B uploads its start.
    let cancel_ev = json!({
        "id": "ev-c-cancel", "deviceId": "dev-c-003", "originSeq": 1,
        "atMs": old_ms + 5_600_000,
        "action": { "type": "timer.cancel", "timerId": "t-x", "observedElapsedMs": 600_000 }
    });
    let after_cancel = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": base["snapshot"], "events": [cancel_ev.clone()],
            "compactedUpToSeq": 4, "nowMs": cutoff + 2 * DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    // The cancel waits for its start, as it does in a log without sealing.
    assert_eq!(after_cancel["uncompactedEventIds"], json!(["ev-c-cancel"]));

    // Device B later uploads the offline start for t-x -> must converge to cancelled at 600_000 ms.
    let start_ev = json!({
        "id": "ev-b-start", "deviceId": "dev-b-002", "originSeq": 1,
        "atMs": old_ms + 5_000_000,
        "action": { "type": "timer.start", "timerId": "t-x", "phase": "focus", "plannedDurationMs": 1_500_000 }
    });
    let late = [cancel_ev, start_ev];
    let now_ms = cutoff + 3 * DAY_MS;
    assert_history_required(&after_cancel["snapshot"], &late, now_ms, &["ev-b-start"]);
    let reduced = call(
        "eventLog.reduce.v1",
        json!({
            "snapshot": after_cancel["snapshot"], "segments": emitted_segments(&base),
            "events": late, "nowMs": now_ms
        }),
    );
    let tx_item = reduced["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["timerId"] == "t-x")
        .expect("t-x in history");
    assert_eq!(tx_item["status"], "cancelled");
    assert_eq!(tx_item["elapsedMs"], 600_000);

    // Subsequent compaction seals t-x together with its cancel.
    let final_compact = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": after_cancel["snapshot"], "segments": emitted_segments(&base),
            "events": late, "compactedUpToSeq": 5, "nowMs": cutoff + 3 * DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    assert!(final_compact["snapshot"]["dependentEvents"].is_null());
    let sealed = &emitted_segments(&final_compact)[0]["sessions"];
    let sealed_tx = row(sealed.as_array().unwrap(), "t-x");
    assert_eq!(sealed_tx["status"], "cancelled");
    assert_eq!(sealed_tx["elapsedMs"], 600_000);
}

#[test]
fn post_cutoff_control_for_sealed_timer_does_not_stall_compaction() {
    let old_ms = JAN_2025_MS + 2 * DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let base = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start_event("ev-s-1", 1, old_ms, "t-old", None),
                finish_event("ev-s-2", 2, old_ms + 1_500_000, "t-old"),
                start_event("ev-s-3", 3, cutoff + 1000, "t-live", None),
            ],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );

    // Device B comes online after cutoff and sends a pause for already-sealed t-old dated cutoff+2d,
    // followed by a fresh timer.start. Both must compact once the segment is supplied.
    let later = vec![
        json!({
            "id": "ev-b-1", "deviceId": "dev-b-002", "originSeq": 1, "atMs": cutoff + 2 * DAY_MS,
            "action": { "type": "timer.pause", "timerId": "t-old", "observedElapsedMs": 300_000 }
        }),
        json!({
            "id": "ev-b-2", "deviceId": "dev-b-002", "originSeq": 2, "atMs": cutoff + 2 * DAY_MS + 5000,
            "action": { "type": "timer.start", "timerId": "t-new", "phase": "focus", "plannedDurationMs": 1_500_000 }
        }),
    ];
    let held = ["ev-b-1", "ev-b-2"];
    assert_history_required(&base["snapshot"], &later, cutoff + 3 * DAY_MS, &held[..1]);
    let compacted = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": base["snapshot"], "segments": emitted_segments(&base), "events": later,
            "compactedUpToSeq": 5, "nowMs": cutoff + 3 * DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    assert!(compacted.get("uncompactedEventIds").is_none());
    assert_eq!(compacted["snapshot"]["vectorClock"]["dev-b-002"], 2);
}

#[test]
fn sealing_preserves_interruption_boundary_of_retained_session() {
    let t = JAN_2025_MS + DAY_MS;
    // Start A at t, start B at t+10s (interrupting A), finish B at t+15s, finish A at t+20s.
    // Cutoff at t+18s would seal B while retaining A; B must stay until A is also sealable.
    let events = vec![
        start_event("ev-a-start", 1, t, "t-a", None),
        start_event("ev-b-start", 2, t + 10_000, "t-b", None),
        finish_event("ev-b-finish", 3, t + 15_000, "t-b"),
        finish_event("ev-a-finish", 4, t + 20_000, "t-a"),
    ];
    let unsealed = call(
        "eventLog.reduce.v1",
        json!({ "events": events, "nowMs": t + 60_000 }),
    );
    let expected_a = unsealed["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["timerId"] == "t-a")
        .unwrap()["elapsedMs"]
        .as_i64()
        .unwrap();
    assert_eq!(expected_a, 10_000);

    let compacted = call(
        "eventLog.compact.v1",
        json!({
            "events": events,
            "compactedUpToSeq": 4,
            "nowMs": t + 60_000,
            "sealHistoryBeforeMs": t + 18_000
        }),
    );
    let after = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": compacted["snapshot"], "events": [], "nowMs": t + 60_000 }),
    );
    let got_a = after["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["timerId"] == "t-a")
        .unwrap()["elapsedMs"]
        .as_i64()
        .unwrap();
    assert_eq!(got_a, 10_000);
}

#[test]
fn merging_sealed_snapshot_with_stale_unsealed_peer_preserves_archived_finish() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let start = start_event("ev-m-1", 1, t, "t-shared", None);
    let finish = finish_event("ev-m-2", 2, t + 600_000, "t-shared");
    let live = start_event("ev-m-3", 3, cutoff + 1000, "t-live", None);
    let sealed = compact(
        vec![start.clone(), finish, live],
        cutoff + DAY_MS,
        Some(cutoff),
    );
    let stale = compact(vec![start.clone()], t + 10_000_000, None);

    // The stale running session must not resurrect over the sealed 600_000 ms finish.
    let merged = merge_both_ways(&sealed["snapshot"], &stale["snapshot"]);
    assert_eq!(merged, sealed["snapshot"]);
    let projected = call(
        "eventLog.projectSegments.v1",
        json!({ "segments": [sealed["emittedSegments"][0]["segment"]], "snapshot": merged }),
    );
    let history = projected["history"].as_array().unwrap();
    let item = history.iter().find(|h| h["timerId"] == "t-shared").unwrap();
    assert_eq!(item["elapsedMs"], 600_000);

    // A session the sealed peer never saw is refused, not dropped.
    let offline = device_event(
        "ev-b-1",
        "dev-b-002",
        1,
        t + 5_000_000,
        json!({ "type": "timer.start", "timerId": "t-offline", "phase": "focus", "plannedDurationMs": 1_500_000 }),
    );
    let concurrent = compact(vec![start, offline], t + 10_000_000, None);
    assert_concurrent_merge_refused(&sealed["snapshot"], &concurrent["snapshot"]);
}

#[test]
fn merging_sealed_snapshot_keeps_the_peer_that_saw_every_event() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let events = vec![
        start_event("ev-d-1", 1, t, "t-old", None),
        finish_event("ev-d-2", 2, t + 600_000, "t-old"),
        start_event("ev-d-3", 3, cutoff + 1_000, "t-live", None),
    ];
    let sealed = compact(events.clone(), cutoff + DAY_MS, Some(cutoff));
    assert_eq!(
        merge_both_ways(&sealed["snapshot"], &sealed["snapshot"]),
        sealed["snapshot"]
    );
    let empty = compact(Vec::new(), cutoff, None);
    assert_eq!(
        merge_both_ways(&sealed["snapshot"], &empty["snapshot"]),
        sealed["snapshot"]
    );

    // Same events: the sealed form wins in both directions.
    let unsealed = compact(events.clone(), cutoff + DAY_MS, None);
    assert_eq!(
        merge_both_ways(&sealed["snapshot"], &unsealed["snapshot"]),
        sealed["snapshot"]
    );

    // An unsealed peer that saw more still holds the old session, so nothing is lost.
    let mut more = events;
    more.push(finish_event("ev-d-4", 4, cutoff + 900_000, "t-live"));
    let newer = compact(more, cutoff + DAY_MS, None);
    let merged = merge_both_ways(&sealed["snapshot"], &newer["snapshot"]);
    assert_eq!(merged, newer["snapshot"]);
    assert_eq!(merged["version"], 2);
    assert!(merged["sessions"].get("t-old").is_some());
}

#[test]
fn equal_clock_sealed_merge_is_commutative_across_seal_layouts_and_cursors() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 90 * DAY_MS;
    let events = vec![
        start_event("ev-e-1", 1, t, "t-one", None),
        finish_event("ev-e-2", 2, t + 600_000, "t-one"),
        start_event("ev-e-3", 3, t + DAY_MS, "t-two", None),
        finish_event("ev-e-4", 4, t + DAY_MS + 600_000, "t-two"),
        start_event("ev-e-5", 5, cutoff + 1_000, "t-par", None),
        finish_event("ev-e-6", 6, cutoff + 601_000, "t-par"),
        break_event("ev-e-7", 7, cutoff + 601_000, "t-brk", "t-par"),
    ];
    let at_once = compact(events.clone(), cutoff + DAY_MS, Some(cutoff));
    // t-two is still running here, so only t-one seals in the first step.
    let first = compact(events[..3].to_vec(), cutoff + DAY_MS, Some(cutoff));
    let stepwise = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": first["snapshot"], "segments": emitted_segments(&first),
            "events": events[3..], "compactedUpToSeq": 9,
            "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let refs = |out: &Value| {
        out["snapshot"]["historySegments"]
            .as_object()
            .unwrap()
            .len()
    };
    assert_eq!((refs(&at_once), refs(&stepwise)), (1, 2));

    let mut numbered = at_once["snapshot"].clone();
    numbered["dependentEvents"]["ev-e-7"]["seq"] = json!(7);
    let merged = merge_both_ways(&numbered, &stepwise["snapshot"]);
    assert_eq!(merged["compactedUpToSeq"], 9);
    assert_eq!(merged["dependentEvents"]["ev-e-7"]["seq"], 7);
    assert_eq!(merge_both_ways(&merged, &numbered), merged);
    assert_eq!(merge_both_ways(&merged, &stepwise["snapshot"]), merged);
}

#[test]
fn sealed_fingerprint_uses_cutoff_prefix_and_avoids_false_mismatch() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let events = vec![
        start_event("ev-fp-1", 1, t, "t-old", None),
        finish_event("ev-fp-2", 2, t + 1_500_000, "t-old"),
        start_event("ev-fp-3", 3, cutoff + 1000, "t-cur", None),
    ];
    let unsealed_fp = call(
        "eventLog.reduce.v1",
        json!({ "events": events, "nowMs": cutoff + DAY_MS, "includeFingerprint": true }),
    )["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let sealed = call(
        "eventLog.compact.v1",
        json!({
            "events": events, "compactedUpToSeq": 3,
            "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let sealed_fp = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": sealed["snapshot"], "events": [], "nowMs": cutoff + DAY_MS, "includeFingerprint": true }),
    )["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        sealed_fp.contains(&format!("-sealed-{cutoff}-")),
        "unexpected sealed fingerprint prefix: {sealed_fp}"
    );
    assert_ne!(
        unsealed_fp.split_once(':').unwrap().0,
        sealed_fp.split_once(':').unwrap().0
    );
    // Core keeps the previous cutoff when the caller passes none, so both peers seal the late
    // session alike and their fingerprints agree.
    let late_events = vec![
        json!({
            "id": "ev-fp-late-1", "deviceId": "dev-b-002", "originSeq": 1, "atMs": t + 5_000_000,
            "action": { "type": "timer.start", "timerId": "t-late", "phase": "focus", "plannedDurationMs": 1_500_000 }
        }),
        json!({
            "id": "ev-fp-late-2", "deviceId": "dev-b-002", "originSeq": 2, "atMs": t + 6_500_000,
            "action": { "type": "timer.finish", "timerId": "t-late" }
        }),
    ];
    let client_compacted = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": sealed["snapshot"], "segments": emitted_segments(&sealed), "events": late_events,
            "compactedUpToSeq": 5, "nowMs": cutoff + DAY_MS
        }),
    );
    let server_sealed = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": sealed["snapshot"], "segments": emitted_segments(&sealed), "events": late_events,
            "compactedUpToSeq": 5, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let client_fp = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": client_compacted["snapshot"], "events": [], "nowMs": cutoff + DAY_MS, "includeFingerprint": true }),
    )["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let server_fp = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": server_sealed["snapshot"], "events": [], "nowMs": cutoff + DAY_MS, "includeFingerprint": true }),
    )["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(client_fp, server_fp);
    // The late session added a segment, so the layout part of the prefix changes with it.
    assert_ne!(
        client_fp.split_once(':').unwrap().0,
        sealed_fp.split_once(':').unwrap().0
    );
}

fn with_live(mut events: Vec<Value>, cutoff: i64) -> Vec<Value> {
    let live = json!({ "type": "timer.start", "timerId": "t-live", "phase": "focus", "plannedDurationMs": 1_500_000 });
    events.push(device_event(
        "ev-live",
        "dev-c-003",
        1,
        cutoff + 1_000,
        live,
    ));
    events
}

/// Seals `events` plus a live session at the cutoff, so every closed session is archived.
fn sealed_with_live(events: Vec<Value>, cutoff: i64) -> Value {
    let sealed = compact(with_live(events, cutoff), cutoff + DAY_MS, Some(cutoff));
    assert!(sealed.get("uncompactedEventIds").is_none());
    sealed["snapshot"].clone()
}

#[test]
fn merging_sealed_snapshot_refuses_controls_the_sealed_peer_never_saw() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let start = start_event("ev-uf-1", 1, t, "t-old", None);
    let finish = finish_event("ev-uf-2", 2, t + 600_000, "t-old");
    let cancel = device_event(
        "ev-uf-2",
        "dev-a-001",
        2,
        t + 600_000,
        json!({ "type": "timer.cancel", "timerId": "t-old", "observedElapsedMs": 600_000 }),
    );
    let sealed_cancel = sealed_with_live(vec![start.clone(), cancel], cutoff);
    let sealed_finish = sealed_with_live(vec![start.clone(), finish.clone()], cutoff);
    for finish_at in [t + 300_000, cutoff + 2_000] {
        let unseen = json!({ "type": "timer.finish", "timerId": "t-old" });
        let unseen = device_event("ev-uf-b1", "dev-b-002", 1, finish_at, unseen);
        let peer = compact(vec![start.clone(), unseen], cutoff + DAY_MS, None);
        assert_concurrent_merge_refused(&sealed_cancel, &peer["snapshot"]);
    }

    // A shared finish must not hide a pause that would shorten the archived 600_000 ms.
    let pause = json!({ "type": "timer.pause", "timerId": "t-old", "observedElapsedMs": 300_000 });
    let pause = device_event("ev-uf-b1", "dev-b-002", 1, t + 300_000, pause);
    let paused = compact(
        vec![start.clone(), pause.clone(), finish.clone()],
        cutoff + DAY_MS,
        None,
    );
    let session = &paused["snapshot"]["sessions"]["t-old"];
    assert_eq!(session["elapsedAtAnchorMs"], 300_000);
    assert_concurrent_merge_refused(&sealed_finish, &paused["snapshot"]);
}

#[test]
fn merging_sealed_snapshot_keeps_a_late_control_when_the_stale_peer_only_saw_the_start() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let start = start_event("ev-or-1", 1, t, "t-old", None);
    let events = vec![
        start.clone(),
        finish_event("ev-or-2", 2, t + 600_000, "t-old"),
    ];
    let first = compact(with_live(events, cutoff), cutoff + DAY_MS, Some(cutoff));
    // A late control for the sealed timer is replayed into its segment.
    let late = json!({ "type": "timer.pause", "timerId": "t-old", "observedElapsedMs": 60_000 });
    let late = device_event("ev-or-b1", "dev-b-002", 1, t + 60_000, late);
    let resealed = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": first["snapshot"], "segments": emitted_segments(&first),
            "events": [late], "compactedUpToSeq": 4,
            "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let sealed = resealed["snapshot"].clone();
    assert!(sealed["dependentEvents"].is_null());
    let rows = emitted_segments(&resealed)[0]["sessions"].clone();
    assert_eq!(row(rows.as_array().unwrap(), "t-old")["elapsedMs"], 60_000);

    let stale = compact(vec![start], t + 60_000, None);
    let merged = merge_both_ways(&sealed, &stale["snapshot"]);
    assert_eq!(merged, sealed);
    assert!(merged["sessions"].get("t-old").is_none());
}

#[test]
fn merging_sealed_snapshot_refuses_unseen_dependent_break_events() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let parent = vec![
        start_event("ev-dc-1", 1, t, "t-par", None),
        finish_event("ev-dc-2", 2, t + 600_000, "t-par"),
    ];
    let mut family = parent.clone();
    family.push(break_event("ev-dc-3", 3, t + 600_001, "t-ch", "t-par"));
    let mut cancelled = family.clone();
    cancelled.push(device_event(
        "ev-dc-4",
        "dev-a-001",
        4,
        t + 700_000,
        json!({ "type": "timer.cancel", "timerId": "t-ch", "observedElapsedMs": 100_000 }),
    ));
    let finish = json!({ "type": "timer.finish", "timerId": "t-ch" });
    // The unseen child finish is refused on either side of the seal cutoff.
    for finish_at in [t + 800_000, cutoff + 2_000] {
        let mut peer = family.clone();
        peer.push(device_event(
            "ev-dc-b1",
            "dev-b-002",
            1,
            finish_at,
            finish.clone(),
        ));
        let peer = compact(peer, cutoff + DAY_MS, None);
        let sealed = sealed_with_live(cancelled.clone(), cutoff);
        assert_concurrent_merge_refused(&sealed, &peer["snapshot"]);
    }

    // A break of a sealed parent that the sealed peer never saw is refused as well.
    let orphan = json!({
        "type": "timer.start", "timerId": "t-late", "phase": "short_break",
        "plannedDurationMs": 300_000, "afterTimerId": "t-par"
    });
    let mut peer = parent.clone();
    peer.push(device_event(
        "ev-dc-b1",
        "dev-b-002",
        1,
        t + 600_001,
        orphan,
    ));
    let peer = compact(peer, cutoff + DAY_MS, None);
    assert_concurrent_merge_refused(&sealed_with_live(parent, cutoff), &peer["snapshot"]);
}

#[test]
fn merged_archive_replays_both_peers_and_rejects_year_10000() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let start = start_event("ev-co-1", 1, t, "t-obs", None);
    let live = json!({
        "id": "ev-co-live", "deviceId": "dev-c-003", "originSeq": 1, "atMs": cutoff + 1_000,
        "action": { "type": "timer.start", "timerId": "t-live", "phase": "focus", "plannedDurationMs": 1_500_000 }
    });
    let peer_a = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start.clone(),
                finish_event("ev-co-fa", 2, t + 600_000, "t-obs"),
                live.clone()
            ],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let peer_b = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start,
                json!({ "id": "ev-co-pb", "deviceId": "dev-b-002", "originSeq": 1, "atMs": t + 300_000,
                        "action": { "type": "timer.pause", "timerId": "t-obs", "observedElapsedMs": 300_000 } }),
                json!({ "id": "ev-co-fb", "deviceId": "dev-b-002", "originSeq": 2, "atMs": t + 900_000,
                        "action": { "type": "timer.finish", "timerId": "t-obs" } }),
                live
            ],
            "compactedUpToSeq": 4, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    assert_double_archive_refused(&peer_a, &peer_b);
    let rows = merged_archive(&peer_a, &peer_b);
    // Merging replays every event: the earlier finish wins, and the pause before it stops the clock.
    assert_eq!(row(&rows, "t-obs")["endedAt"], "2025-01-02T00:10:00.000Z");
    assert_eq!(row(&rows, "t-obs")["elapsedMs"], 300_000);

    // Year 10000 timestamp cannot emit an unreadable segment month.
    let y10k = 253_402_300_800_000_i64;
    let err = call_err(
        "eventLog.compact.v1",
        json!({
            "events": [
                start_event("ev-y10k-1", 1, y10k, "t-y10k", None),
                finish_event("ev-y10k-2", 2, y10k + 600_000, "t-y10k"),
                start_event("ev-y10k-3", 3, y10k + 2_000_000, "t-y10k-live", None)
            ],
            "compactedUpToSeq": 3,
            "nowMs": y10k + 3_000_000,
            "sealHistoryBeforeMs": y10k + 1_000_000
        }),
    );
    assert!(err.contains("253402301400000"), "unexpected err: {err}");
}

#[test]
fn merged_archive_keeps_a_cancel_over_an_earlier_resume() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    // Cancel at +600s beats resume at +400s + auto-complete.
    let start = start_event("ev-nr-1", 1, t, "t-nonexp", None);
    let live = json!({
        "id": "ev-nr-live", "deviceId": "dev-c-003", "originSeq": 1, "atMs": cutoff + 1_000,
        "action": { "type": "timer.start", "timerId": "t-live", "phase": "focus", "plannedDurationMs": 1_500_000 }
    });
    let peer_a = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start.clone(),
                json!({ "id": "ev-nr-c", "deviceId": "dev-a-001", "originSeq": 2, "atMs": t + 600_000,
                        "action": { "type": "timer.cancel", "timerId": "t-nonexp", "observedElapsedMs": 600_000 } }),
                live.clone()
            ],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let peer_b = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start,
                json!({ "id": "ev-nr-p", "deviceId": "dev-b-002", "originSeq": 1, "atMs": t + 300_000,
                        "action": { "type": "timer.pause", "timerId": "t-nonexp", "observedElapsedMs": 300_000 } }),
                json!({ "id": "ev-nr-r", "deviceId": "dev-b-002", "originSeq": 2, "atMs": t + 400_000,
                        "action": { "type": "timer.resume", "timerId": "t-nonexp", "observedElapsedMs": 300_000 } }),
                live
            ],
            "compactedUpToSeq": 4, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    assert_double_archive_refused(&peer_b, &peer_a);
    let rows = merged_archive(&peer_b, &peer_a);
    assert_eq!(row(&rows, "t-nonexp")["status"], "cancelled");
    assert_eq!(row(&rows, "t-nonexp")["elapsedMs"], 600_000);
}

#[test]
fn merged_archive_keeps_the_earliest_explicit_finish() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let start = start_event("ev-ef-1", 1, t, "t-race", None);
    let live = json!({
        "id": "ev-ef-live", "deviceId": "dev-c-003", "originSeq": 1, "atMs": cutoff + 1000,
        "action": { "type": "timer.start", "timerId": "t-live", "phase": "focus", "plannedDurationMs": 1_500_000 }
    });
    let early = call(
        "eventLog.compact.v1",
        json!({
            "events": [start.clone(), finish_event("ev-ef-early", 2, t + 600_000, "t-race"), live.clone()],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let late = call(
        "eventLog.compact.v1",
        json!({
            "events": [
                start,
                json!({
                    "id": "ev-ef-late", "deviceId": "dev-b-002", "originSeq": 1, "atMs": t + 900_000,
                    "action": { "type": "timer.finish", "timerId": "t-race" }
                }),
                live,
            ],
            "compactedUpToSeq": 3, "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    assert_double_archive_refused(&late, &early);
    let rows = merged_archive(&late, &early);
    assert_eq!(row(&rows, "t-race")["elapsedMs"], 600_000);
}

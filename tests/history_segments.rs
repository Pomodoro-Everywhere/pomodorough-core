use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const DAY_MS: i64 = 86_400_000;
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

fn assert_concurrent_merge_refused(left: &Value, right: &Value) {
    for (left, right) in [(left, right), (right, left)] {
        let err = call_err(
            "eventLog.mergeSnapshots.v1",
            json!({ "left": left, "right": right }),
        );
        assert!(err.contains("concurrent events"), "unexpected err: {err}");
    }
}

#[test]
fn sealing_breaks_snapshot_ceiling_and_preserves_exact_history() {
    let mut snapshot = Value::Null;
    let mut all_segments = Vec::new();
    let mut seq = 1i64;
    let mut base_ms = JAN_2025_MS;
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
    let total = projected["history"].as_array().unwrap().len()
        + reduced["history"].as_array().unwrap().len();
    assert_eq!(total, 10_000);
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

    // Late retarget on already-sealed t-jan-1 is ignored; late new session in Jan is accepted;
    // task rename resolves archived taskId on projection.
    let late = vec![
        json!({
            "id": "ev-late-1", "deviceId": "dev-b-002", "originSeq": 1, "atMs": old_ms + 2_000_000,
            "action": { "type": "timer.retarget", "timerId": "t-jan-1", "taskId": null }
        }),
        json!({
            "id": "ev-late-2", "deviceId": "dev-b-002", "originSeq": 2, "atMs": old_ms + 3_000_000,
            "action": {
                "type": "timer.start", "timerId": "t-jan-late", "phase": "focus",
                "plannedDurationMs": 1_500_000, "taskId": task_a
            }
        }),
        json!({
            "id": "ev-late-3", "deviceId": "dev-b-002", "originSeq": 3, "atMs": old_ms + 4_500_000,
            "action": { "type": "timer.finish", "timerId": "t-jan-late" }
        }),
        json!({
            "id": "ev-ren-1", "deviceId": "dev-a-001", "originSeq": 6, "atMs": cutoff + 2 * DAY_MS,
            "action": { "type": "task.rename", "taskId": task_a, "newTaskId": task_b, "title": "Beta" }
        }),
    ];
    let reduced = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": c1["snapshot"], "events": late, "nowMs": cutoff + 3 * DAY_MS }),
    );
    assert_eq!(reduced["outcomes"]["ev-late-1"]["status"], "ignored");
    assert_eq!(reduced["outcomes"]["ev-late-2"]["status"], "applied");

    // Compacting the late offline session creates a second immutable addendum segment for 2025-01.
    let c2 = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": c1["snapshot"], "events": late,
            "compactedUpToSeq": 9, "nowMs": cutoff + 3 * DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    let emitted2 = c2["emittedSegments"].as_array().unwrap();
    assert_eq!(emitted2.len(), 1);
    let seg2 = emitted2[0]["segment"].clone();
    assert_ne!(emitted2[0]["segmentId"].as_str().unwrap(), seg1_id);
    assert_eq!(
        c2["snapshot"]["historySegments"].as_object().unwrap().len(),
        2
    );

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
    assert!(after_cancel.get("uncompactedEventIds").is_none());
    assert!(
        after_cancel["snapshot"]["dependentEvents"]
            .get("ev-c-cancel")
            .is_some()
    );

    // Device B later uploads the offline start for t-x -> must converge to cancelled at 600_000 ms.
    let start_ev = json!({
        "id": "ev-b-start", "deviceId": "dev-b-002", "originSeq": 1,
        "atMs": old_ms + 5_000_000,
        "action": { "type": "timer.start", "timerId": "t-x", "phase": "focus", "plannedDurationMs": 1_500_000 }
    });
    let reduced = call(
        "eventLog.reduce.v1",
        json!({ "snapshot": after_cancel["snapshot"], "events": [start_ev.clone()], "nowMs": cutoff + 3 * DAY_MS }),
    );
    let tx_item = reduced["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["timerId"] == "t-x")
        .expect("t-x in history");
    assert_eq!(tx_item["status"], "cancelled");
    assert_eq!(tx_item["elapsedMs"], 600_000);

    // Subsequent compaction seals t-x and prunes ev-c-cancel from dependentEvents.
    let final_compact = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": after_cancel["snapshot"], "events": [start_ev],
            "compactedUpToSeq": 5, "nowMs": cutoff + 3 * DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    );
    assert!(final_compact["snapshot"]["dependentEvents"].is_null());
    assert_eq!(
        final_compact["emittedSegments"][0]["segment"]["sessions"][0]["status"],
        "cancelled"
    );
    assert_eq!(
        final_compact["emittedSegments"][0]["segment"]["sessions"][0]["elapsedMs"],
        600_000
    );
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
    // followed by a fresh timer.start. Both must compact without stalling dev-b-002.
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
    let compacted = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": base["snapshot"], "events": later,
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
            "snapshot": first["snapshot"], "events": events[3..], "compactedUpToSeq": 9,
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
    // Late pre-cutoff session compacted without sealing vs with sealing gets distinct layout prefix.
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
            "snapshot": sealed["snapshot"], "events": late_events,
            "compactedUpToSeq": 5, "nowMs": cutoff + DAY_MS
        }),
    );
    let server_sealed = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": sealed["snapshot"], "events": late_events,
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
    assert_ne!(
        client_fp.split_once(':').unwrap().0,
        server_fp.split_once(':').unwrap().0
    );
}

/// Seals `events` plus a live session at the cutoff, so every closed session is archived.
fn sealed_with_live(mut events: Vec<Value>, cutoff: i64) -> Value {
    let live = json!({ "type": "timer.start", "timerId": "t-live", "phase": "focus", "plannedDurationMs": 1_500_000 });
    events.push(device_event(
        "ev-live",
        "dev-c-003",
        1,
        cutoff + 1_000,
        live,
    ));
    let sealed = compact(events, cutoff + DAY_MS, Some(cutoff));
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
fn merging_sealed_snapshot_ignores_orphan_controls_when_the_stale_peer_only_saw_the_start() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    let start = start_event("ev-or-1", 1, t, "t-old", None);
    let sealed = sealed_with_live(
        vec![
            start.clone(),
            finish_event("ev-or-2", 2, t + 600_000, "t-old"),
        ],
        cutoff,
    );
    // A late control for the sealed timer stays in dependentEvents.
    let late = json!({ "type": "timer.pause", "timerId": "t-old", "observedElapsedMs": 60_000 });
    let late = device_event("ev-or-b1", "dev-b-002", 1, t + 60_000, late);
    let sealed = call(
        "eventLog.compact.v1",
        json!({
            "snapshot": sealed, "events": [late], "compactedUpToSeq": 4,
            "nowMs": cutoff + DAY_MS, "sealHistoryBeforeMs": cutoff
        }),
    )["snapshot"]
        .clone();
    assert!(sealed["dependentEvents"].get("ev-or-b1").is_some());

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
fn archived_history_keeps_the_winning_row_elapsed_and_rejects_year_10000() {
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
    let projected = call(
        "eventLog.projectSegments.v1",
        json!({
            "segments": [
                peer_a["emittedSegments"][0]["segment"],
                peer_b["emittedSegments"][0]["segment"]
            ]
        }),
    );
    let item = projected["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["timerId"] == "t-obs")
        .unwrap();
    // The earlier finish wins with its own elapsed time. Another row's pause cannot change it.
    assert_eq!(item["elapsedMs"], 600_000);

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
fn archived_history_ranking_is_order_independent_and_matches_live_session_rank() {
    let t = JAN_2025_MS + DAY_MS;
    let cutoff = JAN_2025_MS + 60 * DAY_MS;
    // Order-independence with mixed metadata-bearing and metadata-free rows (ABC, BCA, CAB).
    let seg_a = json!({
        "version": 1, "month": "2025-01",
        "sessions": [{
            "timerId": "t-mix", "phase": "focus", "status": "cancelled",
            "plannedDurationMs": 1_500_000, "startedAtMs": t + 10_000, "endedAtMs": t + 15_000,
            "elapsedMs": 5_000, "startedVersion": { "atMs": t + 10_000, "deviceId": "dev-a", "id": "s-a" },
            "finishVersion": { "atMs": t + 15_000, "deviceId": "dev-a", "id": "c-a" }
        }]
    });
    let seg_b = json!({
        "version": 1, "month": "2025-01",
        "sessions": [{
            "timerId": "t-mix", "phase": "focus", "status": "cancelled",
            "plannedDurationMs": 1_500_000, "startedAtMs": t + 20_000, "endedAtMs": t + 30_000,
            "elapsedMs": 10_000
        }]
    });
    let seg_c = json!({
        "version": 1, "month": "2025-01",
        "sessions": [{
            "timerId": "t-mix", "phase": "focus", "status": "completed",
            "plannedDurationMs": 1_500_000, "startedAtMs": t, "endedAtMs": t + 20_000,
            "elapsedMs": 20_000, "explicitFinish": true,
            "startedVersion": { "atMs": t, "deviceId": "dev-c", "id": "s-c" },
            "finishVersion": { "atMs": t + 20_000, "deviceId": "dev-c", "id": "f-c" }
        }]
    });
    let mut results = Vec::new();
    for perm in [
        vec![seg_a.clone(), seg_b.clone(), seg_c.clone()],
        vec![seg_b.clone(), seg_c.clone(), seg_a.clone()],
        vec![seg_c.clone(), seg_a.clone(), seg_b.clone()],
    ] {
        let out = call("eventLog.projectSegments.v1", json!({ "segments": perm }));
        results.push(out["history"].clone());
    }
    assert_eq!(results[0], results[1]);
    assert_eq!(results[1], results[2]);

    // Non-explicit terminal rows match live session_rank: cancel at +600s beats resume at +400s + auto-complete.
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
    let projected = call(
        "eventLog.projectSegments.v1",
        json!({
            "segments": [
                peer_b["emittedSegments"][0]["segment"],
                peer_a["emittedSegments"][0]["segment"]
            ]
        }),
    );
    let item = projected["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["timerId"] == "t-nonexp")
        .unwrap();
    assert_eq!(item["status"], "cancelled");
    assert_eq!(item["elapsedMs"], 600_000);
}

#[test]
fn archived_history_prefers_earliest_explicit_finish_across_segments() {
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
    let projected = call(
        "eventLog.projectSegments.v1",
        json!({
            "segments": [late["emittedSegments"][0]["segment"], early["emittedSegments"][0]["segment"]]
        }),
    );
    let item = projected["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["timerId"] == "t-race")
        .expect("t-race in archived history");
    assert_eq!(item["elapsedMs"], 600_000);
}

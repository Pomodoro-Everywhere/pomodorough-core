//! Sealed snapshots and their segments must match exactly, or Core refuses them.

use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const CUTOFF_MS: i64 = 2_000_000;
const NOW_MS: i64 = 6_000_000;
const FOCUS_MS: i64 = 1_500_000;

fn call(op: &str, input: &Value) -> Result<Value, String> {
    dispatch_json(op, &input.to_string())
        .map(|raw| serde_json::from_str(&raw).expect("valid json"))
        .map_err(|err| err.to_string())
}

fn focus(seq: i64, at_ms: i64, timer: &str) -> [Value; 2] {
    let event = |seq: i64, at_ms: i64, action: Value| {
        json!({
            "id": format!("event-{seq:04}"), "deviceId": "device-a",
            "originSeq": seq, "atMs": at_ms, "action": action
        })
    };
    [
        event(
            seq,
            at_ms,
            json!({
                "type": "timer.start", "timerId": timer, "phase": "focus",
                "plannedDurationMs": FOCUS_MS
            }),
        ),
        event(
            seq + 1,
            at_ms + 60_000,
            json!({ "type": "timer.finish", "timerId": timer }),
        ),
    ]
}

/// One sealed session, one retained session, and the emitted segment.
fn sealed(archived_timer: &str) -> (Value, Value) {
    let events = [
        focus(1, 1_000, archived_timer),
        focus(3, CUTOFF_MS + 1_000, "timer-live"),
    ]
    .concat();
    let output = call(
        "eventLog.compact.v1",
        &json!({
            "events": events, "compactedUpToSeq": 4, "nowMs": NOW_MS,
            "sealHistoryBeforeMs": CUTOFF_MS
        }),
    )
    .expect("compacts");
    let segments = output["emittedSegments"].as_array().expect("one segment");
    assert_eq!(segments.len(), 1);
    (output["snapshot"].clone(), segments[0]["segment"].clone())
}

/// Every operation that restores segments must give the same answer.
fn assert_refused(snapshot: &Value, segments: &Value, message: &str) {
    let base = json!({
        "snapshot": snapshot, "segments": segments, "events": [],
        "compactedUpToSeq": 4, "nowMs": NOW_MS
    });
    let mut reduce = base.clone();
    reduce.as_object_mut().unwrap().remove("compactedUpToSeq");
    let merge = json!({ "left": snapshot, "right": snapshot, "segments": segments });
    for (op, input) in [
        ("eventLog.compact.v1", &base),
        ("eventLog.reduce.v1", &reduce),
        ("eventLog.mergeSnapshots.v1", &merge),
    ] {
        let error = call(op, input).expect_err(op);
        assert!(error.contains(message), "{op}: {error}");
    }
}

fn only_segment_id(snapshot: &Value) -> String {
    let refs = snapshot["historySegments"].as_object().unwrap();
    refs.keys().next().unwrap().clone()
}

#[test]
fn the_exact_segments_are_accepted() {
    let (snapshot, segment) = sealed("timer-old");
    let output = call(
        "eventLog.compact.v1",
        &json!({
            "snapshot": snapshot, "segments": [segment], "events": [],
            "compactedUpToSeq": 4, "nowMs": NOW_MS
        }),
    )
    .expect("accepts its own segment");
    assert_eq!(output["emittedSegments"], Value::Null);
    assert_eq!(
        output["snapshot"]["historySegments"],
        snapshot["historySegments"]
    );
}

#[test]
fn missing_extra_and_duplicate_segments_are_refused() {
    let (snapshot, segment) = sealed("timer-old");
    let (_, foreign) = sealed("timer-other");
    let merge = json!({ "left": snapshot, "right": snapshot, "segments": [] });
    let error = call("eventLog.mergeSnapshots.v1", &merge).expect_err("a join needs every segment");
    assert!(error.contains("missing history segment"), "{error}");
    assert_refused(
        &snapshot,
        &json!([segment, foreign]),
        "history segment is not referenced by the snapshot",
    );
    assert_refused(
        &snapshot,
        &json!([segment, segment]),
        "duplicate history segment",
    );
}

#[test]
fn changed_evidence_no_longer_matches_the_reference() {
    let (snapshot, segment) = sealed("timer-old");
    let mut changed = segment.clone();
    let session = &mut changed["evidence"]["sessions"]["timer-old"];
    assert_eq!(session["plannedDurationMs"], FOCUS_MS);
    session["plannedDurationMs"] = json!(FOCUS_MS + 60_000);
    let error = call(
        "eventLog.reduce.v1",
        &json!({ "snapshot": snapshot, "segments": [changed], "events": [], "nowMs": NOW_MS }),
    );
    error.expect_err("a changed segment has another hash");
}

#[test]
fn a_changed_reference_is_refused() {
    let (snapshot, segment) = sealed("timer-old");
    let id = only_segment_id(&snapshot);
    let mut changed = snapshot.clone();
    changed["historySegments"][&id]["maxEndedAtMs"] = json!(CUTOFF_MS - 1);
    assert_refused(
        &changed,
        &json!([segment]),
        "history segment does not match its reference",
    );

    let mut wrong_keys = snapshot.clone();
    wrong_keys["historySegments"][&id]["timerKeysSha256"] = json!("0".repeat(64));
    assert_refused(
        &wrong_keys,
        &json!([segment]),
        "archivedTimerKeys do not match their reference",
    );
}

/// Without its real key, a pause of the sealed timer would compact and lose the pause for good.
#[test]
fn a_changed_timer_index_is_refused_without_segments() {
    let (mut snapshot, _) = sealed("timer-old");
    let id = only_segment_id(&snapshot);
    snapshot["archivedTimerKeys"][&id] = json!("00000000");
    assert_refused(
        &snapshot,
        &Value::Null,
        "archivedTimerKeys do not match their reference",
    );
}

/// A lower cutoff would accept a start that a sealed session interrupts.
#[test]
fn a_cutoff_that_does_not_cover_its_segments_is_refused() {
    let (snapshot, segment) = sealed("timer-old");
    let id = only_segment_id(&snapshot);
    let last_end = snapshot["historySegments"][&id]["maxEndedAtMs"].clone();
    for cutoff in [json!(1_000), last_end] {
        let mut changed = snapshot.clone();
        changed["historySealedBeforeMs"] = cutoff;
        for segments in [Value::Null, json!([segment])] {
            assert_refused(
                &changed,
                &segments,
                "history segment ends after historySealedBeforeMs",
            );
        }
    }
}

#[test]
fn a_malformed_task_version_is_refused() {
    let (_, segment) = sealed("timer-old");
    let project = |task: Value, version: Value| {
        let mut changed = segment.clone();
        changed["sessions"][0]["taskId"] = task;
        changed["sessions"][0]["taskVersion"] = version;
        call(
            "eventLog.projectSegments.v1",
            &json!({ "segments": [changed] }),
        )
    };
    let valid = json!({ "atMs": 1_000, "deviceId": "device-a", "id": "event-0001" });
    assert!(project(json!("task-a"), valid.clone()).is_ok());
    let error = project(Value::Null, valid.clone()).unwrap_err();
    assert!(
        error.contains("archived taskVersion needs a taskId"),
        "{error}"
    );
    for (field, value) in [
        ("atMs", json!(-1)),
        ("deviceId", json!("")),
        ("id", json!("")),
    ] {
        let mut version = valid.clone();
        version[field] = value;
        let error = project(json!("task-a"), version).unwrap_err();
        assert!(
            error.contains(&format!("archived taskVersion {field}")),
            "{error}"
        );
    }
}

#[test]
fn malformed_timer_keys_are_refused() {
    let (snapshot, segment) = sealed("timer-old");
    let id = only_segment_id(&snapshot);
    for keys in [
        "",
        "0000000",
        "ABCDEF01",
        "zzzzzzzz",
        "\u{e9}\u{e9}\u{e9}\u{e9}",
        "0000000100000000",
        "0000000000000000",
    ] {
        let mut changed = snapshot.clone();
        changed["archivedTimerKeys"][&id] = json!(keys);
        assert_refused(&changed, &json!([segment]), "invalid archivedTimerKeys");
    }
    let mut absent = snapshot.clone();
    absent.as_object_mut().unwrap().remove("archivedTimerKeys");
    assert_refused(
        &absent,
        &json!([segment]),
        "archivedTimerKeys must match historySegments",
    );
}

#[test]
fn a_timer_cannot_be_both_sealed_and_retained() {
    const REFUSED: &str = "timer is archived more than once or still retained";
    let (snapshot, segment) = sealed("timer-old");
    let segments = json!([segment]);
    let project = |snapshot: &Value| {
        let input = json!({ "snapshot": snapshot, "segments": segments });
        call("eventLog.projectSegments.v1", &input)
    };
    project(&snapshot).expect("the untouched pair projects");

    let session = &segment["evidence"]["sessions"]["timer-old"];
    let late_pause = json!({
        "id": "event-late", "deviceId": "device-a", "originSeq": 2, "atMs": 31_000,
        "action": { "type": "timer.pause", "timerId": "timer-old", "observedElapsedMs": 30_000 }
    });
    for (field, key, retained) in [
        ("sessions", "timer-old", session),
        ("dependentEvents", "event-late", &late_pause),
    ] {
        let mut both = snapshot.clone();
        both[field][key] = retained.clone();
        assert_refused(&both, &segments, REFUSED);
        let error = project(&both).expect_err(field);
        assert!(error.contains(REFUSED), "{field}: {error}");
    }
}

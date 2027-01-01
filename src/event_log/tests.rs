use serde_json::{Value, json};

use super::timeline::REPLAY_STEPS;
use crate::{dispatch_json, task};

mod endings;
mod renames;
mod seed;

const BASE_MS: i64 = 1_766_728_800_000;

fn task_id_for(title: &str) -> String {
    task::identity(title).expect("valid title").0
}

fn ev(id: &str, device: &str, origin_seq: i64, at_ms: i64, action: Value) -> Value {
    json!({
        "id": id,
        "deviceId": device,
        "originSeq": origin_seq,
        "atMs": at_ms,
        "action": action,
    })
}

fn reduce(snapshot: Option<&Value>, events: &[Value], now_ms: i64) -> Value {
    let mut req = json!({ "events": events, "nowMs": now_ms });
    if let Some(snap) = snapshot {
        req["snapshot"] = snap.clone();
    }
    let out = dispatch_json("eventLog.reduce.v1", &req.to_string()).expect("reduce ok");
    serde_json::from_str(&out).expect("valid json")
}

fn compact(snapshot: Option<&Value>, events: &[Value], up_to_seq: i64, now_ms: i64) -> Value {
    compact_with_retained(snapshot, events, up_to_seq, now_ms).0
}

fn compact_with_retained(
    snapshot: Option<&Value>,
    events: &[Value],
    up_to_seq: i64,
    now_ms: i64,
) -> (Value, Vec<Value>) {
    let mut req = json!({
        "events": events,
        "compactedUpToSeq": up_to_seq,
        "nowMs": now_ms,
    });
    if let Some(snap) = snapshot {
        req["snapshot"] = snap.clone();
    }
    let out = dispatch_json("eventLog.compact.v1", &req.to_string()).expect("compact ok");
    let parsed: Value = serde_json::from_str(&out).expect("valid json");
    let retained_ids: std::collections::BTreeSet<&str> = parsed["uncompactedEventIds"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let retained = events
        .iter()
        .filter(|e| e["id"].as_str().is_some_and(|id| retained_ids.contains(id)))
        .cloned()
        .collect();
    (parsed["snapshot"].clone(), retained)
}

fn merge_snaps(left: &Value, right: &Value) -> Value {
    let req = json!({ "left": left, "right": right });
    let out = dispatch_json("eventLog.mergeSnapshots.v1", &req.to_string()).expect("merge ok");
    let parsed: Value = serde_json::from_str(&out).expect("valid json");
    parsed["snapshot"].clone()
}

fn plan_delta(
    local_clock: Value,
    local_compacted: Value,
    remote_clock: Value,
    remote_compacted: Value,
) -> Value {
    let req = json!({
        "localClock": local_clock,
        "localCompactedClock": local_compacted,
        "remoteClock": remote_clock,
        "remoteCompactedClock": remote_compacted,
    });
    let out = dispatch_json("eventLog.planPeerDelta.v1", &req.to_string()).expect("plan ok");
    serde_json::from_str(&out).expect("valid json")
}

#[test]
fn task_focus_has_one_outcome_and_matches_replay_after_restart() {
    let task = task_id_for("Draft");
    let intent = ev(
        "intent",
        "dev-a",
        1,
        BASE_MS,
        json!({
            "type":"task.startFocus", "timerId":"focus", "taskId":task,
            "title":"Draft", "plannedDurationMs":60000
        }),
    );
    let now = BASE_MS + 2000;
    let result = reduce(None, &[intent.clone(), intent.clone()], now);
    assert_eq!(result["outcomes"]["intent"]["status"], "applied");
    assert_eq!(result["canonicalTimer"]["taskId"], task);
    assert_eq!(result["selectedTaskId"], task);
    assert_eq!(result["tasks"][0]["title"], "Draft");
    let newer = ev(
        "other",
        "dev-b",
        1,
        BASE_MS + 1000,
        json!({
            "type":"timer.start","timerId":"focus","phase":"focus","plannedDurationMs":60000
        }),
    );
    let replay = reduce(None, &[intent.clone(), newer.clone()], now);
    let snapshot = compact(None, &[newer], 1, now);
    let result = reduce(Some(&snapshot), &[intent], now);
    assert_eq!(result["tasks"], replay["tasks"]);
    assert_eq!(result["outcomes"]["intent"]["status"], "partial");
    assert_eq!(result["tasks"][0]["title"], "Draft");
    assert_eq!(result["selectedTaskId"], task);
    assert_eq!(result["canonicalTimer"], replay["canonicalTimer"]);
}

#[test]
fn incomplete_origin_cannot_claim_a_comparable_fingerprint() {
    let action = json!({"type":"pref.autoStart","enabled":true});
    let first = ev("first", "origin", 1, BASE_MS, action.clone());
    let next = ev("next", "origin", 2, BASE_MS + 1, action.clone());
    let third = ev("third", "origin", 3, BASE_MS + 2, action);
    let compare = |snapshot: Option<&Value>, events: Value| {
        let mut input = json!({"events":events,"nowMs":BASE_MS+3,"includeFingerprint":true});
        if let Some(snapshot) = snapshot {
            input["snapshot"] = snapshot.clone();
        }
        let raw = dispatch_json("eventLog.reduce.v1", &input.to_string()).unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()
    };
    let gap = compare(None, json!([next]));
    assert!(gap.get("fingerprint").is_none());
    assert_eq!(gap["vectorClock"], json!({}));
    assert_eq!(gap["autoStartBreaks"], true);
    let repaired = compare(None, json!([next, first, next]));
    assert!(repaired["fingerprint"].is_string());
    assert_eq!(repaired["vectorClock"]["origin"], 2);
    let snapshot = compact(None, std::slice::from_ref(&first), 1, BASE_MS + 3);
    let post_snap_gap = compare(Some(&snapshot), json!([third]));
    assert!(post_snap_gap.get("fingerprint").is_none());
    assert_eq!(post_snap_gap["vectorClock"], json!({"origin": 1}));
    let post_snap_repaired = compare(Some(&snapshot), json!([third, next]));
    assert!(post_snap_repaired["fingerprint"].is_string());
    assert_eq!(post_snap_repaired["vectorClock"], json!({"origin": 3}));
}

#[test]
fn fingerprint_survives_clock_skew_compaction_and_duplicate_delivery() {
    let start = ev(
        "start",
        "dev-a",
        1,
        BASE_MS,
        json!({"type":"timer.start","timerId":"focus","phase":"focus","plannedDurationMs":60000}),
    );
    let now = BASE_MS + 90000;
    let snapshot = compact(None, std::slice::from_ref(&start), 1, now);
    let fingerprint = |request: Value| {
        let raw = dispatch_json("eventLog.reduce.v1", &request.to_string()).unwrap();
        let result: Value = serde_json::from_str(&raw).unwrap();
        result["fingerprint"].as_str().unwrap().to_owned()
    };
    let before = fingerprint(json!({"events":[start],"nowMs":BASE_MS,"includeFingerprint":true}));
    let after = fingerprint(
        json!({"snapshot":snapshot,"events":[start],"nowMs":now,"includeFingerprint":true}),
    );
    assert_eq!(before, after);
    let mut changed = start;
    changed["action"]["plannedDurationMs"] = json!(120000);
    assert_ne!(
        before,
        fingerprint(json!({"events":[changed],"nowMs":now,"includeFingerprint":true}))
    );
    assert!(
        reduce(Some(&snapshot), &[], now)
            .get("fingerprint")
            .is_none()
    );
}

fn focus_start(id: &str, time: i64) -> Value {
    ev(
        id,
        id,
        1,
        BASE_MS + time,
        json!({"type":"timer.start","timerId":id,"phase":"focus","plannedDurationMs":60000}),
    )
}

fn control(kind: &str, time: i64, elapsed: i64) -> Value {
    let mut action = json!({"type":format!("timer.{kind}"),"timerId":"x"});
    if matches!(kind, "resume" | "pause" | "cancel") {
        action["observedElapsedMs"] = json!(elapsed);
    }
    ev(kind, kind, 1, BASE_MS + time, action)
}

fn restart(id: &str, time: i64, plan: i64) -> Value {
    let mut event = focus_start(id, time);
    event["action"]["timerId"] = json!("x");
    event["action"]["plannedDurationMs"] = json!(plan);
    event
}

#[test]
fn restarted_break_ignores_focus_retarget() {
    let now = BASE_MS + 40000;
    let start = focus_start("x", 0);
    let edit = ev(
        "edit",
        "editor",
        1,
        BASE_MS + 25000,
        json!({"type":"timer.retarget","timerId":"x","taskId":task_id_for("Draft")}),
    );
    let mut replacement = restart("b", 20000, 60000);
    replacement["action"]["phase"] = json!("short_break");
    let a = compact(None, &[start.clone(), edit.clone()], 2, now);
    let b = compact(None, std::slice::from_ref(&replacement), 1, now);
    let replay = reduce(None, &[start, replacement.clone(), edit], now);
    assert!(replay["canonicalTimer"]["taskId"].is_null());
    for result in [
        reduce(Some(&a), &[replacement], now),
        reduce(Some(&merge_snaps(&a, &b)), &[], now),
        reduce(Some(&merge_snaps(&b, &a)), &[], now),
    ] {
        assert_eq!(result["canonicalTimer"], replay["canonicalTimer"]);
    }
}

#[test]
fn peer_checkpoints_fit_one_merge_request() {
    let device = "d".repeat(128);
    let mut events = vec![focus_start("x", 0)];
    events.extend((1..=30000).map(|seq| {
        ev(
            &format!("{seq:0128}"),
            &device,
            seq,
            BASE_MS + seq,
            json!({"type":"timer.pause","timerId":"x","observedElapsedMs":seq}),
        )
    }));
    let (peer, _) = compact_with_retained(None, &events, 30001, BASE_MS + 31000);
    let merged = merge_snaps(&peer, &peer);
    assert_eq!(merged["sessions"], peer["sessions"]);
    let mut legacy = compact(None, &[], 0, BASE_MS);
    legacy["version"] = json!(1);
    let (upgraded, _) = compact_with_retained(Some(&legacy), &events, 30001, BASE_MS + 31000);
    assert_eq!(upgraded["sessions"], peer["sessions"]);
}

#[test]
fn oversized_observation_batch_retains_replayable_tail() {
    let device = "d".repeat(128);
    let pauses = |range: std::ops::RangeInclusive<i64>| {
        range
            .map(|seq| {
                ev(
                    &format!("{:0128}", 50000 - seq),
                    &device,
                    seq,
                    BASE_MS + seq,
                    json!({"type":"timer.pause","timerId":"x","observedElapsedMs":seq}),
                )
            })
            .collect::<Vec<_>>()
    };
    let now = BASE_MS + 50000;
    let mut prefix = vec![focus_start("x", 0)];
    prefix.extend(pauses(1..=20000));
    let base = compact(None, &prefix, 20001, now);
    drop(prefix);
    let mut tail = pauses(20000..=30000);
    tail.extend((2..=10001).map(|i| {
        ev(
            &format!("gap{i}"),
            "gap",
            i,
            BASE_MS + i,
            json!({"type":"pref.autoStart","enabled":true}),
        )
    }));
    let (next, retained) = compact_with_retained(Some(&base), &tail, 30001, now);
    let covered = next["vectorClock"][&device].as_i64().unwrap();
    assert!(covered > 20000 && covered < 30000);
    assert_eq!(retained, tail[(covered - 19999) as usize..]);
    assert_eq!(
        reduce(Some(&base), &tail, now)["canonicalTimer"],
        reduce(Some(&next), &retained, now)["canonicalTimer"]
    );
}

#[test]
fn restart_preserves_original_task_through_late_interruption() {
    let now = BASE_MS + 40000;
    let edit = |id: &str, t| {
        ev(
            id,
            id,
            1,
            BASE_MS + t,
            json!({"type":"timer.retarget","timerId":"x","taskId":task_id_for(id)}),
        )
    };
    let a = compact(None, &[focus_start("x", 0), edit("draft", 35000)], 2, now);
    let b = compact(
        None,
        &[restart("b", 20000, 60000), edit("copy", 25000)],
        2,
        now,
    );
    let c = compact(None, &[focus_start("y", 22000)], 1, now);
    let left = merge_snaps(&merge_snaps(&a, &b), &c);
    let right = merge_snaps(&a, &merge_snaps(&b, &c));
    assert_eq!(left["sessions"]["x"]["taskId"], Value::Null);
    assert_eq!(left["sessions"]["x"], right["sessions"]["x"]);
}

#[test]
fn resume_invalidates_retarget_after_completion() {
    let now = BASE_MS + 80000;
    let mut events = vec![
        focus_start("x", 0),
        control("pause", 10000, 10000),
        ev(
            "edit",
            "edit",
            1,
            BASE_MS + 70000,
            json!({"type":"timer.retarget","timerId":"x","taskId":task_id_for("draft")}),
        ),
    ];
    let snap = compact(None, &events, 3, now);
    events.push(control("resume", 15000, 10000));
    assert_eq!(
        reduce(Some(&snap), &events[3..], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn restored_timer_recovers_retarget() {
    let now = BASE_MS + 40000;
    let mut pause = control("pause", 10000, 1000);
    let mut finish = control("finish", 1000, 0);
    pause["action"]["timerId"] = json!("y");
    finish["action"]["timerId"] = json!("y");
    let a = compact(
        None,
        &[
            focus_start("x", 2000),
            ev(
                "edit",
                "edit",
                1,
                BASE_MS + 15000,
                json!({"type":"timer.retarget","timerId":"x","taskId":task_id_for("draft")}),
            ),
        ],
        2,
        now,
    );
    let b = compact(
        None,
        &[focus_start("y", 0), focus_start("x", 2000), pause],
        3,
        now,
    );
    let c = compact(None, &[focus_start("y", 0), finish], 2, now);
    let left = merge_snaps(&merge_snaps(&a, &b), &c);
    let right = merge_snaps(&a, &merge_snaps(&b, &c));
    assert_eq!(left["sessions"]["x"]["taskId"], task_id_for("draft"));
    assert_eq!(left["sessions"]["x"], right["sessions"]["x"]);
}

#[test]
fn pause_before_missing_incarnation_survives_compaction() {
    let now = BASE_MS + 40000;
    let events = [
        focus_start("y", 5000),
        restart("again", 30000, 60000),
        control("pause", 10000, 4000),
        focus_start("x", 0),
    ];
    let base = compact(None, &events[..2], 2, now);
    let (next, mut tail) = compact_with_retained(Some(&base), &events[2..3], 3, now);
    tail.push(events[3].clone());
    assert_eq!(
        reduce(Some(&next), &tail, now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn checkpoint_progress_after_dependent_break() {
    let now = BASE_MS + 90000;
    let mut child = focus_start("z", 60000);
    child["deviceId"] = json!("x");
    child["originSeq"] = json!(2);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    let finish = ev(
        "end",
        "x",
        3,
        BASE_MS + 70000,
        json!({"type":"timer.finish","timerId":"z"}),
    );
    let pref = ev(
        "pref",
        "x",
        4,
        now,
        json!({"type":"pref.autoStart","enabled":true}),
    );
    let events = [focus_start("x", 0), child, finish, pref];
    let (base, tail) = compact_with_retained(None, &events, 4, now);
    assert!(tail.is_empty());
    assert_eq!(base["vectorClock"]["x"], 4);
    for extra in [vec![], vec![control("pause", 10000, 5000)]] {
        let replay = reduce(None, &[events.to_vec(), extra.clone()].concat(), now);
        let result = reduce(Some(&base), &extra, now);
        assert_eq!(result["history"], replay["history"]);
        assert_eq!(result["canonicalTimer"], replay["canonicalTimer"]);
    }
}

#[test]
fn checkpoint_legacy_parent_requires_completion_evidence() {
    let now = BASE_MS + 80000;
    for end in [
        control("finish", 70000, 0),
        control("cancel", 70000, 5000),
        focus_start("y", 70000),
    ] {
        let mut child = focus_start("z", 65000);
        child["action"]["afterTimerId"] = json!("x");
        child["action"]["phase"] = json!("short_break");
        let events = [
            focus_start("x", 0),
            control("pause", 10000, 5000),
            end,
            child,
        ];
        let mut snap = compact(None, &events[..3], 3, now);
        snap["version"] = json!(1);
        for field in ["observations", "cancellations", "lastActivationVersion"] {
            snap["sessions"]["x"].as_object_mut().unwrap().remove(field);
        }
        assert_eq!(
            reduce(Some(&snap), &events[3..], now)["history"],
            reduce(None, &events, now)["history"]
        );
    }
}

#[test]
fn legacy_wrapper_fits_upgrade_budget() {
    let mut base = compact(None, &[], 0, BASE_MS);
    base["version"] = json!(1);
    let target = super::model::MAX_SNAPSHOT_BYTES - 12;
    let entries = (target - base.to_string().len() - 64) / 133;
    base["vectorClock"] = Value::Object(
        (0..entries)
            .map(|i| (format!("{i:0128}"), json!(1)))
            .collect(),
    );
    let rest = target - base.to_string().len();
    for n in [rest / 2, rest - rest / 2] {
        let key = format!("a{}", "x".repeat(n - 6));
        let key = if base["vectorClock"].get(&key).is_some() {
            key.replace('a', "b")
        } else {
            key
        };
        base["vectorClock"][key] = json!(1);
    }
    assert_eq!(base.to_string().len(), target);
    let upgraded = compact(Some(&base), &[], 0, BASE_MS);
    assert_eq!(upgraded["version"], 2);
    assert_eq!(compact(Some(&upgraded), &[], 0, BASE_MS), upgraded);
    assert_eq!(merge_snaps(&upgraded, &upgraded), upgraded);
    assert_eq!(
        merge_snaps(&base, &compact(None, &[], 0, BASE_MS))["version"],
        2
    );
}

#[test]
fn retained_sequence_join_is_commutative() {
    let mut child = focus_start("z", 65000);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    let left = compact(None, &[focus_start("x", 0), child], 42, BASE_MS + 70000);
    let mut right = left.clone();
    right["dependentEvents"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap()["seq"] = json!(42);
    assert_eq!(merge_snaps(&left, &right), merge_snaps(&right, &left));
}

#[test]
fn checkpoint_large_legacy_upgrade() {
    let mut base = compact(None, &[], 0, BASE_MS);
    base["version"] = json!(1);
    base["vectorClock"] = Value::Object(
        (0..66000)
            .map(|i| (format!("{i:0128}"), json!(1)))
            .collect(),
    );
    assert!(base.to_string().len() > 8 * 1024 * 1024);
    let upgraded = compact(Some(&base), &[], 0, BASE_MS);
    assert_eq!(upgraded["version"], 2);
    assert_eq!(upgraded["vectorClock"], base["vectorClock"]);
    let empty = compact(None, &[], 0, BASE_MS);
    assert_eq!(
        merge_snaps(&upgraded, &empty)["vectorClock"],
        base["vectorClock"]
    );
}

#[test]
fn legacy_break_yields_to_recovered_dependency() {
    let now = BASE_MS + 80000;
    let mut child = focus_start("z", 60000);
    child["action"]["phase"] = json!("short_break");
    let mut finish = control("finish", 70000, 10000);
    finish["action"]["timerId"] = json!("z");
    let mut events = [focus_start("x", 0), child, finish];
    let mut old = compact(None, &events, 3, now);
    old["version"] = json!(1);
    let upgraded = compact(Some(&old), &[], 3, now);
    events[1]["action"]["afterTimerId"] = json!("x");
    let current = compact(None, &events, 3, now);
    let late = [control("pause", 10000, 10000)];
    let expected = reduce(None, &[events.as_slice(), &late].concat(), now);
    assert_eq!(expected["history"], json!([]));
    for joined in [
        merge_snaps(&upgraded, &current),
        merge_snaps(&current, &upgraded),
    ] {
        for base in [&joined, &merge_snaps(&joined, &upgraded)] {
            let out = reduce(Some(base), &late, now);
            assert_eq!(out["history"], expected["history"]);
            assert_eq!(out["canonicalTimer"], expected["canonicalTimer"]);
        }
    }
}

#[test]
fn legacy_retarget_before_restart_reopens() {
    let old = legacy_checkpoint(&[focus_start("x", 0), draft_edit(5000)], true);
    let now = BASE_MS + 90000;
    let next = [restart("new", 10000, 60000)];
    let peer = compact(None, &next, 1, now);
    for base in [merge_snaps(&old, &peer), compact(Some(&old), &next, 3, now)] {
        assert_eq!(
            reduce(Some(&base), &[], now)["history"],
            reduce(None, &next, now)["history"]
        );
    }
}

#[test]
fn restart_with_retarget_does_not_import_earlier_task_baseline() {
    let old = compact(None, &[focus_start("x", 0)], 1, BASE_MS);
    let now = BASE_MS + 90000;
    let events = [restart("new", 10000, 60000), draft_edit(15000)];
    let peer = compact(None, &events, 2, now);
    let joined = merge_snaps(&old, &peer);
    assert_eq!(
        reduce(Some(&joined), &[], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn legacy_post_finish_retarget_preserves_original_task() {
    let mut start = focus_start("x", 0);
    start["action"]["taskId"] = json!(task_id_for("Original"));
    let now = BASE_MS + 85000;
    let old = legacy_checkpoint(&[start.clone(), draft_edit(20000)], true);
    let events = [start, control("finish", 10000, 0)];
    let peer = compact(None, &events, 2, now);
    let joined = merge_snaps(&old, &peer);
    assert_eq!(
        reduce(Some(&joined), &[], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn recovered_missing_task_version_preserves_baseline() {
    let mut start = focus_start("x", 0);
    start["action"]["taskId"] = json!(task_id_for("Original"));
    let edited = legacy_checkpoint(&[start.clone(), draft_edit(20000)], true);
    let events = [start, control("finish", 10000, 0)];
    let mut old = legacy_checkpoint(&events, true);
    old["sessions"]["x"]
        .as_object_mut()
        .unwrap()
        .remove("taskVersion");
    let now = BASE_MS + 85000;
    for joined in [merge_snaps(&old, &edited), merge_snaps(&edited, &old)] {
        assert_eq!(
            reduce(Some(&joined), &[], now)["history"],
            reduce(None, &events, now)["history"]
        );
    }
}

#[test]
fn omitted_task_version_cannot_retarget_restart() {
    let mut first = focus_start("x", 0);
    first["action"]["taskId"] = json!(task_id_for("Zebra"));
    let events = [first, control("finish", 20000, 0)];
    let mut old = legacy_checkpoint(&events, true);
    old["sessions"]["x"]
        .as_object_mut()
        .unwrap()
        .remove("taskVersion");
    let mut restart = focus_start("restart", 10000);
    restart["action"]["timerId"] = json!("x");
    let now = BASE_MS + 85000;
    let tail = [restart];
    let peer = compact(None, &tail, 1, now);
    let expected = reduce(None, &[events.as_slice(), &tail].concat(), now);
    for got in [
        reduce(Some(&old), &tail, now),
        reduce(Some(&merge_snaps(&old, &peer)), &[], now),
        reduce(Some(&merge_snaps(&peer, &old)), &[], now),
    ] {
        assert_eq!(got["history"], expected["history"]);
    }
}

fn on_z(mut event: Value) -> Value {
    event["action"]["timerId"] = json!("z");
    event
}

fn legacy_z(id: &str, at: i64) -> Value {
    let mut start = on_z(focus_start(id, at));
    start["action"]["phase"] = json!("short_break");
    start
}

#[test]
fn late_focus_survives_recovered_break_and_earlier_peer() {
    let now = BASE_MS + 150000;
    let mut events = [focus_start("x", 0), legacy_z("z", 60000)];
    let old = legacy_checkpoint(&events, true);
    let later = [on_z(focus_start("later", 10000))];
    let base = compact(Some(&old), &later, 3, now);
    let peer = compact(None, &[on_z(focus_start("first", 5000))], 1, now);
    events[1]["action"]["afterTimerId"] = json!("x");
    let current = compact(None, &events, 2, now);
    let tail = [control("pause", 20000, 20000)];
    let expected = reduce(None, &[&events[..], &later, &tail].concat(), now);
    for prior in [merge_snaps(&base, &peer), base] {
        let joined = merge_snaps(&prior, &current);
        assert_eq!(
            reduce(Some(&joined), &tail, now)["history"],
            expected["history"]
        );
    }
}

#[test]
fn interval_finish_survives_start_only_peer() {
    let now = BASE_MS + 150000;
    let mut events = [
        focus_start("z", 0),
        focus_start("y", 5000),
        on_z(control("finish", 10000, 0)),
        focus_start("x", 20000),
        legacy_z("again", 80000),
    ];
    let mut old = legacy_checkpoint(&events, true);
    old["sessions"]["z"]
        .as_object_mut()
        .unwrap()
        .remove("replacedSessions");
    let peer = compact(None, &events[..1], 1, now);
    events[4]["action"]["afterTimerId"] = json!("x");
    let current = compact(None, &events[3..], 2, now);
    let joined = merge_snaps(&merge_snaps(&old, &peer), &current);
    let tail = [control("pause", 30000, 10000)];
    let expected = reduce(None, &[&events[..], &tail].concat(), now);
    assert_eq!(
        reduce(Some(&joined), &tail, now)["history"],
        expected["history"]
    );
}

#[test]
fn prior_finish_survives_separation_before_start_arrives() {
    let now = BASE_MS + 150000;
    let mut events = [
        focus_start("z", 0),
        focus_start("y", 5000),
        on_z(control("finish", 10000, 0)),
        focus_start("x", 20000),
        legacy_z("again", 80000),
    ];
    let old = legacy_checkpoint(&events[3..], true);
    let base = compact(Some(&old), &events[1..3], 4, now);
    let peer = compact(None, &events[..1], 1, now);
    events[4]["action"]["afterTimerId"] = json!("x");
    let current = compact(None, &events[3..], 2, now);
    let separated = merge_snaps(&base, &current);
    let tail = [control("pause", 30000, 10000)];
    let expected = reduce(None, &[&events[..], &tail].concat(), now);
    let joined = merge_snaps(&separated, &peer);
    assert_eq!(
        reduce(Some(&joined), &tail, now)["history"],
        expected["history"]
    );
    let late = [&events[..1], &tail].concat();
    assert_eq!(
        reduce(Some(&separated), &late, now)["history"],
        expected["history"]
    );
}

#[test]
fn later_break_owns_controls_missing_its_start_on_one_peer() {
    let now = BASE_MS + 280000;
    let mut events = [
        focus_start("x", 0),
        control("pause", 10000, 10000),
        legacy_z("z", 60000),
        focus_start("second", 80000),
        legacy_z("again", 140000),
        focus_start("w", 145000),
        on_z(control("finish", 150000, 0)),
        on_z(focus_start("third", 200000)),
    ];
    let peer = compact(
        None,
        &[&events[..1], &events[2..3], &events[5..]].concat(),
        5,
        now,
    );
    events[2]["action"]["afterTimerId"] = json!("x");
    events[4]["action"]["afterTimerId"] = json!("second");
    let current = compact(None, &[&events[..1], &events[2..5]].concat(), 4, now);
    let joined = merge_snaps(&peer, &current);
    assert_eq!(
        reduce(Some(&joined), &events[1..2], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn clear_survives_rejected_break() {
    for at in [16000, 70000] {
        let now = BASE_MS + 150000;
        let mut clear = on_z(control("clear", at, 0));
        clear["action"] = json!({"type":"timer.clear","timerId":"z"});
        let mut events = [
            focus_start("x", 0),
            control("pause", 5000, 5000),
            focus_start("z", 10000),
            on_z(control("finish", 15000, 0)),
            clear,
            legacy_z("again", 60000),
        ];
        let old = legacy_checkpoint(&[&events[..1], &events[5..]].concat(), true);
        let base = compact(Some(&old), &events[2..5], 5, now);
        events[5]["action"]["afterTimerId"] = json!("x");
        let current = compact(None, &[&events[..1], &events[5..]].concat(), 2, now);
        let joined = merge_snaps(&base, &current);
        assert_eq!(
            reduce(Some(&joined), &events[1..2], now)["canonicalTimer"],
            reduce(None, &events, now)["canonicalTimer"],
            "{at}"
        );
    }
}

fn conditional_z(id: &str, at: i64, parent: &str) -> Value {
    let mut event = legacy_z(id, at);
    event["action"]["afterTimerId"] = json!(parent);
    event
}

#[test]
fn late_control_outcome_before_compacted_restart_matches_replay() {
    let now = BASE_MS + 150000;
    let events = [
        focus_start("x", 0),
        conditional_z("z", 60000, "x"),
        on_z(control("pause", 80000, 20000)),
        on_z(focus_start("restart", 90000)),
    ];
    let (base, retained) = compact_with_retained(None, &events, 4, now);
    for kind in ["finish", "pause"] {
        let mut late = on_z(control(kind, 75000, 15000));
        late["id"] = json!("late");
        late["deviceId"] = json!("offline");
        let tail = [late];
        let expected = reduce(None, &[&events[..], &tail].concat(), now);
        let actual = reduce(Some(&base), &[&retained[..], &tail].concat(), now);
        assert_eq!(expected["outcomes"]["late"]["status"], "applied");
        assert_eq!(actual["outcomes"]["late"], expected["outcomes"]["late"]);
    }
}

#[test]
fn late_control_outcome_before_recovered_resume_matches_replay() {
    let now = BASE_MS + 150000;
    let mut events = [
        focus_start("x", 0),
        legacy_z("z", 60000),
        on_z(control("resume", 80000, 20000)),
    ];
    let old = legacy_checkpoint(&events, true);
    events[1] = conditional_z("z", 60000, "x");
    let joined = merge_snaps(&old, &compact(None, &events[..2], 2, now));
    for kind in ["pause", "cancel"] {
        let tail = [on_z(control(kind, 75000, 15000))];
        let expected = reduce(None, &[&events[..], &tail].concat(), now);
        let actual = reduce(Some(&joined), &tail, now);
        assert_eq!(expected["outcomes"][kind]["status"], "applied");
        assert_eq!(actual["outcomes"][kind], expected["outcomes"][kind]);
    }
}

#[test]
fn recovered_finish_precedes_earlier_dependency() {
    let now = BASE_MS + 150000;
    let x = focus_start("x", 20000);
    let old = legacy_checkpoint(&[x.clone(), legacy_z("again", 80000)], true);
    let finish = on_z(control("finish", 10000, 0));
    let base = compact(Some(&old), std::slice::from_ref(&finish), 3, now);
    let current = [x, conditional_z("again", 80000, "x")];
    let separated = merge_snaps(&base, &compact(None, &current, 2, now));
    let start = [focus_start("z", 0)];
    let joined = merge_snaps(&separated, &compact(None, &start, 1, now));
    let mut b = conditional_z("b", 15000, "z");
    b["action"]["timerId"] = json!("b");
    let tail = [b];
    let all = [&start[..], &[finish], &tail, &current].concat();
    assert_eq!(
        reduce(Some(&joined), &tail, now)["history"],
        reduce(None, &all, now)["history"]
    );
}

#[test]
fn rejected_break_does_not_erase_controls_across_restart() {
    let now = BASE_MS + 200000;
    let x = focus_start("x", 20000);
    let old = legacy_checkpoint(&[x.clone(), legacy_z("again", 80000)], true);
    let controls = [
        focus_start("y", 5000),
        on_z(control("finish", 10000, 0)),
        on_z(control("clear", 110000, 0)),
    ];
    let base = compact(Some(&old), &controls, 5, now);
    let current = [x, conditional_z("again", 80000, "x")];
    let separated = merge_snaps(&base, &compact(None, &current, 2, now));
    let peer = [focus_start("z", 0), on_z(focus_start("third", 100000))];
    let joined = merge_snaps(&separated, &compact(None, &peer, 2, now));
    let tail = [control("pause", 30000, 10000)];
    let all = [&peer[..], &controls, &current, &tail].concat();
    let expected = reduce(None, &all, now);
    let actual = reduce(Some(&joined), &tail, now);
    assert_eq!(actual["history"], expected["history"]);
    assert_eq!(actual["canonicalTimer"], expected["canonicalTimer"]);
}

#[test]
fn rejected_break_returns_finish_to_surviving_start() {
    let now = BASE_MS + 280000;
    let peer = [
        focus_start("z", 60000),
        focus_start("w", 145000),
        on_z(control("finish", 150000, 0)),
        on_z(focus_start("third", 200000)),
    ];
    let current = [focus_start("x", 80000), conditional_z("again", 140000, "x")];
    let joined = merge_snaps(
        &compact(None, &peer, 4, now),
        &compact(None, &current, 2, now),
    );
    let tail = [control("pause", 90000, 10000)];
    let all = [&peer[..], &current, &tail].concat();
    assert_eq!(
        reduce(Some(&joined), &tail, now)["history"],
        reduce(None, &all, now)["history"]
    );
}

#[test]
fn rejected_legacy_break_returns_post_start_finish() {
    let now = BASE_MS + 150000;
    let old = legacy_checkpoint(&[focus_start("x", 0), legacy_z("again", 60000)], true);
    let prior = [
        focus_start("z", 10000),
        focus_start("y", 15000),
        on_z(control("finish", 70000, 0)),
    ];
    let base = compact(Some(&old), &prior, 5, now);
    let current = [focus_start("x", 0), conditional_z("again", 60000, "x")];
    let joined = merge_snaps(&base, &compact(None, &current, 2, now));
    let tail = [control("pause", 5000, 5000)];
    let all = [&prior[..], &current, &tail].concat();
    assert_eq!(
        reduce(Some(&joined), &tail, now)["history"],
        reduce(None, &all, now)["history"]
    );
}

#[test]
fn cancel_before_compacted_finish_matches_replay() {
    let now = BASE_MS + 150000;
    let prior = [focus_start("x", 0), control("finish", 80000, 0)];
    let tail = [control("cancel", 30000, 30000)];
    let expected = reduce(None, &[&prior[..], &tail].concat(), now);
    let actual = reduce(Some(&compact(None, &prior, 2, now)), &tail, now);
    assert_eq!(actual["outcomes"]["cancel"], expected["outcomes"]["cancel"]);
    assert_eq!(actual["history"], expected["history"]);
}

#[test]
fn restarted_conditional_pause_blocks_nested_break() {
    check_nested_break(false);
}

#[test]
fn conditional_focus_preserves_nested_pause() {
    check_nested_break(true);
}

fn check_nested_break(conditional: bool) {
    let now = BASE_MS + 250000;
    let mut prior = [
        focus_start("x", 0),
        legacy_z("again", 60000),
        on_z(control("pause", 70000, 10000)),
        focus_start("y", 125000),
    ];
    let old = nested_legacy_checkpoint(&prior, now);
    prior[1] = conditional_z("again", 60000, "x");
    let mut next = [on_z(focus_start(
        "third",
        if conditional { 190000 } else { 150000 },
    ))];
    let peer = compact(None, &next, 1, now);
    let current = if conditional {
        next[0]["action"]["afterTimerId"] = json!("y");
        compact(
            None,
            &[
                prior[0].clone(),
                prior[1].clone(),
                prior[3].clone(),
                next[0].clone(),
            ],
            4,
            now,
        )
    } else {
        compact(None, &prior[..2], 2, now)
    };
    let mut b = conditional_z("b", 123000, "z");
    b["action"]["timerId"] = json!("b");
    let tail = [b];
    let expected = reduce(None, &[&prior[..], &next, &tail].concat(), now);
    for base in [
        merge_snaps(&merge_snaps(&old, &peer), &current),
        merge_snaps(&merge_snaps(&old, &current), &peer),
    ] {
        let actual = reduce(Some(&base), &tail, now);
        assert_eq!(actual["outcomes"]["b"], expected["outcomes"]["b"]);
        assert_eq!(actual["history"], expected["history"]);
    }
}

fn nested_legacy_checkpoint(prior: &[Value], now: i64) -> Value {
    let mut old = compact(None, prior, 4, now);
    old["version"] = json!(1);
    for session in old["sessions"].as_object_mut().unwrap().values_mut() {
        for field in [
            "observations",
            "cancellations",
            "taskEdits",
            "lastActivationVersion",
        ] {
            session.as_object_mut().unwrap().remove(field);
        }
    }
    old
}

#[test]
fn legacy_retarget_after_restart_is_not_archived() {
    let old = legacy_checkpoint(&[focus_start("x", 0), draft_edit(30000)], false);
    let next = compact(None, &[restart("next", 20000, 60000)], 1, BASE_MS + 85000);
    let joined = merge_snaps(&old, &next);
    let prior = &joined["sessions"]["x"]["replacedSessions"][0];
    assert!(prior["taskId"].is_null());
    assert_eq!(prior["taskVersion"], prior["startedVersion"]);
}

#[test]
fn later_legacy_pause_does_not_shorten_earlier_finish() {
    let first = focus_start("x", 0);
    let mut later = control("finish", 20000, 0);
    later["id"] = json!("later");
    later["deviceId"] = json!("later");
    let old = legacy_checkpoint(
        &[first.clone(), control("pause", 15000, 5000), later],
        false,
    );
    let next = compact(
        None,
        &[first, control("finish", 10000, 0)],
        2,
        BASE_MS + 85000,
    );
    for joined in [merge_snaps(&old, &next), merge_snaps(&next, &old)] {
        assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 10000);
    }
}

#[test]
fn dated_pause_beats_inferred_legacy_elapsed() {
    let now = BASE_MS + 150000;
    let first = focus_start("x", 0);
    let a = compact(None, &[first.clone(), control("finish", 70000, 0)], 2, now);
    let old = |id: &str, at, elapsed| {
        let mut pause = control("pause", at, elapsed);
        let mut finish = control("finish", at + 15000, 0);
        for (kind, event) in [("p", &mut pause), ("f", &mut finish)] {
            event["id"] = json!(format!("{kind}{id}"));
            event["deviceId"] = event["id"].clone();
        }
        legacy_checkpoint(&[first.clone(), pause, finish], false)
    };
    let b = old("b", 75000, 10000);
    let d = old("d", 65000, 20000);
    let pause = control("pause", 5000, 5000);
    let c = compact(None, &[first.clone(), pause.clone()], 2, now);
    let ab = merge_snaps(&a, &b);
    for base in [
        merge_snaps(&ab, &c),
        merge_snaps(&a, &merge_snaps(&b, &c)),
        merge_snaps(&merge_snaps(&a, &c), &b),
    ] {
        assert_eq!(
            reduce(Some(&base), &[], now)["history"][0]["elapsedMs"],
            5000
        );
    }
    assert_eq!(
        reduce(Some(&ab), &[pause], now)["history"][0]["elapsedMs"],
        5000
    );
    assert_eq!(
        merge_snaps(&ab, &d)["sessions"],
        merge_snaps(&merge_snaps(&a, &d), &b)["sessions"]
    );
}

#[test]
fn earlier_live_finish_accepts_dated_pause() {
    let now = BASE_MS + 150000;
    let first = focus_start("x", 0);
    let mut later = control("finish", 50000, 0);
    later["id"] = json!("later");
    later["deviceId"] = json!("later");
    for end in [later, focus_start("y", 50000)] {
        let base = legacy_checkpoint(&[first.clone(), control("pause", 30000, 10000), end], false);
        let earlier = compact(Some(&base), &[control("finish", 20000, 0)], 4, now);
        assert_eq!(earlier["sessions"]["x"]["elapsedAtAnchorMs"], 20000);
        let mut pause = control("pause", 5000, 5000);
        pause["deviceId"] = json!("early");
        pause["id"] = json!("early");
        assert_eq!(
            reduce(Some(&earlier), &[pause], now)["history"][0]["elapsedMs"],
            5000
        );
    }
}

#[test]
fn archived_restart_keeps_intermediate_edit() {
    let now = BASE_MS + 150000;
    let a = compact(
        None,
        &[restart("first", 0, 300000), draft_edit(80000)],
        2,
        now,
    );
    let b = compact(None, &[restart("second", 75000, 60000)], 1, now);
    let c = compact(None, &[restart("third", 95000, 60000)], 1, now);
    for base in [
        merge_snaps(&merge_snaps(&a, &b), &c),
        merge_snaps(&a, &merge_snaps(&b, &c)),
    ] {
        assert_eq!(
            base["sessions"]["x"]["replacedSessions"][1]["taskId"],
            task_id_for("Draft")
        );
    }
}

#[test]
fn archived_restart_bounds_prior_terminal() {
    let now = BASE_MS + 150000;
    let c = compact(None, &[restart("next", 20000, 60000)], 1, now);
    for displaced in [false, true] {
        let mut prior = vec![focus_start("x", 0)];
        if displaced {
            prior.push(focus_start("y", 15000));
        }
        let a = compact(None, &prior, prior.len() as i64, now);
        prior.push(control("pause", 30000, 15000));
        let b = compact(None, &prior, prior.len() as i64, now);
        assert_eq!(
            merge_snaps(&merge_snaps(&a, &b), &c)["sessions"]["x"]["replacedSessions"],
            merge_snaps(&a, &merge_snaps(&b, &c))["sessions"]["x"]["replacedSessions"]
        );
    }
}

#[test]
fn archived_cancellation_is_stable() {
    let now = BASE_MS + 150000;
    let prior = [focus_start("x", 0), control("cancel", 10000, 10000)];
    let a = compact(None, &prior, 2, now);
    let c = compact(None, &[restart("next", 20000, 60000)], 1, now);
    for kind in ["pause", "resume"] {
        let b = compact(
            None,
            &[&prior[..], &[control(kind, 30000, 10000)]].concat(),
            3,
            now,
        );
        assert_eq!(
            merge_snaps(&merge_snaps(&a, &b), &c)["sessions"],
            merge_snaps(&a, &merge_snaps(&b, &c))["sessions"]
        );
    }
}

#[test]
fn rejected_restart_with_late_finish_converges() {
    let now = BASE_MS + 150000;
    let parent = legacy_z("parent", 0);
    let mut second = restart("next", 65000, 60000);
    let start = focus_start("x", 61000);
    let a = legacy_checkpoint(
        &[
            start.clone(),
            control("pause", 62000, 1000),
            focus_start("y", 130000),
        ],
        false,
    );
    let d = compact(None, &[start, control("finish", 70000, 0)], 2, now);
    let b = legacy_checkpoint(&[parent.clone(), second.clone()], false);
    second["action"]["afterTimerId"] = json!("z");
    let c = compact(None, &[parent, second], 2, now);
    let mut tail = on_z(control("pause", 5000, 5000));
    tail["id"] = json!("late");
    tail["deviceId"] = json!("late");
    let left = merge_snaps(&merge_snaps(&a, &d), &b);
    let right = merge_snaps(&a, &merge_snaps(&d, &b));
    let project = |base: &Value| {
        reduce(
            Some(&merge_snaps(base, &c)),
            std::slice::from_ref(&tail),
            now,
        )
    };
    assert_eq!(project(&left)["history"], project(&right)["history"]);
    assert_eq!(left["sessions"], right["sessions"]);
}

#[test]
fn rejected_restart_restores_displaced_legacy_pause() {
    let now = BASE_MS + 150000;
    let parent = legacy_z("parent", 0);
    let mut second = restart("next", 65000, 60000);
    let original = [
        focus_start("x", 61000),
        control("pause", 62000, 1000),
        focus_start("y", 130000),
    ];
    let a = legacy_checkpoint(&original, false);
    let b = legacy_checkpoint(&[parent.clone(), second.clone()], false);
    second["action"]["afterTimerId"] = json!("z");
    let c = compact(None, &[parent.clone(), second.clone()], 2, now);
    let mut tail = on_z(control("pause", 5000, 5000));
    tail["id"] = json!("late");
    tail["deviceId"] = json!("late");
    let expected = reduce(
        None,
        &[&original[..], &[parent, second, tail.clone()]].concat(),
        now,
    );
    let base = merge_snaps(&merge_snaps(&a, &b), &c);
    assert_eq!(
        reduce(Some(&base), &[tail], now)["history"],
        expected["history"]
    );
}

#[test]
fn rejected_restart_replays_task_edits() {
    let now = BASE_MS + 150000;
    let parent = legacy_z("parent", 10000);
    let mut second = restart("next", 75000, 60000);
    let mut first = restart("first", 0, 300000);
    first["action"]["taskId"] = json!(task_id_for("Other"));
    let original = [
        first,
        control("pause", 5000, 5000),
        control("resume", 71000, 5000),
        draft_edit(80000),
    ];
    let a = compact(None, &original, 4, now);
    let b = legacy_checkpoint(&[parent.clone(), second.clone()], false);
    second["action"]["afterTimerId"] = json!("z");
    let c = compact(None, &[parent.clone(), second.clone()], 2, now);
    let mut tail = on_z(control("pause", 15000, 5000));
    tail["id"] = json!("late");
    tail["deviceId"] = json!("late");
    let expected = reduce(
        None,
        &[&original[..], &[parent, second, tail.clone()]].concat(),
        now,
    );
    let base = merge_snaps(&merge_snaps(&a, &b), &c);
    assert_eq!(
        reduce(Some(&base), &[tail], now)["canonicalTimer"],
        expected["canonicalTimer"]
    );
}

#[test]
fn earlier_finish_keeps_its_own_activation() {
    let now = BASE_MS + 150000;
    let first = focus_start("x", 0);
    let a = compact(None, &[first.clone(), control("finish", 20000, 0)], 2, now);
    let mut later = control("finish", 50000, 0);
    later["id"] = json!("later");
    later["deviceId"] = json!("later");
    let b = legacy_checkpoint(&[first.clone(), later], false);
    let pause = control("pause", 5000, 5000);
    let c = compact(None, &[first, pause.clone()], 2, now);
    let base = merge_snaps(&a, &b);
    assert_eq!(
        reduce(Some(&base), &[pause], now)["history"][0]["elapsedMs"],
        5000
    );
    assert_eq!(
        reduce(Some(&merge_snaps(&base, &c)), &[], now)["history"][0]["elapsedMs"],
        5000
    );
}

#[test]
fn retarget_outcome_uses_legacy_pause_evidence() {
    let now = BASE_MS + 200000;
    for cancelled in [true, false] {
        let end = if cancelled {
            control("cancel", 80000, 10000)
        } else {
            focus_start("y", 80000)
        };
        let mut events = vec![focus_start("x", 0), control("pause", 10000, 10000), end];
        let mut base = legacy_checkpoint(&events, false);
        if !cancelled {
            let resume = control("resume", 90000, 10000);
            base = compact(Some(&base), std::slice::from_ref(&resume), 4, now);
            events.push(resume);
        }
        events.push(draft_edit(70000));
        let expected = reduce(None, &events, now);
        let actual = reduce(Some(&base), &[draft_edit(70000)], now);
        assert_eq!(actual["outcomes"]["edit"], expected["outcomes"]["edit"]);
        assert_eq!(actual["history"], expected["history"]);
    }
}

#[test]
fn rejected_focus_restores_prior_session() {
    let now = BASE_MS + 150000;
    let first = focus_start("x", 0);
    let brk = legacy_z("brk", 10000);
    let mut second = restart("second", 75000, 60000);
    let old = legacy_checkpoint(&[brk.clone(), second.clone()], true);
    second["action"]["afterTimerId"] = json!("z");
    let peer = compact(None, std::slice::from_ref(&first), 1, now);
    let current = compact(None, &[brk.clone(), second.clone()], 2, now);
    let tail = on_z(control("pause", 20000, 10000));
    let expected = reduce(None, &[first, brk, second, tail.clone()], now);
    for base in [
        merge_snaps(&merge_snaps(&peer, &old), &current),
        merge_snaps(&peer, &merge_snaps(&old, &current)),
    ] {
        let actual = reduce(Some(&base), std::slice::from_ref(&tail), now);
        assert_eq!(actual["history"], expected["history"]);
    }
}

#[test]
fn legacy_cancel_with_later_resume_blocks_break() {
    check_incomplete_parent("cancel", "resume");
}

#[test]
fn legacy_finish_with_earlier_finish_blocks_break() {
    check_incomplete_parent("finish", "finish");
}

fn check_incomplete_parent(kind: &str, other: &str) {
    let now = BASE_MS + 150000;
    let prior = [
        focus_start("x", 0),
        control("pause", 10000, 10000),
        control(kind, 80000, 10000),
    ];
    let old = legacy_checkpoint(&prior, false);
    let mut earlier = control(other, 70000, 10000);
    earlier["id"] = json!("earlier");
    earlier["deviceId"] = json!("earlier");
    let peer = compact(None, &[prior[0].clone(), earlier.clone()], 2, now);
    let next = compact(None, &[restart("second", 100000, 60000)], 1, now);
    let tail = [conditional_z("z", 65000, "x")];
    let expected = reduce(None, &[&prior[..], &[earlier], &tail].concat(), now);
    let joined = merge_snaps(&old, &peer);
    for base in [
        &joined,
        &merge_snaps(&joined, &next),
        &merge_snaps(&old, &merge_snaps(&peer, &next)),
    ] {
        let actual = reduce(Some(base), &tail, now);
        assert_eq!(actual["outcomes"]["z"], expected["outcomes"]["z"]);
    }
    assert_eq!(
        merge_snaps(&joined, &next),
        merge_snaps(&old, &merge_snaps(&peer, &next))
    );
}

#[test]
fn compacted_retarget_outcome_matches_replay() {
    for (prior, at) in [
        (
            vec![focus_start("x", 0), control("finish", 80000, 0)],
            70000,
        ),
        (
            vec![
                focus_start("x", 0),
                control("cancel", 30000, 30000),
                control("resume", 50000, 30000),
            ],
            40000,
        ),
    ] {
        let now = BASE_MS + 150000;
        let edit = [draft_edit(at)];
        let expected = reduce(None, &[&prior[..], &edit].concat(), now);
        let base = compact(None, &prior, prior.len() as i64, now);
        let actual = reduce(Some(&base), &edit, now);
        assert_eq!(actual["outcomes"]["edit"], expected["outcomes"]["edit"]);
        assert_eq!(actual["history"], expected["history"]);
    }
}

#[test]
fn incomplete_legacy_terminal_blocks_earlier_break() {
    let now = BASE_MS + 150000;
    for kind in ["cancel", "finish"] {
        let prior = [
            focus_start("x", 0),
            control("pause", 10000, 10000),
            control(kind, 80000, 10000),
        ];
        let old = legacy_checkpoint(&prior, false);
        let tail = [conditional_z("z", 65000, "x")];
        let expected = reduce(None, &[&prior[..], &tail].concat(), now);
        let next = [restart("second", 100000, 60000)];
        for base in [
            merge_snaps(&old, &compact(None, &prior[..1], 1, now)),
            compact(Some(&old), &next, 4, now),
            merge_snaps(&old, &compact(None, &next, 1, now)),
        ] {
            let actual = reduce(Some(&base), &tail, now);
            assert_eq!(actual["outcomes"]["z"], expected["outcomes"]["z"], "{kind}");
        }
    }
}

#[test]
fn legacy_pause_survives_both_restart_merge_groupings() {
    let now = BASE_MS + 150000;
    let prior = [
        focus_start("x", 0),
        control("pause", 10000, 10000),
        focus_start("y", 70000),
    ];
    let next = [restart("second", 100000, 60000)];
    let a = legacy_checkpoint(&prior, false);
    let b = compact(None, &prior[..1], 1, now);
    let c = compact(None, &next, 1, now);
    let left = merge_snaps(&merge_snaps(&a, &b), &c);
    let right = merge_snaps(&a, &merge_snaps(&b, &c));
    let tail = [conditional_z("z", 65000, "x")];
    let expected = reduce(None, &[&prior[..], &next, &tail].concat(), now);
    assert_eq!(
        reduce(Some(&right), &tail, now)["history"],
        expected["history"]
    );
    assert_eq!(left, right);
}

#[test]
fn resumed_legacy_parent_completes_before_restart() {
    let now = BASE_MS + 150000;
    let prior = [
        focus_start("x", 0),
        control("pause", 10000, 10000),
        focus_start("y", 20000),
    ];
    let old = legacy_checkpoint(&prior, false);
    let next = [
        control("resume", 30000, 10000),
        restart("second", 100000, 60000),
    ];
    let base = compact(Some(&old), &next, 5, now);
    let tail = [conditional_z("z", 90000, "x")];
    let expected = reduce(None, &[&prior[..], &next, &tail].concat(), now);
    assert_eq!(
        reduce(Some(&base), &tail, now)["history"],
        expected["history"]
    );
}

#[test]
fn rejected_legacy_break_returns_unanchored_controls() {
    let now = BASE_MS + 150000;
    for kind in ["cancel", "pause", "resume", "finish"] {
        let mut events = vec![focus_start("x", 0), legacy_z("again", 60000)];
        if kind == "finish" {
            events.push(on_z(control("pause", 62000, 2000)));
        }
        events.push(on_z(control(kind, 65000, 5000)));
        let mut old = legacy_checkpoint(&events, true);
        let z = old["sessions"]["z"].as_object_mut().unwrap();
        for field in ["observations", "cancellations", "legacyCancellations"] {
            z.remove(field);
        }
        events[1] = conditional_z("again", 60000, "x");
        let current = compact(None, &events[..2], 2, now);
        let peer = [focus_start("z", 10000)];
        let joined = merge_snaps(&merge_snaps(&old, &current), &compact(None, &peer, 1, now));
        let mut tail = control("pause", 5000, 5000);
        tail["id"] = json!("parent-pause");
        tail["deviceId"] = json!("parent-pause");
        events.extend(peer);
        events.push(tail.clone());
        let expected = reduce(None, &events, now);
        let actual = reduce(Some(&joined), &[tail], now);
        assert_eq!(actual["history"], expected["history"], "{kind}");
        assert_eq!(
            actual["canonicalTimer"], expected["canonicalTimer"],
            "{kind}"
        );
    }
}

#[test]
fn displaced_legacy_pause_blocks_break_after_later_control() {
    let now = BASE_MS + 150000;
    let prior = [
        focus_start("x", 0),
        control("pause", 10000, 10000),
        focus_start("y", 70000),
    ];
    let old = legacy_checkpoint(&prior, false);
    for next in [
        control("resume", 80000, 10000),
        restart("second", 100000, 60000),
    ] {
        let base = compact(Some(&old), std::slice::from_ref(&next), 4, now);
        let tail = [conditional_z("z", 65000, "x")];
        let all = [&prior[..], &[next], &tail].concat();
        assert_eq!(
            reduce(Some(&base), &tail, now)["history"],
            reduce(None, &all, now)["history"]
        );
    }
}

fn check_break_interval(kind: &str, restart: bool) {
    let now = BASE_MS + 280000;
    let mut events = vec![
        focus_start("x", 0),
        legacy_z("z", 60000),
        focus_start("y", 65000),
        on_z(control(kind, 70000, 5000)),
        focus_start("second", 80000),
        legacy_z("again", 140000),
    ];
    let mut old = legacy_checkpoint(&events, true);
    old["sessions"]["z"]
        .as_object_mut()
        .unwrap()
        .remove("replacedSessions");
    let legacy = events[1].clone();
    events[1]["action"]["afterTimerId"] = json!("x");
    events[5]["action"]["afterTimerId"] = json!("second");
    let current = compact(None, &[&events[..2], &events[4..]].concat(), 4, now);
    let mut joined = merge_snaps(&old, &current);
    if restart {
        let next = on_z(focus_start("third", 200000));
        let peer = compact(None, &[events[0].clone(), legacy, next.clone()], 3, now);
        joined = merge_snaps(&joined, &peer);
        events.push(next);
    }
    assert_eq!(
        reduce(Some(&joined), &[], now)["history"],
        reduce(None, &events, now)["history"],
        "{kind}"
    );
}

#[test]
fn intervals_combine_across_recovered_children_and_restart() {
    check_break_interval("finish", true);
}

#[test]
fn interval_stops_interrupt_other_timers() {
    for kind in ["pause", "cancel"] {
        check_break_interval(kind, false);
    }
}

#[test]
fn reused_break_depends_only_on_its_own_parent() {
    let now = BASE_MS + 200000;
    let mut events = [
        focus_start("x", 0),
        focus_start("z", 60000),
        focus_start("y", 65000),
        control("finish", 70000, 10000),
        focus_start("second", 80000),
        focus_start("again", 140000),
    ];
    for i in [1, 5] {
        events[i]["action"]["phase"] = json!("short_break");
        events[i]["action"]["timerId"] = json!("z");
    }
    events[3]["action"]["timerId"] = json!("z");
    let mut old = legacy_checkpoint(&events, true);
    old["sessions"]["z"]
        .as_object_mut()
        .unwrap()
        .remove("replacedSessions");
    events[1]["action"]["afterTimerId"] = json!("x");
    events[5]["action"]["afterTimerId"] = json!("second");
    let current = compact(None, &[&events[..2], &events[4..]].concat(), 4, now);
    for (parent, time) in [("second", 100000), ("x", 20000)] {
        let mut pause = control("pause", time, 20000);
        pause["action"]["timerId"] = json!(parent);
        let tail = [pause];
        let expected = reduce(None, &[events.as_slice(), &tail].concat(), now);
        for joined in [merge_snaps(&old, &current), merge_snaps(&current, &old)] {
            assert_eq!(
                reduce(Some(&joined), &tail, now)["history"],
                expected["history"],
                "{parent}"
            );
        }
    }
}

#[test]
fn recovered_child_must_not_overlap_live_start() {
    let (mut base, _) = recovered_break();
    base["sessions"]["z"] = base["recoveredChildren"]["z"].clone();
    let req = json!({"snapshot":base, "events":[], "nowMs":BASE_MS + 85000});
    assert!(dispatch_json("eventLog.reduce.v1", &req.to_string()).is_err());
}

#[test]
fn legacy_break_cannot_interrupt_focus_after_dependency_recovery() {
    let now = BASE_MS + 220000;
    let parent = focus_start("second", 80000);
    let focus = focus_start("x", 100000);
    let child = conditional_z("again", 140000, "second");
    let a = compact(None, std::slice::from_ref(&focus), 1, now);
    let mut b = compact(None, &[parent.clone(), legacy_z("again", 140000)], 2, now);
    b["version"] = json!(1);
    let c = compact(None, &[parent.clone(), child.clone()], 2, now);
    assert_eq!(b["vectorClock"]["again"], 1);
    assert!(b["dependentEvents"]["again"].is_null());
    assert_eq!(b["sessions"]["z"]["startedAtMs"], BASE_MS + 140000);
    assert_eq!(c["dependentEvents"]["again"], child);
    let joined = merge_snaps(&merge_snaps(&a, &b), &c);
    let expected = reduce(None, &[parent, focus, child], now);
    assert_eq!(
        reduce(Some(&joined), &[], now)["history"],
        expected["history"]
    );
}

#[test]
fn recovered_child_requires_matching_dependency() {
    let (mut base, _) = recovered_break();
    assert!(base["recoveredChildren"]["z"].is_object());
    base["recoveredChildren"]["z"]["timerId"] = json!("x");
    let req = json!({"snapshot":base, "events":[], "nowMs":BASE_MS + 85000});
    assert!(dispatch_json("eventLog.reduce.v1", &req.to_string()).is_err());
}

#[test]
fn recovered_break_keeps_earlier_compacted_focus() {
    let (base, mut events) = recovered_break();
    let mut focus = focus_start("other", 5000);
    focus["action"]["timerId"] = json!("z");
    let now = BASE_MS + 85000;
    let tail = [focus];
    events.extend_from_slice(&tail);
    let peer = compact(None, &tail, 1, now);
    let expected = reduce(None, &events, now);
    let current = compact(None, &events[..2], 2, now);
    events[1]["action"]
        .as_object_mut()
        .unwrap()
        .remove("afterTimerId");
    let old = legacy_checkpoint(&events[..2], true);
    for checkpoint in [
        merge_snaps(&merge_snaps(&old, &peer), &current),
        compact(Some(&base), &tail, 3, now),
        merge_snaps(&base, &peer),
        merge_snaps(&peer, &base),
    ] {
        assert_eq!(
            reduce(Some(&checkpoint), &[], now)["history"],
            expected["history"]
        );
    }
}

#[test]
fn recovered_break_keeps_legacy_finish_before_restart() {
    let now = BASE_MS + 100000;
    let mut child = focus_start("z", 60000);
    child["action"]["phase"] = json!("short_break");
    let mut finish = control("finish", 70000, 10000);
    finish["action"]["timerId"] = json!("z");
    let mut later = focus_start("later", 90000);
    later["action"]["timerId"] = json!("z");
    let mut events = [
        focus_start("x", 0),
        child,
        focus_start("y", 65000),
        finish,
        later,
    ];
    let old = legacy_checkpoint(&events[..4], true);
    events[1]["action"]["afterTimerId"] = json!("x");
    let current = compact(None, &events[..2], 2, now);
    let peer = compact(None, &events[4..], 1, now);
    for joined in [
        merge_snaps(&merge_snaps(&old, &peer), &current),
        merge_snaps(&merge_snaps(&old, &current), &peer),
    ] {
        assert_eq!(
            reduce(Some(&joined), &[], now)["history"],
            reduce(None, &events, now)["history"]
        );
    }
}

fn recovered_break() -> (Value, Vec<Value>) {
    let mut events = vec![focus_start("x", 0), focus_start("z", 60000)];
    events[1]["action"]["phase"] = json!("short_break");
    let old = legacy_checkpoint(&events, true);
    events[1]["action"]["afterTimerId"] = json!("x");
    let current = compact(None, &events, 2, BASE_MS + 85000);
    (merge_snaps(&old, &current), events)
}

#[test]
fn rejected_break_cannot_replace_earlier_focus() {
    let (base, mut events) = recovered_break();
    let mut focus = focus_start("other", 5000);
    focus["action"]["timerId"] = json!("z");
    let tail = [focus, control("pause", 10000, 5000)];
    events.extend_from_slice(&tail);
    let now = BASE_MS + 85000;
    assert_eq!(
        reduce(Some(&base), &tail, now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn rejected_break_cannot_interrupt_parent_after_restart() {
    let (base, mut events) = recovered_break();
    let mut focus = focus_start("later", 90000);
    focus["action"]["timerId"] = json!("z");
    let tail = [
        control("pause", 10000, 10000),
        control("resume", 20000, 10000),
        focus,
    ];
    events.extend_from_slice(&tail);
    let now = BASE_MS + 100000;
    let peer = compact(
        None,
        &[
            events[0].clone(),
            tail[0].clone(),
            tail[1].clone(),
            tail[2].clone(),
        ],
        4,
        now,
    );
    for joined in [
        compact(Some(&base), &tail, 5, now),
        merge_snaps(&base, &peer),
    ] {
        assert_eq!(
            reduce(Some(&joined), &[], now)["history"],
            reduce(None, &events, now)["history"]
        );
    }
}

#[test]
fn recovered_dependency_preserves_legacy_only_finish() {
    let now = BASE_MS + 80000;
    let mut child = focus_start("z", 60000);
    child["action"]["phase"] = json!("short_break");
    let mut finish = control("finish", 70000, 10000);
    finish["action"]["timerId"] = json!("z");
    let mut events = [focus_start("x", 0), child, finish];
    let mut old = compact(None, &events, 3, now);
    old["version"] = json!(1);
    events[1]["action"]["afterTimerId"] = json!("x");
    let current = compact(None, &events[..2], 2, now);
    let joined = merge_snaps(&old, &current);
    let expected = reduce(None, &events, now);
    assert_eq!(expected["history"].as_array().unwrap().len(), 2);
    assert_eq!(
        reduce(Some(&joined), &[], now)["history"],
        expected["history"]
    );
}

#[test]
fn late_pause_invalidates_dependent_break() {
    let now = BASE_MS + 70000;
    let mut child = focus_start("z", 60000);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    let events = [focus_start("x", 0), child, control("pause", 10000, 10000)];
    let (base, mut tail) = compact_with_retained(None, &events[..2], 2, now);
    tail.push(events[2].clone());
    assert_eq!(
        reduce(Some(&base), &tail, now)["canonicalTimer"],
        reduce(None, &events, now)["canonicalTimer"]
    );
}

#[test]
fn dependent_break_precedes_late_parent_pause() {
    let now = BASE_MS + 80000;
    let mut child = focus_start("z", 60000);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    let events = [focus_start("x", 0), control("pause", 70000, 30000), child];
    let base = compact(None, &events[..2], 2, now);
    assert_eq!(
        reduce(Some(&base), &events[2..], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn natural_completion_before_reused_parent_survives() {
    let now = BASE_MS + 80000;
    let mut child = focus_start("z", 65000);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    let events = [restart("again", 70000, 90000), focus_start("x", 0), child];
    let expected = reduce(None, &events, now);
    assert_eq!(expected["history"][0]["elapsedMs"], 5000);
    for n in 1..=2 {
        let base = compact(None, &events[..n], n as i64, now);
        assert_eq!(
            reduce(Some(&base), &events[n..], now)["history"],
            expected["history"]
        );
    }
}

#[test]
fn prior_parent_resume_and_pause_match_full_replay() {
    let now = BASE_MS + 80000;
    for (kind, elapsed, accepted) in [
        ("pause", 10000, false),
        ("resume", 55000, true),
        ("resume", 0, false),
    ] {
        let mut child = focus_start("z", 65000);
        child["action"]["afterTimerId"] = json!("x");
        child["action"]["phase"] = json!("short_break");
        let events = [
            restart("again", 70000, 90000),
            focus_start("x", 0),
            control(kind, 50000, elapsed),
            child,
        ];
        let expected = reduce(None, &events, now);
        assert_eq!(
            expected["history"].as_array().unwrap().len(),
            usize::from(accepted)
        );
        let restart = compact(None, &events[..1], 1, now);
        let parent = compact(None, &events[1..3], 2, now);
        for base in [
            merge_snaps(&restart, &parent),
            merge_snaps(&parent, &restart),
        ] {
            assert_eq!(
                reduce(Some(&base), &events[3..], now)["history"],
                expected["history"]
            );
        }
        assert_eq!(
            reduce(Some(&restart), &events[1..], now)["history"],
            expected["history"]
        );
    }
}

#[test]
fn legacy_natural_completion_respects_offline_finish() {
    let events = [
        focus_start("x", 0),
        ev(
            "pref",
            "b",
            1,
            BASE_MS + 70000,
            json!({"type":"pref.autoStart","enabled":true}),
        ),
    ];
    let now = BASE_MS + 80000;
    let mut snap = compact(None, &events, 2, now);
    snap["version"] = json!(1);
    let session = snap["sessions"]["x"].as_object_mut().unwrap();
    assert_eq!(session["status"], "completed");
    session.remove("observations");
    session.remove("lastActivationVersion");
    let result = reduce(Some(&snap), &[control("finish", 10000, 0)], now);
    assert_eq!(result["history"][0]["elapsedMs"], 10000);
}

#[test]
fn dependent_break_before_reused_parent_survives() {
    let now = BASE_MS + 80000;
    let mut child = focus_start("z", 35000);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    let events = [
        focus_start("x", 0),
        control("finish", 30000, 0),
        restart("again", 40000, 60000),
        child,
    ];
    let base = compact(None, &events[..3], 3, now);
    assert_eq!(
        reduce(Some(&base), &events[3..], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn late_prior_controls_match_replay() {
    let now = BASE_MS + 40000;
    for late in ["pause", "resume", "cancel", "finish"] {
        let events = [
            focus_start("x", 0),
            focus_start("y", 5000),
            restart("again", 30000, 60000),
            control(late, 10000, 4000),
        ];
        let base = compact(None, &events[..3], 3, now);
        let replay = reduce(None, &events, now);
        assert_eq!(
            reduce(Some(&base), &events[3..], now)["history"],
            replay["history"],
            "{late}"
        );
    }
}

#[test]
fn late_prior_finish_invalidates_pause() {
    let now = BASE_MS + 40000;
    let events = [
        focus_start("x", 0),
        focus_start("y", 15000),
        control("pause", 20000, 10000),
        restart("again", 30000, 60000),
        control("finish", 10000, 0),
    ];
    let base = compact(None, &events[..4], 4, now);
    let peer = compact(None, &[events[0].clone(), events[4].clone()], 2, now);
    let replay = reduce(None, &events, now);
    for result in [
        reduce(Some(&base), &events[4..], now),
        reduce(Some(&merge_snaps(&base, &peer)), &[], now),
    ] {
        assert_eq!(result["history"], replay["history"]);
    }
}

#[test]
fn legacy_pause_interrupts_peer_before_restart() {
    let now = BASE_MS + 40000;
    let events = [
        focus_start("x", 0),
        focus_start("y", 10000),
        control("pause", 20000, 10000),
        restart("again", 30000, 60000),
    ];
    let mut base = compact(None, &events[..3], 3, now);
    base["version"] = json!(1);
    base["sessions"]["x"]
        .as_object_mut()
        .unwrap()
        .remove("observations");
    assert_eq!(
        reduce(Some(&base), &events[3..], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn dependent_break_cannot_use_future_completion() {
    let now = BASE_MS + 90000;
    let mut child = focus_start("z", 60000);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    let events = [
        focus_start("x", 0),
        control("pause", 10000, 10000),
        control("resume", 20000, 10000),
        focus_start("other", 80000),
        child,
    ];
    let base = compact(None, &events[..4], 4, now);
    assert_eq!(
        reduce(Some(&base), &events[4..], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

fn draft_edit(time: i64) -> Value {
    ev(
        "edit",
        "editor",
        1,
        BASE_MS + time,
        json!({"type":"timer.retarget","timerId":"x","taskId":task_id_for("Draft")}),
    )
}

#[test]
fn focus_retarget_survives_intermediate_break() {
    let now = BASE_MS + 40000;
    let mut pause = restart("break", 20000, 60000);
    pause["action"]["phase"] = json!("short_break");
    let a = compact(None, &[focus_start("x", 0), draft_edit(35000)], 2, now);
    let b = compact(None, &[pause], 1, now);
    let c = compact(None, &[restart("again", 30000, 60000)], 1, now);
    assert_eq!(
        merge_snaps(&merge_snaps(&a, &b), &c)["sessions"],
        merge_snaps(&a, &merge_snaps(&b, &c))["sessions"]
    );
}

#[test]
fn inactive_retarget_stays_ignored_after_reactivation() {
    let now = BASE_MS + 40000;
    for kind in ["finish", "pause"] {
        let events = [
            focus_start("x", 0),
            focus_start("y", 10000),
            control(kind, 25000, 10000),
            draft_edit(15000),
        ];
        let a = compact(None, &events[..3], 3, now);
        let b = compact(None, &[events[0].clone(), events[3].clone()], 2, now);
        for result in [compact(Some(&a), &events[3..], 4, now), merge_snaps(&a, &b)] {
            assert_eq!(
                result["sessions"]["x"]["taskId"],
                compact(None, &events, 4, now)["sessions"]["x"]["taskId"]
            );
        }
    }
}

#[test]
fn invalid_clear_key_is_rejected() {
    let now = BASE_MS + 40000;
    let mut snap = compact(None, &[focus_start("x", 0)], 1, now);
    snap["sessions"]["x"]["clearedAt"] = json!({"id":"","deviceId":"a","atMs":now});
    let req = json!({"snapshot":snap, "events":[], "nowMs":now});
    assert!(dispatch_json("eventLog.reduce.v1", &req.to_string()).is_err());
}

#[test]
fn restart_recovers_controls_after_finish() {
    let now = BASE_MS + 40000;
    for kind in ["pause", "resume", "cancel"] {
        let events = [
            focus_start("x", 0),
            control("finish", 10000, 0),
            control(kind, 25000, 2000),
        ];
        let late = [restart("b", 20000, 60000)];
        let snap = compact(None, &events, 3, now);
        let merged = merge_snaps(&snap, &compact(None, &late, 1, now));
        let replay = reduce(None, &[events.as_slice(), late.as_slice()].concat(), now);
        for result in [
            reduce(Some(&snap), &late, now),
            reduce(Some(&merged), &[], now),
        ] {
            assert_eq!(result["canonicalTimer"], replay["canonicalTimer"], "{kind}");
            assert_eq!(result["history"], replay["history"], "{kind}");
        }
    }
}

#[test]
fn cancellation_precedes_displacement() {
    let now = BASE_MS + 30000;
    let events = [focus_start("x", 2000), focus_start("y", 15000)];
    let late = [control("cancel", 10000, 8000)];
    let snap = compact(None, &events, 2, now);
    let peer = compact(None, &[events[0].clone(), late[0].clone()], 2, now);
    for result in [
        reduce(Some(&snap), &late, now),
        reduce(Some(&merge_snaps(&snap, &peer)), &[], now),
    ] {
        assert_eq!(result["history"][0]["status"], "cancelled");
    }
}

#[test]
fn legacy_pause_survives_same_finish_and_restart() {
    let now = BASE_MS + 30000;
    let events = [
        focus_start("x", 0),
        control("pause", 4000, 3000),
        control("finish", 10000, 0),
    ];
    let mut snap = compact(None, &events, 3, now);
    snap["version"] = json!(1);
    snap["sessions"]["x"]
        .as_object_mut()
        .unwrap()
        .remove("observations");
    let peer = compact(None, &[events[0].clone(), events[2].clone()], 2, now);
    assert_eq!(
        merge_snaps(&snap, &peer)["sessions"]["x"]["elapsedAtAnchorMs"],
        3000
    );
    let mut paused = compact(None, &events[..2], 2, now);
    paused["version"] = json!(1);
    let session = paused["sessions"]["x"].as_object_mut().unwrap();
    session.remove("observations");
    session.remove("lastActivationVersion");
    let late = [restart("b", 2000, 60000)];
    assert_eq!(
        compact(Some(&paused), &late, 1, now)["sessions"]["x"]["status"],
        "paused"
    );
}

#[test]
fn restart_preserves_peer_interruption_by_pause() {
    let now = BASE_MS + 90000;
    let events = [
        focus_start("x", 0),
        focus_start("y", 10000),
        control("pause", 20000, 10000),
        restart("again", 80000, 300000),
    ];
    let snap = compact(None, &events, 4, now);
    assert_eq!(snap["sessions"]["y"]["status"], "superseded");
    assert_eq!(snap["sessions"]["y"]["elapsedAtAnchorMs"], 10000);
}

#[test]
fn late_control_precedes_dependent_start() {
    let now = BASE_MS + 80000;
    let events = [
        focus_start("x", 0),
        focus_start("y", 5000),
        control("pause", 70000, 5000),
    ];
    let mut dependent = focus_start("z", 68000);
    dependent["action"]["afterTimerId"] = json!("y");
    let late = [control("cancel", 10000, 4000), dependent];
    let snap = compact(None, &events, 3, now);
    let replay = reduce(None, &[events.as_slice(), late.as_slice()].concat(), now);
    assert_eq!(
        reduce(Some(&snap), &late, now)["history"],
        replay["history"]
    );
}

#[test]
fn legacy_displaced_pause_survives_join_and_finish() {
    let now = BASE_MS + 20000;
    let events = [
        focus_start("x", 0),
        control("pause", 4000, 3000),
        focus_start("y", 10000),
    ];
    let mut snap = compact(None, &events, 3, now);
    snap["version"] = json!(1);
    let session = snap["sessions"]["x"].as_object_mut().unwrap();
    session.remove("observations");
    session.remove("lastActivationVersion");
    let peer = compact(None, &events[..1], 1, now);
    let joined = merge_snaps(&snap, &peer);
    assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 3000);
    assert_eq!(
        reduce(Some(&snap), &[control("finish", 15000, 0)], now)["history"][0]["elapsedMs"],
        3000
    );
}

#[test]
fn legacy_pause_survives_earlier_displacement_and_peer_completion() {
    let now = BASE_MS + 80000;
    for (at, peer) in [
        (70000, vec![focus_start("w", 20000)]),
        (70000, vec![focus_start("w", 65000)]),
        (10000, vec![focus_start("x", 0)]),
        (70000, vec![focus_start("x", 0)]),
        (
            10000,
            vec![focus_start("x", 0), control("finish", 15000, 0)],
        ),
    ] {
        let events = [
            focus_start("x", 0),
            control("pause", 4000, 3000),
            focus_start("y", at),
        ];
        let mut base = compact(None, &events, 3, now);
        base["version"] = json!(1);
        let x = base["sessions"]["x"].as_object_mut().unwrap();
        x.remove("observations");
        x.remove("lastActivationVersion");
        let other = compact(None, &peer, 2, now);
        for joined in [
            merge_snaps(&base, &other),
            merge_snaps(&other, &base),
            compact(Some(&base), &peer, 5, now),
        ] {
            assert_eq!(
                joined["sessions"]["x"]["elapsedAtAnchorMs"], 3000,
                "{at} {peer:?}"
            );
            if peer.len() == 1 {
                let mut child = focus_start("z", 62000);
                child["action"]["afterTimerId"] = json!("x");
                child["action"]["phase"] = json!("short_break");
                assert_ne!(
                    reduce(Some(&joined), &[child], now)["canonicalTimer"]["timerId"],
                    "z"
                );
                assert_eq!(joined["sessions"]["x"]["status"], "superseded");
            }
        }
    }
}

fn legacy_checkpoint(events: &[Value], activation: bool) -> Value {
    let mut base = compact(None, events, events.len() as i64, BASE_MS + 85000);
    base["version"] = json!(1);
    let x = base["sessions"]["x"].as_object_mut().unwrap();
    for key in ["observations", "taskEdits", "cancellations"] {
        x.remove(key);
    }
    if !activation {
        x.remove("lastActivationVersion");
    }
    base
}

fn competing_legacy_bounds() -> (Value, Value, Value) {
    let legacy = |elapsed, end| {
        let mut pause = control("pause", elapsed, elapsed);
        let mut finish = control("finish", end, 0);
        for event in [&mut pause, &mut finish] {
            let id = format!("{}-{end}", event["id"].as_str().unwrap());
            event["id"] = json!(id);
            event["deviceId"] = json!(id);
        }
        legacy_checkpoint(&[focus_start("x", 0), pause, finish], false)
    };
    let a = legacy(10000, 70000);
    let b = legacy(5000, 80000);
    let ab = merge_snaps(&a, &b);
    assert_eq!(ab["sessions"]["x"]["elapsedAtAnchorMs"], 10000);
    assert_eq!(ab["sessions"]["x"]["inferredElapsedMs"], 5000);
    (a, b, control("finish", 65000, 0))
}

#[test]
fn full_legacy_finish_tracks_tighter_bounds() {
    let (a, b, finish) = competing_legacy_bounds();
    let c = legacy_checkpoint(&[focus_start("x", 0), finish], false);
    let expected = merge_snaps(&merge_snaps(&a, &b), &c);
    assert_eq!(expected["sessions"]["x"]["elapsedAtAnchorMs"], 5000);
    assert_eq!(expected, merge_snaps(&merge_snaps(&a, &c), &b));
}

#[test]
fn earlier_finish_precedes_legacy_cancel() {
    let start = focus_start("x", 0);
    let k = legacy_checkpoint(&[start.clone(), control("cancel", 70000, 10000)], false);
    let now = BASE_MS + 85000;
    for end in [5000, 65000] {
        let finish = control("finish", end, 0);
        let f = compact(None, &[start.clone(), finish.clone()], 2, now);
        let replay = reduce(Some(&k), &[finish], now);
        assert_eq!(replay["history"][0]["elapsedMs"], end.min(60000));
        assert_eq!(
            replay["history"],
            reduce(Some(&merge_snaps(&k, &f)), &[], now)["history"]
        );
    }
}

#[test]
fn inferred_bound_before_first_observation() {
    let (a, _, finish) = competing_legacy_bounds();
    let now = BASE_MS + 85000;
    let pause = control("pause", 64200, 5000);
    let modern = compact(
        None,
        &[focus_start("x", 0), pause.clone(), finish.clone()],
        3,
        now,
    );
    let child = conditional_z("z", 63000, "x");
    let replay = reduce(Some(&a), &[child.clone(), pause, finish], now);
    let joined = reduce(Some(&merge_snaps(&a, &modern)), &[child], now);
    assert_eq!(joined["outcomes"]["z"], replay["outcomes"]["z"]);
}

#[test]
fn inferred_bound_preserves_earlier_retarget() {
    let (a, _, finish) = competing_legacy_bounds();
    let now = BASE_MS + 85000;
    let modern = compact(
        None,
        &[focus_start("x", 0), control("pause", 64200, 5000), finish],
        3,
        now,
    );
    let edited = compact(Some(&a), &[draft_edit(63000)], 4, now);
    let task = &edited["sessions"]["x"]["taskId"];
    assert!(task.is_string());
    assert_eq!(
        merge_snaps(&edited, &modern)["sessions"]["x"]["taskId"],
        *task
    );
}

#[test]
fn tighter_inferred_bound_survives_import() {
    let (a, b, finish) = competing_legacy_bounds();
    let c = compact(None, &[focus_start("x", 0), finish], 2, BASE_MS + 85000);
    let joined = merge_snaps(&merge_snaps(&a, &b), &c);
    assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 5000);
    assert_eq!(joined, merge_snaps(&merge_snaps(&a, &c), &b));
    assert_eq!(
        reduce(Some(&joined), &[], BASE_MS + 85000)["history"][0]["elapsedMs"],
        5000
    );
}

#[test]
fn tighter_inferred_bound_survives_offline_finish() {
    let (a, b, finish) = competing_legacy_bounds();
    let ab = merge_snaps(&a, &b);
    let replay = reduce(Some(&ab), &[finish], BASE_MS + 85000);
    assert_eq!(replay["history"][0]["elapsedMs"], 5000);
}

#[test]
fn displaced_pause_keeps_inferred_bound() {
    let (a, _, finish) = competing_legacy_bounds();
    let start = focus_start("x", 0);
    let c = compact(None, &[start.clone(), finish], 2, BASE_MS + 95000);
    for at in [90000, 68000] {
        let p = legacy_checkpoint(
            &[
                start.clone(),
                control("pause", 20000, 20000),
                focus_start("y", at),
            ],
            false,
        );
        let joined = merge_snaps(&merge_snaps(&a, &p), &c);
        assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 10000);
        assert_eq!(joined, merge_snaps(&merge_snaps(&a, &c), &p));
    }
}

#[test]
fn offline_finish_before_displacement_respects_wall_time() {
    let start = focus_start("x", 0);
    let p = legacy_checkpoint(
        &[
            start.clone(),
            control("pause", 20000, 20000),
            focus_start("y", 50000),
        ],
        false,
    );
    let f = compact(
        None,
        &[start, control("finish", 70000, 0)],
        2,
        BASE_MS + 85000,
    );
    let (_, _, mut earlier) = competing_legacy_bounds();
    earlier["atMs"] = json!(BASE_MS + 5000);
    earlier["id"] = json!("offline");
    earlier["deviceId"] = json!("offline");
    let result = reduce(Some(&merge_snaps(&f, &p)), &[earlier], BASE_MS + 85000);
    assert_eq!(result["history"][0]["elapsedMs"], 5000);
}

#[test]
fn inferred_bound_blocks_premature_break_after_restart() {
    let (a, _, finish) = competing_legacy_bounds();
    let start = focus_start("x", 0);
    let now = BASE_MS + 85000;
    let next = compact(None, &[restart("second", 64000, 60000)], 1, now);
    let tail = [conditional_z("z", 63000, "x")];
    let legacy = legacy_checkpoint(&[start.clone(), finish.clone()], false);
    let modern = compact(
        None,
        &[start, control("pause", 64200, 5000), finish],
        3,
        now,
    );
    for peer in [&legacy, &modern] {
        let first = merge_snaps(&merge_snaps(&a, peer), &next);
        let second = merge_snaps(&merge_snaps(&a, &next), peer);
        assert_eq!(
            reduce(Some(&first), &tail, now)["outcomes"]["z"],
            reduce(Some(&second), &tail, now)["outcomes"]["z"]
        );
    }
    assert_eq!(
        merge_snaps(&a, &legacy)["sessions"]["x"]["elapsedAtAnchorMs"],
        10000
    );
}

#[test]
fn rejected_restart_restores_undated_finish_bound() {
    for at in [10000, 20000, 5000] {
        check_rejected_restart_bound(at);
    }
}

fn check_rejected_restart_bound(at: i64) {
    let (a, _, _) = competing_legacy_bounds();
    let parent = legacy_z("parent", 0);
    let mut second = restart("second", 62000, 60000);
    second["action"]["phase"] = json!("short_break");
    let b = legacy_checkpoint(&[parent.clone(), second.clone()], false);
    second["action"]["afterTimerId"] = json!("z");
    let now = BASE_MS + 85000;
    let c = compact(None, &[parent.clone(), second], 2, now);
    let tail = [on_z(control("pause", at, at))];
    let paused = compact(None, &[parent, tail[0].clone()], 2, now);
    let mut saved = a.clone();
    saved["sessions"]["z"] = paused["sessions"]["z"].clone();
    saved["vectorClock"]
        .as_object_mut()
        .unwrap()
        .extend(paused["vectorClock"].as_object().unwrap().clone());
    for (base, pending) in [(&a, tail.as_slice()), (&saved, &[][..])] {
        let left = merge_snaps(&merge_snaps(base, &b), &c);
        let right = merge_snaps(base, &merge_snaps(&b, &c));
        let history = |base: &Value| reduce(Some(base), pending, now)["history"].clone();
        assert_eq!(history(&left), history(&right));
        assert_eq!(history(&left)[0]["elapsedMs"], 10000);
    }
}

#[test]
fn equal_displacements_keep_both_activation_anchors() {
    let start = focus_start("x", 0);
    let displaced = focus_start("y", 5000);
    let a = legacy_checkpoint(
        &[
            start.clone(),
            control("pause", 3000, 3000),
            displaced.clone(),
        ],
        true,
    );
    let mut pause = control("pause", 2000, 1000);
    pause["deviceId"] = json!("peer");
    pause["id"] = json!("earlier");
    let b = legacy_checkpoint(&[start.clone(), pause, displaced], true);
    let end = compact(
        None,
        &[start, control("finish", 2500, 0)],
        2,
        BASE_MS + 85000,
    );
    let first = merge_snaps(&merge_snaps(&a, &b), &end);
    let second = merge_snaps(&a, &merge_snaps(&b, &end));
    assert_eq!(first["sessions"]["x"]["elapsedAtAnchorMs"], 1000);
    assert_eq!(first, second);
}

#[test]
fn displaced_pause_and_resume_tie_is_commutative() {
    let start = focus_start("x", 0);
    let displaced = focus_start("y", 5000);
    let a = legacy_checkpoint(
        &[
            start.clone(),
            control("pause", 3000, 3000),
            displaced.clone(),
        ],
        false,
    );
    let b = legacy_checkpoint(&[start, control("resume", 3000, 1000), displaced], false);
    assert_eq!(merge_snaps(&a, &b), merge_snaps(&b, &a));
}

#[test]
fn earlier_finish_matches_legacy_tail_and_join() {
    for (controls, activation, time, expected) in [
        (vec![], false, 4000, 4000),
        (vec![control("pause", 4000, 3000)], true, 8000, 3000),
        (
            vec![control("pause", 2000, 1000), control("resume", 4000, 1000)],
            true,
            5000,
            2000,
        ),
    ] {
        let start = focus_start("x", 0);
        let mut events = vec![start.clone()];
        events.extend(controls);
        events.push(control("finish", 10000, 0));
        let base = legacy_checkpoint(&events, activation);
        let mut early = control("finish", time, 0);
        early["deviceId"] = json!("early");
        early["id"] = json!("early");
        let now = BASE_MS + 85000;
        let peer = compact(None, &[start, early.clone()], 2, now);
        for joined in [merge_snaps(&base, &peer), merge_snaps(&peer, &base)] {
            assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], expected);
        }
        assert_eq!(
            reduce(Some(&base), &[early], now)["history"][0]["elapsedMs"],
            expected
        );
    }
}

#[test]
fn legacy_paused_edit_survives_terminal_and_late_control() {
    for kind in ["finish", "cancel"] {
        for activation in [true, false] {
            let events = [
                focus_start("x", 0),
                control("pause", 10000, 5000),
                control(kind, 80000, 5000),
            ];
            let base = legacy_checkpoint(&events, activation);
            let mut late = control("pause", 90000, 5000);
            late["deviceId"] = json!("late");
            late["id"] = json!("late");
            let tail = [draft_edit(70000), late];
            let now = BASE_MS + 91000;
            let terminal = reduce(Some(&base), &tail[..1], now);
            assert_eq!(terminal["history"][0]["taskId"], task_id_for("Draft"));
            let out = reduce(Some(&base), &tail, now);
            let full = reduce(None, &[events.as_slice(), &tail].concat(), now);
            assert_eq!(full["canonicalTimer"]["taskId"], task_id_for("Draft"));
            assert_eq!(
                out["canonicalTimer"], full["canonicalTimer"],
                "{kind} {activation}"
            );
            assert_eq!(out["history"], full["history"]);
        }
    }
}

#[test]
fn legacy_retarget_survives_invalidated_peer_edit() {
    let now = BASE_MS + 85000;
    let start = focus_start("x", 0);
    let mut old = draft_edit(5000);
    old["deviceId"] = json!("old");
    old["id"] = json!("old");
    old["action"]["taskId"] = json!(task_id_for("Old"));
    let legacy = legacy_checkpoint(&[start.clone(), old], true);
    let newer = compact(
        None,
        &[
            start.clone(),
            control("pause", 10000, 5000),
            draft_edit(70000),
        ],
        3,
        now,
    );
    let other = compact(None, &[start, focus_start("y", 20000)], 2, now);
    let joined = merge_snaps(&merge_snaps(&newer, &legacy), &other);
    assert_eq!(joined["sessions"]["x"]["taskId"], task_id_for("Old"));
}

fn legacy_pause_snapshot(time: i64, elapsed: i64, displaced: bool) -> Value {
    let mut events = vec![focus_start("x", 0), control("pause", time, elapsed)];
    if displaced {
        events.push(focus_start("y", time + 1000));
    }
    let mut snapshot = compact(None, &events, events.len() as i64, BASE_MS + 20000);
    snapshot["version"] = json!(1);
    let x = snapshot["sessions"]["x"].as_object_mut().unwrap();
    x.remove("observations");
    x.remove("lastActivationVersion");
    snapshot
}

#[test]
fn legacy_finish_keeps_elapsed_after_later_displacement() {
    let mut end = compact(
        None,
        &[
            focus_start("x", 0),
            control("pause", 4000, 3000),
            control("finish", 10000, 0),
        ],
        3,
        BASE_MS + 20000,
    );
    end["version"] = json!(1);
    let x = end["sessions"]["x"].as_object_mut().unwrap();
    x.remove("observations");
    x.remove("lastActivationVersion");
    let other = legacy_pause_snapshot(12000, 5000, true);
    for joined in [merge_snaps(&end, &other), merge_snaps(&other, &end)] {
        assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 3000);
    }
}

#[test]
fn legacy_terminal_retains_retarget_during_pause() {
    for terminal in [focus_start("y", 80000), control("finish", 80000, 0)] {
        let events = [focus_start("x", 0), control("pause", 10000, 5000), terminal];
        let mut base = compact(None, &events, 3, BASE_MS + 85000);
        base["version"] = json!(1);
        let x = base["sessions"]["x"].as_object_mut().unwrap();
        x.remove("observations");
        x.remove("lastActivationVersion");
        let result = reduce(Some(&base), &[draft_edit(70000)], BASE_MS + 85000);
        let history = result["history"].as_array().unwrap();
        let row = history.iter().find(|r| r["timerId"] == "x").unwrap();
        assert_eq!(row["taskId"], task_id_for("Draft"));
    }
}

#[test]
fn legacy_pauses_at_same_displacement_join_associatively() {
    let a = legacy_pause_snapshot(4000, 3000, true);
    let b = legacy_pause_snapshot(4000, 1000, true);
    let end = compact(
        None,
        &[focus_start("x", 0), control("finish", 15000, 0)],
        2,
        BASE_MS + 20000,
    );
    let first = merge_snaps(&merge_snaps(&a, &b), &end);
    let second = merge_snaps(&a, &merge_snaps(&b, &end));
    assert_eq!(first["sessions"]["x"], second["sessions"]["x"]);
}

#[test]
fn legacy_pause_after_finish_cannot_change_history() {
    let pause = legacy_pause_snapshot(12000, 3000, true);
    let end = |time| {
        compact(
            None,
            &[focus_start("x", 0), control("finish", time, 0)],
            2,
            BASE_MS + 20000,
        )
    };
    let early = end(10000);
    let late = merge_snaps(&pause, &end(15000));
    for other in [pause, late] {
        for joined in [merge_snaps(&early, &other), merge_snaps(&other, &early)] {
            assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 10000);
        }
    }
}

#[test]
fn distinct_legacy_pauses_converge_before_finish() {
    let a = legacy_pause_snapshot(4000, 3000, true);
    let b = legacy_pause_snapshot(7000, 5000, true);
    let end = compact(
        None,
        &[focus_start("x", 0), control("finish", 15000, 0)],
        2,
        BASE_MS + 20000,
    );
    let first = merge_snaps(&merge_snaps(&end, &a), &b);
    let second = merge_snaps(&merge_snaps(&end, &b), &a);
    assert_eq!(first["sessions"]["x"]["elapsedAtAnchorMs"], 5000);
    assert_eq!(first["sessions"]["x"], second["sessions"]["x"]);
}

#[test]
fn legacy_pause_allows_retarget_after_planned_duration() {
    let base = legacy_pause_snapshot(10000, 5000, false);
    let result = reduce(Some(&base), &[draft_edit(70000)], BASE_MS + 71000);
    assert_eq!(result["canonicalTimer"]["taskId"], task_id_for("Draft"));
}

#[test]
fn legacy_pause_survives_repeated_finish_joins() {
    let now = BASE_MS + 20000;
    let events = [
        focus_start("x", 0),
        control("pause", 4000, 3000),
        focus_start("y", 10000),
    ];
    let mut base = compact(None, &events, 3, now);
    base["version"] = json!(1);
    let x = base["sessions"]["x"].as_object_mut().unwrap();
    x.remove("observations");
    x.remove("lastActivationVersion");
    let peer = [
        focus_start("x", 0),
        control("finish", 15000, 0),
        control("resume", 17000, 8000),
    ];
    let earlier = compact(
        None,
        &[focus_start("x", 0), control("finish", 12000, 0)],
        2,
        now,
    );
    let later = compact(None, &peer[..2], 2, now);
    let joined = merge_snaps(&merge_snaps(&base, &later), &earlier);
    assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 3000);
    assert_eq!(joined, merge_snaps(&base, &merge_snaps(&later, &earlier)));
    for count in [2, 3] {
        let other = compact(None, &peer[..count], count as i64, now);
        let joined = merge_snaps(&base, &other);
        assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 3000);
        assert_eq!(merge_snaps(&joined, &other), joined);
        assert_eq!(merge_snaps(&other, &joined), joined);
    }
}

#[test]
fn legacy_resume_stays_current_after_upgrade() {
    let now = BASE_MS + 20000;
    let mut resume = control("resume", 10000, 5000);
    resume["action"]["timerId"] = json!("y");
    let events = [
        focus_start("y", 0),
        focus_start("x", 5000),
        control("pause", 8000, 3000),
        resume,
    ];
    let mut base = compact(None, &events, 4, now);
    base["version"] = json!(1);
    for session in base["sessions"].as_object_mut().unwrap().values_mut() {
        let fields = session.as_object_mut().unwrap();
        fields.remove("observations");
        fields.remove("lastActivationVersion");
    }
    for snapshot in [
        compact(Some(&base), &[], 4, now),
        merge_snaps(&base, &compact(None, &[], 0, now)),
    ] {
        assert_eq!(snapshot["sessions"]["x"]["elapsedAtAnchorMs"], 3000);
        assert_eq!(snapshot["sessions"]["y"]["status"], "running");
        assert_eq!(merge_snaps(&snapshot, &snapshot), snapshot);
        assert_eq!(
            reduce(Some(&snapshot), &[], now)["canonicalTimer"],
            reduce(None, &events, now)["canonicalTimer"]
        );
    }
}

#[test]
fn later_cancel_does_not_revive_ignored_retarget() {
    let events = [
        focus_start("x", 0),
        draft_edit(70000),
        control("cancel", 80000, 5000),
    ];
    let out = reduce(None, &events, BASE_MS + 85000);
    assert_eq!(out["history"][0]["timerId"], "x");
    assert!(out["history"][0]["taskId"].is_null());
}

#[test]
fn legacy_displaced_resume_preserves_recorded_elapsed() {
    let old = legacy_checkpoint(
        &[
            focus_start("x", 0),
            control("resume", 4000, 1000),
            focus_start("y", 10000),
        ],
        false,
    );
    let peer = compact(None, &[focus_start("w", 8000)], 1, BASE_MS + 85000);
    let joined = merge_snaps(&old, &peer);
    for base in [&joined, &merge_snaps(&joined, &old)] {
        assert_eq!(base["sessions"]["x"]["status"], "superseded");
        assert_eq!(base["sessions"]["x"]["elapsedAtAnchorMs"], 7000);
    }
}

#[test]
fn late_pause_does_not_revive_ignored_retarget() {
    let events = [
        focus_start("x", 0),
        draft_edit(70000),
        control("pause", 80000, 60000),
    ];
    let result = reduce(None, &events, BASE_MS + 80000);
    assert!(result["canonicalTimer"]["taskId"].is_null());
}

#[test]
fn legacy_displaced_pause_without_activation_keeps_elapsed() {
    let now = BASE_MS + 80000;
    let events = [
        focus_start("x", 0),
        control("pause", 4000, 3000),
        focus_start("y", 70000),
    ];
    let mut snap = compact(None, &events, 3, now);
    snap["version"] = json!(1);
    let session = snap["sessions"]["x"].as_object_mut().unwrap();
    session.remove("observations");
    session.remove("lastActivationVersion");
    assert_eq!(
        reduce(Some(&snap), &[], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn reconcile_before_dependent_start() {
    let now = BASE_MS + 80000;
    let events = [
        focus_start("x", 0),
        focus_start("y", 5000),
        control("finish", 70000, 0),
    ];
    let mut dependent = focus_start("z", 68000);
    dependent["action"]["afterTimerId"] = json!("y");
    let late = [control("pause", 10000, 4000), dependent];
    let snap = compact(None, &events, 3, now);
    let replay = reduce(None, &[events.as_slice(), late.as_slice()].concat(), now);
    let actual = reduce(Some(&snap), &late, now);
    assert_eq!(actual["canonicalTimer"], replay["canonicalTimer"]);
    assert_eq!(actual["history"], replay["history"]);
}

#[test]
fn interrupted_finish_is_idempotent() {
    let events = [
        focus_start("x", 0),
        control("resume", 2000, 1000),
        focus_start("y", 5000),
        control("finish", 10000, 0),
    ];
    let snap = compact(None, &events, 4, BASE_MS + 35000);
    assert_eq!(snap["sessions"]["x"]["elapsedAtAnchorMs"], 4000);
    assert_eq!(merge_snaps(&snap, &snap), snap);
}

#[test]
fn earlier_finish_invalidates_cancel_before_next_control() {
    let now = BASE_MS + 35000;
    let prefix = [
        focus_start("x", 0),
        focus_start("y", 15000),
        control("cancel", 20000, 5000),
    ];
    let snap = compact(None, &prefix, 3, now);
    let cancel = ev(
        "cy",
        "cy",
        1,
        BASE_MS + 18000,
        json!({"type":"timer.cancel","timerId":"y","observedElapsedMs":2000}),
    );
    let tail = [control("finish", 10000, 0), cancel];
    let replay = reduce(None, &[prefix.as_slice(), tail.as_slice()].concat(), now);
    assert_eq!(
        reduce(Some(&snap), &tail, now)["history"],
        replay["history"]
    );
}

#[test]
fn intermediate_resume_interrupts_other_timer() {
    let events = [
        focus_start("x", 0),
        focus_start("y", 10000),
        control("resume", 20000, 5000),
        control("pause", 30000, 15000),
    ];
    let snap = compact(None, &events, 4, BASE_MS + 35000);
    assert_eq!(snap["sessions"]["y"]["elapsedAtAnchorMs"], 10000);
}

#[test]
fn legacy_running_finish_counts_elapsed_without_activation() {
    let mut snap = compact(None, &[focus_start("x", 0)], 1, BASE_MS + 1000);
    snap["version"] = json!(1);
    let session = snap["sessions"]["x"].as_object_mut().unwrap();
    session.remove("observations");
    session.remove("lastActivationVersion");
    let result = reduce(Some(&snap), &[control("finish", 10000, 0)], BASE_MS + 15000);
    assert_eq!(result["history"][0]["elapsedMs"], 10000);
}

#[test]
fn legacy_displaced_start_accepts_earlier_finish() {
    let now = BASE_MS + 30000;
    let events = [
        focus_start("x", 0),
        focus_start("y", 20000),
        control("finish", 10000, 0),
    ];
    let mut base = compact(None, &events[..2], 2, now);
    base["version"] = json!(1);
    base["sessions"]["x"]
        .as_object_mut()
        .unwrap()
        .remove("lastActivationVersion");
    assert_eq!(
        reduce(Some(&base), &events[2..], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn legacy_displaced_parent_cannot_start_break() {
    let now = BASE_MS + 80000;
    let mut child = focus_start("z", 65000);
    child["action"]["afterTimerId"] = json!("x");
    child["action"]["phase"] = json!("short_break");
    for (kind, at) in [("pause", 10000), ("resume", 50000)] {
        let events = [
            focus_start("x", 0),
            control(kind, at, 10000),
            focus_start("y", 70000),
            child.clone(),
        ];
        let mut base = compact(None, &events[..3], 3, now);
        base["version"] = json!(1);
        base["sessions"]["x"]
            .as_object_mut()
            .unwrap()
            .remove("observations");
        assert_eq!(
            reduce(Some(&base), &events[3..], now)["history"],
            reduce(None, &events, now)["history"]
        );
    }
}

#[test]
fn legacy_activation_survives_restart_join() {
    let now = BASE_MS + 40000;
    let events = [
        focus_start("x", 0),
        control("pause", 10000, 10000),
        control("finish", 20000, 0),
        focus_start("y", 5000),
        restart("again", 30000, 60000),
    ];
    let mut base = compact(None, &events[..3], 3, now);
    base["version"] = json!(1);
    base["sessions"]["x"]
        .as_object_mut()
        .unwrap()
        .remove("observations");
    let peer = compact(None, &events[3..], 2, now);
    let expected = reduce(None, &events, now);
    assert_eq!(
        reduce(Some(&merge_snaps(&base, &peer)), &[], now)["history"],
        expected["history"]
    );
    assert_eq!(
        reduce(Some(&base), &events[3..], now)["history"],
        expected["history"]
    );
}

#[test]
fn compacted_finish_accepts_same_tick_earlier_edit() {
    let now = BASE_MS + 15000;
    let mut edit = draft_edit(10000);
    edit["deviceId"] = json!("a");
    let mut finish = control("finish", 10000, 0);
    finish["deviceId"] = json!("b");
    let events = [
        focus_start("x", 0),
        finish,
        edit,
        ev(
            "pref",
            "a",
            2,
            BASE_MS + 11000,
            json!({"type":"pref.autoStart","enabled":true}),
        ),
    ];
    let base = compact(None, &events[..2], 2, now);
    let (checkpoint, retained) = compact_with_retained(Some(&base), &events[2..], 4, now);
    assert!(retained.is_empty());
    assert_eq!(checkpoint["vectorClock"]["a"], 2);
    assert_eq!(
        reduce(Some(&checkpoint), &[], now)["history"],
        reduce(None, &events, now)["history"]
    );
}

#[test]
fn same_millisecond_retarget_respects_terminal_order() {
    for (device, expected) in [("a", json!(task_id_for("Draft"))), ("c", Value::Null)] {
        let mut edit = draft_edit(10000);
        edit["deviceId"] = json!(device);
        let mut finish = control("finish", 10000, 0);
        finish["deviceId"] = json!("b");
        let events = [focus_start("x", 0), edit, finish];
        let result = reduce(None, &events, BASE_MS + 15000);
        assert_eq!(result["history"][0]["taskId"], expected);
    }
}

#[test]
fn untouched_legacy_finish_keeps_elapsed_without_activation() {
    let events = [
        focus_start("x", 0),
        control("pause", 4000, 3000),
        control("finish", 10000, 0),
    ];
    let mut snap = compact(None, &events, 3, BASE_MS + 15000);
    snap["version"] = json!(1);
    let session = snap["sessions"]["x"].as_object_mut().unwrap();
    session.remove("observations");
    session.remove("lastActivationVersion");
    let peer = compact(
        None,
        &[focus_start("x", 0), control("resume", 2000, 1500)],
        2,
        BASE_MS + 15000,
    );
    for joined in [merge_snaps(&snap, &peer), merge_snaps(&peer, &snap)] {
        assert_eq!(
            reduce(Some(&joined), &[], BASE_MS + 35000)["history"][0]["elapsedMs"],
            3000
        );
    }
    assert_eq!(
        reduce(Some(&snap), &[], BASE_MS + 35000)["history"][0]["elapsedMs"],
        3000
    );
    assert_eq!(
        reduce(
            Some(&snap),
            &[control("resume", 20000, 1000)],
            BASE_MS + 35000
        )["history"][0]["elapsedMs"],
        3000
    );
}

#[test]
fn restart_discards_displaced_pause_and_clamps_legacy_finish() {
    let now = BASE_MS + 20000;
    let start = restart("a", 0, 120000);
    let newer = restart("b", 5000, 60000);
    let b = compact(None, std::slice::from_ref(&newer), 1, now);
    for legacy in [false, true] {
        let (pause, end, expected) = if legacy {
            (
                control("pause", 6000, 80000),
                control("finish", 10000, 0),
                60000,
            )
        } else {
            (control("pause", 2000, 1000), focus_start("y", 10000), 5000)
        };
        let mut a = compact(None, &[start.clone(), pause, end], 3, now);
        if legacy {
            a["version"] = json!(1);
            a["sessions"]["x"]
                .as_object_mut()
                .unwrap()
                .remove("observations");
        }
        for snap in [
            merge_snaps(&a, &b),
            compact(Some(&a), std::slice::from_ref(&newer), 4, now),
        ] {
            let reopened = reduce(Some(&snap), &[], now);
            assert_eq!(reopened["history"][0]["elapsedMs"], expected);
        }
    }
}

#[test]
fn three_offline_devices_converge_after_restart_and_lost_replies() {
    let start = focus_start("x", 0);
    let shared = compact(None, std::slice::from_ref(&start), 1, BASE_MS);
    for third in [control("cancel", 14000, 7000), focus_start("y", 8000)] {
        let mut edits = [
            control("pause", 4000, 3000),
            control("finish", 10000, 0),
            third,
        ];
        for (edit, device) in edits.iter_mut().zip(["x", "phone", "watch"]) {
            edit["deviceId"] = json!(device);
            edit["originSeq"] = json!(if device == "x" { 2 } else { 1 });
        }
        let peers = [0, 1, 2].map(|i| {
            let local = std::slice::from_ref(&edits[i]);
            let (checkpoint, tail) =
                compact_with_retained(Some(&shared), local, 2, BASE_MS + [90000, 11000, 15000][i]);
            assert!(tail.is_empty());
            let disk = serde_json::to_vec(&checkpoint).unwrap();
            serde_json::from_slice::<Value>(&disk).unwrap()
        });
        let full = [std::slice::from_ref(&start), &edits].concat();
        let expected = frontier_projection(None, &full);
        for [a, b, c] in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let first = merge_snaps(&peers[a], &peers[b]);
            // The acknowledgement was lost. The sender retries its checkpoint and event.
            let retry = merge_snaps(&first, &peers[b]);
            let joined = merge_snaps(&retry, &peers[c]);
            let duplicate = std::slice::from_ref(&edits[b]);
            assert_eq!(
                frontier_projection(Some(&joined), duplicate),
                expected,
                "{a}{b}{c}"
            );
            let tail = [edits[c].clone(), edits[b].clone(), edits[c].clone()];
            assert_eq!(
                frontier_projection(Some(&peers[a]), &tail),
                expected,
                "tail {a}{b}{c}"
            );
        }
    }
}

fn frontier_projection(snapshot: Option<&Value>, events: &[Value]) -> Value {
    let request = json!({
        "snapshot": snapshot, "events": events, "nowMs": BASE_MS + 90000,
        "includeFingerprint": true
    });
    let raw = dispatch_json("eventLog.reduce.v1", &request.to_string()).unwrap();
    let mut result: Value = serde_json::from_str(&raw).unwrap();
    assert!(result["fingerprint"].is_string());
    result.as_object_mut().unwrap().remove("outcomes");
    result
}

#[test]
fn timer_partitions_match_full_replay() {
    let now = BASE_MS + 80000;
    let x = focus_start("x", 0);
    let y = focus_start("y", 10000);
    let mut failures = Vec::new();
    for (name, left, right) in [
        (
            "cancel",
            vec![x.clone(), y.clone()],
            vec![x.clone(), control("cancel", 20000, 5000)],
        ),
        (
            "earlier start",
            vec![x.clone(), y.clone()],
            vec![focus_start("z", 5000)],
        ),
        (
            "pause",
            vec![x.clone(), y.clone()],
            vec![x.clone(), control("pause", 5000, 3000)],
        ),
        (
            "clear",
            vec![x.clone(), control("clear", 15000, 0)],
            vec![y.clone()],
        ),
    ] {
        let a = compact(None, &left, left.len() as i64, now);
        let b = compact(None, &right, right.len() as i64, now);
        let joined = merge_snaps(&a, &b);
        let full = reduce(None, &[left, right.clone()].concat(), now);
        for actual in [
            reduce(Some(&a), &right, now),
            reduce(Some(&joined), &[], now),
        ] {
            for field in ["history", "canonicalTimer"] {
                if actual[field] != full[field] {
                    failures.push((name, field));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn competing_finishes_survive_intervening_restart() {
    let now = BASE_MS + 40000;
    let mut late = control("finish", 30000, 0);
    late["id"] = json!("late");
    late["deviceId"] = json!("late");
    let a = compact(None, &[focus_start("x", 0), late], 2, now);
    let b = compact(None, &[restart("b", 20000, 60000)], 1, now);
    let c = compact(
        None,
        &[focus_start("x", 0), control("finish", 10000, 0)],
        2,
        now,
    );
    for snap in [
        merge_snaps(&merge_snaps(&a, &b), &c),
        merge_snaps(&merge_snaps(&a, &c), &b),
    ] {
        let result = reduce(Some(&snap), &[], now);
        assert_eq!(result["history"][0]["elapsedMs"], 10000);
        assert_eq!(snap["sessions"]["x"]["status"], "completed");
    }
}

#[test]
fn compacted_clear_only_affects_target_after_late_finish() {
    let now = BASE_MS + 30000;
    for (id, start, clear, finish) in [("x", 8000, 10000, 5000), ("y", 15000, 18000, 10000)] {
        let mut action = control("clear", clear, 0);
        action["action"]["timerId"] = json!(id);
        let prior = [
            focus_start("x", 0),
            focus_start("y", start),
            control("resume", 20000, 5000),
        ];
        let snap = compact(None, &prior, 3, now);
        let cleared = compact(Some(&snap), std::slice::from_ref(&action), 4, now);
        let end = control("finish", finish, 0);
        let actual = reduce(Some(&cleared), std::slice::from_ref(&end), now);
        let events = [prior.to_vec(), vec![action, end]].concat();
        let expected = reduce(None, &events, now);
        assert_eq!(actual["canonicalTimer"], expected["canonicalTimer"]);
        assert_eq!(actual["canonicalTimer"].is_null(), id == "y");
    }
}

#[test]
fn restart_preserves_first_interruption_of_peer() {
    let now = BASE_MS + 30000;
    let a = compact(None, &[focus_start("y", 0)], 1, now);
    let starts = [focus_start("x", 10000), restart("b", 25000, 60000)];
    let b = compact(None, &starts, 2, now);
    for snapshot in [compact(Some(&a), &starts, 3, now), merge_snaps(&a, &b)] {
        let result = reduce(Some(&snapshot), &[], now);
        assert_eq!(result["history"][0]["elapsedMs"], 10000);
    }
}

#[test]
fn late_finish_removes_interruption_from_finished_peer() {
    let now = BASE_MS + 30000;
    let mut resume = control("resume", 15000, 5000);
    resume["action"]["timerId"] = json!("y");
    let prior = compact(
        None,
        &[
            focus_start("y", 0),
            focus_start("x", 10000),
            resume,
            control("finish", 20000, 0),
        ],
        4,
        now,
    );
    let finish = ev(
        "fy",
        "fy",
        1,
        BASE_MS + 5000,
        json!({"type":"timer.finish","timerId":"y"}),
    );
    let result = compact(Some(&prior), &[finish], 5, now);
    assert_eq!(result["sessions"]["x"]["elapsedAtAnchorMs"], 10000);
}

#[test]
fn earlier_finish_restores_before_next_action() {
    let now = BASE_MS + 30000;
    let prior = compact(
        None,
        &[
            focus_start("x", 0),
            focus_start("y", 15000),
            control("resume", 20000, 5000),
        ],
        3,
        now,
    );
    let mut pause = control("pause", 18000, 3000);
    pause["action"]["timerId"] = json!("y");
    let result = compact(Some(&prior), &[control("finish", 10000, 0), pause], 5, now);
    assert_eq!(result["sessions"]["y"]["status"], "paused");
}

#[test]
fn late_restart_rebases_finished_timer() {
    let now = BASE_MS + 20000;
    let prior = compact(
        None,
        &[focus_start("x", 0), control("finish", 10000, 0)],
        2,
        now,
    );
    let result = reduce(Some(&prior), &[restart("b", 5000, 60000)], now);
    assert_eq!(result["history"][0]["elapsedMs"], 5000);
}

#[test]
fn restart_join_preserves_raw_observation() {
    let now = BASE_MS + 20000;
    let a = compact(
        None,
        &[restart("a", 0, 120000), control("pause", 10000, 80000)],
        2,
        now,
    );
    let b = compact(None, &[restart("b", 5000, 60000)], 1, now);
    let c = compact(None, &[restart("c", 8000, 120000)], 1, now);
    let joined = merge_snaps(&merge_snaps(&a, &b), &c);
    assert_eq!(joined["sessions"]["x"]["elapsedAtAnchorMs"], 80000);
    assert_eq!(joined, merge_snaps(&a, &merge_snaps(&b, &c)));
}

#[test]
fn legacy_cancel_preserves_elapsed() {
    let now = BASE_MS + 20000;
    let mut prior = compact(
        None,
        &[focus_start("x", 0), control("cancel", 4000, 3000)],
        2,
        now,
    );
    prior["version"] = json!(1);
    let session = prior["sessions"]["x"].as_object_mut().unwrap();
    session.remove("observations");
    session.remove("cancellations");
    let result = reduce(Some(&prior), &[control("finish", 10000, 0)], now);
    assert_eq!(result["history"][0]["elapsedMs"], 3000);
}

#[test]
fn displaced_session_rechecks_next_boundary() {
    let now = BASE_MS + 90000;
    let prior = compact(
        None,
        &[
            focus_start("x", 0),
            focus_start("y", 15000),
            control("resume", 20000, 5000),
            focus_start("z", 80000),
        ],
        4,
        now,
    );
    let result = compact(Some(&prior), &[control("finish", 10000, 0)], 5, now);
    assert_eq!(result["sessions"]["y"]["status"], "completed");
}

#[test]
fn clear_survives_earlier_finish() {
    let now = BASE_MS + 30000;
    let prior = compact(
        None,
        &[focus_start("x", 0), control("resume", 20000, 5000)],
        2,
        now,
    );
    let cleared = compact(Some(&prior), &[control("clear", 15000, 0)], 3, now);
    let result = reduce(Some(&cleared), &[control("finish", 10000, 0)], now);
    assert!(result["canonicalTimer"].is_null());
}

#[test]
fn earlier_finish_restores_other_timer_across_partitions() {
    let now = BASE_MS + 30000;
    let x = focus_start("x", 0);
    let y = focus_start("y", 15000);
    let finish = ev(
        "early",
        "e",
        1,
        BASE_MS + 10000,
        json!({"type":"timer.finish","timerId":"x"}),
    );
    let late = ev(
        "late",
        "l",
        1,
        now,
        json!({"type":"timer.finish","timerId":"x"}),
    );
    let resume = ev(
        "resume",
        "r",
        1,
        BASE_MS + 20000,
        json!({"type":"timer.resume","timerId":"x","observedElapsedMs":5000}),
    );
    let a = compact(None, &[x.clone(), late], 2, now);
    let b = compact(None, &[x.clone(), finish.clone()], 2, now);
    let c = compact(None, std::slice::from_ref(&y), 1, now);
    let prior = compact(None, &[x, y, resume], 3, now);
    let tail = compact(Some(&prior), &[finish], 4, now);
    for snapshot in [
        merge_snaps(&merge_snaps(&a, &c), &b),
        merge_snaps(&merge_snaps(&a, &b), &c),
        tail,
    ] {
        let result = reduce(Some(&snapshot), &[], now);
        assert_eq!(result["canonicalTimer"]["id"], "y");
        assert_eq!(result["canonicalTimer"]["status"], "running");
    }
}

#[test]
fn finish_preserves_stopped_elapsed() {
    let x = focus_start("x", 0);
    let y = focus_start("y", 5000);
    let cancel = ev(
        "cancel",
        "c",
        1,
        BASE_MS + 4000,
        json!({"type":"timer.cancel","timerId":"x","observedElapsedMs":3000}),
    );
    let now = BASE_MS + 10000;
    let finish = ev(
        "finish",
        "f",
        1,
        now,
        json!({"type":"timer.finish","timerId":"x"}),
    );
    for (stop, elapsed) in [(cancel, 3000), (y, 5000)] {
        let result = reduce(None, &[x.clone(), stop, finish.clone()], now);
        let row = result["history"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["timerId"] == "x")
            .unwrap();
        assert_eq!(row["elapsedMs"], elapsed);
    }
}

#[test]
fn first_finish_closes_session_across_partitions() {
    let start = ev(
        "start",
        "a",
        1,
        BASE_MS,
        json!({"type":"timer.start","timerId":"focus","phase":"focus","plannedDurationMs":60000}),
    );
    let finish = |id, time| {
        ev(
            id,
            id,
            1,
            BASE_MS + time,
            json!({"type":"timer.finish","timerId":"focus"}),
        )
    };
    let pause = ev(
        "pause",
        "p",
        1,
        BASE_MS + 15000,
        json!({"type":"timer.pause","timerId":"focus","observedElapsedMs":13000}),
    );
    let now = BASE_MS + 30000;
    let branch = |event| compact(None, &[start.clone(), event], 2, now);
    let first = branch(finish("early", 10000));
    let middle = branch(pause.clone());
    let last = branch(finish("late", 20000));
    let expected = reduce(Some(&first), &[], now)["history"].clone();
    for joined in [
        merge_snaps(&merge_snaps(&first, &middle), &last),
        merge_snaps(&first, &merge_snaps(&middle, &last)),
        compact(Some(&last), &[finish("early", 10000)], 3, now),
    ] {
        assert_eq!(reduce(Some(&joined), &[], now)["history"], expected);
    }
    let all = [start, finish("early", 10000), pause, finish("late", 20000)];
    assert_eq!(reduce(None, &all, now)["history"], expected);
}

#[test]
fn reused_timer_id_does_not_inherit_old_observations() {
    let action =
        json!({"type":"timer.start","timerId":"focus","phase":"focus","plannedDurationMs":60000});
    let start = ev("start", "a", 1, BASE_MS, action.clone());
    let pause = ev(
        "pause",
        "a",
        2,
        BASE_MS + 4000,
        json!({"type":"timer.pause","timerId":"focus","observedElapsedMs":3000}),
    );
    let restart = ev("restart", "b", 1, BASE_MS + 5000, action);
    let now = BASE_MS + 20000;
    let old = compact(None, &[start, pause], 2, now);
    let new = compact(None, &[restart], 1, now);
    let joined = merge_snaps(&old, &new);
    let mut expected = new["sessions"].clone();
    expected["focus"]["replacedSessions"] = json!([old["sessions"]["focus"]]);
    expected["focus"]["priorStarts"] = json!([old["sessions"]["focus"]["startedVersion"]]);
    expected["focus"]["priorLimits"] = json!([[
        old["sessions"]["focus"]["startedVersion"],
        old["sessions"]["focus"]["plannedDurationMs"]
    ]]);
    expected["focus"]["priorControls"] = json!([old["sessions"]["focus"]["lastVersion"]]);
    expected["focus"]["priorStops"] =
        json!([[old["sessions"]["focus"]["lastVersion"], 3000, false]]);
    assert_eq!(joined["sessions"], expected);
    assert_eq!(
        reduce(Some(&joined), &[], now)["canonicalTimer"]["status"],
        "running"
    );
}

#[test]
fn reused_timer_keeps_controls_after_restart() {
    let action =
        json!({"type":"timer.start","timerId":"focus","phase":"focus","plannedDurationMs":60000});
    let start = ev("start", "a", 1, BASE_MS, action.clone());
    let restart = ev("restart", "b", 1, BASE_MS + 5000, action);
    let now = BASE_MS + 20000;
    let new = compact(None, std::slice::from_ref(&restart), 1, now);
    for action in [
        json!({"type":"timer.finish","timerId":"focus"}),
        json!({"type":"timer.pause","timerId":"focus","observedElapsedMs":2000}),
        json!({"type":"timer.cancel","timerId":"focus","observedElapsedMs":2000}),
    ] {
        let control = ev("control", "a", 2, BASE_MS + 10000, action);
        let old = compact(None, &[start.clone(), control.clone()], 2, now);
        let expected = reduce(None, &[start.clone(), restart.clone(), control], now);
        for joined in [merge_snaps(&old, &new), merge_snaps(&new, &old)] {
            let actual = reduce(Some(&joined), &[], now);
            assert_eq!(actual["canonicalTimer"], expected["canonicalTimer"]);
            assert_eq!(actual["history"], expected["history"]);
        }
    }
}

#[test]
fn legacy_finish_survives_later_peer_pause() {
    let start = focus_start("focus", 0);
    let pause = |id, time| {
        ev(
            id,
            id,
            1,
            BASE_MS + time,
            json!({"type":"timer.pause","timerId":"focus","observedElapsedMs":3000}),
        )
    };
    let finish = ev(
        "finish",
        "focus",
        2,
        BASE_MS + 10000,
        json!({"type":"timer.finish","timerId":"focus"}),
    );
    let now = BASE_MS + 30000;
    let mut old = compact(None, &[start.clone(), pause("early", 4000), finish], 3, now);
    old["sessions"]["focus"]
        .as_object_mut()
        .unwrap()
        .remove("observations");
    let late = compact(None, &[start.clone(), pause("late", 20000)], 2, now);
    let resume = ev(
        "resume",
        "b",
        1,
        BASE_MS + 2000,
        json!({"type":"timer.resume","timerId":"focus","observedElapsedMs":1500}),
    );
    let early = compact(None, &[start, resume.clone()], 2, now);
    for joined in [
        merge_snaps(&old, &late),
        merge_snaps(&old, &early),
        merge_snaps(&early, &old),
    ] {
        assert_eq!(
            reduce(Some(&joined), &[], now)["history"][0]["elapsedMs"],
            3000
        );
    }
    assert_eq!(
        reduce(Some(&old), &[resume], now)["history"][0]["elapsedMs"],
        3000
    );
}

#[test]
fn pre_observation_snapshot_preserves_paused_elapsed() {
    let start = ev(
        "start",
        "dev-a",
        1,
        BASE_MS,
        json!({"type":"timer.start","timerId":"focus","phase":"focus","plannedDurationMs":60000}),
    );
    let pause = ev(
        "pause",
        "dev-a",
        2,
        BASE_MS + 4000,
        json!({"type":"timer.pause","timerId":"focus","observedElapsedMs":3000}),
    );
    let finish = ev(
        "finish",
        "dev-b",
        1,
        BASE_MS + 10000,
        json!({"type":"timer.finish","timerId":"focus"}),
    );
    let now = BASE_MS + 30000;
    let mut paused = compact(None, &[start.clone(), pause.clone()], 2, now);
    let mut finished = compact(None, &[start.clone(), pause, finish.clone()], 3, now);
    for snapshot in [&mut paused, &mut finished] {
        snapshot["sessions"]["focus"]
            .as_object_mut()
            .unwrap()
            .remove("observations");
    }
    assert_eq!(merge_snaps(&finished, &finished), finished);
    let result = reduce(Some(&paused), std::slice::from_ref(&finish), now);
    assert_eq!(result["history"][0]["elapsedMs"], 3000);
    let other = compact(None, &[start, finish], 2, now);
    let joined = merge_snaps(&paused, &other);
    assert_eq!(
        reduce(Some(&joined), &[], now)["history"],
        result["history"]
    );
}

#[test]
fn checkpoint_writers_upgrade_legacy_snapshots() {
    let mut legacy = compact(None, &[], 0, BASE_MS);
    legacy["version"] = json!(1);
    let rewritten = compact(Some(&legacy), &[], 0, BASE_MS);
    assert_eq!(rewritten["version"], 2);
    assert_eq!(merge_snaps(&legacy, &legacy)["version"], 2);
    assert_eq!(
        reduce(Some(&legacy), &[], BASE_MS),
        reduce(Some(&rewritten), &[], BASE_MS)
    );
}

#[test]
fn explicit_finish_survives_offline_controls_and_compaction() {
    let start = ev(
        "start",
        "dev-a",
        1,
        BASE_MS,
        json!({"type":"timer.start","timerId":"focus","phase":"focus","plannedDurationMs":60000}),
    );
    let finish = ev(
        "finish",
        "dev-a",
        2,
        BASE_MS + 10000,
        json!({"type":"timer.finish","timerId":"focus"}),
    );
    let now = BASE_MS + 30000;
    let completed = compact(None, &[start.clone(), finish.clone()], 2, now);
    for kind in ["timer.pause", "timer.resume", "timer.cancel"] {
        let other = ev(
            "other",
            "dev-b",
            1,
            BASE_MS + 20000,
            json!({"type":kind,"timerId":"focus","observedElapsedMs":20000}),
        );
        let remote = compact(None, &[start.clone(), other.clone()], 2, now);
        let joined = merge_snaps(&completed, &remote);
        assert_eq!(joined, merge_snaps(&remote, &completed));
        for result in [
            reduce(None, &[other.clone(), start.clone(), finish.clone()], now),
            reduce(Some(&completed), &[other], now),
            reduce(Some(&remote), std::slice::from_ref(&finish), now),
            reduce(Some(&joined), &[], now),
        ] {
            assert_eq!(result["canonicalTimer"]["status"], "completed", "{kind}");
            assert_eq!(result["history"][0]["elapsedMs"], 10000, "{kind}");
        }
    }
}

#[test]
fn permutation_invariance_out_of_order_events_converge() {
    let t1 = task_id_for("Deep work");
    let t2 = task_id_for("Ship sync v2");
    let events = vec![
        ev(
            "e1",
            "dev-a",
            1,
            BASE_MS + 1_000,
            json!({"type": "task.upsert", "taskId": t1, "title": "Deep work"}),
        ),
        ev(
            "e2",
            "dev-a",
            2,
            BASE_MS + 2_000,
            json!({"type": "pref.selectedTask", "taskId": t1}),
        ),
        ev(
            "e3",
            "dev-a",
            3,
            BASE_MS + 3_000,
            json!({"type": "timer.start", "timerId": "tm-1", "phase": "focus", "plannedDurationMs": 1_500_000, "taskId": t1}),
        ),
        ev(
            "e4",
            "dev-b",
            1,
            BASE_MS + 60_000,
            json!({"type": "timer.pause", "timerId": "tm-1", "observedElapsedMs": 57_000}),
        ),
        ev(
            "e5",
            "dev-b",
            2,
            BASE_MS + 120_000,
            json!({"type": "timer.resume", "timerId": "tm-1", "observedElapsedMs": 57_000}),
        ),
        ev(
            "e6",
            "dev-a",
            4,
            BASE_MS + 200_000,
            json!({"type": "task.rename", "taskId": t1, "newTaskId": t2, "title": "Ship sync v2"}),
        ),
        ev(
            "e7",
            "dev-b",
            3,
            BASE_MS + 300_000,
            json!({"type": "timer.finish", "timerId": "tm-1"}),
        ),
        ev(
            "e8",
            "dev-a",
            5,
            BASE_MS + 310_000,
            json!({"type": "task.complete", "taskId": t2, "done": true}),
        ),
        ev(
            "e9",
            "dev-b",
            4,
            BASE_MS + 320_000,
            json!({"type": "task.plan", "taskId": t2, "day": "2026-12-26", "rank": 0, "estimate": 4}),
        ),
    ];
    let now = BASE_MS + 400_000;
    let forward = reduce(None, &events, now);
    let mut reversed = events.clone();
    reversed.reverse();
    let backward = reduce(None, &reversed, now);
    assert_eq!(forward, backward);
    assert_eq!(forward["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(forward["tasks"][0]["id"], t2);
    assert_eq!(forward["history"][0]["taskId"], t2);
    assert_eq!(forward["history"][0]["status"], "completed");
    assert_eq!(forward["selectedTaskId"], t2);
    assert_eq!(forward["taskCompletions"][0]["done"], true);
    assert_eq!(forward["taskPlans"][0]["estimate"], 4);
}

#[test]
fn compaction_equivalence_and_long_offline_client_catchup() {
    let t_alpha = task_id_for("Alpha");
    let t_beta = task_id_for("Beta");
    let old_events = vec![
        ev(
            "e1",
            "dev-a",
            1,
            BASE_MS + 1_000,
            json!({"type": "task.upsert", "taskId": t_alpha, "title": "Alpha"}),
        ),
        ev(
            "e2",
            "dev-a",
            2,
            BASE_MS + 2_000,
            json!({"type": "timer.start", "timerId": "tm-1", "phase": "focus", "plannedDurationMs": 60_000, "taskId": t_alpha}),
        ),
        ev(
            "e3",
            "dev-a",
            3,
            BASE_MS + 100_000,
            json!({"type": "task.delete", "taskId": t_alpha}),
        ),
        ev(
            "e4",
            "dev-a",
            4,
            BASE_MS + 110_000,
            json!({"type": "pref.duration", "phase": "focus", "durationMs": 1_800_000}),
        ),
    ];
    // Server compacts events 1..4 while dev-offline was disconnected for months.
    let snap = compact(None, &old_events, 4, BASE_MS + 200_000);

    // dev-offline reconnects with:
    // - an already-compacted retry from dev-a (should be ignored via vectorClock)
    // - a stale upsert of Alpha from BEFORE it was deleted (must NOT resurrect Alpha!)
    // - a valid offline completed focus session on Beta (must be preserved!)
    // - an older duration edit from BEFORE dev-a's 30m setting (must NOT clobber!)
    let tail_and_offline = vec![
        ev(
            "e1",
            "dev-a",
            1,
            BASE_MS + 1_000,
            json!({"type": "task.upsert", "taskId": t_alpha, "title": "Alpha"}),
        ),
        ev(
            "off-1",
            "dev-off",
            1,
            BASE_MS + 50_000,
            json!({"type": "task.upsert", "taskId": t_alpha, "title": "Alpha"}),
        ),
        ev(
            "off-2",
            "dev-off",
            2,
            BASE_MS + 55_000,
            json!({"type": "pref.duration", "phase": "focus", "durationMs": 1_200_000}),
        ),
        ev(
            "off-3",
            "dev-off",
            3,
            BASE_MS + 60_000,
            json!({"type": "task.upsert", "taskId": t_beta, "title": "Beta"}),
        ),
        ev(
            "off-4",
            "dev-off",
            4,
            BASE_MS + 65_000,
            json!({"type": "timer.start", "timerId": "tm-off", "phase": "focus", "plannedDurationMs": 60_000, "taskId": t_beta}),
        ),
        ev(
            "off-5",
            "dev-off",
            5,
            BASE_MS + 90_000,
            json!({"type": "timer.finish", "timerId": "tm-off"}),
        ),
    ];

    let now = BASE_MS + 500_000;
    let compacted_result = reduce(Some(&snap), &tail_and_offline, now);
    let mut full_events = old_events.clone();
    full_events.extend(tail_and_offline.iter().cloned());
    let full_result = reduce(None, &full_events, now);

    assert_eq!(compacted_result["tasks"], full_result["tasks"]);
    assert_eq!(compacted_result["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(compacted_result["tasks"][0]["id"], t_beta);
    assert_eq!(compacted_result["durationsMs"], full_result["durationsMs"]);
    assert_eq!(compacted_result["durationsMs"]["focus"], 1_800_000);
    assert_eq!(compacted_result["history"].as_array().unwrap().len(), 2);
    assert_eq!(compacted_result["outcomes"]["e1"]["status"], "duplicate");
    assert_eq!(compacted_result["outcomes"]["off-1"]["status"], "ignored");
    assert_eq!(compacted_result["outcomes"]["off-2"]["status"], "ignored");
    assert_eq!(compacted_result["outcomes"]["off-5"]["status"], "applied");
}

#[test]
fn offline_auto_start_break_dropped_when_parent_focus_cancelled() {
    let events = vec![
        ev(
            "e1",
            "dev-a",
            1,
            BASE_MS,
            json!({"type": "timer.start", "timerId": "tm-focus", "phase": "focus", "plannedDurationMs": 1_500_000}),
        ),
        // Device B cancels focus at +5m
        ev(
            "e2",
            "dev-b",
            1,
            BASE_MS + 300_000,
            json!({"type": "timer.cancel", "timerId": "tm-focus", "observedElapsedMs": 300_000}),
        ),
        // Device A (offline) auto-started a break at +25m assuming tm-focus finished
        ev(
            "e3",
            "dev-a",
            2,
            BASE_MS + 1_500_000,
            json!({"type": "timer.start", "timerId": "tm-break", "phase": "short_break", "plannedDurationMs": 300_000, "afterTimerId": "tm-focus"}),
        ),
    ];
    let result = reduce(None, &events, BASE_MS + 1_600_000);
    assert_eq!(result["outcomes"]["e3"]["status"], "ignored");
    assert_eq!(result["canonicalTimer"]["id"], "tm-focus");
    assert_eq!(result["canonicalTimer"]["status"], "cancelled");
    assert_eq!(result["history"].as_array().unwrap().len(), 1);
}

#[test]
fn auto_start_break_succeeds_when_parent_focus_auto_completed() {
    let events = vec![
        ev(
            "e1",
            "dev-a",
            1,
            BASE_MS,
            json!({"type": "timer.start", "timerId": "tm-focus", "phase": "focus", "plannedDurationMs": 1_500_000}),
        ),
        ev(
            "e2",
            "dev-a",
            2,
            BASE_MS + 1_500_000,
            json!({"type": "timer.start", "timerId": "tm-break", "phase": "short_break", "plannedDurationMs": 300_000, "afterTimerId": "tm-focus"}),
        ),
    ];
    let result = reduce(None, &events, BASE_MS + 1_600_000);
    assert_eq!(result["outcomes"]["e2"]["status"], "applied");
    assert_eq!(result["canonicalTimer"]["id"], "tm-break");
    assert_eq!(result["canonicalTimer"]["status"], "running");
    assert_eq!(result["history"].as_array().unwrap().len(), 1);
    assert_eq!(result["history"][0]["status"], "completed");
}

#[test]
fn open_ended_focus_runs_past_planned_duration_until_finished() {
    let events = vec![ev(
        "e1",
        "dev-a",
        1,
        BASE_MS,
        json!({"type": "timer.start", "timerId": "tm-flow", "phase": "focus", "plannedDurationMs": 1_500_000, "openEnded": true}),
    )];
    let running = reduce(None, &events, BASE_MS + 3_600_000);
    assert_eq!(running["canonicalTimer"]["status"], "running");
    assert_eq!(running["canonicalTimer"]["openEnded"], true);
    assert!(running["history"].as_array().unwrap().is_empty());

    let mut finished_events = events;
    finished_events.push(ev(
        "e2",
        "dev-a",
        2,
        BASE_MS + 2_400_000,
        json!({"type": "timer.finish", "timerId": "tm-flow"}),
    ));
    let finished = reduce(None, &finished_events, BASE_MS + 3_600_000);
    assert_eq!(finished["canonicalTimer"]["status"], "completed");
    assert_eq!(finished["history"][0]["elapsedMs"], 2_400_000);
}

#[test]
fn crdt_snapshot_merge_is_commutative_associative_and_idempotent() {
    let t_a = task_id_for("Task A");
    let t_b = task_id_for("Task B");
    let t_c = task_id_for("Task C");

    let snap_a = compact(
        None,
        &[
            ev(
                "a1",
                "dev-a",
                1,
                BASE_MS + 1_000,
                json!({"type": "task.upsert", "taskId": t_a, "title": "Task A"}),
            ),
            ev(
                "a2",
                "dev-a",
                2,
                BASE_MS + 2_000,
                json!({"type": "pref.autoStart", "enabled": true}),
            ),
            ev(
                "a3",
                "dev-a",
                3,
                BASE_MS + 3_000,
                json!({"type": "timer.start", "timerId": "tm-a", "phase": "focus", "plannedDurationMs": 60_000}),
            ),
        ],
        3,
        BASE_MS + 100_000,
    );
    let snap_b = compact(
        None,
        &[
            ev(
                "b1",
                "dev-b",
                1,
                BASE_MS + 1_500,
                json!({"type": "task.upsert", "taskId": t_b, "title": "Task B"}),
            ),
            ev(
                "b2",
                "dev-b",
                2,
                BASE_MS + 2_500,
                json!({"type": "pref.autoStart", "enabled": false}),
            ),
            ev(
                "b3",
                "dev-b",
                3,
                BASE_MS + 5_000,
                json!({"type": "timer.start", "timerId": "tm-b", "phase": "focus", "plannedDurationMs": 60_000}),
            ),
        ],
        3,
        BASE_MS + 100_000,
    );
    let snap_c = compact(
        None,
        &[
            ev(
                "c1",
                "dev-c",
                1,
                BASE_MS + 4_000,
                json!({"type": "task.upsert", "taskId": t_c, "title": "Task C"}),
            ),
            ev(
                "c2",
                "dev-c",
                2,
                BASE_MS + 4_500,
                json!({"type": "task.delete", "taskId": t_a}),
            ),
        ],
        2,
        BASE_MS + 100_000,
    );

    // Commutative: merge(A, B) == merge(B, A)
    assert_eq!(merge_snaps(&snap_a, &snap_b), merge_snaps(&snap_b, &snap_a));
    // Idempotent: merge(A, A) == A
    assert_eq!(merge_snaps(&snap_a, &snap_a), snap_a);
    // Associative: merge(merge(A, B), C) == merge(A, merge(B, C))
    let left_assoc = merge_snaps(&merge_snaps(&snap_a, &snap_b), &snap_c);
    let right_assoc = merge_snaps(&snap_a, &merge_snaps(&snap_b, &snap_c));
    assert_eq!(left_assoc, right_assoc);
    assert_eq!(left_assoc["autoStart"]["enabled"], false);
    assert_eq!(left_assoc["tasks"][&t_a]["deleted"], true);
    assert_eq!(left_assoc["tasks"][&t_b]["deleted"], false);
    assert_eq!(left_assoc["tasks"][&t_c]["deleted"], false);
}

#[test]
fn peer_delta_planner_handles_normal_and_long_offline_iroh_peers() {
    // Normal peer: remote is behind local, but NOT behind local compaction.
    let normal = plan_delta(
        json!({"dev-a": 10, "dev-b": 5}),
        json!({"dev-a": 4, "dev-b": 2}),
        json!({"dev-a": 7, "dev-b": 5}),
        json!({"dev-a": 4, "dev-b": 2}),
    );
    assert_eq!(normal["sendSnapshot"], false);
    assert_eq!(normal["requestSnapshot"], false);
    assert_eq!(normal["sendAfter"], json!({"dev-a": 7}));

    // Long-offline peer: remote dev-a=1 is behind local compacted dev-a=4!
    let offline = plan_delta(
        json!({"dev-a": 10, "dev-b": 5}),
        json!({"dev-a": 4, "dev-b": 2}),
        json!({"dev-a": 1, "dev-b": 5}),
        json!({}),
    );
    assert_eq!(offline["sendSnapshot"], true);
    assert_eq!(offline["requestSnapshot"], false);
    assert_eq!(offline["sendAfter"], json!({"dev-a": 4}));
}

#[test]
fn unknown_action_type_is_ignored_for_forward_compatibility() {
    let events = vec![
        ev(
            "e1",
            "dev-new",
            1,
            BASE_MS + 1_000,
            json!({"type": "future.widget", "foo": 42}),
        ),
        ev(
            "e2",
            "dev-new",
            2,
            BASE_MS + 2_000,
            json!({"type": "pref.autoStart", "enabled": true}),
        ),
    ];
    let result = reduce(None, &events, BASE_MS + 5_000);
    assert_eq!(result["outcomes"]["e1"]["status"], "ignored");
    assert_eq!(result["outcomes"]["e2"]["status"], "applied");
    assert_eq!(result["autoStartBreaks"], true);
}

#[test]
fn conflicting_duplicate_event_id_fails_closed() {
    let events = vec![
        ev(
            "dup-1",
            "dev-a",
            1,
            BASE_MS + 1_000,
            json!({"type": "pref.autoStart", "enabled": true}),
        ),
        ev(
            "dup-1",
            "dev-a",
            1,
            BASE_MS + 1_000,
            json!({"type": "pref.autoStart", "enabled": false}),
        ),
    ];
    let req = json!({ "events": events, "nowMs": BASE_MS + 2_000 });
    let err = dispatch_json("eventLog.reduce.v1", &req.to_string()).unwrap_err();
    assert!(
        err.to_string().contains("conflicting duplicate event id"),
        "{err}"
    );
}

#[test]
fn multi_device_server_and_iroh_convergence_under_repeated_compaction() {
    // Deterministic PRNG (xorshift64) so test is 100% reproducible while
    // exercising 200+ mixed operations across 5 devices, offline partitions,
    // repeated server compaction, and independent Iroh peer compaction.
    let mut seed: u64 = 0x5EED_C0DE_2026_1226;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let devices = [
        "dev-phone",
        "dev-mac",
        "dev-linux",
        "dev-android",
        "dev-web",
    ];
    let titles = [
        "Write spec",
        "Fix sync",
        "Ship release",
        "Review PR",
        "Read book",
    ];
    let mut origin_seqs = [0i64; 5];
    let mut all_events: Vec<Value> = Vec::new();
    let mut active_timers: Vec<String> = Vec::new();
    let mut next_timer_num = 1u64;

    for step in 0..180 {
        let dev_idx = (next_u64() as usize) % devices.len();
        origin_seqs[dev_idx] += 1;
        let dev = devices[dev_idx];
        let oseq = origin_seqs[dev_idx];
        let id = format!("ev-{dev}-{oseq}");
        // Simulate slight clock jitter across devices while staying valid.
        let jitter = ((next_u64() % 15_000) as i64) - 7_500;
        let at_ms = BASE_MS + (step as i64) * 20_000 + jitter;
        let kind = next_u64() % 10;
        let title = titles[(next_u64() as usize) % titles.len()];
        let tid = task_id_for(title);

        let action = match kind {
            0 => json!({"type": "task.upsert", "taskId": tid, "title": title}),
            1 => json!({"type": "task.delete", "taskId": tid}),
            2 => json!({"type": "task.complete", "taskId": tid, "done": (next_u64() % 2) == 0}),
            3 => json!({
                "type": "task.plan",
                "taskId": tid,
                "day": if next_u64() % 3 == 0 { Value::Null } else { json!("2026-12-26") },
                "rank": 0,
                "estimate": ((next_u64() % 6) + 1)
            }),
            4 => json!({
                "type": "pref.duration",
                "phase": "focus",
                "durationMs": (((next_u64() % 5) + 1) * 5 * 60_000)
            }),
            5 => json!({"type": "pref.autoStart", "enabled": (next_u64() % 2) == 0}),
            6 => {
                json!({"type": "pref.selectedTask", "taskId": if next_u64() % 3 == 0 { Value::Null } else { json!(tid) }})
            }
            7 => {
                let timer_id = format!("tm-{next_timer_num}");
                next_timer_num += 1;
                active_timers.push(timer_id.clone());
                json!({
                    "type": "timer.start",
                    "timerId": timer_id,
                    "phase": "focus",
                    "plannedDurationMs": 300_000,
                    "taskId": tid
                })
            }
            8 if !active_timers.is_empty() => {
                let timer_id = active_timers[(next_u64() as usize) % active_timers.len()].clone();
                json!({"type": "timer.finish", "timerId": timer_id})
            }
            _ if !active_timers.is_empty() => {
                let timer_id = active_timers[(next_u64() as usize) % active_timers.len()].clone();
                json!({"type": "timer.cancel", "timerId": timer_id, "observedElapsedMs": 30_000})
            }
            _ => json!({"type": "pref.autoStart", "enabled": true}),
        };
        all_events.push(ev(&id, dev, oseq, at_ms, action));
    }

    let now_ms = BASE_MS + 180 * 25_000;
    // Ground truth: replay every event from scratch.
    let oracle = reduce(None, &all_events, now_ms);

    // Server incremental compaction every 35 events (in arrival order),
    // retaining any uncompactedEventIds across rounds just like real storage.
    let mut server_snap: Option<Value> = None;
    let mut server_retained: Vec<Value> = Vec::new();
    let mut compacted_seq = 0i64;
    for chunk in all_events.chunks(35) {
        compacted_seq += chunk.len() as i64;
        server_retained.extend(chunk.iter().cloned());
        let (next_snap, next_retained) = compact_with_retained(
            server_snap.as_ref(),
            &server_retained,
            compacted_seq,
            now_ms,
        );
        server_snap = Some(next_snap);
        server_retained = next_retained;
    }
    let from_server_compacted = reduce(server_snap.as_ref(), &server_retained, now_ms);
    assert_eq!(from_server_compacted["tasks"], oracle["tasks"]);
    assert_eq!(
        from_server_compacted["taskCompletions"],
        oracle["taskCompletions"]
    );
    assert_eq!(from_server_compacted["taskPlans"], oracle["taskPlans"]);
    assert_eq!(from_server_compacted["durationsMs"], oracle["durationsMs"]);
    assert_eq!(
        from_server_compacted["autoStartBreaks"],
        oracle["autoStartBreaks"]
    );
    assert_eq!(
        from_server_compacted["selectedTaskId"],
        oracle["selectedTaskId"]
    );
    assert_eq!(from_server_compacted["vectorClock"], oracle["vectorClock"]);

    // Iroh P2P: partition into 3 disjoint device groups (contiguous per-device
    // originSeq prefixes), compact each peer independently while retaining
    // uncompacted cross-peer dependency events, then merge snapshots in two
    // different orders and replay the retained uncompacted tail.
    let p1: Vec<Value> = all_events
        .iter()
        .filter(|e| matches!(e["deviceId"].as_str(), Some("dev-phone" | "dev-mac")))
        .cloned()
        .collect();
    let p2: Vec<Value> = all_events
        .iter()
        .filter(|e| matches!(e["deviceId"].as_str(), Some("dev-linux" | "dev-android")))
        .cloned()
        .collect();
    let p3: Vec<Value> = all_events
        .iter()
        .filter(|e| e["deviceId"].as_str() == Some("dev-web"))
        .cloned()
        .collect();
    let (s1, r1) = compact_with_retained(None, &p1, p1.len() as i64, now_ms);
    let (s2, r2) = compact_with_retained(None, &p2, p2.len() as i64, now_ms);
    let (s3, r3) = compact_with_retained(None, &p3, p3.len() as i64, now_ms);
    let m123 = merge_snaps(&merge_snaps(&s1, &s2), &s3);
    let m321 = merge_snaps(&s3, &merge_snaps(&s2, &s1));
    assert_eq!(m123, m321);
    let mut iroh_retained = Vec::new();
    iroh_retained.extend(r1);
    iroh_retained.extend(r2);
    iroh_retained.extend(r3);
    let iroh_reduced = reduce(Some(&m123), &iroh_retained, now_ms);
    assert_eq!(iroh_reduced["tasks"], oracle["tasks"]);
    assert_eq!(iroh_reduced["taskCompletions"], oracle["taskCompletions"]);
    assert_eq!(iroh_reduced["taskPlans"], oracle["taskPlans"]);
    assert_eq!(iroh_reduced["durationsMs"], oracle["durationsMs"]);
    assert_eq!(iroh_reduced["autoStartBreaks"], oracle["autoStartBreaks"]);
    assert_eq!(iroh_reduced["selectedTaskId"], oracle["selectedTaskId"]);
    assert_eq!(iroh_reduced["vectorClock"], oracle["vectorClock"]);
}

#[test]
fn coderabbit_t1_t2_t3_t4_snapshot_join_commutativity_and_independent_versions() {
    let tx = task_id_for("Task X");
    let ty = task_id_for("Task Y");

    // T1: A selects X; B extends A with rename X->Y. merge(A,B) == merge(B,A).
    let base_events = vec![
        ev(
            "a1",
            "dev-a",
            1,
            BASE_MS + 1_000,
            json!({"type": "task.upsert", "taskId": tx, "title": "Task X"}),
        ),
        ev(
            "a2",
            "dev-a",
            2,
            BASE_MS + 2_000,
            json!({"type": "pref.selectedTask", "taskId": tx}),
        ),
    ];
    let snap_a = compact(None, &base_events, 2, BASE_MS + 5_000);
    let rename_ev = ev(
        "b1",
        "dev-b",
        1,
        BASE_MS + 3_000,
        json!({"type": "task.rename", "taskId": tx, "newTaskId": ty, "title": "Task Y"}),
    );
    let snap_b = compact(
        Some(&snap_a),
        std::slice::from_ref(&rename_ev),
        3,
        BASE_MS + 5_000,
    );
    assert_eq!(merge_snaps(&snap_a, &snap_b), merge_snaps(&snap_b, &snap_a));

    // T2 & T4: Start T on X at 1_000, pause at 3_000, offline retarget to Y at 2_000.
    // Retarget must apply, preserve Y across merge(A,B) and merge(B,A), and keep
    // lastIntent as pause (not retarget!).
    let start_t = ev(
        "s1",
        "dev-a",
        1,
        BASE_MS + 1_000,
        json!({"type": "timer.start", "timerId": "tm-1", "phase": "focus", "plannedDurationMs": 60_000, "taskId": tx}),
    );
    let pause_t = ev(
        "p1",
        "dev-a",
        2,
        BASE_MS + 3_000,
        json!({"type": "timer.pause", "timerId": "tm-1", "observedElapsedMs": 2_000}),
    );
    let retarget_t = ev(
        "r1",
        "dev-b",
        1,
        BASE_MS + 2_000,
        json!({"type": "timer.retarget", "timerId": "tm-1", "taskId": ty}),
    );
    let snap_no_retarget = compact(
        None,
        &[start_t.clone(), pause_t.clone()],
        2,
        BASE_MS + 4_000,
    );
    let after_late_retarget = reduce(
        Some(&snap_no_retarget),
        std::slice::from_ref(&retarget_t),
        BASE_MS + 5_000,
    );
    assert_eq!(after_late_retarget["canonicalTimer"]["taskId"], ty);
    assert_eq!(
        after_late_retarget["canonicalTimer"]["lastIntent"]["type"],
        "pause"
    );
    assert_eq!(
        after_late_retarget["canonicalTimer"]["lastIntent"]["commandId"],
        "p1"
    );

    let snap_with_retarget = compact(None, &[start_t, retarget_t, pause_t], 3, BASE_MS + 4_000);
    let merged_lr = merge_snaps(&snap_no_retarget, &snap_with_retarget);
    let merged_rl = merge_snaps(&snap_with_retarget, &snap_no_retarget);
    assert_eq!(merged_lr, merged_rl);
    let reduced_merged = reduce(Some(&merged_lr), &[], BASE_MS + 5_000);
    assert_eq!(reduced_merged["canonicalTimer"]["taskId"], ty);

    // T3: Start timer-zz at 1_000, extend with timer-aa at 2_000 -> merging prefix
    // with extension must keep timer-aa as current (not superseded timer-zz!).
    let start_zz = ev(
        "zz1",
        "dev-a",
        1,
        BASE_MS + 1_000,
        json!({"type": "timer.start", "timerId": "timer-zz", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let start_aa = ev(
        "aa1",
        "dev-a",
        2,
        BASE_MS + 2_000,
        json!({"type": "timer.start", "timerId": "timer-aa", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let prefix = compact(None, &[start_zz], 1, BASE_MS + 3_000);
    let ext = compact(Some(&prefix), &[start_aa], 2, BASE_MS + 3_000);
    let merged_prefix_ext = merge_snaps(&prefix, &ext);
    assert_eq!(merged_prefix_ext, merge_snaps(&ext, &prefix));
    let reduced_curr = reduce(Some(&merged_prefix_ext), &[], BASE_MS + 3_000);
    assert_eq!(reduced_curr["canonicalTimer"]["id"], "timer-aa");
    assert_eq!(reduced_curr["canonicalTimer"]["status"], "running");
}

#[test]
fn coderabbit_t5_t6_t7_t8_t9_t10_t11_t12_regressions() {
    let ta = task_id_for("Alpha");
    let tb = task_id_for("Beta");

    // T5: Full VersionKey (atMs, deviceId, id) when combining renamed-task edits.
    let t5_events = vec![
        ev(
            "u1",
            "dev-a",
            1,
            BASE_MS + 1_000,
            json!({"type": "task.upsert", "taskId": ta, "title": "Alpha"}),
        ),
        ev(
            "rn1",
            "dev-a",
            2,
            BASE_MS + 2_000,
            json!({"type": "task.rename", "taskId": ta, "newTaskId": tb, "title": "Beta"}),
        ),
        ev(
            "aaaaaaaa",
            "device-z",
            1,
            BASE_MS + 3_000,
            json!({"type": "task.complete", "taskId": ta, "done": true}),
        ),
        ev(
            "zzzzzzzz",
            "device-a",
            1,
            BASE_MS + 3_000,
            json!({"type": "task.complete", "taskId": tb, "done": false}),
        ),
    ];
    let t5_out = reduce(None, &t5_events, BASE_MS + 5_000);
    assert_eq!(t5_out["taskCompletions"][0]["done"], true);
    assert_eq!(t5_out["taskCompletions"][0]["editId"], "aaaaaaaa");

    // T6 & T7 & Arch #1: Contiguous prefix, missing-dependency pause, and unknown action
    // are NOT retired into vectorClock and are returned in uncompactedEventIds.
    let gap_ev = ev(
        "g2",
        "dev-gap",
        2,
        BASE_MS + 2_000,
        json!({"type": "pref.autoStart", "enabled": true}),
    );
    let missing_pause = ev(
        "mp1",
        "dev-p",
        1,
        BASE_MS + 31_000,
        json!({"type": "timer.pause", "timerId": "tm-missing", "observedElapsedMs": 30_000}),
    );
    let unknown_ev = ev(
        "uk1",
        "dev-u",
        1,
        BASE_MS + 1_000,
        json!({"type": "future.action", "x": 1}),
    );
    let raw = dispatch_json(
        "eventLog.compact.v1",
        &json!({"events": [gap_ev, missing_pause, unknown_ev], "compactedUpToSeq": 3, "nowMs": BASE_MS + 40_000}).to_string(),
    ).expect("compact ok");
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["snapshot"]["vectorClock"], json!({}));
    assert_eq!(parsed["uncompactedEventIds"], json!(["g2", "mp1", "uk1"]));

    // T8: Compacted natural completion revised by earlier offline finish AND competing start.
    let start_a = ev(
        "sa1",
        "dev-a",
        1,
        BASE_MS + 1_000,
        json!({"type": "timer.start", "timerId": "tm-a", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let later_pref = ev(
        "sa2",
        "dev-a",
        2,
        BASE_MS + 100_000,
        json!({"type": "pref.autoStart", "enabled": true}),
    );
    let snap_auto = compact(
        None,
        &[start_a.clone(), later_pref.clone()],
        2,
        BASE_MS + 100_000,
    );
    let early_finish = ev(
        "ef1",
        "dev-b",
        1,
        BASE_MS + 31_000,
        json!({"type": "timer.finish", "timerId": "tm-a"}),
    );
    let revised_finish = reduce(
        Some(&snap_auto),
        std::slice::from_ref(&early_finish),
        BASE_MS + 120_000,
    );
    assert_eq!(revised_finish["history"][0]["elapsedMs"], 30_000);
    let early_start_b = ev(
        "sb1",
        "dev-b",
        1,
        BASE_MS + 31_000,
        json!({"type": "timer.start", "timerId": "tm-b", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let revised_super = reduce(Some(&snap_auto), &[early_start_b], BASE_MS + 120_000);
    let tm_a_row = revised_super["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["timerId"] == "tm-a")
        .unwrap();
    assert_eq!(tm_a_row["status"], "superseded");
    assert_eq!(tm_a_row["elapsedMs"], 30_000);

    // T9: Offline clear at 2_000 must NOT clear current_timer_id after pause at 3_000.
    let st9 = ev(
        "t9s",
        "dev-a",
        1,
        BASE_MS + 1_000,
        json!({"type": "timer.start", "timerId": "tm-9", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let p9 = ev(
        "t9p",
        "dev-a",
        2,
        BASE_MS + 3_000,
        json!({"type": "timer.pause", "timerId": "tm-9", "observedElapsedMs": 2_000}),
    );
    let c9 = ev(
        "t9c",
        "dev-b",
        1,
        BASE_MS + 2_000,
        json!({"type": "timer.clear", "timerId": "tm-9"}),
    );
    let snap9 = compact(None, &[st9, p9], 2, BASE_MS + 4_000);
    let out9 = reduce(Some(&snap9), &[c9], BASE_MS + 5_000);
    assert_eq!(out9["canonicalTimer"]["id"], "tm-9");
    assert_eq!(out9["canonicalTimer"]["status"], "paused");

    // T10: Offline rename Alpha->Beta at 2_000 after Alpha deleted at 3_000 keeps Beta!
    let up_a = ev(
        "u10",
        "dev-a",
        1,
        BASE_MS + 1_000,
        json!({"type": "task.upsert", "taskId": ta, "title": "Alpha"}),
    );
    let del_a = ev(
        "d10",
        "dev-a",
        2,
        BASE_MS + 3_000,
        json!({"type": "task.delete", "taskId": ta}),
    );
    let ren_ab = ev(
        "r10",
        "dev-b",
        1,
        BASE_MS + 2_000,
        json!({"type": "task.rename", "taskId": ta, "newTaskId": tb, "title": "Beta"}),
    );
    let snap10 = compact(None, &[up_a, del_a], 2, BASE_MS + 4_000);
    let out10 = reduce(Some(&snap10), &[ren_ab], BASE_MS + 5_000);
    assert_eq!(out10["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(out10["tasks"][0]["id"], tb);

    // T11: Resume A at 21_000 after B started at 11_000 keeps A running as current!
    let out11 = reduce(
        None,
        &[
            ev(
                "s11a",
                "dev-a",
                1,
                BASE_MS + 1_000,
                json!({"type": "timer.start", "timerId": "tm-a", "phase": "focus", "plannedDurationMs": 60_000}),
            ),
            ev(
                "s11b",
                "dev-b",
                1,
                BASE_MS + 11_000,
                json!({"type": "timer.start", "timerId": "tm-b", "phase": "focus", "plannedDurationMs": 60_000}),
            ),
            ev(
                "r11a",
                "dev-a",
                2,
                BASE_MS + 21_000,
                json!({"type": "timer.resume", "timerId": "tm-a", "observedElapsedMs": 10_000}),
            ),
        ],
        BASE_MS + 22_000,
    );
    assert_eq!(out11["canonicalTimer"]["id"], "tm-a");
    assert_eq!(out11["canonicalTimer"]["status"], "running");

    // T12: Malformed snapshot with plannedDurationMs: -1 returns InvalidInput (no panic!).
    let mut bad_snap = compact(None, &[], 0, BASE_MS + 1_000);
    bad_snap["sessions"] = json!({
        "tm-bad": {
            "timerId": "tm-bad",
            "phase": "focus",
            "status": "running",
            "plannedDurationMs": -1,
            "elapsedAtAnchorMs": 0,
            "anchorAtMs": BASE_MS + 1_000,
            "startedAtMs": BASE_MS + 1_000,
            "startedVersion": {"atMs": BASE_MS + 1_000, "deviceId": "dev-a", "id": "b1"},
            "lastVersion": {"atMs": BASE_MS + 1_000, "deviceId": "dev-a", "id": "b1"}
        }
    });
    let err = dispatch_json(
        "eventLog.reduce.v1",
        &json!({"snapshot": bad_snap, "events": [], "nowMs": BASE_MS + 2_000}).to_string(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("plannedDurationMs"), "{err}");
}

#[test]
fn compaction_splitting_running_timer_preserves_exact_early_finish_elapsed() {
    // Regression test: compaction must not prematurely auto-complete a running
    // timer at `nowMs` when its early `timer.finish` still sits in the uncompacted tail.
    let start = ev(
        "s1",
        "dev-a",
        1,
        BASE_MS + 2_000,
        json!({"type": "timer.start", "timerId": "tm-split", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let finish = ev(
        "f1",
        "dev-a",
        2,
        BASE_MS + 60_000,
        json!({"type": "timer.finish", "timerId": "tm-split"}),
    );
    let snap = compact(None, std::slice::from_ref(&start), 1, BASE_MS + 75_000);
    let from_compacted = reduce(Some(&snap), std::slice::from_ref(&finish), BASE_MS + 90_000);
    let from_full = reduce(None, &[start, finish], BASE_MS + 90_000);
    assert_eq!(from_compacted["history"], from_full["history"]);
    assert_eq!(from_compacted["history"][0]["elapsedMs"], 58_000);
}

#[test]
fn compact_retains_cross_device_transition_depending_on_gapped_start() {
    // dev-b seq 2 starts a timer (seq 1 missing -> cannot compact dev-b).
    // dev-a seq 1 finishes that timer; because dev-b seq 2 is excluded from the
    // compactable prefix, dev-a seq 1 MUST also remain uncompacted.
    let start_b2 = ev(
        "b2",
        "dev-b",
        2,
        BASE_MS + 1_000,
        json!({"type": "timer.start", "timerId": "tm-gap", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let finish_a1 = ev(
        "a1",
        "dev-a",
        1,
        BASE_MS + 15_000,
        json!({"type": "timer.finish", "timerId": "tm-gap"}),
    );
    let (snap, retained) = compact_with_retained(
        None,
        &[start_b2.clone(), finish_a1.clone()],
        2,
        BASE_MS + 20_000,
    );
    assert_eq!(snap["vectorClock"], json!({}));
    assert_eq!(retained.len(), 2);
    let reduced = reduce(Some(&snap), &retained, BASE_MS + 20_000);
    assert_eq!(reduced["history"].as_array().unwrap().len(), 1);
    assert_eq!(reduced["history"][0]["elapsedMs"], 14_000);
}

#[test]
fn review_b2_and_b3_clear_does_not_block_early_cancel_and_resume_supersedes_late_overlap() {
    // B2: start(1s, 60s), clear(62s) compacted before late offline cancel(10s, 9s).
    let start = ev(
        "b2-s",
        "dev-a",
        1,
        BASE_MS + 1_000,
        json!({"type": "timer.start", "timerId": "tm-b2", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let cancel = ev(
        "b2-c",
        "dev-a",
        2,
        BASE_MS + 10_000,
        json!({"type": "timer.cancel", "timerId": "tm-b2", "observedElapsedMs": 9_000}),
    );
    let clear = ev(
        "b2-cl",
        "dev-b",
        1,
        BASE_MS + 62_000,
        json!({"type": "timer.clear", "timerId": "tm-b2"}),
    );
    let now = BASE_MS + 80_000;
    let oracle_b2 = reduce(None, &[start.clone(), cancel.clone(), clear.clone()], now);
    let snap_clear = compact(None, &[start.clone(), clear.clone()], 2, now);
    let from_compacted_b2 = reduce(Some(&snap_clear), std::slice::from_ref(&cancel), now);
    let snap_cancel = compact(None, &[start, cancel], 2, now);
    let merged_b2 = reduce(Some(&merge_snaps(&snap_clear, &snap_cancel)), &[], now);
    assert_eq!(oracle_b2["history"][0]["status"], "cancelled");
    assert_eq!(oracle_b2["history"][0]["elapsedMs"], 9_000);
    assert_eq!(from_compacted_b2["history"], oracle_b2["history"]);
    assert_eq!(merged_b2["history"], oracle_b2["history"]);
    assert_eq!(from_compacted_b2["currentTimer"], Value::Null);
    assert_eq!(merged_b2["currentTimer"], Value::Null);

    // B3: start(tm-a, 1s), resume(tm-a, 21s) compacted before late offline start(tm-b, 11s).
    let start_a = ev(
        "b3-sa",
        "dev-a",
        1,
        BASE_MS + 1_000,
        json!({"type": "timer.start", "timerId": "tm-a", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let resume_a = ev(
        "b3-ra",
        "dev-a",
        2,
        BASE_MS + 21_000,
        json!({"type": "timer.resume", "timerId": "tm-a", "observedElapsedMs": 15_000}),
    );
    let start_b = ev(
        "b3-sb",
        "dev-b",
        1,
        BASE_MS + 11_000,
        json!({"type": "timer.start", "timerId": "tm-b", "phase": "focus", "plannedDurationMs": 60_000}),
    );
    let oracle_b3 = reduce(
        None,
        &[start_a.clone(), resume_a.clone(), start_b.clone()],
        now,
    );
    let snap_a = compact(None, &[start_a, resume_a], 2, now);
    let from_compacted_b3 = reduce(Some(&snap_a), std::slice::from_ref(&start_b), now);
    let snap_b = compact(None, &[start_b], 1, now);
    let merged_b3 = reduce(Some(&merge_snaps(&snap_a, &snap_b)), &[], now);
    assert_eq!(from_compacted_b3["history"], oracle_b3["history"]);
    assert_eq!(merged_b3["history"], oracle_b3["history"]);
    let tm_b_hist = oracle_b3["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "tm-b")
        .expect("tm-b in history");
    assert_eq!(tm_b_hist["status"], "superseded");
    assert_eq!(tm_b_hist["elapsedMs"], 10_000);
}

#[test]
fn replay_work_for_a_retarget_does_not_grow_with_earlier_retargets() {
    let work = |retargets: i64| {
        let mut events = vec![ev(
            "e1",
            "dev",
            1,
            BASE_MS,
            json!({"type":"timer.start","timerId":"f","phase":"focus","plannedDurationMs":25 * 60_000}),
        )];
        for i in 0..retargets {
            let action =
                json!({"type":"timer.retarget","timerId":"f","taskId":format!("t{}", i % 2)});
            events.push(ev(
                &format!("e{}", i + 2),
                "dev",
                i + 2,
                BASE_MS + i + 1,
                action,
            ));
        }
        let before = REPLAY_STEPS.get();
        reduce(None, &events, BASE_MS + retargets + 1);
        REPLAY_STEPS.get() - before
    };
    let (short, long) = (work(100), work(400));
    assert!(short > 0);
    assert!(
        long <= 5 * short,
        "{short} steps for 100 retargets, {long} for 400"
    );
}

#[test]
fn late_controls_do_not_revisit_the_retargets_after_them() {
    let start =
        json!({"type":"timer.start","timerId":"f","phase":"focus","plannedDurationMs":25 * 60_000});
    let work = |count: i64| {
        let mut retargets = vec![ev("e1", "dev", 1, BASE_MS, start.clone())];
        for i in 0..count {
            let action =
                json!({"type":"timer.retarget","timerId":"f","taskId":format!("t{}", i % 2)});
            let at = BASE_MS + 100_000 + i;
            retargets.push(ev(&format!("r{i}"), "dev", i + 2, at, action));
        }
        let snapshot = compact(None, &retargets, count + 1, BASE_MS + 200_000);
        let late: Vec<_> = (0..count)
            .map(|i| {
                let kind = ["timer.pause", "timer.resume"][i as usize % 2];
                let action = json!({"type":kind,"timerId":"f","observedElapsedMs":i});
                ev(&format!("c{i}"), "late", i + 1, BASE_MS + 1 + i, action)
            })
            .collect();
        let before = REPLAY_STEPS.get();
        let state = reduce(Some(&snapshot), &late, BASE_MS + 200_000);
        assert_eq!(state["outcomes"]["c0"]["status"], "applied");
        REPLAY_STEPS.get() - before
    };
    let (short, long) = (work(100), work(400));
    assert!(short >= 100);
    assert!(
        long <= 5 * short,
        "{short} steps for 100 late controls, {long} for 400"
    );
}

#[test]
fn loading_a_snapshot_reads_each_retargeted_session_a_fixed_number_of_times() {
    let work = |count: i64| {
        let mut events = Vec::new();
        for i in 0..count {
            let (timer, at) = (format!("f{i:04}"), BASE_MS + i * 31 * 60_000);
            for (offset, action) in [
                (
                    0,
                    json!({"type":"timer.start","timerId":timer,"phase":"focus","plannedDurationMs":25 * 60_000}),
                ),
                (
                    1,
                    json!({"type":"timer.retarget","timerId":timer,"taskId":"t"}),
                ),
                (2, json!({"type":"timer.finish","timerId":timer})),
            ] {
                let seq = events.len() as i64 + 1;
                events.push(ev(&format!("e{seq}"), "dev", seq, at + offset, action));
            }
        }
        let now = BASE_MS + count * 31 * 60_000;
        let snapshot = compact(None, &events, 3 * count, now);
        let before = REPLAY_STEPS.get();
        reduce(Some(&snapshot), &[], now);
        REPLAY_STEPS.get() - before
    };
    let (short, long) = (work(100), work(400));
    assert!(short >= 100);
    assert!(
        long <= 5 * short,
        "{short} steps for 100 sessions, {long} for 400"
    );
}

#[test]
fn replay_work_grows_with_events_not_with_history() {
    let cycle_ms = 31 * 60_000;
    let log = |cycles: i64| {
        let mut events = Vec::new();
        for i in 0..cycles {
            let (focus, rest) = (format!("f{i}"), format!("b{i}"));
            let at = BASE_MS + i * cycle_ms;
            let done = at + 25 * 60_000;
            for (at_ms, action) in [
                (
                    at,
                    json!({"type":"timer.start","timerId":focus,"phase":"focus","plannedDurationMs":25 * 60_000}),
                ),
                (done, json!({"type":"timer.finish","timerId":focus})),
                (
                    done + 1,
                    json!({"type":"timer.start","timerId":rest,"phase":"short_break","plannedDurationMs":5 * 60_000,"afterTimerId":focus}),
                ),
                (
                    done + 5 * 60_000 + 1,
                    json!({"type":"timer.finish","timerId":rest}),
                ),
            ] {
                let seq = events.len() as i64 + 1;
                events.push(ev(&format!("e{seq}"), "dev", seq, at_ms, action));
            }
        }
        events
    };
    let work = |cycles: i64| {
        let before = REPLAY_STEPS.get();
        let state = reduce(None, &log(cycles), BASE_MS + (cycles + 1) * cycle_ms);
        assert_eq!(
            state["history"].as_array().unwrap().len(),
            2 * cycles as usize
        );
        REPLAY_STEPS.get() - before
    };
    let (short, long) = (work(100), work(400));
    assert!(short > 0);
    assert!(
        long <= 5 * short,
        "{short} steps for 100 cycles, {long} for 400"
    );
}

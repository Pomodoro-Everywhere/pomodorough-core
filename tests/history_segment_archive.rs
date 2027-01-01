//! Sealing must be invisible: a sealed log gives the same history and timer as an unsealed one.

use std::collections::BTreeMap;

use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const CUTOFF_MS: i64 = 2_000_000;
const NOW_MS: i64 = 3_100_000;
const FOCUS_MS: i64 = 1_500_000;
const BREAK_MS: i64 = 300_000;

fn call(op: &str, input: &Value) -> Result<Value, String> {
    dispatch_json(op, &input.to_string())
        .map(|raw| serde_json::from_str(&raw).expect("valid json"))
        .map_err(|err| err.to_string())
}

fn event(device: char, seq: i64, at_ms: i64, action: Value) -> Value {
    json!({
        "id": format!("event-{device}-{seq:03}"), "deviceId": format!("device-{device}"),
        "originSeq": seq, "atMs": at_ms, "action": action
    })
}

fn start(timer: &str) -> Value {
    json!({ "type": "timer.start", "timerId": timer, "phase": "focus", "plannedDurationMs": FOCUS_MS })
}

fn start_after(timer: &str, parent: &str) -> Value {
    json!({
        "type": "timer.start", "timerId": timer, "phase": "short_break",
        "plannedDurationMs": BREAK_MS, "afterTimerId": parent
    })
}

fn control(kind: &str, timer: &str) -> Value {
    json!({ "type": format!("timer.{kind}"), "timerId": timer })
}

fn observed(kind: &str, timer: &str, elapsed_ms: i64) -> Value {
    json!({ "type": format!("timer.{kind}"), "timerId": timer, "observedElapsedMs": elapsed_ms })
}

/// One device's checkpoint, its stored segments and the events it has not compacted yet.
#[derive(Clone, Default)]
struct Peer {
    snapshot: Value,
    segments: BTreeMap<String, Value>,
    pending: Vec<Value>,
    /// How often a compaction restored some sealed segments but not all.
    partial_restores: usize,
}

impl Peer {
    fn sealed(events: Vec<Value>) -> Self {
        let mut peer = Self::default();
        peer.receive(events);
        peer.compact(NOW_MS, Some(CUTOFF_MS));
        peer
    }

    fn unsealed(events: Vec<Value>) -> Self {
        let mut peer = Self::default();
        peer.receive(events);
        peer.compact(NOW_MS, None);
        peer
    }

    fn receive(&mut self, events: Vec<Value>) {
        self.pending.extend(events);
    }

    fn referenced_segments(&self) -> Vec<Value> {
        self.snapshot["historySegments"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, _)| self.segments[id].clone())
            .collect()
    }

    fn reduce_input(&self, now_ms: i64) -> Value {
        json!({
            "snapshot": self.snapshot, "events": self.pending, "nowMs": now_ms,
            "includeFingerprint": true
        })
    }

    fn segment_bodies(&self, ids: &Value) -> Vec<Value> {
        let ids = ids.as_array().into_iter().flatten();
        ids.map(|id| self.segments[id.as_str().unwrap()].clone())
            .collect()
    }

    /// Calls Core like a client: it supplies only the segments that Core names, until none is new.
    fn call_with_required(&self, op: &str, mut input: Value) -> (Value, Value) {
        let mut supplied = json!([]);
        loop {
            let output = call(op, &input).expect(op);
            let required = &output["historyRequiredSegmentIds"];
            if required.is_null() {
                return (output, supplied);
            }
            let (before, now) = (supplied.as_array().unwrap(), required.as_array().unwrap());
            assert!(now.len() > before.len() && before.iter().all(|id| now.contains(id)));
            supplied = required.clone();
            input["segments"] = json!(self.segment_bodies(&supplied));
        }
    }

    fn required_event_ids(&self, now_ms: i64) -> Vec<Value> {
        let reduced = call("eventLog.reduce.v1", &self.reduce_input(now_ms)).expect("reduce");
        let required = reduced["historyRequiredEventIds"].as_array().cloned();
        let required = required.unwrap_or_default();
        assert!(required.is_empty() || reduced["fingerprint"].is_null());
        required
    }

    fn compact_input(&self, now_ms: i64, cutoff_ms: Option<i64>) -> Value {
        json!({
            "snapshot": self.snapshot, "events": self.pending, "compactedUpToSeq": 0,
            "nowMs": now_ms, "sealHistoryBeforeMs": cutoff_ms
        })
    }

    /// Compacts like a caller: segments are supplied only when Core asked for them.
    fn compact(&mut self, now_ms: i64, cutoff_ms: Option<i64>) {
        let input = self.compact_input(now_ms, cutoff_ms);
        let (output, supplied) = self.call_with_required("eventLog.compact.v1", input);
        let supplied = supplied.as_array().unwrap().len();
        let referenced = self.referenced_segments().len();
        self.partial_restores += usize::from(0 < supplied && supplied < referenced);
        self.adopt(&output);
    }

    fn compact_without_segments(&mut self, now_ms: i64, cutoff_ms: Option<i64>) {
        let input = self.compact_input(now_ms, cutoff_ms);
        let output = call("eventLog.compact.v1", &input).expect("compact");
        self.adopt(&output);
    }

    fn adopt(&mut self, output: &Value) {
        self.snapshot = output["snapshot"].clone();
        for item in output["emittedSegments"].as_array().into_iter().flatten() {
            let id = item["segmentId"].as_str().unwrap().to_owned();
            self.segments.insert(id, item["segment"].clone());
        }
        let left = output["uncompactedEventIds"].as_array().cloned();
        let left = left.unwrap_or_default();
        self.pending.retain(|event| left.contains(&event["id"]));
    }

    /// Everything a user can see: the timer, and recent plus archived history.
    fn view(&self, now_ms: i64) -> Value {
        let input = self.reduce_input(now_ms);
        let (reduced, _) = self.call_with_required("eventLog.reduce.v1", input);
        assert!(reduced["historyRequiredEventIds"].is_null());
        let sealed = reduced["historySegments"].as_array().into_iter().flatten();
        // One call per segment, as a caller does when all of them are too large for one request.
        let sealed = sealed.map(|item| self.segment_bodies(&json!([item["segmentId"]])));
        let rows_of = |segment| self.rows_of(segment, &reduced["historySegments"]);
        let mut rows: Vec<Value> = sealed.flat_map(rows_of).collect();
        rows.extend(reduced["history"].as_array().unwrap().clone());
        view_of(&reduced["canonicalTimer"], rows)
    }

    fn archived_rows(&self) -> Vec<Value> {
        self.rows_of(self.referenced_segments(), &Value::Null)
    }

    /// Rows of `segments`, when a reduction left the segments in `still_sealed` sealed.
    fn rows_of(&self, segments: Vec<Value>, still_sealed: &Value) -> Vec<Value> {
        let input = json!({
            "segments": segments, "snapshot": self.snapshot,
            "events": self.pending, "historySegments": still_sealed
        });
        let projected = call("eventLog.projectSegments.v1", &input).expect("project");
        projected["history"].as_array().unwrap().clone()
    }

    /// The fingerprint after every sealed session is put back.
    fn restored_fingerprint(&self, now_ms: i64) -> Value {
        let mut input = self.reduce_input(now_ms);
        if self.snapshot["version"] == 3 {
            input["segments"] = json!(self.referenced_segments());
        }
        call("eventLog.reduce.v1", &input).expect("reduce")["fingerprint"].clone()
    }

    fn session(&self, timer: &str) -> (String, i64) {
        let view = self.view(NOW_MS);
        let row = &view["history"][timer];
        (
            row["status"].as_str().expect(timer).to_owned(),
            row["elapsedMs"].as_i64().unwrap(),
        )
    }
}

fn view_of(timer: &Value, rows: Vec<Value>) -> Value {
    let count = rows.len();
    let by_timer: BTreeMap<String, Value> = rows
        .into_iter()
        .map(|row| (row["timerId"].as_str().unwrap().to_owned(), row))
        .collect();
    assert_eq!(by_timer.len(), count, "a timer is shown twice");
    json!({ "timer": timer, "history": by_timer })
}

fn raw_view(events: &[Value], now_ms: i64) -> Value {
    let input = json!({ "events": events, "nowMs": now_ms });
    let reduced = call("eventLog.reduce.v1", &input).expect("reduce");
    view_of(
        &reduced["canonicalTimer"],
        reduced["history"].as_array().unwrap().clone(),
    )
}

fn merge(left: &Peer, right: &Peer, with_segments: bool) -> Result<Peer, String> {
    let mut merged = left.clone();
    merged.segments.extend(right.segments.clone());
    let mut input = json!({ "left": left.snapshot, "right": right.snapshot });
    if with_segments {
        let mut segments = BTreeMap::new();
        for peer in [left, right] {
            for (id, _) in peer.snapshot["historySegments"]
                .as_object()
                .into_iter()
                .flatten()
            {
                segments.insert(id.clone(), peer.segments[id].clone());
            }
        }
        input["segments"] = json!(segments.into_values().collect::<Vec<_>>());
    }
    merged.adopt(&call("eventLog.mergeSnapshots.v1", &input)?);
    // Callers keep the events neither checkpoint covers; Core skips the covered ones.
    merged.pending = [left.pending.clone(), right.pending.clone()].concat();
    Ok(merged)
}

/// P completed at 600 000 ms, followed by a live timer that lets P seal.
fn sealed_parent_events() -> Vec<Value> {
    vec![
        event('a', 1, 101_000, start("timer-p")),
        event('a', 2, 701_000, control("finish", "timer-p")),
        event('a', 3, 3_000_000, start("timer-live")),
    ]
}

fn assert_late_event_matches_replay(late: &[Value]) -> Peer {
    let mut all = sealed_parent_events();
    let mut peer = Peer::sealed(all.clone());
    assert_eq!(peer.segments.len(), 1);
    assert!(peer.snapshot["sessions"].get("timer-p").is_none());
    let untouched = peer.snapshot["vectorClock"].clone();
    peer.receive(late.to_vec());
    all.extend(late.to_vec());

    let mut without = peer.clone();
    without.compact_without_segments(NOW_MS, Some(CUTOFF_MS));
    assert_eq!(
        without.pending.len(),
        late.len(),
        "a held event was dropped"
    );
    assert_eq!(without.snapshot["vectorClock"], untouched);

    peer.compact(NOW_MS, Some(CUTOFF_MS));
    assert!(peer.pending.is_empty());
    let expected = raw_view(&all, NOW_MS);
    assert_eq!(peer.view(NOW_MS), expected);
    assert_eq!(without.view(NOW_MS), expected);
    let unsealed = Peer::unsealed(all);
    for (left, right) in [(&peer, &unsealed), (&unsealed, &peer)] {
        let merged = merge(left, right, false).expect("equal clocks merge");
        assert_eq!(merged.view(NOW_MS), expected);
    }
    peer
}

#[test]
fn late_break_of_a_sealed_parent_is_kept() {
    let late = event('b', 1, 702_000, start_after("timer-b", "timer-p"));
    let peer = assert_late_event_matches_replay(&[late]);
    assert_eq!(peer.session("timer-b"), ("completed".into(), BREAK_MS));
}

#[test]
fn late_pause_of_a_sealed_timer_shortens_it() {
    let late = event('b', 1, 401_000, observed("pause", "timer-p", 300_000));
    let peer = assert_late_event_matches_replay(&[late]);
    assert_eq!(peer.session("timer-p"), ("completed".into(), 300_000));
}

#[test]
fn late_independent_start_is_interrupted_by_a_sealed_timer() {
    let late = event('b', 1, 1_000, start("timer-q"));
    let peer = assert_late_event_matches_replay(&[late]);
    assert_eq!(peer.session("timer-q"), ("superseded".into(), 100_000));
}

#[test]
fn late_duplicate_start_does_not_hide_the_sealed_timer() {
    let late = event('b', 1, 1_000, start("timer-p"));
    let peer = assert_late_event_matches_replay(&[late]);
    assert_eq!(peer.session("timer-p"), ("completed".into(), 600_000));
}

#[test]
fn late_start_before_a_cleared_timer_does_not_become_current() {
    let mut events = sealed_parent_events();
    events[2] = event('a', 3, 710_000, control("clear", "timer-p"));
    let mut peer = Peer::sealed(events.clone());
    let late = event('b', 1, 1_000, start("timer-q"));
    peer.receive(vec![late.clone()]);
    peer.compact(NOW_MS, Some(CUTOFF_MS));
    events.push(late);
    let expected = raw_view(&events, NOW_MS);
    assert!(expected["timer"].is_null());
    assert_eq!(peer.view(NOW_MS), expected);
}

#[test]
fn sealing_keeps_the_canonical_break_and_its_parent() {
    let mut events = sealed_parent_events();
    events[2] = event('a', 3, 710_000, control("clear", "timer-p"));
    events.push(event('a', 4, 720_000, start_after("timer-b", "timer-p")));
    events.push(event('a', 5, 820_000, control("finish", "timer-b")));
    let peer = Peer::sealed(events.clone());
    let view = peer.view(NOW_MS);
    assert_eq!(view["timer"]["id"], "timer-b");
    assert_eq!(view, raw_view(&events, NOW_MS));
}

#[test]
fn sealing_keeps_the_parent_of_an_uncompacted_break() {
    let mut events = sealed_parent_events();
    // device-b's first event is missing, so its break cannot be compacted yet.
    events.push(event('b', 2, 702_000, start_after("timer-b", "timer-p")));
    let peer = Peer::sealed(events.clone());
    assert_eq!(peer.pending.len(), 1);
    assert!(peer.snapshot["sessions"].get("timer-p").is_some());
    assert_eq!(peer.view(NOW_MS), raw_view(&events, NOW_MS));
    assert_eq!(peer.session("timer-b"), ("completed".into(), BREAK_MS));
}

#[test]
fn concurrent_sealed_snapshots_merge_only_with_their_segments() {
    let shared = event('a', 1, 101_000, start("timer-p"));
    let early = event('a', 2, 701_000, control("finish", "timer-p"));
    let late = event('b', 1, 901_000, control("finish", "timer-p"));
    let live = event('c', 1, 3_000_000, start("timer-live"));
    let left = Peer::sealed(vec![shared.clone(), early.clone(), live.clone()]);
    let right = Peer::sealed(vec![shared.clone(), late.clone(), live.clone()]);
    let expected = raw_view(&[shared, early, late, live], NOW_MS);
    assert_eq!(expected["history"]["timer-p"]["elapsedMs"], 600_000);
    for (left, right) in [(&left, &right), (&right, &left)] {
        let refused = merge(left, right, false).err().expect("concurrent");
        assert!(refused.contains("concurrent events"), "{refused}");
        let merged = merge(left, right, true).expect("segments supplied");
        assert_eq!(merged.view(NOW_MS), expected);
    }
    // Showing both archives at once would need a guess between two finishes.
    let both: Vec<&Value> = left
        .segments
        .values()
        .chain(right.segments.values())
        .collect();
    let refused = call("eventLog.projectSegments.v1", &json!({ "segments": both }));
    assert!(refused.unwrap_err().contains("archived more than once"));
}

#[test]
fn unchanged_segments_are_not_emitted_again() {
    let mut peer = Peer::sealed(sealed_parent_events());
    let before = peer.snapshot["historySegments"].clone();
    peer.receive(vec![event(
        'b',
        1,
        1_000_000,
        observed("cancel", "timer-new", 5_000),
    )]);
    let mut input = peer.compact_input(NOW_MS, Some(CUTOFF_MS));
    input["segments"] = json!(peer.referenced_segments());
    let output = call("eventLog.compact.v1", &input).unwrap();
    assert!(output["emittedSegments"].is_null());
    assert_eq!(output["snapshot"]["historySegments"], before);
}

#[test]
fn a_held_start_stays_reducible_without_segments() {
    let mut events = sealed_parent_events();
    // device-b's first event is missing, so this start cannot be compacted yet.
    events.push(event('b', 2, 1_000_000, start("timer-q")));
    let peer = Peer::sealed(events.clone());
    assert_eq!(peer.segments.len(), 1);
    assert_eq!(peer.pending.len(), 1);
    assert_eq!(peer.snapshot["historySealedBeforeMs"], 1_000_000);
    assert!(peer.required_event_ids(NOW_MS).is_empty());
    assert_eq!(peer.view(NOW_MS), raw_view(&events, NOW_MS));
}

#[test]
fn merging_with_segments_keeps_the_later_cutoff() {
    let events = sealed_parent_events();
    let later = Peer::sealed(events.clone());
    let mut earlier = Peer::default();
    earlier.receive(events);
    earlier.compact(NOW_MS, Some(CUTOFF_MS / 2));
    assert_eq!(earlier.snapshot["historySealedBeforeMs"], CUTOFF_MS / 2);
    for (left, right) in [(&later, &earlier), (&earlier, &later)] {
        let merged = merge(left, right, true).expect("segments supplied");
        assert_eq!(merged.snapshot["historySealedBeforeMs"], CUTOFF_MS);
    }
}

/// Callers acknowledge by clock and server `seq`, so neither may pass an event still waiting.
#[test]
fn a_waiting_event_is_not_reported_as_applied() {
    let mut peer = Peer::sealed(sealed_parent_events());
    let mut pause = event('b', 1, 401_000, observed("pause", "timer-p", 300_000));
    pause["seq"] = json!(4);
    let mut start = event('c', 1, NOW_MS - 1_000, start("timer-c"));
    start["seq"] = json!(5);
    peer.receive(vec![pause, start]);

    let reduced = call("eventLog.reduce.v1", &peer.reduce_input(NOW_MS)).unwrap();
    assert_eq!(reduced["vectorClock"]["device-b"], Value::Null);
    assert_eq!(reduced["vectorClock"]["device-c"], 1);

    let mut input = peer.compact_input(NOW_MS, None);
    input["compactedUpToSeq"] = json!(5);
    let waiting = call("eventLog.compact.v1", &input).unwrap();
    assert_eq!(waiting["uncompactedEventIds"], json!(["event-b-001"]));
    assert_eq!(waiting["snapshot"]["compactedUpToSeq"], 3);

    input["segments"] = json!(peer.referenced_segments());
    let resolved = call("eventLog.compact.v1", &input).unwrap();
    assert_eq!(resolved["snapshot"]["vectorClock"]["device-b"], 1);
    assert_eq!(resolved["snapshot"]["compactedUpToSeq"], 5);
}

/// An unsealed checkpoint whose cursor passed an event that it still holds back.
fn unsealed_past_a_held_event() -> Peer {
    let mut peer = Peer::default();
    peer.receive(sealed_parent_events());
    // device-b's first event is missing, so its second one has to wait.
    let mut after_gap = event('b', 2, NOW_MS - 1_000, start("timer-b"));
    after_gap["seq"] = json!(4);
    peer.receive(vec![after_gap]);
    let mut input = peer.compact_input(NOW_MS, None);
    input["compactedUpToSeq"] = json!(5);
    let output = call("eventLog.compact.v1", &input).unwrap();
    assert_eq!(output["uncompactedEventIds"], json!(["event-b-002"]));
    assert_eq!(output["snapshot"]["compactedUpToSeq"], 5);
    peer.adopt(&output);
    peer
}

#[test]
fn the_first_seal_lowers_a_cursor_that_passed_a_held_event() {
    let peer = unsealed_past_a_held_event();
    let mut input = peer.compact_input(NOW_MS, Some(CUTOFF_MS));
    for requested in [0, 5] {
        input["compactedUpToSeq"] = json!(requested);
        for segments in [Value::Null, json!([])] {
            input["segments"] = segments;
            let sealed = call("eventLog.compact.v1", &input).unwrap();
            assert_eq!(sealed["snapshot"]["version"], 3);
            assert_eq!(sealed["uncompactedEventIds"], json!(["event-b-002"]));
            assert_eq!(sealed["snapshot"]["compactedUpToSeq"], 3);
        }
    }
}

#[test]
fn a_sealed_merge_ignores_the_cursor_of_an_unsealed_side() {
    let unsealed = unsealed_past_a_held_event();
    let mut sealed = Peer::sealed(sealed_parent_events());
    sealed.snapshot["compactedUpToSeq"] = json!(3);
    for (left, right) in [(&sealed, &unsealed), (&unsealed, &sealed)] {
        for with_segments in [false, true] {
            let merged = merge(left, right, with_segments).expect("equal clocks merge");
            assert_eq!(merged.snapshot["version"], 3);
            assert_eq!(merged.snapshot["compactedUpToSeq"], 3);
        }
    }

    // A sealed side never passes an event it holds, so an unsealed result may repeat its cursor.
    let mut newer = sealed_parent_events();
    newer.push(event('c', 1, NOW_MS - 1_000, start("timer-c")));
    let newer = Peer::unsealed(newer);
    for (left, right) in [(&sealed, &newer), (&newer, &sealed)] {
        let merged = merge(left, right, false).expect("one side saw every event");
        assert_eq!(merged.snapshot["version"], 2);
        assert_eq!(merged.snapshot["compactedUpToSeq"], 3);
    }
}

#[test]
fn a_rename_that_waits_for_a_gap_also_renames_sealed_rows() {
    let identity =
        |title: &str| call("task.identity.v1", &json!({ "title": title })).unwrap()["id"].clone();
    let (alpha, beta) = (identity("Alpha"), identity("Beta"));
    let upsert = |seq: i64, task: &Value, title: &str| {
        let action = json!({ "type": "task.upsert", "taskId": task, "title": title });
        event('a', seq, 500 + seq, action)
    };
    let mut focus = start("timer-p");
    focus["taskId"] = alpha.clone();
    let mut events = vec![
        upsert(1, &alpha, "Alpha"),
        event('a', 2, 1_000, focus),
        event('a', 3, 601_000, control("finish", "timer-p")),
        event('a', 4, CUTOFF_MS + 1_000, start("timer-new")),
    ];
    let mut peer = Peer::sealed(events.clone());
    assert_eq!(peer.segments.len(), 1);

    // device-b's first event is missing, so the checkpoint cannot take the rename yet.
    let rename = json!({
        "type": "task.rename", "taskId": alpha, "newTaskId": beta, "title": "Beta"
    });
    events.push(event('b', 2, NOW_MS - 1_000, rename));
    peer.receive(vec![events.last().unwrap().clone()]);
    peer.compact(NOW_MS, None);
    assert_eq!(peer.pending.len(), 1);
    assert_eq!(peer.archived_rows()[0]["taskId"], beta);
    assert_eq!(peer.view(NOW_MS), raw_view(&events, NOW_MS));
}

/// An event log in which Alpha became Beta before somebody used the name Alpha again.
fn reused_name_events() -> (Vec<Value>, [Value; 2]) {
    let identity =
        |title: &str| call("task.identity.v1", &json!({ "title": title })).unwrap()["id"].clone();
    let (alpha, beta) = (identity("Alpha"), identity("Beta"));
    let upsert = |seq: i64, at_ms: i64| {
        let action = json!({ "type": "task.upsert", "taskId": alpha, "title": "Alpha" });
        event('a', seq, at_ms, action)
    };
    let focus = |timer: &str| {
        let mut action = start(timer);
        action["taskId"] = alpha.clone();
        action
    };
    let rename = json!({
        "type": "task.rename", "taskId": alpha, "newTaskId": beta, "title": "Beta"
    });
    let events = vec![
        upsert(1, 500),
        event('a', 2, 1_000, focus("timer-old")),
        event('a', 3, 601_000, control("finish", "timer-old")),
        event('a', 4, 700_000, rename),
        upsert(5, 800_000),
        event('a', 6, 900_000, focus("timer-again")),
        event('a', 7, 1_500_000, control("finish", "timer-again")),
        event('a', 8, CUTOFF_MS + 1_000, start("timer-new")),
    ];
    (events, [alpha, beta])
}

fn assert_reused_name_stays_apart(change: impl Fn(&mut Vec<Value>, &Value)) {
    let (mut events, [alpha, beta]) = reused_name_events();
    change(&mut events, &alpha);
    let peer = Peer::sealed(events.clone());
    let rows = peer.archived_rows();
    let task = |timer: &str| {
        let row = rows.iter().find(|row| row["timerId"] == timer);
        row.unwrap()["taskId"].clone()
    };
    assert_eq!(task("timer-old"), beta);
    assert_eq!(task("timer-again"), alpha);
    assert_eq!(peer.view(NOW_MS), raw_view(&events, NOW_MS));
}

#[test]
fn a_sealed_row_stays_with_its_task_when_the_old_name_is_used_again() {
    assert_reused_name_stays_apart(|_, _| {});
}

/// The checkpoint keeps a focus that depends on another timer as events only.
#[test]
fn a_sealed_dependent_row_stays_with_its_task_when_the_old_name_is_used_again() {
    assert_reused_name_stays_apart(|events, _| {
        events[5]["action"]["afterTimerId"] = json!("timer-old");
    });
}

/// The focus starts before the rename, and gets its task only after Alpha is back.
#[test]
fn a_sealed_dependent_row_keeps_a_task_that_it_got_later() {
    assert_reused_name_stays_apart(|events, alpha| {
        let action = &mut events[5]["action"];
        action["afterTimerId"] = json!("timer-old");
        action["taskId"] = Value::Null;
        events[5]["atMs"] = json!(650_000);
        let assign = json!({
            "type": "timer.retarget", "timerId": "timer-again", "taskId": alpha
        });
        events.push(event('a', 9, 900_000, assign));
    });
}

/// A pause and resume in the same instant leave the row alone, but later events still see them.
#[test]
fn a_segment_whose_row_is_unchanged_still_takes_new_evidence() {
    let late = [
        event('b', 1, 401_000, observed("pause", "timer-p", 300_000)),
        event('b', 2, 401_000, observed("resume", "timer-p", 300_000)),
    ];
    let peer = assert_late_event_matches_replay(&late);
    assert_eq!(peer.session("timer-p"), ("completed".into(), 600_000));
    assert_eq!(peer.segments.len(), 2);
    assert_eq!(peer.referenced_segments().len(), 1);
    let unsealed = Peer::unsealed([sealed_parent_events(), late.to_vec()].concat());
    assert_eq!(
        peer.restored_fingerprint(NOW_MS),
        unsealed.restored_fingerprint(NOW_MS)
    );
}

const JAN_10_2025_MS: i64 = 1_736_467_200_000;
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
const SEEDS: u64 = 60;
const RANDOM_NOW_MS: i64 = JAN_10_2025_MS + 120 * DAY_MS;

/// SplitMix64: every failure is reproducible from its seed.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        usize::try_from((mixed ^ (mixed >> 31)) % bound as u64).unwrap()
    }

    fn minutes(&mut self, bound: usize) -> i64 {
        i64::try_from(self.below(bound)).unwrap() * MINUTE_MS
    }

    fn one_in(&mut self, bound: usize) -> bool {
        self.below(bound) == 0
    }
}

fn random_control(random: &mut Random, timer: &str) -> Value {
    let elapsed_ms = random.minutes(25);
    match random.below(6) {
        0 => observed("pause", timer, elapsed_ms),
        1 => observed("resume", timer, elapsed_ms),
        2 => observed("cancel", timer, elapsed_ms),
        3 => control("clear", timer),
        _ => control("finish", timer),
    }
}

/// Four months of sessions from three devices that often act on each other's timers.
fn random_events(random: &mut Random) -> Vec<Value> {
    let mut sequences = [0_i64; 3];
    let mut timers: Vec<(String, i64)> = Vec::new();
    let mut events = Vec::new();
    for index in 0..30 {
        let device = random.below(3);
        sequences[device] += 1;
        let day = i64::try_from(random.below(12)).unwrap() * 10;
        let mut at_ms = JAN_10_2025_MS + day * DAY_MS + random.minutes(240);
        let action = if timers.is_empty() || random.one_in(2) {
            let timer = format!("timer-{index:02}");
            let action = match timers.is_empty() || !random.one_in(5) {
                true => start(&timer),
                false => {
                    let (parent, parent_ms) = timers[random.below(timers.len())].clone();
                    at_ms = parent_ms + random.minutes(40);
                    start_after(&timer, &parent)
                }
            };
            timers.push((timer, at_ms));
            action
        } else {
            let (timer, started_ms) = timers[random.below(timers.len())].clone();
            // Device clocks disagree, so a control can carry an earlier time than its start.
            at_ms = started_ms + random.minutes(60) - 20 * MINUTE_MS;
            random_control(random, &timer)
        };
        let name = ['a', 'b', 'c'][device];
        events.push(event(name, sequences[device], at_ms, action));
    }
    events
}

const TITLES: [&str; 3] = ["Alpha", "Beta", "Gamma"];

/// The names are few, so a task often takes a name that another task had before.
fn random_task_edit(random: &mut Random, tasks: &[Value; 3], timer: &str) -> Value {
    let from = random.below(3);
    let to = (from + 1 + random.below(2)) % 3;
    match random.below(4) {
        0 => json!({ "type": "task.upsert", "taskId": tasks[from], "title": TITLES[from] }),
        1 => json!({ "type": "timer.retarget", "timerId": timer, "taskId": tasks[from] }),
        _ => json!({
            "type": "task.rename", "taskId": tasks[from], "newTaskId": tasks[to],
            "title": TITLES[to]
        }),
    }
}

/// Finished sessions, some of them started by another one, with a task edit near each.
fn random_task_events(random: &mut Random) -> Vec<Value> {
    let tasks = TITLES
        .map(|title| call("task.identity.v1", &json!({ "title": title })).unwrap()["id"].clone());
    let mut events = Vec::new();
    for index in 0..10_i64 {
        let at_ms = JAN_10_2025_MS + index * 10 * DAY_MS;
        let timers = [format!("parent-{index}"), format!("child-{index}")];
        for (timer, start_ms) in timers.iter().zip([at_ms, at_ms + 30 * MINUTE_MS]) {
            let mut action = start(timer);
            let task = random.below(3);
            action["taskId"] = tasks[task].clone();
            if timer != &timers[0] && random.one_in(2) {
                action["afterTimerId"] = json!(timers[0]);
            } else if random.one_in(2) {
                // This focus also brings the task back if it was renamed.
                action = json!({
                    "type": "task.startFocus", "timerId": timer, "taskId": tasks[task],
                    "title": TITLES[task], "plannedDurationMs": FOCUS_MS
                });
            }
            events.push((start_ms, action));
            events.push((start_ms + 20 * MINUTE_MS, control("finish", timer)));
        }
        let edited = &timers[random.below(2)];
        let edit = random_task_edit(random, &tasks, edited);
        events.push((at_ms + random.minutes(60), edit));
    }
    let numbered = (1..).zip(events);
    numbered
        .map(|(seq, (at_ms, action))| event('a', seq, at_ms, action))
        .collect()
}

/// Delivers events late and out of order, sealing at random times on one peer only.
fn deliver_randomly(
    seed: u64,
    events_from: impl Fn(&mut Random) -> Vec<Value>,
) -> (Peer, Peer, usize) {
    let mut random = Random(seed);
    let mut waiting = events_from(&mut random);
    let mut delivered = Vec::new();
    let (mut sealed, mut unsealed) = (Peer::default(), Peer::default());
    let mut held = 0;
    while !waiting.is_empty() {
        let size = 1 + random.below(6);
        for _ in 0..size.min(waiting.len()) {
            let next = random.below(waiting.len().min(8));
            let event = waiting.remove(next);
            sealed.receive(vec![event.clone()]);
            unsealed.receive(vec![event.clone()]);
            delivered.push(event);
        }
        let cutoff_ms = (!random.one_in(4)).then(|| JAN_10_2025_MS + random.minutes(110 * 1_440));
        held += usize::from(!sealed.required_event_ids(RANDOM_NOW_MS).is_empty());
        let withheld = random.one_in(3);
        compact_both(seed, &mut sealed, &mut unsealed, cutoff_ms, withheld);
    }
    compact_both(seed, &mut sealed, &mut unsealed, Some(RANDOM_NOW_MS), false);
    assert_eq!(
        sealed.view(RANDOM_NOW_MS),
        raw_view(&delivered, RANDOM_NOW_MS)
    );
    (sealed, unsealed, held)
}

/// How far compaction gets depends on how events were batched, sealed or not. From the same
/// checkpoint, a peer that supplies its segments must get exactly as far as an unsealed one.
fn compact_both(
    seed: u64,
    sealed: &mut Peer,
    unsealed: &mut Peer,
    cutoff_ms: Option<i64>,
    withheld: bool,
) {
    let clock = |peer: &Peer| peer.snapshot["vectorClock"].clone();
    let aligned = clock(sealed) == clock(unsealed);
    if withheld {
        sealed.compact_without_segments(RANDOM_NOW_MS, cutoff_ms);
    } else {
        sealed.compact(RANDOM_NOW_MS, cutoff_ms);
    }
    unsealed.compact(RANDOM_NOW_MS, None);
    if aligned && !withheld {
        assert_eq!(clock(sealed), clock(unsealed), "seed {seed}");
    }
    assert_same_result(seed, sealed, unsealed);
}

fn assert_same_result(seed: u64, sealed: &Peer, unsealed: &Peer) {
    let expected = unsealed.view(RANDOM_NOW_MS);
    assert_eq!(sealed.view(RANDOM_NOW_MS), expected, "seed {seed}");
    assert_eq!(
        sealed.restored_fingerprint(RANDOM_NOW_MS),
        unsealed.restored_fingerprint(RANDOM_NOW_MS),
        "seed {seed}"
    );
}

#[test]
fn random_delivery_gives_the_same_result_with_and_without_sealing() {
    let (mut held, mut segments, mut partial) = (0, 0, 0);
    for seed in 0..SEEDS {
        let (sealed, unsealed, held_rounds) = deliver_randomly(seed, random_events);
        held += held_rounds;
        segments += sealed.segments.len();
        partial += sealed.partial_restores;
        for (left, right) in [(&sealed, &unsealed), (&unsealed, &sealed)] {
            let merged = merge(left, right, true).expect("merge");
            assert_same_result(seed, &merged, &unsealed);
        }
    }
    assert!(
        held > SEEDS as usize,
        "too few rounds needed segments: {held}"
    );
    assert!(
        segments > SEEDS as usize,
        "too few segments were sealed: {segments}"
    );
    assert!(
        partial > SEEDS as usize / 5,
        "too few partial restores: {partial}"
    );
}

#[test]
fn random_task_edits_give_the_same_result_with_and_without_sealing() {
    let mut recorded = 0;
    for seed in 0..SEEDS {
        let (sealed, unsealed, _) = deliver_randomly(seed, random_task_events);
        assert_same_result(seed, &sealed, &unsealed);
        for segment in sealed.referenced_segments() {
            let rows = segment["sessions"].as_array().unwrap();
            recorded += rows
                .iter()
                .filter(|row| row["taskVersion"] != Value::Null)
                .count();
        }
    }
    assert!(
        recorded > SEEDS as usize,
        "too few rows needed their task version: {recorded}"
    );
}

#[test]
fn random_concurrent_sealed_peers_join_with_segments() {
    for seed in 0..SEEDS {
        let mut random = Random(seed ^ 0xA5A5);
        let events = random_events(&mut random);
        let mut peers = [Peer::default(), Peer::default()];
        let mut union = Vec::new();
        for event in &events {
            // Each peer has a prefix of every device's events, as real clocks do.
            let sequence = event["originSeq"].as_i64().unwrap();
            let device = event["deviceId"].as_str().unwrap().as_bytes()[7];
            let mut seen = false;
            for (index, peer) in peers.iter_mut().enumerate() {
                let limit = 4 + i64::try_from((usize::from(device) + index * 2) % 3).unwrap() * 3;
                if sequence <= limit {
                    peer.receive(vec![event.clone()]);
                    seen = true;
                }
            }
            if seen {
                union.push(event.clone());
            }
        }
        for peer in &mut peers {
            let cutoff_ms = JAN_10_2025_MS + random.minutes(110 * 1_440);
            peer.compact(RANDOM_NOW_MS, Some(cutoff_ms));
        }
        let expected = raw_view(&union, RANDOM_NOW_MS);
        for (left, right) in [(&peers[0], &peers[1]), (&peers[1], &peers[0])] {
            let merged = merge(left, right, true).expect("merge");
            assert_eq!(merged.view(RANDOM_NOW_MS), expected, "seed {seed}");
        }
    }
}

const MONTH_ENDS_MS: [i64; 5] = [
    1_738_368_000_000, // 2025-02-01
    1_740_787_200_000, // 2025-03-01
    1_743_465_600_000, // 2025-04-01
    1_746_057_600_000, // 2025-05-01
    1_748_736_000_000, // 2025-06-01
];
const LATE_SEEDS: u64 = 100;

struct Devices {
    random: Random,
    sequences: [i64; 3],
}

impl Devices {
    fn record(&mut self, at_ms: i64, action: Value) -> Value {
        let device = self.random.below(3);
        self.sequences[device] += 1;
        event(
            ['a', 'b', 'c'][device],
            self.sequences[device],
            at_ms,
            action,
        )
    }

    /// Sessions around every month end. Finishes come up to six hours late, so that other timers
    /// start between the end of a session and its finish.
    fn record_months(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        for (month, month_end_ms) in MONTH_ENDS_MS.iter().enumerate() {
            for index in 0..4 {
                let timer = format!("timer-{month}-{index}");
                let start_ms = month_end_ms + self.random.minutes(480) - 240 * MINUTE_MS;
                events.push(self.record(start_ms, start(&timer)));
                if !self.random.one_in(4) {
                    let control_ms = start_ms + self.random.minutes(360);
                    let action = random_control(&mut self.random, &timer);
                    events.push(self.record(control_ms, action));
                }
                if self.random.one_in(4) {
                    let after = start_after(&format!("break-{month}-{index}"), &timer);
                    let after_ms = start_ms + self.random.minutes(400);
                    events.push(self.record(after_ms, after));
                }
            }
        }
        events
    }

    /// An event of a device that was offline, mostly for one of the last two months.
    fn record_late(&mut self, index: usize) -> Value {
        let month = match self.random.one_in(5) {
            true => self.random.below(MONTH_ENDS_MS.len()),
            false => MONTH_ENDS_MS.len() - 1 - self.random.below(2),
        };
        let timer = format!("timer-{month}-{}", self.random.below(4));
        let at_ms = MONTH_ENDS_MS[month] + self.random.minutes(960) - 300 * MINUTE_MS;
        let action = match self.random.below(4) {
            0 => start(&format!("late-{index}")),
            1 => start_after(&format!("late-{index}"), &timer),
            2 => start(&timer),
            _ => random_control(&mut self.random, &timer),
        };
        self.record(at_ms, action)
    }
}

/// One finished focus per month, sealed, as `[id of the oldest segment, .., id of the newest]`.
fn sealed_months() -> (Peer, Vec<Value>, Vec<String>) {
    sealed_months_after(|_| {})
}

fn sealed_months_after(change: impl Fn(&mut Vec<Value>)) -> (Peer, Vec<Value>, Vec<String>) {
    let mut events = Vec::new();
    for (month, month_end_ms) in (1..).zip(MONTH_ENDS_MS) {
        let timer = format!("timer-{month}");
        let at_ms = month_end_ms + DAY_MS;
        events.push(event('a', month * 2 - 1, at_ms, start(&timer)));
        events.push(event(
            'a',
            month * 2,
            at_ms + FOCUS_MS,
            control("finish", &timer),
        ));
    }
    let now_ms = MONTH_ENDS_MS[4] + 40 * DAY_MS;
    // The current timer never leaves the snapshot.
    events.push(event('a', 11, now_ms - DAY_MS, start("timer-current")));
    change(&mut events);
    let mut peer = Peer::default();
    peer.receive(events.clone());
    peer.compact(now_ms, Some(now_ms));
    let ids: Vec<String> = peer.snapshot["historySegments"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(ids.len(), 5);
    (peer, events, ids)
}

#[test]
fn a_late_event_needs_only_the_segments_from_its_month_on() {
    let now_ms = MONTH_ENDS_MS[4] + 40 * DAY_MS;
    for month in 0..5 {
        let (mut peer, mut events, ids) = sealed_months();
        let at_ms = MONTH_ENDS_MS[month] + DAY_MS + MINUTE_MS;
        let late = event('b', 1, at_ms, start("timer-late"));
        peer.receive(vec![late.clone()]);
        events.push(late);
        let reduced = call("eventLog.reduce.v1", &peer.reduce_input(now_ms)).unwrap();
        assert_eq!(reduced["historyRequiredSegmentIds"], json!(ids[month..]));
        let compacted = call("eventLog.compact.v1", &peer.compact_input(now_ms, None)).unwrap();
        assert_eq!(compacted["historyRequiredSegmentIds"], json!(ids[month..]));

        assert_eq!(peer.view(now_ms), raw_view(&events, now_ms));
        peer.compact(now_ms, None);
        assert_eq!(peer.view(now_ms), raw_view(&events, now_ms));
        let refs = peer.snapshot["historySegments"].as_object().unwrap();
        let kept = ids.iter().filter(|id| refs.contains_key(*id)).count();
        assert_eq!((refs.len(), kept), (5, 4), "only one month changed");
    }
}

/// A late control names its timer's month and every later one at once.
#[test]
fn a_late_control_needs_the_segments_from_its_timer_on() {
    let now_ms = MONTH_ENDS_MS[4] + 40 * DAY_MS;
    let (mut peer, mut events, ids) = sealed_months();
    let late = event(
        'b',
        1,
        MONTH_ENDS_MS[1] + DAY_MS + MINUTE_MS,
        observed("cancel", "timer-2", 0),
    );
    peer.receive(vec![late.clone()]);
    events.push(late);
    let reduced = call("eventLog.reduce.v1", &peer.reduce_input(now_ms)).unwrap();
    assert_eq!(reduced["historyRequiredSegmentIds"], json!(ids[1..]));
    assert_eq!(peer.view(now_ms), raw_view(&events, now_ms));
}

/// The late focus brings Alpha back. The older month stays sealed, but its row must follow.
#[test]
fn a_late_focus_that_brings_back_a_task_also_changes_rows_that_stay_sealed() {
    let now_ms = MONTH_ENDS_MS[4] + 40 * DAY_MS;
    let (_, [alpha, beta]) = reused_name_events();
    let rename = json!({
        "type": "task.rename", "taskId": alpha, "newTaskId": beta, "title": "Beta"
    });
    let (mut peer, mut events, ids) = sealed_months_after(|events| {
        // An offline device still used the old name after the rename.
        events[2]["action"]["taskId"] = alpha.clone();
        events.push(event('c', 1, MONTH_ENDS_MS[0], rename.clone()));
    });
    let sealed = |peer: &Peer| peer.segment_bodies(&json!([ids[1]]));
    let row = &peer.rows_of(sealed(&peer), &Value::Null)[0];
    assert_eq!(
        (&row["timerId"], &row["taskId"]),
        (&json!("timer-2"), &beta)
    );

    let focus = json!({
        "type": "task.startFocus", "timerId": "timer-late", "taskId": alpha, "title": "Alpha",
        "plannedDurationMs": FOCUS_MS
    });
    let late = event('b', 1, MONTH_ENDS_MS[4] + 2 * DAY_MS, focus);
    peer.receive(vec![late.clone()]);
    events.push(late);
    let held = call("eventLog.reduce.v1", &peer.reduce_input(now_ms)).unwrap();
    let rows = peer.rows_of(sealed(&peer), &held["historySegments"]);
    assert_eq!(
        rows[0]["taskId"], beta,
        "the focus waits, so nothing changed"
    );

    let (reduced, _) = peer.call_with_required("eventLog.reduce.v1", peer.reduce_input(now_ms));
    let rows = peer.rows_of(sealed(&peer), &reduced["historySegments"]);
    assert_eq!(rows[0]["taskId"], alpha);
    assert_eq!(peer.view(now_ms), raw_view(&events, now_ms));
    peer.compact(now_ms, None);
    assert_eq!(peer.view(now_ms), raw_view(&events, now_ms));
}

#[test]
fn rows_are_refused_for_segments_that_the_snapshot_does_not_reference() {
    let (peer, _, ids) = sealed_months();
    let mut changed = peer.snapshot["historySegments"][&ids[0]].clone();
    changed["sessionCount"] = json!(2);
    let input = json!({
        "segments": [], "snapshot": peer.snapshot, "events": [], "historySegments": [changed]
    });
    let refused = call("eventLog.projectSegments.v1", &input).unwrap_err();
    assert!(refused.contains("historySegments do not match the snapshot"));
}

#[test]
fn an_event_that_is_already_compacted_needs_no_segments() {
    let now_ms = MONTH_ENDS_MS[4] + 40 * DAY_MS;
    let (mut peer, events, _) = sealed_months();
    peer.pending = events;
    let reduced = call("eventLog.reduce.v1", &peer.reduce_input(now_ms)).unwrap();
    let compacted = call("eventLog.compact.v1", &peer.compact_input(now_ms, None)).unwrap();
    for output in [reduced, compacted] {
        assert_eq!(output.get("historyRequiredSegmentIds"), None);
    }
}

/// An old month cannot come back while a newer one stays sealed.
#[test]
fn segments_that_need_others_are_ignored_and_all_are_named() {
    let now_ms = MONTH_ENDS_MS[4] + 40 * DAY_MS;
    let (mut peer, _, ids) = sealed_months();
    let late = event('b', 1, MONTH_ENDS_MS[4] + 2 * DAY_MS, start("timer-late"));
    peer.receive(vec![late]);
    for op in ["eventLog.reduce.v1", "eventLog.compact.v1"] {
        let mut input = match op {
            "eventLog.reduce.v1" => peer.reduce_input(now_ms),
            _ => peer.compact_input(now_ms, None),
        };
        let without = call(op, &input).unwrap();
        assert_eq!(without["historyRequiredSegmentIds"], json!(ids[4..]));
        input["segments"] = json!(peer.segment_bodies(&json!([ids[1]])));
        let mut with_old = call(op, &input).unwrap();
        assert_eq!(with_old["historyRequiredSegmentIds"], json!(ids[1..]));
        with_old["historyRequiredSegmentIds"] = without["historyRequiredSegmentIds"].clone();
        assert_eq!(with_old, without, "{op}");
    }
}

/// A session that crosses the end of a month needs the month in which it started.
#[test]
fn a_restored_session_brings_back_the_segments_it_overlaps() {
    let february_ms = MONTH_ENDS_MS[0];
    let now_ms = february_ms + 40 * DAY_MS;
    let before = february_ms - 20 * MINUTE_MS;
    let events = vec![
        event('a', 1, before, start("timer-old")),
        event('b', 1, before + MINUTE_MS, start("timer-long")),
        event(
            'b',
            2,
            before + 26 * MINUTE_MS,
            control("finish", "timer-long"),
        ),
        event('a', 2, now_ms - DAY_MS, start("timer-current")),
    ];
    let mut peer = Peer::default();
    peer.receive(events.clone());
    peer.compact(now_ms, Some(now_ms));
    let late = event(
        'c',
        1,
        before + 30 * MINUTE_MS,
        observed("cancel", "timer-long", 0),
    );
    peer.receive(vec![late.clone()]);
    let reduced = call("eventLog.reduce.v1", &peer.reduce_input(now_ms)).unwrap();
    let named = reduced["historyRequiredSegmentIds"].as_array().unwrap();
    assert_eq!(named.len(), 1, "the timer is only in the newest segment");
    let (_, supplied) = peer.call_with_required("eventLog.reduce.v1", peer.reduce_input(now_ms));
    assert_eq!(supplied.as_array().unwrap().len(), 2);
    let all = [events, vec![late]].concat();
    assert_eq!(peer.view(now_ms), raw_view(&all, now_ms));
}

/// An event for a recent month restores only the newest segments, and nobody can tell.
#[test]
fn random_late_events_restore_only_the_newest_segments() {
    let now_ms = MONTH_ENDS_MS[4] + 40 * DAY_MS;
    let mut partial = 0;
    for seed in 0..LATE_SEEDS {
        let mut devices = Devices {
            random: Random(seed ^ 0x5A5A),
            sequences: [0; 3],
        };
        let mut events = devices.record_months();
        let (mut sealed, mut unsealed) = (Peer::default(), Peer::default());
        sealed.receive(events.clone());
        unsealed.receive(events.clone());
        sealed.compact(now_ms, Some(now_ms));
        unsealed.compact(now_ms, None);
        for index in 0..1 + devices.random.below(4) {
            let late = devices.record_late(index);
            events.push(late.clone());
            sealed.receive(vec![late.clone()]);
            unsealed.receive(vec![late]);
            assert_eq!(
                sealed.view(now_ms),
                raw_view(&events, now_ms),
                "seed {seed}"
            );
            if devices.random.one_in(2) {
                sealed.compact(now_ms, Some(now_ms));
                unsealed.compact(now_ms, None);
            }
            assert_eq!(
                sealed.view(now_ms),
                raw_view(&events, now_ms),
                "seed {seed}"
            );
            assert_eq!(
                sealed.restored_fingerprint(now_ms),
                unsealed.restored_fingerprint(now_ms),
                "seed {seed}"
            );
        }
        partial += sealed.partial_restores;
    }
    assert!(
        partial > LATE_SEEDS as usize / 5,
        "too few partial restores: {partial}"
    );
}

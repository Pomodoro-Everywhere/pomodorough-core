use std::collections::{BTreeMap, BTreeSet};

use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn i64_range(&mut self, low: i64, high: i64) -> i64 {
        low + (self.next_u64() % ((high - low + 1) as u64)) as i64
    }
}

fn call(op: &str, input: Value) -> Value {
    let raw = dispatch_json(op, &input.to_string()).unwrap_or_else(|e| panic!("{op} failed: {e}"));
    serde_json::from_str(&raw).expect("core output is valid json")
}

fn empty_state(device_id: &str) -> Value {
    json!({
        "deviceId": device_id,
        "logEpoch": 1,
        "lastSeq": 0,
        "nextOriginSeq": 1,
        "maxAtMs": 0,
        "snapshot": null,
        "syncedEvents": {},
        "pendingEvents": {},
        "rejectedEvents": [],
        "peerCursors": {}
    })
}

fn canonical_task_id(title: &str) -> String {
    let out = call("task.identity.v1", json!({ "title": title }));
    out["id"].as_str().unwrap().to_owned()
}

struct MockServer {
    log_epoch: i64,
    next_seq: i64,
    compacted_seq: i64,
    snapshot: Option<Value>,
    events: Vec<Value>,
    all_accepted: Vec<Value>,
    compacted_receipts: BTreeMap<(String, i64), (String, String)>,
    max_skew_ms: i64,
}

impl MockServer {
    fn new() -> Self {
        Self {
            log_epoch: 1,
            next_seq: 1,
            compacted_seq: 0,
            snapshot: None,
            events: Vec::new(),
            all_accepted: Vec::new(),
            compacted_receipts: BTreeMap::new(),
            max_skew_ms: 300_000,
        }
    }

    fn compacted_clock(&self) -> BTreeMap<String, i64> {
        self.snapshot
            .as_ref()
            .and_then(|s| s["vectorClock"].as_object())
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_i64().unwrap()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn origin_head(&self, device_id: &str) -> i64 {
        let mut head = self.compacted_clock().get(device_id).copied().unwrap_or(0);
        for ev in &self.events {
            if ev["deviceId"].as_str() == Some(device_id) {
                head = head.max(ev["originSeq"].as_i64().unwrap());
            }
        }
        head
    }

    fn sync(&mut self, req: &Value, server_now_ms: i64) -> Value {
        let device_id = req["deviceId"].as_str().unwrap();
        let after_seq = req["afterSeq"].as_i64().unwrap();
        let expected_epoch = req["expectedLogEpoch"].as_i64().unwrap();
        let limit = req["limit"].as_u64().unwrap_or(500) as usize;
        let push = req["push"].as_array().cloned().unwrap_or_default();
        let reset = expected_epoch > 0 && expected_epoch != self.log_epoch;
        let acks = if reset {
            push.iter()
                .map(|ev| {
                    json!({
                        "id": ev["id"],
                        "status": "rejected",
                        "code": "epoch_mismatch",
                        "reason": "log epoch mismatch"
                    })
                })
                .collect()
        } else {
            self.ingest_push(device_id, &push, server_now_ms)
        };
        let needs_snap = reset || (self.compacted_seq > 0 && after_seq < self.compacted_seq);
        let base_seq = if needs_snap {
            self.compacted_seq
        } else {
            after_seq
        };
        let tail: Vec<Value> = self
            .events
            .iter()
            .filter(|ev| ev["seq"].as_i64().unwrap() > base_seq)
            .cloned()
            .collect();
        let has_more = tail.len() > limit;
        let mut delivered: Vec<Value> = if needs_snap {
            self.events
                .iter()
                .filter(|ev| ev["seq"].as_i64().unwrap() <= base_seq)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        delivered.extend(tail.into_iter().take(limit));
        let head_seq = self
            .events
            .last()
            .map(|e| e["seq"].as_i64().unwrap())
            .unwrap_or(0)
            .max(self.compacted_seq);
        let fingerprint = if req["includeFingerprint"].as_bool().unwrap_or(false) && !has_more {
            let reduced = call(
                "eventLog.reduce.v1",
                json!({
                    "includeFingerprint": true,
                    "snapshot": self.snapshot,
                    "events": self.events,
                    "nowMs": server_now_ms
                }),
            );
            reduced["fingerprint"].as_str().map(str::to_owned)
        } else {
            None
        };
        json!({
            "serverTimeMs": server_now_ms,
            "logEpoch": self.log_epoch,
            "reset": reset,
            "headSeq": head_seq,
            "originHead": self.origin_head(device_id),
            "baseSeq": base_seq,
            "compactedSeq": self.compacted_seq,
            "hasMore": has_more,
            "snapshot": if needs_snap { self.snapshot.clone() } else { None },
            "acks": acks,
            "events": delivered,
            "fingerprint": fingerprint
        })
    }

    fn ingest_push(&mut self, device_id: &str, push: &[Value], now_ms: i64) -> Vec<Value> {
        let batch = call(
            "eventLog.validateBatch.v1",
            json!({
                "events": push,
                "nowMs": now_ms,
                "maxFutureSkewMs": self.max_skew_ms,
                "requestDeviceId": device_id
            }),
        );
        let results = batch["results"].as_array().unwrap();
        let compacted = self.compacted_clock();
        let mut acks = Vec::with_capacity(push.len());
        for (ev, res) in push.iter().zip(results.iter()) {
            let id = ev["id"].as_str().unwrap();
            if !res["ok"].as_bool().unwrap() {
                acks.push(json!({
                    "id": id,
                    "status": "rejected",
                    "code": res["code"],
                    "reason": res["reason"]
                }));
                continue;
            }
            let origin_seq = ev["originSeq"].as_i64().unwrap();
            if compacted.get(device_id).copied().unwrap_or(0) >= origin_seq {
                let key = (device_id.to_owned(), origin_seq);
                if let Some((rec_id, rec_action)) = self.compacted_receipts.get(&key) {
                    if rec_id == id && rec_action.as_str() == ev["action"].to_string().as_str() {
                        acks.push(json!({ "id": id, "status": "duplicate", "reason": "already compacted" }));
                    } else {
                        acks.push(json!({
                            "id": id,
                            "status": "rejected",
                            "code": "origin_conflict",
                            "reason": "conflicting device origin sequence"
                        }));
                    }
                } else {
                    acks.push(json!({
                        "id": id,
                        "status": "unverified_compacted",
                        "code": "compacted_unverified",
                        "reason": "origin sequence already compacted; cannot prove duplicate"
                    }));
                }
                continue;
            }
            if let Some(existing) = self.events.iter().find(|e| e["id"].as_str() == Some(id)) {
                acks.push(json!({ "id": id, "status": "duplicate", "seq": existing["seq"] }));
                continue;
            }
            if self.events.iter().any(|e| {
                e["deviceId"].as_str() == Some(device_id)
                    && e["originSeq"].as_i64() == Some(origin_seq)
            }) {
                acks.push(json!({
                    "id": id,
                    "status": "rejected",
                    "code": "origin_conflict",
                    "reason": "conflicting device origin sequence"
                }));
                continue;
            }
            let mut stored = ev.clone();
            let seq = self.next_seq;
            self.next_seq += 1;
            stored["seq"] = json!(seq);
            self.events.push(stored.clone());
            self.all_accepted.push(stored);
            acks.push(json!({ "id": id, "status": "accepted", "seq": seq }));
        }
        acks
    }

    fn compact(&mut self, now_ms: i64, keep_tail: usize) {
        if self.events.len() <= keep_tail {
            return;
        }
        let cut = self.events.len() - keep_tail;
        let candidates = self.events[..cut].to_vec();
        let cutoff_seq = candidates.last().unwrap()["seq"].as_i64().unwrap();
        let out = call(
            "eventLog.compact.v1",
            json!({
                "snapshot": self.snapshot,
                "events": candidates,
                "compactedUpToSeq": cutoff_seq,
                "nowMs": now_ms
            }),
        );
        let kept: BTreeSet<String> = out["uncompactedEventIds"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        self.snapshot = Some(out["snapshot"].clone());
        let mut max_pruned = self.compacted_seq;
        let receipts = &mut self.compacted_receipts;
        self.events.retain(|ev| {
            let seq = ev["seq"].as_i64().unwrap();
            let id = ev["id"].as_str().unwrap();
            if seq <= cutoff_seq && !kept.contains(id) {
                let dev = ev["deviceId"].as_str().unwrap().to_owned();
                let oseq = ev["originSeq"].as_i64().unwrap();
                receipts.insert((dev, oseq), (id.to_owned(), ev["action"].to_string()));
                max_pruned = max_pruned.max(seq);
                false
            } else {
                true
            }
        });
        self.compacted_seq = max_pruned;
    }
}

fn random_action(
    rng: &mut Rng,
    timers: &mut Vec<String>,
    tasks: &[String],
    counter: &mut u64,
) -> Value {
    *counter += 1;
    let choice = rng.usize(12);
    let task_id = &tasks[rng.usize(tasks.len())];
    match choice {
        0 => {
            let tid = format!("timer-{}", *counter);
            timers.push(tid.clone());
            json!({
                "type": "timer.start",
                "timerId": tid,
                "phase": "focus",
                "plannedDurationMs": 1_500_000,
                "taskId": task_id
            })
        }
        1 if !timers.is_empty() => {
            let tid = timers[rng.usize(timers.len())].clone();
            json!({
                "type": "timer.pause",
                "timerId": tid,
                "observedElapsedMs": rng.i64_range(10_000, 600_000)
            })
        }
        2 if !timers.is_empty() => {
            let tid = timers[rng.usize(timers.len())].clone();
            json!({
                "type": "timer.resume",
                "timerId": tid,
                "observedElapsedMs": rng.i64_range(10_000, 600_000)
            })
        }
        3 if !timers.is_empty() => {
            let tid = timers[rng.usize(timers.len())].clone();
            json!({ "type": "timer.finish", "timerId": tid })
        }
        4 if !timers.is_empty() => {
            let tid = timers[rng.usize(timers.len())].clone();
            json!({
                "type": "timer.cancel",
                "timerId": tid,
                "observedElapsedMs": rng.i64_range(5_000, 300_000)
            })
        }
        5 if !timers.is_empty() => {
            let tid = timers[rng.usize(timers.len())].clone();
            json!({ "type": "timer.retarget", "timerId": tid, "taskId": task_id })
        }
        6 => json!({ "type": "task.complete", "taskId": task_id, "done": rng.usize(2) == 0 }),
        7 => json!({
            "type": "task.plan",
            "taskId": task_id,
            "day": "2026-12-30",
            "rank": rng.i64_range(0, 100),
            "estimate": (rng.usize(6) + 1) as u8
        }),
        8 => {
            let phase = ["focus", "short_break", "long_break"][rng.usize(3)];
            json!({
                "type": "pref.duration",
                "phase": phase,
                "durationMs": (rng.i64_range(1, 45)) * 60_000
            })
        }
        9 => json!({ "type": "pref.autoStart", "enabled": rng.usize(2) == 0 }),
        10 => json!({ "type": "pref.selectedTask", "taskId": task_id }),
        _ => {
            let tid = format!("timer-sf-{}", *counter);
            timers.push(tid.clone());
            let title = format!("Task {}", rng.usize(4) + 1);
            let canonical = canonical_task_id(&title);
            json!({
                "type": "task.startFocus",
                "timerId": tid,
                "taskId": canonical,
                "title": title,
                "plannedDurationMs": 1_500_000
            })
        }
    }
}

#[test]
fn clock_skew_restamp_recovers_without_losing_edits() {
    let mut server = MockServer::new();
    let mut state = empty_state("dev-skewed");
    let server_now = 1_766_728_800_000_i64;
    let skewed_now = server_now + 900_000; // +15 minutes ahead

    let t1 = canonical_task_id("Deep Work");
    for (i, action) in [
        json!({ "type": "task.upsert", "taskId": t1, "title": "Deep Work" }),
        json!({ "type": "pref.autoStart", "enabled": true }),
        json!({ "type": "timer.start", "timerId": "t-skew-1", "phase": "focus", "plannedDurationMs": 1_500_000 }),
    ]
    .into_iter()
    .enumerate()
    {
        let out = call(
            "eventLog.engine.recordAction.v1",
            json!({
                "state": state,
                "action": action,
                "nowMs": skewed_now + (i as i64) * 1000,
                "eventId": format!("ev-skew-{i}")
            }),
        );
        state = out["state"].clone();
    }

    // First sync rejects all 3 for clock skew; engine must restamp & keep them pending!
    let req1 = call(
        "eventLog.engine.buildSyncRequest.v1",
        json!({ "state": state }),
    )["request"]
        .clone();
    let resp1 = server.sync(&req1, server_now);
    let applied1 = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": state, "response": resp1 }),
    );
    state = applied1["state"].clone();
    assert_eq!(applied1["outcome"]["restampedCount"].as_u64(), Some(3));
    assert_eq!(applied1["outcome"]["retrySuggested"].as_bool(), Some(true));
    assert_eq!(state["pendingEvents"].as_object().unwrap().len(), 3);
    assert_eq!(state["rejectedEvents"].as_array().unwrap().len(), 0);
    assert!(state["maxAtMs"].as_i64().unwrap() < server_now + 10_000);

    // Second sync succeeds with zero lost edits!
    let req2 = call(
        "eventLog.engine.buildSyncRequest.v1",
        json!({ "state": state, "includeFingerprint": true }),
    )["request"]
        .clone();
    let resp2 = server.sync(&req2, server_now + 2_000);
    let applied2 = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": state, "response": resp2 }),
    );
    state = applied2["state"].clone();
    assert_eq!(state["pendingEvents"].as_object().unwrap().len(), 0);
    assert_eq!(state["syncedEvents"].as_object().unwrap().len(), 3);
    assert!(applied2["outcome"]["fingerprintMismatch"].is_null());
}

#[test]
fn restore_backup_and_unverified_compacted_never_lose_edits() {
    let mut server = MockServer::new();
    let mut state = empty_state("dev-iphone");
    let now = 1_766_728_800_000_i64;

    for i in 1..=5 {
        let out = call(
            "eventLog.engine.recordAction.v1",
            json!({
                "state": state,
                "action": { "type": "pref.autoStart", "enabled": i % 2 == 0 },
                "nowMs": now + i * 1000,
                "eventId": format!("ev-orig-{i}")
            }),
        );
        state = out["state"].clone();
    }
    let req = call(
        "eventLog.engine.buildSyncRequest.v1",
        json!({ "state": state }),
    )["request"]
        .clone();
    let resp = server.sync(&req, now + 10_000);
    let _ = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": state, "response": resp }),
    );
    server.compact(now + 20_000, 0);
    // Simulate ancient compaction where receipt was evicted from bounded table:
    server.compacted_receipts.clear();

    // Simulate a backup restored from originSeq=1 with a brand-new offline edit
    let mut restored = empty_state("dev-iphone");
    restored = call(
        "eventLog.engine.recordAction.v1",
        json!({
            "state": restored,
            "action": { "type": "pref.duration", "phase": "focus", "durationMs": 1_800_000 },
            "nowMs": now + 30_000,
            "eventId": "ev-after-restore"
        }),
    )["state"]
        .clone();

    // Path A: Unrotated restored device gets `unverified_compacted`, archives edit, can restore it!
    let req_unrot = call(
        "eventLog.engine.buildSyncRequest.v1",
        json!({ "state": restored }),
    )["request"]
        .clone();
    let resp_unrot = server.sync(&req_unrot, now + 31_000);
    assert_eq!(resp_unrot["originHead"].as_i64(), Some(5));
    let applied = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": restored, "response": resp_unrot }),
    );
    let after_archive = applied["state"].clone();
    assert_eq!(after_archive["rejectedEvents"].as_array().unwrap().len(), 1);
    assert_eq!(
        after_archive["rejectedEvents"][0]["code"].as_str(),
        Some("compacted_unverified")
    );
    assert_eq!(after_archive["nextOriginSeq"].as_i64(), Some(6));

    // Restore the archived edit and sync cleanly
    let restored_out = call(
        "eventLog.engine.restoreRejected.v1",
        json!({
            "state": after_archive,
            "eventId": "ev-after-restore",
            "newEventId": "ev-after-restore-retry",
            "nowMs": now + 32_000
        }),
    );
    let after_restore = restored_out["state"].clone();
    assert_eq!(after_restore["rejectedEvents"].as_array().unwrap().len(), 0);
    assert_eq!(restored_out["restoredEvent"]["originSeq"].as_i64(), Some(6));

    // Path B: Device identity rotation on restore avoids any conflict at all!
    let rotated = call(
        "eventLog.engine.rotateDeviceId.v1",
        json!({ "state": restored, "newDeviceId": "dev-iphone-restored-2" }),
    );
    assert_eq!(rotated["rebasedCount"].as_u64(), Some(1));
    let req_rot = call(
        "eventLog.engine.buildSyncRequest.v1",
        json!({ "state": rotated["state"] }),
    )["request"]
        .clone();
    let resp_rot = server.sync(&req_rot, now + 35_000);
    assert_eq!(resp_rot["acks"][0]["status"].as_str(), Some("accepted"));
}

#[test]
fn deterministic_multi_device_sync_simulator_converges_across_seeds() {
    // 178 and 1032 make a control sort before its timer start across a server compaction.
    for seed in (1..=35_u64).chain([178, 1032]) {
        let mut rng = Rng(seed.wrapping_mul(0x517c_c1b7_2722_0a95));
        let mut server = MockServer::new();
        let mut devices = vec![
            empty_state("dev-alpha"),
            empty_state("dev-beta"),
            empty_state("dev-gamma"),
        ];
        let tasks: Vec<String> = (1..=4)
            .map(|i| canonical_task_id(&format!("Task {i}")))
            .collect();
        let mut timers = Vec::new();
        let mut counter = 0_u64;
        let mut now_ms = 1_766_728_800_000_i64;
        let mut recorded_ledger: BTreeMap<String, Value> = BTreeMap::new();

        // Seed tasks on device 0
        for i in 1..=4 {
            let title = format!("Task {i}");
            let action = json!({ "type": "task.upsert", "taskId": tasks[i - 1], "title": title });
            let eid = format!("s{seed}-seed-task-{i}");
            let out = call(
                "eventLog.engine.recordAction.v1",
                json!({
                    "state": devices[0],
                    "action": action,
                    "nowMs": now_ms,
                    "eventId": eid
                }),
            );
            recorded_ledger.insert(eid, out["event"]["action"].clone());
            devices[0] = out["state"].clone();
            now_ms += 500;
        }

        for step in 0..45 {
            now_ms += rng.i64_range(500, 15_000);
            let d = rng.usize(devices.len());
            match rng.usize(10) {
                0..=5 => {
                    // Record a local action (occasionally with +10m future skew!)
                    let skew = if rng.usize(8) == 0 { 600_000 } else { 0 };
                    let action = random_action(&mut rng, &mut timers, &tasks, &mut counter);
                    let eid = format!("s{seed}-d{d}-st{step}");
                    let out = call(
                        "eventLog.engine.recordAction.v1",
                        json!({
                            "state": devices[d],
                            "action": action,
                            "nowMs": now_ms + skew,
                            "eventId": eid
                        }),
                    );
                    recorded_ledger.insert(eid, out["event"]["action"].clone());
                    devices[d] = out["state"].clone();
                }
                6..=8 => {
                    // Sync device with random page limit and optional dropped response
                    let limit = rng.usize(4) + 2;
                    let req = call(
                        "eventLog.engine.buildSyncRequest.v1",
                        json!({ "state": devices[d], "limit": limit }),
                    )["request"]
                        .clone();
                    let resp = server.sync(&req, now_ms);
                    if rng.usize(6) != 0 {
                        devices[d] = call(
                            "eventLog.engine.applySyncResponse.v1",
                            json!({ "state": devices[d], "response": resp }),
                        )["state"]
                            .clone();
                    }
                }
                _ => {
                    // Trigger server compaction at random tail sizes
                    let keep_tail = rng.usize(4);
                    server.compact(now_ms, keep_tail);
                }
            }
        }

        // Quiesce: sync every device until caught up to headSeq and zero pending
        for _round in 0..20 {
            for dev in &mut devices {
                now_ms += 1_000;
                let req = call(
                    "eventLog.engine.buildSyncRequest.v1",
                    json!({ "state": dev, "limit": 10, "includeFingerprint": true }),
                )["request"]
                    .clone();
                let resp = server.sync(&req, now_ms);
                let out = call(
                    "eventLog.engine.applySyncResponse.v1",
                    json!({ "state": dev, "response": resp }),
                );
                *dev = out["state"].clone();
                assert!(
                    out["outcome"]["fingerprintMismatch"].is_null(),
                    "seed {seed}: unexpected fingerprint mismatch: {}",
                    out["outcome"]["fingerprintMismatch"]
                );
            }
            let head = server
                .events
                .last()
                .map(|e| e["seq"].as_i64().unwrap())
                .unwrap_or(0)
                .max(server.compacted_seq);
            let all_quiet = devices.iter().all(|d| {
                d["lastSeq"].as_i64() == Some(head)
                    && d["pendingEvents"].as_object().unwrap().is_empty()
            });
            if all_quiet {
                break;
            }
        }

        // Independent oracle: every recorded edit must appear in server.all_accepted unchanged!
        let accepted_by_id: BTreeMap<&str, &Value> = server
            .all_accepted
            .iter()
            .map(|ev| (ev["id"].as_str().unwrap(), &ev["action"]))
            .collect();
        assert_eq!(
            accepted_by_id.len(),
            recorded_ledger.len(),
            "seed {seed}: accepted event count != independent recorded ledger"
        );
        for (eid, expected_action) in &recorded_ledger {
            assert_eq!(
                accepted_by_id.get(eid.as_str()).copied(),
                Some(expected_action),
                "seed {seed}: recorded edit {eid} missing or altered in server.all_accepted"
            );
        }

        // Once caught up, no device may keep rows that the server has compacted away.
        // A device may keep fewer rows: a control the server retained because it sorts before its
        // timer start becomes foldable once that start is part of the snapshot.
        let server_rows: BTreeSet<&str> = server
            .events
            .iter()
            .map(|ev| ev["id"].as_str().unwrap())
            .collect();
        for (idx, dev) in devices.iter().enumerate() {
            let device_rows: BTreeSet<&str> = dev["syncedEvents"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert!(
                device_rows.is_subset(&server_rows),
                "seed {seed}: device {idx} keeps rows the server compacted: {:?}",
                device_rows.difference(&server_rows)
            );
        }

        // Full uncompacted replay vs compacted server vs every device must match!
        let full = call(
            "eventLog.reduce.v1",
            json!({
                "includeFingerprint": true,
                "events": server.all_accepted,
                "nowMs": now_ms
            }),
        );
        let full_fp = full["fingerprint"].as_str().expect("full fingerprint");
        let compacted = call(
            "eventLog.reduce.v1",
            json!({
                "includeFingerprint": true,
                "snapshot": server.snapshot,
                "events": server.events,
                "nowMs": now_ms
            }),
        );
        assert_eq!(
            compacted["fingerprint"].as_str(),
            Some(full_fp),
            "seed {seed}: compacted server diverged from full replay"
        );
        for (idx, dev) in devices.iter().enumerate() {
            assert!(
                dev["pendingEvents"].as_object().unwrap().is_empty(),
                "seed {seed}: device {idx} still has pending events"
            );
            assert!(
                dev["rejectedEvents"].as_array().unwrap().is_empty(),
                "seed {seed}: device {idx} lost edits into rejected: {}",
                dev["rejectedEvents"]
            );
            let dev_events: Vec<Value> = dev["syncedEvents"]
                .as_object()
                .unwrap()
                .values()
                .cloned()
                .collect();
            let dev_proj = call(
                "eventLog.reduce.v1",
                json!({
                    "includeFingerprint": true,
                    "snapshot": dev["snapshot"],
                    "events": dev_events,
                    "nowMs": now_ms
                }),
            );
            assert_eq!(
                dev_proj["fingerprint"].as_str(),
                Some(full_fp),
                "seed {seed}: device {idx} projection diverged"
            );
        }
    }
}

#[test]
fn deterministic_p2p_iroh_mesh_and_crdt_merge_laws() {
    for seed in 1..=20_u64 {
        let mut rng = Rng(seed.wrapping_mul(0xa24b_aed4_963e_e407));
        let mut peers = [
            empty_state("peer-a"),
            empty_state("peer-b"),
            empty_state("peer-c"),
        ];
        let tasks: Vec<String> = (1..=3)
            .map(|i| canonical_task_id(&format!("PeerTask {i}")))
            .collect();
        let mut timers = Vec::new();
        let mut counter = 0_u64;
        let mut now_ms = 1_766_728_800_000_i64;
        let mut recorded_events: Vec<Value> = Vec::new();

        for step in 0..30 {
            now_ms += rng.i64_range(1000, 10_000);
            let p = rng.usize(peers.len());
            if rng.usize(3) < 2 {
                let action = random_action(&mut rng, &mut timers, &tasks, &mut counter);
                let out = call(
                    "eventLog.engine.recordAction.v1",
                    json!({
                        "state": peers[p],
                        "action": action,
                        "nowMs": now_ms,
                        "eventId": format!("p{seed}-{p}-{step}")
                    }),
                );
                recorded_events.push(out["event"].clone());
                peers[p] = out["state"].clone();
            } else {
                let q = (p + 1 + rng.usize(peers.len() - 1)) % peers.len();
                let hello_q = call(
                    "eventLog.engine.buildIrohHello.v1",
                    json!({ "state": peers[q], "roomId": "room-1", "keyEpoch": 1 }),
                )["hello"]
                    .clone();
                let delta_p = call(
                    "eventLog.engine.buildIrohDelta.v1",
                    json!({ "state": peers[p], "roomId": "room-1", "remoteHello": hello_q, "keyEpoch": 1 }),
                )["delta"]
                    .clone();
                peers[q] = call(
                    "eventLog.engine.applyIrohDelta.v1",
                    json!({ "state": peers[q], "delta": delta_p, "nowMs": now_ms }),
                )["state"]
                    .clone();
                // Independent local compaction
                peers[q] = call(
                    "eventLog.engine.maybeCompact.v1",
                    json!({
                        "state": peers[q],
                        "nowMs": now_ms,
                        "policy": { "triggerRowCount": 4, "minTailEvents": 1, "maxUncompactedRows": 6 }
                    }),
                )["state"]
                    .clone();
            }
        }

        // Full pairwise convergence rounds
        for _ in 0..3 {
            for i in 0..peers.len() {
                for j in 0..peers.len() {
                    if i == j {
                        continue;
                    }
                    let hello = call(
                        "eventLog.engine.buildIrohHello.v1",
                        json!({ "state": peers[j], "roomId": "room-1", "keyEpoch": 1 }),
                    )["hello"]
                        .clone();
                    let delta = call(
                        "eventLog.engine.buildIrohDelta.v1",
                        json!({ "state": peers[i], "roomId": "room-1", "remoteHello": hello, "keyEpoch": 1 }),
                    )["delta"]
                        .clone();
                    peers[j] = call(
                        "eventLog.engine.applyIrohDelta.v1",
                        json!({ "state": peers[j], "delta": delta, "nowMs": now_ms }),
                    )["state"]
                        .clone();
                }
            }
        }

        let fps: Vec<String> = peers
            .iter()
            .map(|p| {
                let mut evs: Vec<Value> = p["syncedEvents"].as_object().unwrap().values().cloned().collect();
                evs.extend(p["pendingEvents"].as_object().unwrap().values().cloned());
                call(
                    "eventLog.reduce.v1",
                    json!({ "includeFingerprint": true, "snapshot": p["snapshot"], "events": evs, "nowMs": now_ms }),
                )["fingerprint"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        let oracle_fp = call(
            "eventLog.reduce.v1",
            json!({ "includeFingerprint": true, "events": recorded_events, "nowMs": now_ms }),
        )["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            fps[0], oracle_fp,
            "seed {seed}: peer-a diverged from uncompacted ledger oracle"
        );
        assert_eq!(fps[0], fps[1], "seed {seed}: peer-a and peer-b diverged");
        assert_eq!(fps[1], fps[2], "seed {seed}: peer-b and peer-c diverged");

        // Verify CRDT merge commutativity & idempotency on compacted snapshots
        let snaps: Vec<Value> = peers
            .iter()
            .filter_map(|p| {
                let s = &p["snapshot"];
                if s.is_null() { None } else { Some(s.clone()) }
            })
            .collect();
        if snaps.len() >= 2 {
            let ab = call(
                "eventLog.mergeSnapshots.v1",
                json!({ "left": snaps[0], "right": snaps[1] }),
            )["snapshot"]
                .clone();
            let ba = call(
                "eventLog.mergeSnapshots.v1",
                json!({ "left": snaps[1], "right": snaps[0] }),
            )["snapshot"]
                .clone();
            let aa = call(
                "eventLog.mergeSnapshots.v1",
                json!({ "left": snaps[0], "right": snaps[0] }),
            )["snapshot"]
                .clone();
            assert_eq!(ab, ba, "seed {seed}: snapshot merge not commutative");
            assert_eq!(aa, snaps[0], "seed {seed}: snapshot merge not idempotent");
        }
    }
}

#[test]
fn divergence_detection_flags_mismatch_and_batch_validation_reports_codes() {
    let batch = call(
        "eventLog.validateBatch.v1",
        json!({
            "nowMs": 1_766_728_800_000_i64,
            "maxFutureSkewMs": 300_000,
            "requestDeviceId": "dev-1",
            "events": [
                {
                    "id": "ev-ok",
                    "deviceId": "dev-1",
                    "originSeq": 1,
                    "atMs": 1_766_728_800_000_i64,
                    "action": { "type": "pref.autoStart", "enabled": true }
                },
                {
                    "id": "ev-skew",
                    "deviceId": "dev-1",
                    "originSeq": 2,
                    "atMs": 1_766_729_900_000_i64,
                    "action": { "type": "pref.autoStart", "enabled": false }
                },
                {
                    "id": "ev-wrong-dev",
                    "deviceId": "dev-2",
                    "originSeq": 1,
                    "atMs": 1_766_728_800_000_i64,
                    "action": { "type": "pref.autoStart", "enabled": true }
                },
                {
                    "id": "ev-bad-dur",
                    "deviceId": "dev-1",
                    "originSeq": 3,
                    "atMs": 1_766_728_800_000_i64,
                    "action": { "type": "pref.duration", "phase": "focus", "durationMs": 999 }
                }
            ]
        }),
    );
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["code"], "clock_skew");
    assert_eq!(results[2]["code"], "device_mismatch");
    assert_eq!(results[3]["code"], "validation_failed");

    // Divergence check: same core version, different hash triggers fingerprintMismatch
    let state = empty_state("dev-1");
    let resp = json!({
        "serverTimeMs": 1_766_728_800_000_i64,
        "logEpoch": 1,
        "reset": false,
        "headSeq": 0,
        "baseSeq": 0,
        "hasMore": false,
        "originHead": 0,
        "snapshot": null,
        "acks": [],
        "events": [],
        "fingerprint": "0.65.0:0000000000000000000000000000000000000000000000000000000000000000"
    });
    let out = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": state, "response": resp }),
    );
    assert!(out["outcome"]["fingerprintMismatch"].is_object());
}

/// Applies one page to a client that already confirmed `held`, then returns the reported mismatch.
fn mismatch_when_holding(held: &[&Value], fingerprint: &Value, has_more: bool) -> Value {
    let mut state = empty_state("dev-a");
    state["lastSeq"] = json!(3);
    for event in held {
        state["syncedEvents"][event["id"].as_str().unwrap()] = (*event).clone();
    }
    let response = json!({
        "serverTimeMs": 1_766_728_800_000_i64,
        "logEpoch": 1,
        "reset": false,
        "headSeq": 3,
        "baseSeq": 0,
        "hasMore": has_more,
        "originHead": 0,
        "snapshot": null,
        "acks": [],
        "events": [],
        "fingerprint": fingerprint
    });
    let out = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": state, "response": response }),
    );
    out["outcome"]["fingerprintMismatch"].clone()
}

#[test]
fn lost_confirmed_event_is_reported_as_divergence() {
    let events: Vec<Value> = (1..=3)
        .map(|seq| {
            json!({
                "seq": seq,
                "id": format!("event-{seq}"),
                "deviceId": "dev-b",
                "originSeq": seq,
                "atMs": 1_766_728_700_000_i64 + seq,
                "action": { "type": "pref.duration", "phase": "focus", "durationMs": 60_000 * seq }
            })
        })
        .collect();
    let server = call(
        "eventLog.reduce.v1",
        json!({ "events": events, "nowMs": 1_766_728_800_000_i64, "includeFingerprint": true }),
    );
    let fingerprint = &server["fingerprint"];
    assert!(fingerprint.is_string());
    let [first, middle, last] = [&events[0], &events[1], &events[2]];

    assert!(mismatch_when_holding(&[first, middle, last], fingerprint, false).is_null());
    for held in [[first, middle], [first, last], [middle, last]] {
        let mismatch = mismatch_when_holding(&held, fingerprint, false);
        assert_eq!(&mismatch["expected"], fingerprint, "held {held:?}");
        assert_ne!(mismatch["actual"], mismatch["expected"]);
        assert!(mismatch_when_holding(&held, fingerprint, true).is_null());
        // A server whose own log has a gap sends no fingerprint, so nothing is comparable.
        assert!(mismatch_when_holding(&held, &Value::Null, false).is_null());
    }
}

#[test]
fn iroh_room_key_rotation_revokes_member_and_updates_retained_peers() {
    let initial = json!({
        "roomId": "room-abc",
        "keyEpoch": 1,
        "activePeerIds": ["peer-owner", "peer-retained", "peer-removed"],
        "revokedPeerIds": []
    });
    let planned = call(
        "iroh.planRotation.v1",
        json!({
            "state": initial,
            "removePeerId": "peer-removed",
            "newRoomSecret": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "rotatedByDeviceId": "peer-owner",
            "rotatedAtMs": 1_766_728_800_000_i64
        }),
    );
    assert_eq!(planned["state"]["keyEpoch"], 2);
    assert_eq!(
        planned["retainedPeerIds"],
        json!(["peer-owner", "peer-retained"])
    );
    let rotation = planned["rotation"].clone();

    // Retained peer applies rotation
    let applied = call(
        "iroh.applyRotation.v1",
        json!({
            "state": initial,
            "localPeerId": "peer-retained",
            "rotation": rotation
        }),
    );
    assert_eq!(applied["localRevoked"], false);
    assert_eq!(applied["state"]["keyEpoch"], 2);

    // Authorization checks on updated state
    let auth_removed = call(
        "iroh.authorizePeer.v1",
        json!({ "state": applied["state"], "peerId": "peer-removed", "peerKeyEpoch": 2 }),
    );
    assert_eq!(auth_removed["authorized"], false);
    assert_eq!(auth_removed["reason"], "peer_revoked");

    let auth_stale_epoch = call(
        "iroh.authorizePeer.v1",
        json!({ "state": applied["state"], "peerId": "peer-retained", "peerKeyEpoch": 1 }),
    );
    assert_eq!(auth_stale_epoch["authorized"], false);
    assert_eq!(auth_stale_epoch["reason"], "key_epoch_mismatch");

    let auth_ok = call(
        "iroh.authorizePeer.v1",
        json!({ "state": applied["state"], "peerId": "peer-retained", "peerKeyEpoch": 2 }),
    );
    assert_eq!(auth_ok["authorized"], true);
}

#[test]
fn core_review_regression_guards() {
    let now = 1_766_728_800_000_i64;
    // 1. Unacked snapshot-covered pending edit is archived instead of silently dropped.
    let mut state = empty_state("dev-a");
    state = call(
        "eventLog.engine.recordAction.v1",
        json!({
            "state": state,
            "action": { "type": "pref.autoStart", "enabled": true },
            "nowMs": now,
            "eventId": "ev-unacked"
        }),
    )["state"]
        .clone();
    let snap_resp = json!({
        "serverTimeMs": now + 1_000,
        "logEpoch": 1,
        "reset": false,
        "headSeq": 5,
        "baseSeq": 5,
        "hasMore": false,
        "snapshot": { "version": 1, "compactedUpToSeq": 5, "compactedAtMs": now, "vectorClock": { "dev-a": 1 } },
        "acks": [],
        "events": []
    });
    let applied = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": state, "response": snap_resp }),
    );
    assert!(
        applied["state"]["pendingEvents"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        applied["state"]["rejectedEvents"].as_array().unwrap().len(),
        1
    );
    assert_eq!(applied["state"]["rejectedEvents"][0]["id"], "ev-unacked");

    // 2. Clock-skew restamping clamps P2P future events and restamps overflow pending too.
    let mut skew_state = empty_state("dev-skew");
    for i in 1..=3 {
        skew_state = call(
            "eventLog.engine.recordAction.v1",
            json!({
                "state": skew_state,
                "action": { "type": "pref.autoStart", "enabled": i % 2 == 0 },
                "nowMs": now + 900_000 + i,
                "eventId": format!("sk-{i}")
            }),
        )["state"]
            .clone();
    }
    let skew_resp = json!({
        "serverTimeMs": now,
        "logEpoch": 2,
        "reset": false,
        "headSeq": 0,
        "baseSeq": 0,
        "hasMore": false,
        "acks": [{ "id": "sk-1", "status": "rejected", "code": "clock_skew" }],
        "events": []
    });
    let restamped = call(
        "eventLog.engine.applySyncResponse.v1",
        json!({ "state": skew_state, "response": skew_resp }),
    );
    assert_eq!(restamped["state"]["logEpoch"], 2);
    for i in 1..=3 {
        let at = restamped["state"]["pendingEvents"][format!("sk-{i}")]["atMs"]
            .as_i64()
            .unwrap();
        assert!(
            at <= now + 10_000,
            "overflow pending event sk-{i} should be restamped too"
        );
    }

    // 3. Rotation mints fresh event IDs so rebased events cannot collide with old device_id.
    let rotated = call(
        "eventLog.engine.rotateDeviceId.v1",
        json!({ "state": restamped["state"], "newDeviceId": "dev-fresh" }),
    );
    let pending_keys: Vec<String> = rotated["state"]["pendingEvents"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(pending_keys.len(), 3);
    assert!(pending_keys.iter().all(|k| k.starts_with("rot-")));

    // 4. Iroh rotation rejects epoch jumps and revoked planners.
    let room = json!({
        "roomId": "r1",
        "keyEpoch": 1,
        "activePeerIds": ["p1", "p2"],
        "revokedPeerIds": ["p-rev"]
    });
    let bad_plan = pomodorough_core::dispatch_json(
        "iroh.planRotation.v1",
        &json!({
            "state": room,
            "removePeerId": "p2",
            "newRoomSecret": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "rotatedByDeviceId": "p-rev",
            "rotatedAtMs": now
        })
        .to_string(),
    );
    assert!(bad_plan.is_err());
    let bad_jump = pomodorough_core::dispatch_json(
        "iroh.applyRotation.v1",
        &json!({
            "state": room,
            "localPeerId": "p1",
            "rotation": {
                "type": "room_key_rotate",
                "roomId": "r1",
                "fromKeyEpoch": 1,
                "toKeyEpoch": 99,
                "newRoomSecret": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "revokedPeerIds": ["p2"],
                "rotatedByDeviceId": "p1",
                "rotatedAtMs": now
            }
        })
        .to_string(),
    );
    assert!(bad_jump.is_err());
}

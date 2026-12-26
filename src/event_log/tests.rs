use serde_json::{Value, json};

use crate::{dispatch_json, task};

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
    parsed["snapshot"].clone()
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

    // Server incremental compaction every 35 events (in arrival order).
    let mut server_snap: Option<Value> = None;
    let mut compacted_seq = 0i64;
    for chunk in all_events.chunks(35) {
        compacted_seq += chunk.len() as i64;
        server_snap = Some(compact(server_snap.as_ref(), chunk, compacted_seq, now_ms));
    }
    let from_server_compacted = reduce(server_snap.as_ref(), &[], now_ms);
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

    // Iroh P2P: partition into 3 disjoint subsets, compact each peer
    // independently, then merge their snapshots in two different orders.
    let p1: Vec<Value> = all_events.iter().step_by(3).cloned().collect();
    let p2: Vec<Value> = all_events.iter().skip(1).step_by(3).cloned().collect();
    let p3: Vec<Value> = all_events.iter().skip(2).step_by(3).cloned().collect();
    let s1 = compact(None, &p1, p1.len() as i64, now_ms);
    let s2 = compact(None, &p2, p2.len() as i64, now_ms);
    let s3 = compact(None, &p3, p3.len() as i64, now_ms);
    let m123 = merge_snaps(&merge_snaps(&s1, &s2), &s3);
    let m321 = merge_snaps(&s3, &merge_snaps(&s2, &s1));
    assert_eq!(m123, m321);
    let iroh_reduced = reduce(Some(&m123), &[], now_ms);
    assert_eq!(iroh_reduced["tasks"], oracle["tasks"]);
    assert_eq!(iroh_reduced["taskCompletions"], oracle["taskCompletions"]);
    assert_eq!(iroh_reduced["taskPlans"], oracle["taskPlans"]);
    assert_eq!(iroh_reduced["durationsMs"], oracle["durationsMs"]);
    assert_eq!(iroh_reduced["autoStartBreaks"], oracle["autoStartBreaks"]);
    assert_eq!(iroh_reduced["selectedTaskId"], oracle["selectedTaskId"]);
    assert_eq!(iroh_reduced["vectorClock"], oracle["vectorClock"]);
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

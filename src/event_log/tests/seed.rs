use super::*;

const MINUTE_MS: i64 = 60_000;
const STATE_FIELDS: [&str; 8] = [
    "canonicalTimer",
    "history",
    "tasks",
    "taskCompletions",
    "taskPlans",
    "durationsMs",
    "autoStartBreaks",
    "selectedTaskId",
];

fn try_seed(state: &Value) -> Result<Value, crate::CoreError> {
    let input = json!({ "state": state }).to_string();
    let output = dispatch_json("eventLog.seedSnapshot.v1", &input)?;
    let parsed: Value = serde_json::from_str(&output)?;
    Ok(parsed["snapshot"].clone())
}

fn seed(state: &Value) -> Value {
    try_seed(state).expect("seed ok")
}

/// The part of a reduced state that a user can see or that an edit is ordered by.
fn visible(state: &Value) -> Value {
    let mut fields = json!({});
    for name in STATE_FIELDS {
        fields[name] = state[name].clone();
    }
    // A seeded start names itself, because history rows do not name the event.
    let timer = &mut fields["canonicalTimer"];
    if timer["lastIntent"]["type"] == "start" {
        timer["lastIntent"]["commandId"] = json!("start");
        timer["lastIntent"]["deviceId"] = json!("start");
    }
    fields
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn timer_action(&mut self, timers: &mut Vec<String>) -> Value {
        let kind = self.below(6);
        if timers.is_empty() || kind < 2 {
            timers.push(format!("timer-{}", timers.len()));
            let phase = ["focus", "short_break"][self.below(2) as usize];
            return json!({
                "type": "timer.start", "timerId": timers.last(), "phase": phase,
                "plannedDurationMs": (1 + self.below(4) as i64) * MINUTE_MS,
                "openEnded": phase == "focus" && self.below(4) == 0,
                "taskId": (self.below(2) == 0).then(|| task_id_for("Alpha")),
            });
        }
        let back = self.below(timers.len().min(2) as u64) as usize;
        let id = &timers[timers.len() - 1 - back];
        let elapsed = self.below(50_000);
        match kind {
            2 => json!({"type": "timer.pause", "timerId": id, "observedElapsedMs": elapsed}),
            3 => json!({"type": "timer.resume", "timerId": id, "observedElapsedMs": elapsed}),
            4 => json!({"type": "timer.cancel", "timerId": id, "observedElapsedMs": elapsed}),
            _ => [
                json!({"type": "timer.finish", "timerId": id}),
                json!({"type": "timer.clear", "timerId": id}),
            ][self.below(2) as usize]
                .clone(),
        }
    }

    fn other_action(&mut self) -> Value {
        let title = ["Alpha", "Beta", "Gamma"][self.below(3) as usize];
        let task = task_id_for(title);
        let flag = self.below(2) == 0;
        match self.below(7) {
            0 | 1 => json!({"type": "task.upsert", "taskId": task, "title": title}),
            2 => json!({"type": "task.delete", "taskId": task}),
            3 => json!({"type": "task.complete", "taskId": task, "done": flag}),
            4 => json!({
                "type": "task.plan", "taskId": task, "rank": 0,
                "day": flag.then_some("2026-12-26"), "estimate": 1 + self.below(6),
            }),
            5 => json!({
                "type": "pref.duration", "phase": "focus",
                "durationMs": (1 + self.below(30) as i64) * MINUTE_MS,
            }),
            _ if flag => json!({"type": "pref.autoStart", "enabled": self.below(2) == 0}),
            _ => json!({"type": "pref.selectedTask", "taskId": task}),
        }
    }

    /// One device's log. Steps are often zero, so events share milliseconds.
    fn events(&mut self, device: &str, from_ms: i64) -> (Vec<Value>, i64) {
        let mut at_ms = from_ms;
        let mut timers = Vec::new();
        let events = (1..=40)
            .map(|seq| {
                at_ms += [0, 1, 20_000, 70_000][self.below(4) as usize];
                let action = match self.below(2) {
                    0 => self.timer_action(&mut timers),
                    _ => self.other_action(),
                };
                ev(&format!("{device}-{seq}"), device, seq, at_ms, action)
            })
            .collect();
        (events, at_ms)
    }
}

fn random_state(random_seed: u64) -> (Value, i64) {
    let (events, last_ms) = Random(random_seed * 0x9E37_79B9 + 1).events("dev-a", BASE_MS);
    let now_ms = last_ms + 10_000;
    (reduce(None, &events, now_ms), now_ms)
}

fn started(timer_id: &str) -> (Value, i64) {
    let action = json!({
        "type": "timer.start", "timerId": timer_id, "phase": "focus",
        "plannedDurationMs": 25 * MINUTE_MS,
    });
    let events = [ev("start", "dev-a", 1, BASE_MS, action)];
    let now_ms = BASE_MS + MINUTE_MS;
    (reduce(None, &events, now_ms), now_ms)
}

#[test]
fn a_seeded_log_shows_the_state_it_was_seeded_from() {
    for random_seed in 1..=400 {
        let (state, now_ms) = random_state(random_seed);
        let snapshot = seed(&state);
        let shown = reduce(Some(&snapshot), &[], now_ms);
        assert_eq!(
            visible(&shown),
            visible(&state),
            "random seed {random_seed}"
        );
        // Later compactions must keep it too.
        let compacted = compact(Some(&snapshot), &[], 0, now_ms);
        let shown = reduce(Some(&compacted), &[], now_ms);
        assert_eq!(
            visible(&shown),
            visible(&state),
            "random seed {random_seed}"
        );
    }
}

#[test]
fn seeds_of_different_ages_join_the_same_in_any_order() {
    for random_seed in 1..=400 {
        let (events, last_ms) = Random(random_seed * 0x9E37_79B9 + 1).events("dev-a", BASE_MS);
        let now_ms = last_ms + 10_000;
        let seeds = [15, 28, 40].map(|known| {
            let known_until = events[known - 1]["atMs"].as_i64().unwrap();
            seed(&reduce(None, &events[..known], known_until))
        });
        let [older, old, new] = &seeds;
        let joined = merge_snaps(&merge_snaps(older, old), new);
        assert_eq!(
            joined,
            merge_snaps(new, &merge_snaps(old, older)),
            "random seed {random_seed}"
        );
        assert_eq!(&merge_snaps(new, new), new, "random seed {random_seed}");
        let shown = |snapshot: &Value| visible(&reduce(Some(snapshot), &[], now_ms));
        for again in [
            merge_snaps(&merge_snaps(new, older), old),
            merge_snaps(&joined, old),
            compact(Some(&joined), &[], 0, now_ms),
        ] {
            assert_eq!(shown(&again), shown(&joined), "random seed {random_seed}");
        }
    }
}

#[test]
fn a_cancel_in_the_millisecond_of_its_start_joins_with_the_running_timer() {
    let (state, _) = started("instant");
    let mut cancelled = state.clone();
    cancelled["canonicalTimer"]["status"] = json!("cancelled");
    cancelled["canonicalTimer"]["lastIntent"] = json!({
        "type": "cancel", "commandId": "cancel", "deviceId": "dev-a",
        "occurredAt": cancelled["canonicalTimer"]["startedAt"],
    });
    for legacy in [
        json!(null),
        cancelled["canonicalTimer"]["lastIntent"].clone(),
    ] {
        cancelled["canonicalTimer"]["lastIntent"] = legacy;
        let joined = merge_snaps(&seed(&state), &seed(&cancelled));
        let shown = reduce(Some(&joined), &[], BASE_MS + MINUTE_MS);
        assert_eq!(shown["canonicalTimer"]["status"], "cancelled");
    }
}

#[test]
fn a_seeded_running_timer_takes_later_events() {
    let (state, now_ms) = started("running");
    let snapshot = seed(&state);
    let act = |kind: &str| {
        let mut action = json!({"type": format!("timer.{kind}"), "timerId": "running"});
        if matches!(kind, "pause" | "cancel") {
            action["observedElapsedMs"] = json!(MINUTE_MS);
        }
        let event = ev(kind, "dev-b", 1, now_ms, action);
        reduce(Some(&snapshot), &[event], now_ms)
    };
    let paused = act("pause");
    assert_eq!(paused["canonicalTimer"]["status"], "paused");
    assert_eq!(paused["canonicalTimer"]["elapsedAtAnchorMs"], MINUTE_MS);
    for (kind, status) in [("finish", "completed"), ("cancel", "cancelled")] {
        let ended = act(kind);
        assert_eq!(ended["canonicalTimer"]["status"], status);
        assert_eq!(ended["history"][0]["elapsedMs"], MINUTE_MS);
        assert_eq!(ended["history"][0]["commandId"], kind);
    }
}

#[test]
fn an_open_ended_focus_keeps_more_than_four_hours() {
    let five_hours_ms = 300 * MINUTE_MS;
    let now_ms = BASE_MS + five_hours_ms;
    let start = json!({
        "type": "timer.start", "timerId": "long", "phase": "focus",
        "plannedDurationMs": 25 * MINUTE_MS, "openEnded": true,
    });
    let start = ev("start", "dev-a", 1, BASE_MS, start);
    for kind in ["pause", "finish", "cancel"] {
        let mut action = json!({"type": format!("timer.{kind}"), "timerId": "long"});
        if kind != "finish" {
            action["observedElapsedMs"] = json!(five_hours_ms);
        }
        let events = [start.clone(), ev(kind, "dev-a", 2, now_ms, action)];
        let state = reduce(None, &events, now_ms);
        assert_eq!(state["canonicalTimer"]["elapsedAtAnchorMs"], five_hours_ms);
        let shown = reduce(Some(&seed(&state)), &[], now_ms);
        assert_eq!(visible(&shown), visible(&state), "{kind}");
    }
}

#[test]
fn a_start_after_the_seed_replaces_the_seeded_timer() {
    let (state, now_ms) = started("running");
    let start = json!({
        "type": "timer.start", "timerId": "next", "phase": "focus",
        "plannedDurationMs": 25 * MINUTE_MS,
    });
    let events = [ev("next", "dev-b", 1, now_ms, start)];
    let shown = reduce(Some(&seed(&state)), &events, now_ms);
    assert_eq!(shown["canonicalTimer"]["id"], "next");
    assert_eq!(shown["history"][0]["timerId"], "running");
    assert_eq!(shown["history"][0]["status"], "superseded");
}

#[test]
fn a_cleared_timer_stays_hidden_and_a_new_one_shows() {
    let (mut state, now_ms) = started("cleared");
    state["history"] = json!([{
        "id": "cleared", "timerId": "cleared", "phase": "focus", "status": "completed",
        "plannedDurationMs": MINUTE_MS, "completedAt": "2025-12-26T06:01:00Z",
        "elapsedMs": MINUTE_MS,
    }]);
    state["canonicalTimer"] = json!(null);
    let cleared = seed(&state);
    let shown = reduce(Some(&cleared), &[], now_ms);
    assert_eq!(shown["canonicalTimer"], json!(null));
    assert_eq!(shown["history"].as_array().unwrap().len(), 1);
    let running = seed(&started("newer").0);
    let shown = reduce(Some(&merge_snaps(&cleared, &running)), &[], now_ms);
    assert_eq!(shown["canonicalTimer"]["id"], "newer");
}

#[test]
fn an_ended_timer_without_a_history_row_gets_one() {
    let (mut state, now_ms) = started("ended");
    let timer = &mut state["canonicalTimer"];
    timer["status"] = json!("completed");
    timer["elapsedAtAnchorMs"] = json!(MINUTE_MS);
    timer["anchorAt"] = timer["startedAt"].clone();
    state["history"] = json!([]);
    let shown = reduce(Some(&seed(&state)), &[], now_ms);
    assert_eq!(shown["canonicalTimer"]["status"], "completed");
    assert_eq!(shown["history"][0]["elapsedMs"], MINUTE_MS);
}

#[test]
fn peers_with_different_seeds_ask_for_each_others_snapshot() {
    let clock = |state: &Value| seed(state)["vectorClock"].clone();
    let (one, other) = (clock(&started("one").0), clock(&started("other").0));
    assert_eq!(one, clock(&started("one").0));
    let plan_between = |local: &Value, remote: &Value| {
        plan_delta(local.clone(), local.clone(), remote.clone(), remote.clone())
    };
    for (local, remote) in [(&one, &other), (&other, &one)] {
        let plan = plan_between(local, remote);
        assert_eq!(plan["sendSnapshot"], true);
        assert_eq!(plan["requestSnapshot"], true);
    }
    let plan = plan_between(&one, &json!({}));
    assert_eq!(plan["sendSnapshot"], true);
    assert_eq!(plan["requestSnapshot"], false);
    let plan = plan_between(&one, &one);
    assert_eq!(plan["sendSnapshot"], false);
}

#[test]
fn a_state_that_cannot_seed_a_whole_log_is_refused() {
    let (state, _) = started("running");
    let refused = |field: &str, value: Value| {
        let mut state = state.clone();
        state[field] = value;
        try_seed(&state).expect_err(field).to_string()
    };
    let archived = refused("historySegments", json!([{"segmentId": "2025-12:0"}]));
    assert!(archived.contains("whole history"), "{archived}");
    let title = refused(
        "tasks",
        json!([{"id": task_id_for("Alpha"), "title": "Beta"}]),
    );
    assert!(title.contains("task identity"), "{title}");
    refused("durationsMs", json!({"focus": 0}));
    refused("durationsMs", json!({"nap": MINUTE_MS}));
}

/// A resume from a device with a slow clock moves the end before the planned one.
#[test]
fn an_early_end_of_a_timer_that_ran_out_joins_the_same_in_any_order() {
    let action = |id: &str, minutes: i64| {
        json!({
            "type": "timer.start", "timerId": id, "phase": "focus",
            "plannedDurationMs": minutes * MINUTE_MS,
        })
    };
    let start = ev("start", "dev-a", 1, BASE_MS, action("ended", 1));
    let resume = json!({
        "type": "timer.resume", "timerId": "ended", "observedElapsedMs": 20_000,
    });
    let resume = ev("resume", "dev-b", 1, BASE_MS + 1, resume);
    let next_ms = BASE_MS + 5 * MINUTE_MS;
    let next = ev("next", "dev-a", 2, next_ms, action("next", 25));
    let planned = reduce(None, &[start.clone(), next.clone()], next_ms);
    let early = reduce(None, &[start, resume, next], next_ms);
    assert_ne!(planned["history"], early["history"]);
    let (planned, early) = (seed(&planned), seed(&early));
    let shown = |one, other| visible(&reduce(Some(&merge_snaps(one, other)), &[], next_ms));
    assert_eq!(shown(&planned, &early), shown(&early, &planned));
}

/// Imported history can reuse a timer ID. One peer knows who restarted the
/// timer, one lists only the ended row and one knows only the earlier start.
#[test]
fn a_restarted_timer_names_its_starter_however_seeds_are_grouped() {
    let event = |device: &str, seq: i64, after_ms: i64, action: Value| {
        ev(
            &format!("{device}-{seq}"),
            device,
            seq,
            BASE_MS + after_ms,
            action,
        )
    };
    let begin = |id: &str| {
        json!({
            "type": "timer.start", "timerId": id, "phase": "focus",
            "plannedDurationMs": 25 * MINUTE_MS,
        })
    };
    let first = event("dev-b", 1, 0, begin("reused"));
    let restart = event("dev-c", 1, 200_000, begin("reused"));
    let next = event("dev-c", 2, 250_000, begin("next"));
    let pause = json!({
        "type": "timer.pause", "timerId": "reused", "observedElapsedMs": 100_000,
    });
    let pause = event("dev-b", 2, 300_000, pause);
    let known = [
        vec![first.clone(), restart.clone(), next],
        vec![first.clone(), pause],
        vec![first, restart],
    ];
    let [ended, paused, restarted] = known.map(|events| {
        let until_ms = events.last().unwrap()["atMs"].as_i64().unwrap();
        seed(&reduce(None, &events, until_ms))
    });
    let left = merge_snaps(&merge_snaps(&ended, &paused), &restarted);
    let right = merge_snaps(&ended, &merge_snaps(&paused, &restarted));
    let starter = |snapshot: &Value| snapshot["sessions"]["reused"]["startedByDeviceId"].clone();
    assert_eq!(starter(&right), "dev-c");
    assert_eq!(starter(&left), "dev-c");
}

/// Sync v1 lets a device end an older timer after the current one took over.
#[test]
fn the_current_timer_stays_when_an_older_one_ended_later() {
    let iso = |after_ms: i64| {
        let time = chrono::DateTime::from_timestamp_millis(BASE_MS + after_ms).unwrap();
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let ended = json!({
        "id": "older", "timerId": "older", "commandId": "cancel-older", "phase": "focus",
        "status": "cancelled", "plannedDurationMs": 25 * MINUTE_MS, "elapsedMs": MINUTE_MS,
        "startedAt": iso(0), "endedAt": iso(7 * MINUTE_MS),
    });
    let now_ms = BASE_MS + 8 * MINUTE_MS;
    for (status, kind, anchor, elapsed) in [
        ("running", "start", 5, 0),
        ("running", "resume", 6, 1),
        ("paused", "pause", 6, 1),
        ("completed", "start", 6, 1),
    ] {
        // The ended timer ran out.
        let planned = if status == "completed" { 1 } else { 25 };
        let state = json!({ "history": [ended], "canonicalTimer": {
            "id": "current", "phase": "focus", "status": status,
            "plannedDurationMs": planned * MINUTE_MS, "elapsedAtAnchorMs": elapsed * MINUTE_MS,
            "startedAt": iso(5 * MINUTE_MS), "anchorAt": iso(anchor * MINUTE_MS),
            "startedByDeviceId": "dev-a",
            "lastIntent": { "type": kind, "commandId": "last", "occurredAt": iso(anchor * MINUTE_MS) },
        }});
        let shown = reduce(Some(&seed(&state)), &[], now_ms);
        assert_eq!(shown["canonicalTimer"]["id"], "current", "{kind}");
        for field in ["status", "anchorAt", "elapsedAtAnchorMs"] {
            let expected = &state["canonicalTimer"][field];
            assert_eq!(&shown["canonicalTimer"][field], expected, "{kind} {field}");
        }
        let older = shown["history"].as_array().unwrap().iter();
        let older: Vec<_> = older.filter(|row| row["id"] == "older").collect();
        assert_eq!(older.len(), 1, "{kind}");
        assert_eq!(older[0]["status"], "cancelled", "{kind}");
    }
}

#[test]
fn a_negative_planned_duration_is_refused() {
    let (running, _) = started("timer");
    let mut state = json!({ "canonicalTimer": running["canonicalTimer"] });
    state["canonicalTimer"]["plannedDurationMs"] = json!(-1);
    assert!(try_seed(&state).is_err());
    state["canonicalTimer"]["status"] = json!("completed");
    assert!(try_seed(&state).is_err());
}

#[test]
fn a_seed_carries_the_time_of_its_latest_change() {
    let (mut state, _) = started("running");
    let compacted_at_ms = |state: &Value| seed(state)["compactedAtMs"].as_i64().unwrap();
    assert_eq!(compacted_at_ms(&state), BASE_MS);
    let task_id = task_id_for("Alpha");
    state["taskCompletions"] = json!([{
        "taskId": task_id, "done": true, "editId": "done", "updatedAtMs": BASE_MS + 7,
    }]);
    assert_eq!(compacted_at_ms(&state), BASE_MS + 7);
    state["taskPlans"] = json!([{
        "taskId": task_id, "day": "2025-12-26", "rank": 0, "estimate": null,
        "editId": "plan", "updatedAtMs": BASE_MS + 9,
    }]);
    assert_eq!(compacted_at_ms(&state), BASE_MS + 9);
    // A timer that ran out ended after its last change.
    let timer = &mut state["canonicalTimer"];
    timer["status"] = json!("completed");
    timer["elapsedAtAnchorMs"] = timer["plannedDurationMs"].clone();
    timer["anchorAt"] = json!("2025-12-26T06:25:00.000Z");
    assert_eq!(compacted_at_ms(&state), BASE_MS + 25 * MINUTE_MS);
}

/// Old rows can lack the last intent, so nothing else tells the copies apart.
#[test]
fn a_pause_and_a_resume_in_one_millisecond_join_the_same_in_any_order() {
    let (mut running, now_ms) = started("timer");
    let timer = &mut running["canonicalTimer"];
    timer["elapsedAtAnchorMs"] = json!(MINUTE_MS);
    timer["anchorAt"] = json!("2025-12-26T06:01:00.000Z");
    timer["lastIntent"] = json!(null);
    let mut paused = running.clone();
    paused["canonicalTimer"]["status"] = json!("paused");
    let (running, paused) = (seed(&running), seed(&paused));
    let joined = merge_snaps(&running, &paused);
    assert_eq!(joined, merge_snaps(&paused, &running));
    let shown = reduce(Some(&joined), &[], now_ms + MINUTE_MS);
    assert_eq!(shown["canonicalTimer"]["status"], "paused");
}

#[test]
fn a_cleared_timer_that_ran_out_stays_hidden_from_a_peer_that_still_runs_it() {
    let action =
        |kind: &str| json!({ "type": kind, "timerId": "timer", "observedElapsedMs": MINUTE_MS });
    let events = [
        ev(
            "start",
            "dev-a",
            1,
            BASE_MS,
            json!({
                "type": "timer.start", "timerId": "timer", "phase": "focus",
                "plannedDurationMs": 25 * MINUTE_MS,
            }),
        ),
        ev(
            "pause",
            "dev-a",
            2,
            BASE_MS + MINUTE_MS,
            action("timer.pause"),
        ),
        ev(
            "resume",
            "dev-a",
            3,
            BASE_MS + 2 * MINUTE_MS,
            action("timer.resume"),
        ),
    ];
    let running = reduce(None, &events, BASE_MS + 3 * MINUTE_MS);
    let now_ms = BASE_MS + 30 * MINUTE_MS;
    let mut cleared = reduce(None, &events, now_ms);
    assert_eq!(cleared["canonicalTimer"]["status"], "completed");
    cleared["canonicalTimer"] = json!(null);
    let (running, cleared) = (seed(&running), seed(&cleared));
    for joined in [
        merge_snaps(&running, &cleared),
        merge_snaps(&cleared, &running),
    ] {
        let shown = reduce(Some(&joined), &[], now_ms);
        assert_eq!(shown["canonicalTimer"], json!(null));
        assert_eq!(shown["history"][0]["status"], "completed");
    }
}

#[test]
fn task_edits_follow_the_rules_of_the_shared_task_lists() {
    let task_id = task_id_for("Alpha");
    let tasks = json!([{ "id": task_id, "title": "Alpha" }]);
    let completion = |done: bool, at_ms: i64| {
        json!({ "tasks": tasks, "taskCompletions": [{
            "taskId": task_id, "done": done, "editId": "edit", "updatedAtMs": at_ms,
        }]})
    };
    let plan = |day: Value, rank: i64, estimate: Value, at_ms: i64| {
        json!({ "tasks": tasks, "taskPlans": [{
            "taskId": task_id, "day": day, "rank": rank, "estimate": estimate,
            "editId": "edit", "updatedAtMs": at_ms,
        }]})
    };
    let (day, none) = (json!("2025-12-26"), json!(null));
    // An edit from before the lists were shared has no time.
    for state in [
        completion(true, 0),
        plan(day.clone(), 3, none.clone(), 0),
        plan(none.clone(), 0, json!(12), 0),
        plan(none.clone(), 0, none.clone(), BASE_MS),
    ] {
        let shown = reduce(Some(&seed(&state)), &[], BASE_MS);
        for (field, rows) in state.as_object().unwrap() {
            assert_eq!(&shown[field], rows);
        }
    }
    for refused in [
        completion(false, 0),
        completion(true, -1),
        plan(none.clone(), 0, none.clone(), 0),
        plan(day.clone(), 0, none.clone(), -1),
        plan(json!("2025-13-26"), 0, none.clone(), BASE_MS),
        plan(none.clone(), 1, none.clone(), BASE_MS),
        plan(day.clone(), 1 << 53, none.clone(), BASE_MS),
        plan(day.clone(), 0, json!(13), BASE_MS),
    ] {
        assert!(try_seed(&refused).is_err(), "{refused}");
    }
}

/// The first timer ended in the millisecond it started, so its seeded end sorts
/// after the seeded start of the timer that followed in that millisecond.
#[test]
fn a_late_finish_keeps_the_time_of_a_timer_that_ran_out_after_an_instant_one() {
    let start = |id: &str, seq: i64, timer_id: &str| {
        let action = json!({
            "type": "timer.start", "timerId": timer_id, "phase": "focus",
            "plannedDurationMs": MINUTE_MS,
        });
        ev(id, "dev-a", seq, BASE_MS, action)
    };
    let cancel = json!({ "type": "timer.cancel", "timerId": "first", "observedElapsedMs": 0 });
    let cancel = ev("s1-cancel", "dev-a", 2, BASE_MS, cancel);
    let finish = json!({ "type": "timer.finish", "timerId": "second" });
    let finish = ev("finish", "dev-b", 1, BASE_MS + 5 * MINUTE_MS, finish);
    let now_ms = BASE_MS + 6 * MINUTE_MS;
    let replaced = vec![start("s1", 1, "first"), start("s2", 2, "second")];
    let cancelled = vec![start("s1", 1, "first"), cancel, start("s2", 3, "second")];
    for events in [replaced, cancelled] {
        let state = reduce(None, &events, BASE_MS + 2 * MINUTE_MS);
        let mut cleared = state.clone();
        cleared["canonicalTimer"] = json!(null);
        let mut rowless = state.clone();
        rowless["history"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["timerId"] == "first");
        for state in [state, cleared, rowless] {
            let shown = reduce(Some(&seed(&state)), std::slice::from_ref(&finish), now_ms);
            let rows = shown["history"].as_array().unwrap();
            let second = rows.iter().find(|row| row["timerId"] == "second").unwrap();
            assert_eq!(second["elapsedMs"], MINUTE_MS, "{second}");
        }
    }
}

#[test]
fn a_history_row_without_times_takes_them_from_the_current_timer() {
    let (mut state, now_ms) = started("old");
    let timer = &mut state["canonicalTimer"];
    timer["status"] = json!("cancelled");
    timer["elapsedAtAnchorMs"] = json!(10_000);
    timer["anchorAt"] = json!("2025-12-26T06:01:00Z");
    let started_at = timer["startedAt"].clone();
    state["history"] = json!([{
        "id": "old", "timerId": "old", "phase": "focus", "status": "cancelled",
        "plannedDurationMs": 25 * MINUTE_MS, "endedAt": "2025-12-26T06:01:00Z",
    }]);
    let shown = reduce(Some(&seed(&state)), &[], now_ms);
    assert_eq!(shown["canonicalTimer"]["elapsedAtAnchorMs"], 10_000);
    assert_eq!(shown["canonicalTimer"]["startedAt"], started_at);
    assert_eq!(shown["history"][0]["elapsedMs"], 10_000);
}

#[test]
fn a_superseded_current_timer_does_not_bring_an_older_one_back() {
    let (mut state, now_ms) = started("replaced");
    state["canonicalTimer"]["status"] = json!("superseded");
    state["history"] = json!([{
        "id": "older", "timerId": "older", "phase": "focus", "status": "completed",
        "plannedDurationMs": MINUTE_MS, "completedAt": "2025-12-26T05:01:00Z",
        "elapsedMs": MINUTE_MS,
    }]);
    let snapshot = seed(&state);
    assert_eq!(snapshot["currentTimerId"], json!(null));
    let shown = reduce(Some(&snapshot), &[], now_ms);
    assert_eq!(shown["canonicalTimer"], json!(null));
    assert_eq!(shown["history"].as_array().unwrap().len(), 2);
}

#[test]
fn one_start_with_two_lengths_joins_the_same_in_any_order() {
    let (short, now_ms) = started("break");
    let mut long = short.clone();
    long["canonicalTimer"]["plannedDurationMs"] = json!(50 * MINUTE_MS);
    let (short, long) = (seed(&short), seed(&long));
    for joined in [merge_snaps(&short, &long), merge_snaps(&long, &short)] {
        let shown = reduce(Some(&joined), &[], now_ms);
        assert_eq!(shown["canonicalTimer"]["plannedDurationMs"], 50 * MINUTE_MS);
    }
}

/// A timer that one peer resumed at 65 s and still shows as running, because the
/// older timer `b` was cancelled there at 100 s.
fn resumed_and_outlasting() -> (Vec<Value>, Value) {
    let action = |kind: &str| json!({ "type": kind, "timerId": "a", "observedElapsedMs": 20_000 });
    let start = json!({
        "type": "timer.start", "timerId": "a", "phase": "focus",
        "plannedDurationMs": 25 * MINUTE_MS,
    });
    let events = vec![
        ev("sa", "dev-a", 1, BASE_MS + 10_000, start),
        ev("pa", "dev-b", 1, BASE_MS + 30_000, action("timer.pause")),
        ev("ra", "dev-b", 2, BASE_MS + 65_000, action("timer.resume")),
    ];
    let mut running = reduce(None, &events, BASE_MS + 101_000);
    running["history"] = json!([{
        "id": "b", "timerId": "b", "phase": "focus", "status": "cancelled",
        "commandId": "cb", "plannedDurationMs": 25 * MINUTE_MS, "elapsedMs": 1000,
        "startedAt": "2025-12-26T06:00:00Z", "endedAt": "2025-12-26T06:01:40Z",
    }]);
    (events[..2].to_vec(), running)
}

#[test]
fn an_older_end_does_not_undo_a_peers_later_change() {
    let (shared, running) = resumed_and_outlasting();
    let now_ms = BASE_MS + 101_000;
    let running = seed(&running);
    assert_eq!(
        reduce(Some(&running), &[], now_ms)["canonicalTimer"]["status"],
        "running"
    );
    for (kind, status) in [("timer.cancel", "cancelled"), ("timer.finish", "completed")] {
        let mut events = shared.clone();
        let end = json!({ "type": kind, "timerId": "a", "observedElapsedMs": 20_000 });
        events.push(ev("ea", "dev-a", 2, BASE_MS + 70_000, end));
        let ended = reduce(None, &events, now_ms);
        let mut cleared = ended.clone();
        cleared["canonicalTimer"] = json!(null);
        let (ended, cleared) = (seed(&ended), seed(&cleared));
        for joined in [merge_snaps(&running, &ended), merge_snaps(&ended, &running)] {
            let timer = &reduce(Some(&joined), &[], now_ms)["canonicalTimer"];
            assert_eq!(
                (&timer["id"], &timer["status"]),
                (&json!("a"), &json!(status))
            );
        }
        for joined in [
            merge_snaps(&running, &cleared),
            merge_snaps(&cleared, &running),
        ] {
            let shown = reduce(Some(&joined), &[], now_ms);
            assert_eq!(shown["canonicalTimer"], json!(null), "{kind}");
            assert_eq!(shown["history"].as_array().unwrap().len(), 2);
        }
    }
}

#[test]
fn an_older_end_leaves_the_current_timers_last_change_alone() {
    let (_, state) = resumed_and_outlasting();
    let shown = reduce(Some(&seed(&state)), &[], BASE_MS + 101_000);
    assert_eq!(shown["canonicalTimer"], state["canonicalTimer"]);
}

#[test]
fn two_ends_of_an_older_timer_leave_the_running_one_alone() {
    let ended_at = |status: &str, command_id: &str, minute: i64| {
        let (mut state, _) = started("a");
        state["history"] = json!([{
            "id": "b", "timerId": "b", "phase": "focus", "status": status,
            "commandId": command_id, "plannedDurationMs": 25 * MINUTE_MS, "elapsedMs": MINUTE_MS,
            "startedAt": "2025-12-26T05:55:00Z", "endedAt": format!("2025-12-26T06:0{minute}:00Z"),
        }]);
        seed(&state)
    };
    let ends = [
        ended_at("completed", "fin-1", 2),
        ended_at("completed", "fin-2", 3),
        ended_at("cancelled", "can-2", 3),
        ended_at("cancelled", "can-3", 4),
    ];
    for (left, right) in ends
        .iter()
        .flat_map(|one| ends.iter().map(move |two| (one, two)))
    {
        let shown = reduce(
            Some(&merge_snaps(left, right)),
            &[],
            BASE_MS + 5 * MINUTE_MS,
        );
        let timer = &shown["canonicalTimer"];
        assert_eq!(
            (&timer["id"], &timer["status"]),
            (&json!("a"), &json!("running"))
        );
        assert_eq!(shown["history"].as_array().unwrap().len(), 1);
    }
}

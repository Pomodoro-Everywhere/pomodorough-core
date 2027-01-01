//! When a session ends, and what its end may do to other timers.

use serde_json::{Value, json};

use super::{BASE_MS, compact, ev, merge_snaps, reduce};

const PLAN_MS: i64 = 1_500_000;
/// The app reopens two hours after the plan ran out.
const REOPENED_MS: i64 = BASE_MS + PLAN_MS + 7_200_000;

fn start(id: &str, device: &str, seq: i64, at_ms: i64, timer: &str) -> Value {
    let action = json!({
        "type": "timer.start",
        "timerId": timer,
        "phase": "focus",
        "plannedDurationMs": PLAN_MS,
    });
    ev(id, device, seq, at_ms, action)
}

fn control(kind: &str, device: &str, seq: i64, at_ms: i64, timer: &str, elapsed: i64) -> Value {
    let action = json!({
        "type": format!("timer.{kind}"),
        "timerId": timer,
        "observedElapsedMs": elapsed,
    });
    ev(&format!("{kind}-{timer}"), device, seq, at_ms, action)
}

fn finish(device: &str, seq: i64, at_ms: i64, timer: &str) -> Value {
    let action = json!({"type": "timer.finish", "timerId": timer});
    ev(&format!("finish-{timer}"), device, seq, at_ms, action)
}

fn iso(at_ms: i64) -> String {
    super::super::project::format_ms(at_ms).unwrap()
}

fn history<'a>(state: &'a Value, timer: &str) -> &'a Value {
    let rows = state["history"].as_array().unwrap();
    rows.iter().find(|row| row["timerId"] == timer).unwrap()
}

/// Every way to learn the same events has to give the same view.
fn views(events: &[Value], now_ms: i64) -> Value {
    let whole = reduce(None, events, now_ms);
    let arrivals: Vec<Vec<Value>> = (0..events.len())
        .map(|at| {
            let mut order = events.to_vec();
            order.rotate_left(at);
            order
        })
        .collect();
    for order in arrivals {
        assert_eq!(reduce(None, &order, now_ms), whole);
    }
    let parts: Vec<Value> = ["dev-a", "dev-b"]
        .iter()
        .map(|device| {
            let own: Vec<Value> = events
                .iter()
                .filter(|event| event["deviceId"] == *device)
                .cloned()
                .collect();
            compact(None, &own, own.len() as i64, now_ms)
        })
        .collect();
    for (left, right) in [(0, 1), (1, 0)] {
        let joined = reduce(Some(&merge_snaps(&parts[left], &parts[right])), &[], now_ms);
        assert_eq!(joined["history"], whole["history"]);
        assert_eq!(joined["canonicalTimer"], whole["canonicalTimer"]);
    }
    whole
}

#[test]
fn late_finish_keeps_the_time_the_plan_ran_out() {
    let events = [
        start("start", "dev-a", 1, BASE_MS, "focus"),
        finish("dev-a", 2, REOPENED_MS, "focus"),
    ];
    let state = views(&events, REOPENED_MS);
    let row = history(&state, "focus");
    assert_eq!(row["status"], "completed");
    assert_eq!(row["commandId"], "finish-focus");
    assert_eq!(row["elapsedMs"], PLAN_MS);
    assert_eq!(row["endedAt"], iso(BASE_MS + PLAN_MS));
    assert_eq!(row["completedAt"], row["endedAt"]);
    assert_eq!(state["canonicalTimer"]["anchorAt"], row["endedAt"]);
    assert_eq!(
        state["canonicalTimer"]["lastIntent"]["occurredAt"],
        iso(REOPENED_MS)
    );
}

#[test]
fn late_finish_counts_from_the_last_resume() {
    let resumed = BASE_MS + 3_600_000;
    let events = [
        start("start", "dev-a", 1, BASE_MS, "focus"),
        control("pause", "dev-a", 2, BASE_MS + 600_000, "focus", 600_000),
        control("resume", "dev-b", 1, resumed, "focus", 600_000),
        finish("dev-a", 3, REOPENED_MS, "focus"),
    ];
    let state = reduce(None, &events, REOPENED_MS);
    let row = history(&state, "focus");
    assert_eq!(row["endedAt"], iso(resumed + PLAN_MS - 600_000));
}

#[test]
fn early_and_paused_finishes_keep_their_own_time() {
    let early = BASE_MS + 60_000;
    let events = [
        start("start", "dev-a", 1, BASE_MS, "focus"),
        finish("dev-a", 2, early, "focus"),
    ];
    assert_eq!(
        history(&views(&events, REOPENED_MS), "focus")["endedAt"],
        iso(early)
    );
    let events = [
        start("start", "dev-a", 1, BASE_MS, "focus"),
        control("pause", "dev-a", 2, early, "focus", 60_000),
        finish("dev-a", 3, REOPENED_MS, "focus"),
    ];
    let row_state = views(&events, REOPENED_MS);
    let row = history(&row_state, "focus");
    assert_eq!(row["endedAt"], iso(REOPENED_MS));
    assert_eq!(row["elapsedMs"], 60_000);
}

#[test]
fn ending_a_displaced_session_keeps_the_running_timer() {
    let taken_over = BASE_MS + 600_000;
    let later = taken_over + 300_000;
    for (end, status) in [
        (finish("dev-a", 2, later, "first"), "completed"),
        (
            control("cancel", "dev-a", 2, later, "first", 600_000),
            "cancelled",
        ),
    ] {
        let events = [
            start("start-first", "dev-a", 1, BASE_MS, "first"),
            start("start-second", "dev-b", 1, taken_over, "second"),
            end,
        ];
        let state = views(&events, later + 1_000);
        let timer = &state["canonicalTimer"];
        assert_eq!(timer["id"], "second", "{status}");
        assert_eq!(timer["status"], "running");
        assert_eq!(timer["anchorAt"], iso(taken_over));
        let row = history(&state, "first");
        assert_eq!(row["status"], status);
        assert_eq!(row["elapsedMs"], 600_000);
        assert_eq!(state["history"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn break_stamped_at_the_end_of_its_focus_survives_the_late_finish() {
    let ended = BASE_MS + PLAN_MS;
    let reopened = ended + 120_000;
    let action = json!({
        "type": "timer.start",
        "timerId": "break",
        "phase": "short_break",
        "plannedDurationMs": 300_000,
        "afterTimerId": "focus",
    });
    let events = [
        start("start", "dev-a", 1, BASE_MS, "focus"),
        finish("dev-a", 2, reopened, "focus"),
        ev("break", "dev-a", 3, ended, action),
    ];
    let state = views(&events, reopened + 1_000);
    assert_eq!(state["canonicalTimer"]["id"], "break");
    assert_eq!(state["canonicalTimer"]["status"], "running");
    assert_eq!(state["canonicalTimer"]["startedAt"], iso(ended));
    assert_eq!(history(&state, "focus")["endedAt"], iso(ended));
}

const ENGINE: &str = "eventLog.engine.recordAction.v1";

/// Records the actions one after another on one device, as the clients do.
fn record(state: &Value, actions: &[(i64, Value)]) -> Value {
    actions
        .iter()
        .fold(state.clone(), |state, (now_ms, action)| {
            let id = format!("{}-{}", action["type"], action["timerId"]).replace('"', "");
            let input = json!({"state": state, "action": action, "nowMs": now_ms, "eventId": id});
            let out = crate::dispatch_json(ENGINE, &input.to_string()).unwrap();
            serde_json::from_str::<Value>(&out).unwrap()["state"].clone()
        })
}

fn focus_start(timer: &str) -> Value {
    start("unused", "dev-a", 1, BASE_MS, timer)["action"].clone()
}

fn finish_action(timer: &str) -> Value {
    json!({"type": "timer.finish", "timerId": timer})
}

fn break_after(focus: &str, phase: &str) -> Value {
    json!({
        "type": "timer.start",
        "timerId": "break",
        "phase": phase,
        "plannedDurationMs": 300_000,
        "afterTimerId": focus,
    })
}

fn events_of(engine: &Value) -> Vec<Value> {
    let pending = engine["pendingEvents"].as_object().unwrap();
    pending.values().cloned().collect()
}

fn break_at(engine: &Value) -> i64 {
    let recorded = &engine["pendingEvents"]["timer.start-break"];
    recorded["atMs"].as_i64().unwrap()
}

#[test]
fn recorded_break_starts_when_its_focus_ran_out() {
    let ended = BASE_MS + PLAN_MS;
    let engine = record(
        &json!({"deviceId": "dev-a"}),
        &[
            (BASE_MS, focus_start("focus")),
            (ended + 120_000, finish_action("focus")),
            (ended + 120_000, break_after("focus", "short_break")),
        ],
    );
    assert_eq!(break_at(&engine), ended + 1);
    // The next edit still has to come after everything recorded so far.
    assert_eq!(engine["maxAtMs"], ended + 120_000);

    let now_ms = ended + 121_000;
    let state = views(&events_of(&engine), now_ms);
    assert_eq!(state["canonicalTimer"]["id"], "break");
    assert_eq!(state["canonicalTimer"]["status"], "running");
    assert_eq!(state["canonicalTimer"]["startedAt"], iso(ended + 1));

    let over = reduce(None, &events_of(&engine), REOPENED_MS);
    assert_eq!(history(&over, "break")["endedAt"], iso(ended + 300_001));
}

#[test]
fn recorded_break_does_not_take_over_a_timer_started_since() {
    let ended = BASE_MS + PLAN_MS;
    let elsewhere = start("other", "dev-b", 1, ended + 60_000, "other");
    let engine = record(
        &json!({"deviceId": "dev-a", "syncedEvents": {"other": elsewhere}}),
        &[
            (BASE_MS, focus_start("focus")),
            (ended + 120_000, finish_action("focus")),
            (ended + 120_000, break_after("focus", "short_break")),
        ],
    );
    let mut events = events_of(&engine);
    events.push(elsewhere);
    let state = views(&events, ended + 121_000);
    assert_eq!(state["canonicalTimer"]["id"], "other");
    assert_eq!(state["canonicalTimer"]["status"], "running");
}

#[test]
fn recorded_break_keeps_its_own_time_without_a_late_finish() {
    let early = BASE_MS + 60_000;
    let late = BASE_MS + PLAN_MS + 120_000;
    for (finished, after, phase) in [
        (early, "focus", "short_break"),
        (late, "unknown", "short_break"),
        (late, "focus", "focus"),
    ] {
        let engine = record(
            &json!({"deviceId": "dev-a"}),
            &[
                (BASE_MS, focus_start("focus")),
                (finished, finish_action("focus")),
                (finished, break_after(after, phase)),
            ],
        );
        assert_eq!(break_at(&engine), finished + 1, "{after} {phase}");
    }
}

#[test]
fn recorded_break_after_another_break_keeps_its_own_time() {
    let late = BASE_MS + PLAN_MS + 120_000;
    let mut first = focus_start("first");
    first["phase"] = json!("short_break");
    let engine = record(
        &json!({"deviceId": "dev-a"}),
        &[
            (BASE_MS, first),
            (late, finish_action("first")),
            (late, break_after("first", "long_break")),
        ],
    );
    assert_eq!(break_at(&engine), late + 1);
}

#[test]
fn recorded_break_follows_the_control_that_used_up_the_plan() {
    let resumed = BASE_MS + 60_000;
    let mut resume = control("resume", "dev-a", 3, resumed, "focus", PLAN_MS);
    // An ID that sorts after the one of the break.
    resume["id"] = json!("z-resume");
    let synced = json!({
        "start-focus": start("start-focus", "dev-a", 1, BASE_MS, "focus"),
        "pause-focus": control("pause", "dev-a", 2, BASE_MS + 30_000, "focus", 30_000),
        "z-resume": resume,
    });
    let reopened = resumed + 120_000;
    let engine = record(
        &json!({"deviceId": "dev-a", "nextOriginSeq": 4, "maxAtMs": resumed, "syncedEvents": synced}),
        &[
            (reopened, finish_action("focus")),
            (reopened, break_after("focus", "short_break")),
        ],
    );
    let mut events = events_of(&engine);
    events.extend(synced.as_object().unwrap().values().cloned());
    let state = views(&events, reopened + 1_000);
    assert_eq!(history(&state, "focus")["endedAt"], iso(resumed));
    assert_eq!(state["canonicalTimer"]["id"], "break");
}

#[test]
fn recorded_break_finds_its_focus_in_a_compacted_log() {
    let ended = BASE_MS + PLAN_MS;
    let reopened = ended + 120_000;
    let focus = [
        start("start", "dev-a", 1, BASE_MS, "focus"),
        finish("dev-a", 2, reopened, "focus"),
    ];
    let snapshot = compact(None, &focus, 2, reopened);
    let engine = record(
        &json!({"deviceId": "dev-a", "nextOriginSeq": 3, "maxAtMs": reopened, "snapshot": snapshot}),
        &[(reopened, break_after("focus", "short_break"))],
    );
    assert_eq!(break_at(&engine), ended + 1);

    let breaks = events_of(&engine);
    let state = reduce(Some(&snapshot), &breaks, reopened);
    let whole = reduce(None, &[&focus[..], &breaks[..]].concat(), reopened);
    assert_eq!(state["canonicalTimer"]["id"], "break");
    assert_eq!(state["canonicalTimer"], whole["canonicalTimer"]);
    assert_eq!(state["history"], whole["history"]);
}

#[test]
fn late_pause_after_a_clear_shows_the_cancelled_timer_in_any_arrival_order() {
    let started = start("start", "dev-a", 1, BASE_MS, "focus");
    let clear = json!({"type": "timer.clear", "timerId": "focus"});
    let cleared = ev("clear", "dev-b", 1, BASE_MS + 60_000, clear);
    let paused = control("pause", "dev-b", 2, BASE_MS + 300_000, "focus", 59_000);
    let cancelled = control("cancel", "dev-a", 2, BASE_MS + 900_000, "focus", 50_000);
    let now_ms = BASE_MS + 901_000;

    let whole = reduce(
        None,
        &[
            started.clone(),
            cleared.clone(),
            paused.clone(),
            cancelled.clone(),
        ],
        now_ms,
    );
    assert_eq!(whole["canonicalTimer"]["status"], "cancelled");

    let snapshot = compact(None, &[started, cancelled], 4, now_ms);
    let late = reduce(Some(&snapshot), &[cleared, paused], now_ms);
    assert_eq!(late["canonicalTimer"], whole["canonicalTimer"]);
}

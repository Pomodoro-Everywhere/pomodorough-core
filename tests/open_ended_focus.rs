//! An open-ended focus keeps counting after its plan, and every session keeps
//! the time it started.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const PLANNED_MS: i64 = 1_500_000;
const LIMIT_MS: i64 = 14_400_000;

fn at(offset_ms: i64) -> String {
    let (hours, rest) = (10 + offset_ms / 3_600_000, offset_ms % 3_600_000);
    let (minutes, seconds) = (rest / 60_000, rest % 60_000 / 1_000);
    format!("2026-07-15T{hours:02}:{minutes:02}:{seconds:02}Z")
}

fn command(kind: &str, at_ms: i64, observed_elapsed_ms: i64) -> Value {
    json!({
        "id": format!("{kind}-{at_ms}"), "deviceId": "device-a",
        "deviceSequence": at_ms / 1_000 + 1, "timerId": "timer-a", "type": kind,
        "phase": "focus", "plannedDurationMs": PLANNED_MS, "occurredAt": at(at_ms),
        "hlcWallMs": 1_000 + at_ms, "hlcCounter": 0,
        "observedElapsedMs": observed_elapsed_ms
    })
}

fn open_start() -> Value {
    let mut start = command("start", 0, 0);
    start["openEnded"] = json!(true);
    start
}

fn call(operation: &str, input: &Value) -> Result<Value, String> {
    dispatch_json(operation, &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

fn reduce(commands: &[Value], now_ms: i64) -> Value {
    let input = json!({"commands": commands, "now": at(now_ms)});
    call("timer.reduce.v1", &input).unwrap()
}

#[test]
fn open_focus_runs_past_its_plan_until_a_command_ends_it() {
    let running = reduce(&[open_start()], PLANNED_MS + 420_000);
    assert_eq!(running["canonicalTimer"]["status"], "running");
    assert_eq!(running["canonicalTimer"]["openEnded"], true);
    assert_eq!(running["canonicalTimer"]["startedAt"], at(0));
    assert_eq!(running["history"], json!([]));

    let end = PLANNED_MS + 420_000;
    let finished = reduce(&[open_start(), command("finish", end, 0)], end);
    let row = &finished["history"][0];
    assert_eq!(row["status"], "completed");
    assert_eq!(row["openEnded"], true);
    assert_eq!(row["plannedDurationMs"], PLANNED_MS);
    assert_eq!(row["elapsedMs"], end);
    assert_eq!(
        (&row["startedAt"], &row["completedAt"]),
        (&json!(at(0)), &json!(at(end)))
    );
}

#[test]
fn a_planned_focus_still_ends_at_its_plan_and_writes_no_flag() {
    let result = reduce(&[command("start", 0, 0)], PLANNED_MS + 420_000);
    let row = &result["history"][0];
    assert_eq!(row["elapsedMs"], PLANNED_MS);
    assert_eq!(row["completedAt"], at(PLANNED_MS));
    for record in [row, &result["canonicalTimer"], &result["sessions"][0]] {
        assert!(record.get("openEnded").is_none(), "{record}");
    }
}

#[test]
fn an_open_focus_completes_by_itself_at_the_session_limit() {
    let before = reduce(&[open_start()], LIMIT_MS - 1_000);
    assert_eq!(before["canonicalTimer"]["status"], "running");
    let after = reduce(&[open_start()], LIMIT_MS + 60_000);
    assert_eq!(after["history"][0]["elapsedMs"], LIMIT_MS);
    assert_eq!(after["history"][0]["completedAt"], at(LIMIT_MS));
}

#[test]
fn pauses_past_the_plan_keep_their_elapsed_time_and_the_start() {
    let commands = [
        open_start(),
        command("pause", PLANNED_MS + 60_000, PLANNED_MS + 60_000),
        command("resume", PLANNED_MS + 360_000, PLANNED_MS + 60_000),
        command("finish", PLANNED_MS + 480_000, 0),
    ];
    let paused = reduce(&commands[..2], PLANNED_MS + 100_000);
    assert_eq!(
        paused["canonicalTimer"]["elapsedAtAnchorMs"],
        PLANNED_MS + 60_000
    );
    let finished = reduce(&commands, PLANNED_MS + 500_000);
    let row = &finished["history"][0];
    assert_eq!(row["elapsedMs"], PLANNED_MS + 180_000);
    // End minus start minus elapsed is the pause total: five minutes.
    assert_eq!(
        (&row["startedAt"], &row["completedAt"]),
        (&json!(at(0)), &json!(at(PLANNED_MS + 480_000)))
    );
    let beyond = [
        open_start(),
        command("cancel", LIMIT_MS - 60_000, LIMIT_MS + 5),
    ];
    let cancelled = reduce(&beyond, LIMIT_MS - 60_000);
    assert_eq!(cancelled["history"][0]["elapsedMs"], LIMIT_MS);
}

#[test]
fn only_a_focus_start_can_be_open_ended() {
    let message = "invalid shared-core input: invalid timer command";
    let mut pause = command("pause", 60_000, 60_000);
    pause["openEnded"] = json!(true);
    let mut short_break = open_start();
    short_break["phase"] = json!("short_break");
    for commands in [json!([open_start(), pause]), json!([short_break])] {
        let error = call(
            "timer.reduce.v1",
            &json!({"commands": commands, "now": at(0)}),
        );
        assert_eq!(error.unwrap_err(), message);
    }
    for value in [json!(1), json!("true"), Value::Null] {
        let mut start = open_start();
        start["openEnded"] = value.clone();
        let input = json!({"commands": [start], "now": at(0)});
        assert!(call("timer.reduce.v1", &input).is_err(), "{value}");
    }
}

#[test]
fn stored_records_validate_the_flag_the_limit_and_the_start() {
    let row = |patch: Value| {
        let mut row = json!({"id": "timer-a", "timerId": "timer-a", "phase": "focus",
            "status": "completed", "plannedDurationMs": PLANNED_MS,
            "elapsedMs": PLANNED_MS + 60_000, "openEnded": true,
            "startedAt": at(0), "completedAt": at(PLANNED_MS + 60_000)});
        row.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        call(
            "timer.reduce.v1",
            &json!({"commands": [], "history": [row], "now": at(LIMIT_MS)}),
        )
    };
    let kept = row(json!({})).unwrap();
    assert_eq!(kept["history"][0]["elapsedMs"], PLANNED_MS + 60_000);
    assert_eq!(kept["history"][0]["startedAt"], at(0));
    assert!(row(json!({"elapsedMs": LIMIT_MS})).is_ok());
    for patch in [
        json!({"openEnded": false}),
        json!({"phase": "short_break"}),
        json!({"elapsedMs": LIMIT_MS + 1}),
        json!({"startedAt": "yesterday"}),
    ] {
        let error = row(patch.clone()).unwrap_err();
        assert_eq!(
            error, "invalid shared-core input: invalid timer history",
            "{patch}"
        );
    }
}

#[test]
fn canonical_timers_validate_the_flag_the_limit_and_the_start() {
    let timer = |patch: Value| {
        let mut timer = json!({"id": "timer-a", "phase": "focus", "status": "paused",
            "plannedDurationMs": PLANNED_MS, "elapsedAtAnchorMs": PLANNED_MS + 60_000,
            "anchorAt": at(PLANNED_MS), "startedAt": at(0), "openEnded": true});
        timer
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        call(
            "timer.reduce.v1",
            &json!({"commands": [], "canonicalTimer": timer,
            "now": at(LIMIT_MS)}),
        )
    };
    assert_eq!(
        timer(json!({})).unwrap()["canonicalTimer"]["startedAt"],
        at(0)
    );
    for patch in [
        json!({"openEnded": false}),
        json!({"phase": "long_break"}),
        json!({"elapsedAtAnchorMs": LIMIT_MS + 1}),
        json!({"startedAt": "yesterday"}),
    ] {
        let error = timer(patch.clone()).unwrap_err();
        assert_eq!(
            error, "invalid shared-core input: invalid canonical timer",
            "{patch}"
        );
    }
}

#[test]
fn an_unknown_start_is_marked_and_never_written_as_the_real_one() {
    let row = json!({"id": "timer-a", "timerId": "timer-a", "phase": "focus",
        "status": "completed", "plannedDurationMs": PLANNED_MS, "elapsedMs": 60_000,
        "completedAt": at(PLANNED_MS)});
    let input = json!({"commands": [], "history": [row], "now": at(LIMIT_MS)});
    let full = call("timer.reduce.v1", &input).unwrap();
    let session = &full["sessions"][0];
    assert_eq!(
        (&session["startEstimated"], &session["startedAt"]),
        (&json!(true), &json!(at(PLANNED_MS)))
    );
    let page = call(
        "timer.replay.page.v1",
        &json!({"commands": [],
        "sessions": full["sessions"], "currentTimerId": null, "after": null,
        "now": at(LIMIT_MS)}),
    )
    .unwrap();
    for result in [&full, &page] {
        assert!(result["history"][0].get("startedAt").is_none());
    }
    let known = reduce(&[command("start", 0, 0)], 1_000);
    assert!(known["sessions"][0].get("startEstimated").is_none());
}

#[test]
fn the_read_model_counts_up_past_zero() {
    let before = read_view(60_000);
    assert_eq!(before["remainingMs"], (PLANNED_MS - 60_000) as f64);
    let after = read_view(PLANNED_MS + 420_000);
    assert_eq!(after["status"], "running");
    assert_eq!(after["openEnded"], true);
    assert_eq!(after["elapsedMs"], (PLANNED_MS + 420_000) as f64);
    assert_eq!(after["remainingMs"], 0.0);
    assert_eq!(after["progress"], 1.0);
}

fn read_view(now_ms: i64) -> Value {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/read-model-v1.json")).unwrap();
    let mut input = fixture["request"].clone();
    input["source"]["value"]["base"]["canonicalTimer"] = json!({
        "id": "timer-a", "phase": "focus", "status": "running",
        "plannedDurationMs": PLANNED_MS, "elapsedAtAnchorMs": 0, "anchorAt": at(0),
        "startedAt": at(0), "openEnded": true});
    input["observedAt"] = json!(at(now_ms));
    input["calendarIntervals"] = json!([
        {"start": "2026-07-15T00:00:00Z", "end": "2026-07-16T00:00:00Z"}]);
    call("workspace.readModel.v1", &input).unwrap()["canonical"].clone()
}

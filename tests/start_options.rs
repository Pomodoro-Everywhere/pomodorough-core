//! A start can carry its own length and can stay open after its plan.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const PROFILES: [&str; 5] = [
    "appleWorkspace",
    "androidCoordinator",
    "desktopStorage",
    "desktopTerminal",
    "pwaStorage",
];

fn fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/workspace-intent-v1.json")).unwrap()
}

fn request(profile: &str, intent: Value) -> Value {
    let mut request = fixture()["request"].clone();
    request["compatibility"] = json!(profile);
    request["intent"] = intent;
    request
}

fn call(input: &Value) -> Result<Value, String> {
    dispatch_json("workspace.intent.v1", &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

/// What the client does to the alarm, wherever it is in the effect list.
fn alarm(output: &Value) -> Value {
    let effects = output["effectsAfterCommit"].as_array().unwrap();
    let is_alarm = |effect: &&Value| effect["kind"].as_str().unwrap().ends_with("Alarm");
    effects.iter().find(is_alarm).unwrap().clone()
}

fn with_timer(mut input: Value, patch: &Value) -> Value {
    let mut timer = fixture()["timer"].clone();
    let fields = patch.as_object().unwrap().clone();
    timer.as_object_mut().unwrap().extend(fields);
    input["workspace"]["base"]["canonicalTimer"] = timer;
    input
}

#[test]
fn a_start_takes_its_own_length_and_can_stay_open() {
    for profile in PROFILES {
        let plain = call(&request(profile, json!({"kind": "start"}))).unwrap();
        assert_eq!(plain["commands"][0]["plannedDurationMs"], 60_000);
        assert!(plain["commands"][0].get("openEnded").is_none());

        let intent = json!({"kind": "start", "plannedDurationMs": 3_000_000, "openEnded": true});
        let output = call(&request(profile, intent)).unwrap();
        let command = &output["commands"][0];
        assert_eq!(command["plannedDurationMs"], 3_000_000, "{profile}");
        assert_eq!(command["openEnded"], true, "{profile}");
        let timer = &output["projection"]["canonicalTimer"];
        assert_eq!(timer["openEnded"], true, "{profile}");
        assert_eq!(timer["plannedDurationMs"], 3_000_000, "{profile}");
        assert_eq!(
            output["projection"]["durationsMs"]["focus"], 60_000,
            "{profile}"
        );
        assert_eq!(alarm(&output)["durationMs"], 3_000_000, "{profile}");
    }
}

#[test]
fn a_break_takes_a_length_but_cannot_stay_open() {
    let mut input = request("androidCoordinator", json!({"kind": "start"}));
    input["selection"]["phase"] = json!("short_break");
    input["intent"]["plannedDurationMs"] = json!(600_000);
    assert_eq!(
        call(&input).unwrap()["commands"][0]["plannedDurationMs"],
        600_000
    );
    input["intent"]["openEnded"] = json!(true);
    let error = call(&input).unwrap_err();
    assert!(error.ends_with("only a focus can be open-ended"), "{error}");
}

#[test]
fn a_manual_break_grows_after_an_open_focus_unless_it_has_its_own_length() {
    for profile in PROFILES {
        let mut input = request(profile, json!({"kind": "start"}));
        input["selection"]["phase"] = json!("short_break");
        input["workspace"]["base"]["history"] = json!([{
            "id": "past", "timerId": "past", "phase": "focus", "status": "completed",
            "plannedDurationMs": 60_000, "elapsedMs": 90_000, "openEnded": true,
            "completedAt": "2026-07-20T11:59:00Z"}]);
        let grown = call(&input).unwrap();
        assert_eq!(
            grown["commands"][0]["plannedDurationMs"], 180_000,
            "{profile}"
        );
        input["intent"]["plannedDurationMs"] = json!(60_000);
        let own = call(&input).unwrap();
        assert_eq!(own["commands"][0]["plannedDurationMs"], 60_000, "{profile}");
    }
}

fn finished_timer(input: Value) -> Value {
    let done = json!({"status": "completed", "elapsedAtAnchorMs": 60_000});
    let mut input = with_timer(input, &done);
    input["requestedTimer"] = input["workspace"]["base"]["canonicalTimer"].clone();
    input
}

#[test]
fn a_restart_keeps_the_options_of_the_new_session() {
    let intent = json!({"kind": "restart", "plannedDurationMs": 1_800_000, "openEnded": true});
    let output = call(&finished_timer(request("desktopStorage", intent))).unwrap();
    let start = &output["commands"][1];
    assert_eq!(start["type"], "start");
    assert_eq!(start["plannedDurationMs"], 1_800_000);
    assert_eq!(start["openEnded"], true);
    assert!(output["commands"][0].get("openEnded").is_none());
}

#[test]
fn unusable_start_options_are_rejected() {
    for kind in ["start", "restart"] {
        for (key, value) in [
            ("plannedDurationMs", json!(59_999)),
            ("plannedDurationMs", json!(14_400_001)),
            ("plannedDurationMs", json!(-60_000)),
            ("plannedDurationMs", json!(60_000.5)),
            ("plannedDurationMs", Value::Null),
            ("openEnded", json!("yes")),
            ("openEnded", Value::Null),
            ("overtime", json!(true)),
        ] {
            let mut intent = json!({"kind": kind});
            intent[key] = value.clone();
            let input = finished_timer(request("desktopStorage", intent));
            assert!(call(&input).is_err(), "{kind} {key}: {value}");
        }
    }
}

/// A client bug has to show at once, not only when no timer runs.
#[test]
fn unusable_start_options_are_rejected_whatever_the_timer_does() {
    for profile in PROFILES {
        for kind in ["start", "restart"] {
            let refused = |phase: &str, key: &str, value: Value| {
                let mut intent = json!({"kind": kind});
                intent[key] = value;
                let mut input = with_timer(request(profile, intent), &json!({}));
                input["selection"]["phase"] = json!(phase);
                call(&input).err().unwrap_or_default()
            };
            let length = refused("focus", "plannedDurationMs", json!(59_999));
            assert!(length.contains("invalid start length"), "{profile} {kind}");
            let open = refused("short_break", "openEnded", json!(true));
            assert!(open.contains("only a focus"), "{profile} {kind}: {open}");
        }
    }
}

#[test]
fn resuming_past_the_plan_does_not_ring_again() {
    for (elapsed, kind) in [(30_000, "resumeAlarm"), (90_000, "cancelAlarm")] {
        let input = with_timer(
            request("appleWorkspace", json!({"kind": "resume"})),
            &json!({
            "status": "paused", "elapsedAtAnchorMs": elapsed, "openEnded": true}),
        );
        let output = call(&input).unwrap();
        assert_eq!(output["commands"][0]["observedElapsedMs"], elapsed);
        assert_eq!(alarm(&output)["kind"], kind, "{elapsed}");
    }
}

#[test]
fn pausing_an_open_focus_records_the_time_past_the_plan() {
    let mut input = with_timer(
        request("appleWorkspace", json!({"kind": "pause"})),
        &json!({
        "openEnded": true}),
    );
    for key in ["occurredAt", "physicalNow", "observedAt"] {
        input["clock"][key] = json!("2026-07-20T12:02:00Z");
    }
    input["identities"]["commandUuids"] = json!(["019f7f67-8ac0-7000-8000-000000000001"]);
    let output = call(&input).unwrap();
    assert_eq!(output["commands"][0]["observedElapsedMs"], 125_000);
    let timer = &output["projection"]["canonicalTimer"];
    assert_eq!(
        (&timer["status"], &timer["elapsedAtAnchorMs"]),
        (&json!("paused"), &json!(125_000))
    );
}

//! Skip on a finished session tells the room, and peers follow the clear.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const AT: &str = "2026-08-25T12:00:00.000Z";

fn timer(status: &str, phase: &str) -> Value {
    json!({"id":"timer-a","taskId":null,"phase":phase,"status":status,
        "plannedDurationMs":60000,"elapsedAtAnchorMs":60000,"anchorAt":AT})
}

fn row(status: &str, phase: &str) -> Value {
    json!({"id":"history-a","timerId":"timer-a","commandId":"finish-a","phase":phase,
        "status":status,"plannedDurationMs":60000,"completedAt":AT,"endedAt":AT})
}

fn selection(phase: &str, explicit: bool) -> Value {
    json!({"phase":phase,"generation":"4","explicit":explicit})
}

fn skip() -> Value {
    json!({"kind":"skip","selection":selection("short_break", false),"sourcePhase":"short_break",
        "history":[row("completed", "focus")],"referenceTime":AT,
        "calendarIntervals":[{"start":"2026-08-25T00:00:00Z","end":"2026-08-26T00:00:00Z"}]})
}

fn peer_clear(phase: &str, explicit: bool) -> Value {
    json!({"kind":"peerClear","selection":selection(phase, explicit),
        "beforeTimer":timer("completed", "focus"),"afterTimer":null,
        "history":[row("completed", "focus")]})
}

fn dispatch(input: &Value) -> Result<String, String> {
    dispatch_json("timer.completionState.v1", &input.to_string()).map_err(|error| error.to_string())
}

fn plan(input: &Value) -> Value {
    serde_json::from_str(&dispatch(input).unwrap()).unwrap()
}

#[test]
fn skip_names_the_terminal_timer_to_clear() {
    for status in ["completed", "cancelled", "superseded"] {
        let mut request = skip();
        request["canonicalTimer"] = timer(status, "focus");
        let result = plan(&request);
        assert_eq!(result["clearTimerId"], "timer-a", "{status}");
        assert_eq!(result["selection"]["phase"], "focus", "{status}");
        assert_eq!(result["reason"], "skipSelected", "{status}");
    }
}

#[test]
fn skip_into_the_break_keeps_the_finished_focus() {
    let mut request = skip();
    request["sourcePhase"] = json!("focus");
    let shipped = dispatch(&request).unwrap();
    request["canonicalTimer"] = timer("completed", "focus");
    assert_eq!(dispatch(&request).unwrap(), shipped);
    assert_eq!(plan(&request)["selection"]["phase"], "short_break");

    for (status, phase) in [
        ("cancelled", "focus"),
        ("superseded", "focus"),
        ("completed", "short_break"),
    ] {
        request["canonicalTimer"] = timer(status, phase);
        let result = plan(&request);
        assert_eq!(result["clearTimerId"], "timer-a", "{status} {phase}");
    }
}

#[test]
fn skip_without_a_terminal_timer_keeps_the_shipped_output() {
    let shipped = dispatch(&skip()).unwrap();
    assert!(!shipped.contains("clearTimerId"));
    for canonical in [
        Value::Null,
        timer("running", "focus"),
        timer("paused", "focus"),
    ] {
        let mut request = skip();
        request["canonicalTimer"] = canonical.clone();
        assert_eq!(dispatch(&request).unwrap(), shipped, "{canonical}");
    }
}

#[test]
fn skip_rejects_a_malformed_canonical_timer() {
    for canonical in [json!([]), json!("timer-a"), timer("finished", "focus")] {
        let mut request = skip();
        request["canonicalTimer"] = canonical.clone();
        assert!(dispatch(&request).is_err(), "{canonical}");
    }
}

#[test]
fn skip_with_a_timer_rejects_positional_records() {
    for (field, positional) in [
        ("selection", json!(["short_break", "4", false])),
        ("history", json!([["history-a", "timer-a"]])),
        (
            "calendarIntervals",
            json!([["2026-08-25T00:00:00Z", "2026-08-26T00:00:00Z"]]),
        ),
    ] {
        let mut request = skip();
        request["canonicalTimer"] = timer("completed", "focus");
        request[field] = positional;
        let error = dispatch(&request).unwrap_err();
        assert!(error.contains("must be a JSON object"), "{field}: {error}");
    }
}

#[test]
fn peer_clear_of_a_completed_focus_returns_to_focus() {
    for phase in ["short_break", "long_break", "focus"] {
        let result = plan(&peer_clear(phase, false));
        assert_eq!(result["selection"], selection("focus", false), "{phase}");
        assert_eq!(result["reason"], "completionCleared", "{phase}");
        assert!(result["source"].is_null());
    }
}

#[test]
fn peer_clear_keeps_an_explicit_choice() {
    let result = plan(&peer_clear("long_break", true));
    assert_eq!(result["selection"], selection("long_break", true));
    assert_eq!(result["reason"], "explicitSelection");
}

#[test]
fn peer_clear_ignores_changes_that_did_not_clear_a_completed_focus() {
    let mut cases = vec![];
    for (name, field, value) in [
        ("no timer before", "beforeTimer", Value::Null),
        (
            "break finished",
            "beforeTimer",
            timer("completed", "short_break"),
        ),
        (
            "focus cancelled",
            "beforeTimer",
            timer("cancelled", "focus"),
        ),
        ("still finished", "afterTimer", timer("completed", "focus")),
        ("another room", "history", json!([])),
        (
            "finish undone",
            "history",
            json!([row("cancelled", "focus")]),
        ),
        (
            "row describes a break",
            "history",
            json!([row("completed", "short_break")]),
        ),
    ] {
        let mut request = peer_clear("short_break", false);
        request[field] = value;
        cases.push((name, request));
    }
    for (name, request) in cases {
        let result = plan(&request);
        assert_eq!(
            result["selection"],
            selection("short_break", false),
            "{name}"
        );
        assert_eq!(result["reason"], "noClearedCompletion", "{name}");
    }
}

#[test]
fn peer_clear_requires_both_timers_to_be_present() {
    for field in ["beforeTimer", "afterTimer"] {
        let mut request = peer_clear("short_break", false);
        request.as_object_mut().unwrap().remove(field);
        let error = dispatch(&request).unwrap_err();
        assert!(error.contains(field), "{field}: {error}");
        for malformed in [json!([]), json!("timer-a")] {
            let mut request = peer_clear("short_break", false);
            request[field] = malformed;
            assert!(dispatch(&request).is_err(), "{field}");
        }
    }
}

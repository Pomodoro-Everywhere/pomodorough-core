//! What a line typed into the start field means.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const MINUTE_MS: i64 = 60_000;

fn call(input: &Value) -> Result<Value, String> {
    dispatch_json("start.parse.v1", &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

fn id(title: &str) -> String {
    let output = dispatch_json("task.identity.v1", &json!({"title": title}).to_string()).unwrap();
    serde_json::from_str::<Value>(&output).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn task(title: &str, done: bool) -> Value {
    json!({"id": id(title), "title": title, "done": done})
}

fn request(text: &str) -> Value {
    json!({"text": text, "timerStatus": "idle", "nextBreakPhase": "short_break",
        "selectedTaskId": id("Taxes"), "tasks": [
            task("Taxes", false), task("50 Cent", false), task("Call mom", false),
            task("Call dad", false), task("Garden", true), task("Straße fegen", false)]})
}

fn parse(text: &str) -> Value {
    call(&request(text)).unwrap()
}

/// The parts of a focus answer in one line: `50 flow Taxes`, `new Milk`.
fn focus(text: &str) -> String {
    let answer = parse(text);
    assert_eq!(answer["schemaVersion"], 1, "{text}");
    assert_eq!(answer["action"], "startFocus", "{text}: {answer}");
    assert_eq!(answer["phase"], "focus", "{text}");
    assert_eq!(answer["reason"], Value::Null, "{text}");
    let mut parts = Vec::new();
    if let Some(length) = answer["plannedDurationMs"].as_i64() {
        parts.push((length / MINUTE_MS).to_string());
    }
    if answer["openEnded"] == true {
        parts.push("flow".into());
    }
    if answer["task"]["isNew"] == true {
        parts.push("new".into());
    }
    if let Some(title) = answer["task"]["title"].as_str() {
        assert_eq!(answer["task"]["taskId"], id(title), "{text}");
        parts.push(title.into());
    }
    parts.join(" ")
}

#[test]
fn a_length_can_stand_before_the_task() {
    for (text, expected) in [
        ("taxes", "Taxes"),
        ("50 taxes", "50 Taxes"),
        ("50m taxes", "50 Taxes"),
        ("50 min taxes", "50 Taxes"),
        ("50 Minutes  TAXES ", "50 Taxes"),
        ("2h taxes", "120 Taxes"),
        ("1 hour taxes", "60 Taxes"),
        ("1h30 taxes", "90 Taxes"),
        ("1h30m taxes", "90 Taxes"),
        ("1h 30 taxes", "90 Taxes"),
        ("1 h 30 min taxes", "90 Taxes"),
        ("1h 90 taxes", "60 new 90 taxes"),
        ("1h30cent", "new 1h30cent"),
        ("240 taxes", "240 Taxes"),
        ("4h taxes", "240 Taxes"),
        ("50", "50 Taxes"),
        ("45min", "45 Taxes"),
    ] {
        assert_eq!(focus(text), expected, "{text}");
    }
}

#[test]
fn a_number_that_is_no_length_stays_in_the_title() {
    for text in [
        "0 taxes",
        "241 taxes",
        "4h1 taxes",
        "1984 novel",
        "99999999999999999999 h",
        "1.5h taxes",
        "1:30 taxes",
        "-5 taxes",
        "50m2 cleaning",
        "3rd draft",
        "٥٠ taxes",
    ] {
        assert_eq!(focus(text), format!("new {text}"), "{text}");
    }
    assert_eq!(focus("50 m2 cleaning"), "50 new m2 cleaning");
    assert_eq!(focus("50 h.264 encode"), "50 new h.264 encode");
}

#[test]
fn flow_keeps_counting_with_or_without_a_length() {
    for (text, expected) in [
        ("flow taxes", "flow Taxes"),
        ("flow 50 taxes", "50 flow Taxes"),
        ("50 flow taxes", "50 flow Taxes"),
        ("Flow", "flow Taxes"),
        ("flow 1h30", "90 flow Taxes"),
        ("50 flow 20 taxes", "50 flow new 20 taxes"),
        ("workflow", "new workflow"),
    ] {
        assert_eq!(focus(text), expected, "{text}");
    }
}

#[test]
fn quotes_make_any_text_a_title() {
    for (text, expected) in [
        ("\"50 cent\"", "50 Cent"),
        ("\"pause\"", "new pause"),
        ("\"long break\"", "new long break"),
        ("\u{201C}flow chart\u{201D}", "new flow chart"),
        ("\u{201E}flow chart\u{201C}", "new flow chart"),
        ("\u{AB} flow chart \u{BB}", "new flow chart"),
        ("25 \"50 cent\"", "25 50 Cent"),
        ("\"tax\"", "new tax"),
        ("\"A\" and \"B\"", "new \"A\" and \"B\""),
        ("\"", "new \""),
        ("\"\"", "new \"\""),
    ] {
        assert_eq!(focus(text), expected, "{text}");
    }
}

#[test]
fn a_title_that_is_itself_in_quotes_can_be_named() {
    for (text, expected) in [
        ("\"Dune\"", "\"Dune\""),
        ("50 \"dune\"", "50 \"Dune\""),
        ("flow \"dune\"", "flow \"Dune\""),
        ("\"tax\"", "new tax"),
    ] {
        let mut input = request(text);
        input["tasks"][0] = task("\"Dune\"", false);
        let answer = call(&input).unwrap();
        let title = expected.trim_start_matches(['5', '0', ' ']);
        let title = title.trim_start_matches("flow ").trim_start_matches("new ");
        assert_eq!(answer["task"]["title"], title, "{text}");
        assert_eq!(answer["task"]["isNew"], expected.starts_with("new"));
        assert_eq!(answer["task"]["taskId"], id(title), "{text}");
    }
    let mut input = request("+ \"dune\"");
    input["tasks"][0] = task("\"Dune\"", false);
    assert_eq!(call(&input).unwrap()["task"]["title"], "\"Dune\"");
}

/// A pasted line can carry characters nobody sees. Titles never keep them at
/// their ends, so they must not hide a command, a length or a task either.
#[test]
fn invisible_characters_around_words_do_not_matter() {
    for (text, expected) in [
        ("\u{200B}taxes\u{FEFF}", "Taxes"),
        ("50\u{200B} \u{2060}taxes", "50 Taxes"),
        ("\u{FEFF}flow taxes", "flow Taxes"),
        ("\"\u{200B}50 cent\u{200B}\"", "50 Cent"),
    ] {
        assert_eq!(focus(text), expected, "{text:?}");
    }
    let mut input = request("\u{200B}pause");
    input["timerStatus"] = json!("running");
    assert_eq!(call(&input).unwrap()["action"], "pause");
    assert_eq!(parse("\u{FEFF}+ taxes")["task"]["title"], "Taxes");
    assert_eq!(parse("+\u{200B} taxes")["task"]["title"], "Taxes");
}

#[test]
fn an_existing_task_comes_before_a_new_one() {
    for (text, expected) in [
        ("50 cent", "50 Cent"),
        ("tax", "Taxes"),
        ("call", "new call"),
        ("call m", "Call mom"),
        ("mom", "new mom"),
        ("STRASSE FEGEN", "Straße fegen"),
        ("garden", "Garden"),
        ("gard", "new gard"),
    ] {
        assert_eq!(focus(text), expected, "{text}");
    }
    let mut input = request("milk");
    input["tasks"] = json!([task("MILK", true), task("milk", true), task("Milk", false)]);
    assert_eq!(call(&input).unwrap()["task"]["title"], "Milk");
    input["tasks"] = json!([task("MILK", false), task("milk", false)]);
    assert_eq!(call(&input).unwrap()["task"]["title"], "milk");
}

#[test]
fn suggestions_are_open_tasks_with_a_word_that_starts_with_the_text() {
    let ids = |text: &str| parse(text)["matches"].clone();
    assert_eq!(ids("call"), json!([id("Call mom"), id("Call dad")]));
    assert_eq!(ids("50 mo"), json!([id("Call mom")]));
    assert_eq!(
        ids("c"),
        json!([id("Call mom"), id("Call dad"), id("50 Cent")])
    );
    assert_eq!(ids("all"), json!([]));
    assert_eq!(ids("garden"), json!([]));
    assert_eq!(ids("50"), json!([]));
    let mut input = request("t");
    input["tasks"] = (0..20).map(|n| task(&format!("t{n}"), false)).collect();
    assert_eq!(
        call(&input).unwrap()["matches"].as_array().unwrap().len(),
        8
    );
}

#[test]
fn a_length_alone_is_for_the_selected_task() {
    let mut input = request("50");
    input["selectedTaskId"] = Value::Null;
    assert_eq!(call(&input).unwrap()["task"], Value::Null);
    input["selectedTaskId"] = json!(id("Deleted"));
    assert_eq!(call(&input).unwrap()["task"], Value::Null);
}

#[test]
fn breaks_take_a_length_on_either_side() {
    for (text, phase, length) in [
        ("break", "short_break", None),
        ("Long break", "long_break", None),
        ("break 10", "short_break", Some(10)),
        ("short break 10m", "short_break", Some(10)),
        ("10 min break", "short_break", Some(10)),
        ("20 long break", "long_break", Some(20)),
    ] {
        let answer = parse(text);
        assert_eq!(answer["action"], "startBreak", "{text}");
        assert_eq!(answer["phase"], phase, "{text}");
        assert_eq!(
            answer["plannedDurationMs"].as_i64(),
            length.map(|minutes: i64| minutes * MINUTE_MS),
            "{text}"
        );
        assert_eq!(answer["task"], Value::Null, "{text}");
        assert_eq!(answer["openEnded"], false, "{text}");
    }
    let mut input = request("break");
    input["nextBreakPhase"] = json!("long_break");
    assert_eq!(call(&input).unwrap()["phase"], "long_break");
    assert_eq!(focus("break the ice"), "new break the ice");
    assert_eq!(focus("10 break 5"), "10 new break 5");
    assert_eq!(focus("flow break"), "flow new break");
    assert_eq!(focus("long"), "new long");
}

#[test]
fn a_plus_adds_to_today_without_starting() {
    let answer = parse("+ milk");
    assert_eq!(answer["action"], "plan");
    assert_eq!(answer["position"], "last");
    assert_eq!(answer["phase"], Value::Null);
    assert_eq!(
        answer["task"],
        json!({"taskId": id("milk"), "title": "milk", "isNew": true})
    );
    assert_eq!(parse("+taxes")["task"]["title"], "Taxes");
    // Adding `tax` must not plan the task that only starts like it.
    assert_eq!(parse("+ tax")["task"]["title"], "tax");
    assert_eq!(parse("+ 50 cent")["task"]["title"], "50 Cent");
    assert_eq!(parse("+ \"pause\"")["task"]["title"], "pause");
    for text in ["+", " +  "] {
        assert_eq!(parse(text)["reason"], "missingTitle", "{text}");
        assert_eq!(parse(text)["action"], "none", "{text}");
    }
}

#[test]
fn controls_answer_only_to_a_timer_they_fit() {
    for (text, action, fits) in [
        ("pause", "pause", ["running"].as_slice()),
        ("Resume", "resume", &["paused"]),
        ("finish", "finish", &["running", "paused"]),
        ("stop", "cancel", &["running", "paused"]),
        ("cancel", "cancel", &["running", "paused"]),
    ] {
        for status in [
            "idle",
            "running",
            "paused",
            "completed",
            "cancelled",
            "superseded",
        ] {
            let mut input = request(text);
            input["timerStatus"] = json!(status);
            let answer = call(&input).unwrap();
            if fits.contains(&status) {
                assert_eq!(answer["action"], action, "{text} {status}");
            } else {
                assert_eq!(answer["action"], "none", "{text} {status}");
                assert_eq!(answer["reason"], "noActiveTimer", "{text} {status}");
            }
        }
    }
    assert_eq!(parse("skip")["action"], "skip");
}

#[test]
fn a_running_timer_is_never_interrupted() {
    for status in ["running", "paused"] {
        let answer = |text: &str| {
            let mut input = request(text);
            input["timerStatus"] = json!(status);
            call(&input).unwrap()
        };
        let queued = answer("flow 50 taxes");
        assert_eq!(queued["action"], "plan");
        assert_eq!(queued["position"], "first");
        assert_eq!(queued["task"]["title"], "Taxes");
        assert_eq!(queued["plannedDurationMs"], Value::Null);
        assert_eq!(queued["openEnded"], false);
        assert_eq!(answer("+ milk")["position"], "last");
        for text in ["50", "flow", "break", "long break 20"] {
            assert_eq!(answer(text)["reason"], "timerActive", "{text}");
        }
    }
}

#[test]
fn text_that_cannot_be_a_title_is_an_answer() {
    for text in ["", "   ", "\n\t"] {
        assert_eq!(parse(text)["reason"], "empty", "{text:?}");
    }
    assert_eq!(parse("\u{200B}")["reason"], "empty");
    assert_eq!(parse("+ \u{200B}")["reason"], "missingTitle");
    assert_eq!(focus("50 \u{200B}"), "50 Taxes");
    assert_eq!(parse(&"é".repeat(256))["action"], "startFocus");
    assert_eq!(parse(&"é".repeat(257))["reason"], "invalidTitle");
    // The parts of é typed separately are the same title.
    assert_eq!(
        parse("Cafe\u{301}")["task"]["taskId"],
        json!(id("Caf\u{E9}"))
    );
}

#[test]
fn malformed_requests_fail() {
    for (path, value) in [
        ("/text", json!(5)),
        ("/tasks", json!({})),
        ("/tasks/0/id", json!("not-an-id")),
        ("/tasks/0/done", json!(null)),
        ("/tasks/0/title", json!(null)),
        ("/selectedTaskId", json!("")),
        ("/nextBreakPhase", json!("focus")),
        ("/timerStatus", json!("stopped")),
    ] {
        let mut input = request("taxes");
        *input.pointer_mut(path).unwrap() = value;
        assert!(call(&input).is_err(), "{path}");
    }
    for field in ["text", "tasks", "selectedTaskId", "nextBreakPhase"] {
        let mut input = request("taxes");
        input.as_object_mut().unwrap().remove(field);
        assert!(call(&input).is_err(), "{field}");
    }
    let mut input = request("taxes");
    input["locale"] = json!("en");
    assert!(call(&input).is_err());
    let mut input = request("taxes");
    input["tasks"][1]["id"] = input["tasks"][0]["id"].clone();
    assert!(call(&input).is_err(), "two tasks with one ID");
}

//! Finished focus drawn as mountains: `history.landscape.v1`.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

const MINUTE_MS: i64 = 60_000;
const DAY: (&str, &str) = ("2026-07-15T00:00:00Z", "2026-07-16T00:00:00Z");

fn row(id: u8, phase: &str, start: &str, end: &str, minutes: i64) -> Value {
    let id = format!("00000000-0000-4000-8000-0000000000{id:02x}");
    json!({"id": id, "timerId": id, "phase": phase, "status": "completed",
        "plannedDurationMs": minutes * MINUTE_MS, "elapsedMs": minutes * MINUTE_MS,
        "startedAt": format!("2026-07-{start}:00Z"), "completedAt": format!("2026-07-{end}:00Z")})
}

/// The row as a timer writes it when it did not complete.
fn ended(mut row: Value, status: &str) -> Value {
    row["status"] = json!(status);
    row["endedAt"] = row["completedAt"].take();
    row
}

fn spans(bounds: &[(&str, &str)]) -> Value {
    let span = |(start, end): &(&str, &str)| json!({"start": start, "end": end});
    bounds.iter().map(span).collect()
}

fn week() -> Vec<(String, String)> {
    let at = |day: u8| format!("2026-07-{day:02}T00:00:00Z");
    (13..20).map(|day| (at(day), at(day + 1))).collect()
}

fn call(spans: &Value, history: &[Value]) -> Result<Value, String> {
    let input = json!({"spans": spans, "history": history});
    dispatch_json("history.landscape.v1", &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

fn day(history: &[Value]) -> Value {
    call(&spans(&[DAY]), history).unwrap()
}

fn days(history: &[Value]) -> Value {
    let week = week();
    let bounds: Vec<_> = week.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    call(&spans(&bounds), history).unwrap()
}

fn numbers(picture: &Value, field: &str) -> Vec<i64> {
    let peaks = picture["peaks"].as_array().unwrap().iter();
    peaks.map(|peak| peak[field].as_i64().unwrap()).collect()
}

fn points(picture: &Value, ridge: &str) -> Vec<(i64, i64)> {
    let points = picture[ridge].as_array().unwrap().iter();
    points
        .map(|point| (point[0].as_i64().unwrap(), point[1].as_i64().unwrap()))
        .collect()
}

fn lowest_between(picture: &Value, left: i64, right: i64) -> i64 {
    let near = points(picture, "near").into_iter();
    let between = near.filter(|(x, _)| (left..=right).contains(x));
    between.map(|(_, y)| y).min().unwrap()
}

#[test]
fn longer_focus_is_a_higher_mountain_at_the_time_it_ran() {
    let picture = day(&[
        row(3, "focus", "15T14:00", "15T15:30", 90),
        row(1, "focus", "15T09:30", "15T09:55", 25),
        row(2, "focus", "15T11:00", "15T11:50", 50),
    ]);
    assert_eq!(picture["schemaVersion"], 1);
    assert_eq!(
        picture["window"],
        json!({"start": "2026-07-15T09:00:00Z", "end": "2026-07-15T17:00:00Z"})
    );
    assert_eq!(numbers(&picture, "x"), [885, 3020, 7187]);
    let heights = numbers(&picture, "y");
    assert!(heights.is_sorted() && heights[2] < 10_000, "{heights:?}");
    assert_eq!(heights[0], 500 + 3846 * 9500 / 10_000);
    let first = &picture["peaks"][0];
    assert_eq!(first["historyId"], "00000000-0000-4000-8000-000000000001");
    assert_eq!(first["startedAt"], "2026-07-15T09:30:00Z");
    assert_eq!(first["endedAt"], "2026-07-15T09:55:00Z");
    assert_eq!(first["elapsedMs"], 25 * MINUTE_MS);
}

#[test]
fn every_peak_and_both_ends_are_points_of_the_near_ridge() {
    let history = [
        row(1, "focus", "15T09:07", "15T09:32", 25),
        row(2, "short_break", "15T09:32", "15T09:37", 5),
        row(4, "focus", "15T09:37", "15T10:53", 76),
    ];
    for picture in [day(&history), days(&history), day(&[])] {
        let near = points(&picture, "near");
        for (x, y) in numbers(&picture, "x")
            .into_iter()
            .zip(numbers(&picture, "y"))
        {
            assert!(near.contains(&(x, y)), "{x} {y}");
        }
        for ridge in [near, points(&picture, "far")] {
            assert_eq!((ridge[0].0, ridge[ridge.len() - 1].0), (0, 10_000));
            assert!(ridge.is_sorted_by(|a, b| a.0 < b.0));
            assert!(ridge.iter().all(|(_, y)| (500..10_000).contains(y)));
        }
    }
}

#[test]
fn a_break_cuts_a_valley_to_the_ground() {
    let first = row(1, "focus", "15T09:00", "15T09:25", 25);
    let second = row(2, "focus", "15T09:30", "15T09:55", 25);
    let pause = row(3, "short_break", "15T09:25", "15T09:30", 5);
    let without = day(&[first.clone(), second.clone()]);
    let with = day(&[first.clone(), pause.clone(), second.clone()]);
    let peaks = numbers(&with, "x");
    assert_eq!(numbers(&without, "x"), peaks);
    assert_eq!(numbers(&without, "y"), numbers(&with, "y"));
    assert!(lowest_between(&without, peaks[0], peaks[1]) > 1_500);
    assert_eq!(lowest_between(&with, peaks[0], peaks[1]), 500);

    let mut unused = ended(pause, "cancelled");
    unused["elapsedMs"] = json!(0);
    assert_eq!(day(&[first, unused, second]), without);
}

#[test]
fn a_day_without_finished_focus_is_flat_and_keeps_its_hours() {
    let cancelled = ended(row(1, "focus", "15T09:00", "15T09:10", 10), "cancelled");
    let other_day = row(2, "focus", "16T00:00", "16T00:25", 25);
    for history in [vec![], vec![cancelled, other_day]] {
        let picture = day(&history);
        assert_eq!(picture["window"], json!({"start": DAY.0, "end": DAY.1}));
        assert_eq!(picture["near"], json!([[0, 500], [10_000, 500]]));
        assert_eq!(picture["far"], json!([[0, 1100], [10_000, 1100]]));
        assert_eq!(picture["peaks"], json!([]));
    }
}

#[test]
fn a_session_over_midnight_belongs_to_the_day_it_ended() {
    let late = row(1, "focus", "14T23:40", "15T00:30", 50);
    let picture = day(std::slice::from_ref(&late));
    assert_eq!(picture["window"]["start"], DAY.0);
    assert_eq!(numbers(&picture, "x"), [15 * 10_000 / (8 * 60)]);
    assert_eq!(numbers(&picture, "elapsedMs"), [50 * MINUTE_MS]);
    assert_eq!(picture["peaks"][0]["startedAt"], "2026-07-14T23:40:00Z");
    assert_eq!(numbers(&days(&[late]), "span"), [2]);
}

#[test]
fn a_row_without_a_usable_start_counts_back_from_its_end() {
    let known = row(1, "focus", "15T09:30", "15T09:55", 25);
    for start in [None, Some("2026-07-15T10:00:00Z")] {
        let mut row = known.clone();
        row["startedAt"] = json!(start);
        let picture = day(&[row]);
        assert_eq!(picture["near"], day(std::slice::from_ref(&known))["near"]);
        assert_eq!(picture["peaks"][0]["startedAt"], Value::Null);
    }
}

#[test]
fn the_window_shows_whole_hours_and_at_least_a_working_day() {
    for (start, end, minutes, from, to) in [
        ("15T09:29", "15T09:54", 25, "15T08", "15T16"),
        ("15T09:30", "15T09:55", 25, "15T09", "15T17"),
        ("15T00:10", "15T00:35", 25, "15T00", "15T08"),
        ("15T23:00", "15T23:59", 59, "15T16", "16T00"),
        ("15T08:00", "15T20:01", 60, "15T07", "15T21"),
    ] {
        let picture = day(&[row(1, "focus", start, end, minutes)]);
        let window = json!({"start": format!("2026-07-{from}:00:00Z"), "end": format!("2026-07-{to}:00:00Z")});
        assert_eq!(picture["window"], window, "{start}");
    }
}

#[test]
fn several_days_show_one_mountain_for_each_day_with_focus() {
    let picture = days(&[
        row(1, "focus", "13T09:00", "13T09:50", 50),
        row(2, "focus", "13T10:00", "13T10:50", 50),
        row(3, "short_break", "14T09:00", "14T09:05", 5),
        row(4, "focus", "16T09:00", "16T10:30", 90),
        row(5, "focus", "16T11:00", "16T11:25", 25),
    ]);
    assert_eq!(
        picture["window"],
        json!({"start": "2026-07-13T00:00:00Z", "end": "2026-07-20T00:00:00Z"})
    );
    assert_eq!(numbers(&picture, "span"), [0, 3]);
    assert_eq!(numbers(&picture, "x"), [714, 5000]);
    assert_eq!(numbers(&picture, "sessions"), [2, 2]);
    assert_eq!(
        numbers(&picture, "elapsedMs"),
        [100 * MINUTE_MS, 115 * MINUTE_MS]
    );
    assert!(numbers(&picture, "y").is_sorted());
    let longest = |peak: usize| picture["peaks"][peak]["longestHistoryId"].clone();
    assert_eq!(longest(0), "00000000-0000-4000-8000-000000000001");
    assert_eq!(longest(1), "00000000-0000-4000-8000-000000000004");
    assert!(points(&picture, "near").contains(&(10_000, 500)));
}

#[test]
fn a_longer_span_compares_the_average_day() {
    let history: Vec<_> = (13..20)
        .map(|day| {
            let at = |hour: &str| format!("{day}T{hour}");
            row(day, "focus", &at("09:00"), &at("10:00"), 60)
        })
        .collect();
    let week = [("2026-07-13T00:00:00Z", "2026-07-20T00:00:00Z")];
    let picture = call(&spans(&week), &history).unwrap();
    assert_eq!(numbers(&picture, "sessions"), [7]);
    assert_eq!(numbers(&picture, "y"), [500 + 2_500 * 9_500 / 10_000]);
    assert_eq!(numbers(&days(&history), "y")[3], numbers(&picture, "y")[0]);
}

#[test]
fn the_order_of_the_rows_does_not_change_the_picture() {
    let mut history = vec![
        row(1, "focus", "15T09:00", "15T09:25", 25),
        row(2, "focus", "15T09:00", "15T09:25", 25),
        row(3, "long_break", "15T09:25", "15T09:40", 15),
        row(4, "focus", "15T09:40", "15T10:05", 25),
    ];
    let expected = (day(&history), days(&history));
    history.reverse();
    assert_eq!((day(&history), days(&history)), expected);
}

#[test]
fn sessions_that_end_in_one_millisecond_keep_their_order() {
    let ending = |id: u8, fraction: &str| {
        let mut row = row(id, "focus", "15T09:00", "15T09:25", 25);
        row["completedAt"] = json!(format!("2026-07-15T09:25:00.{fraction}Z"));
        row
    };
    let picture = day(&[ending(1, "0009"), ending(2, "0001")]);
    let ended: Vec<_> = (0..2)
        .map(|peak| picture["peaks"][peak]["endedAt"].clone())
        .collect();
    assert_eq!(
        ended,
        ["2026-07-15T09:25:00.0001Z", "2026-07-15T09:25:00.0009Z"]
    );
}

#[test]
fn a_cancelled_break_is_drawn_where_it_ended() {
    let focus = [
        row(1, "focus", "15T09:00", "15T09:25", 25),
        row(2, "focus", "15T09:30", "15T09:55", 25),
    ];
    let pause = ended(
        row(3, "short_break", "15T09:25", "15T09:30", 5),
        "cancelled",
    );
    let mut both = pause.clone();
    both["completedAt"] = json!("2026-07-15T12:00:00Z");
    let picture = |pause: Value| day(&[focus[0].clone(), focus[1].clone(), pause]);
    assert_eq!(picture(both), picture(pause));
}

#[test]
fn days_with_a_clock_change_are_days_and_months_are_spans() {
    let short_day = ("2026-03-29T00:00:00Z", "2026-03-29T22:00:00Z");
    let long_day = ("2026-10-25T00:00:00Z", "2026-10-26T02:00:00Z");
    let month = ("2026-10-01T00:00:00Z", "2026-11-01T02:00:00Z");
    for (span, window) in [(short_day, short_day), (long_day, long_day), (month, month)] {
        let picture = call(&spans(&[span]), &[]).unwrap();
        assert_eq!(
            picture["window"],
            json!({"start": window.0, "end": window.1})
        );
    }
}

#[test]
fn spans_outside_the_contract_are_refused() {
    let day = |start: &str, end: &str| spans(&[(start, end)]);
    let at = |hour: i64| {
        chrono::DateTime::from_timestamp(hour * 3600, 0)
            .unwrap()
            .to_rfc3339()
    };
    let many = |count: i64| -> Value {
        let span = |day| json!({"start": at(day * 24), "end": at(day * 24 + 24)});
        (0..count).map(span).collect()
    };
    assert!(call(&many(62), &[]).is_ok());
    for refused in [
        json!([]),
        many(63),
        day("2026-07-15T00:00:00Z", "2026-07-15T21:59:59Z"),
        day("2026-07-01T00:00:00Z", "2026-08-01T02:00:01Z"),
        day("2026-07-16T00:00:00Z", "2026-07-15T00:00:00Z"),
        spans(&[DAY, DAY]),
        spans(&[DAY, ("2026-07-15T23:00:00Z", "2026-07-16T23:00:00Z")]),
    ] {
        let error = call(&refused, &[]).unwrap_err();
        assert!(error.contains("invalid landscape spans"), "{error}");
    }
    assert!(call(&day("today", "2026-07-16T00:00:00Z"), &[]).is_err());
}

#[test]
fn unknown_fields_and_invalid_history_are_refused() {
    let mut unplanned = row(1, "focus", "15T09:00", "15T09:25", 25);
    unplanned["plannedDurationMs"] = json!(0);
    let error = call(&spans(&[DAY]), &[unplanned]).unwrap_err();
    assert!(error.contains("invalid timer history"), "{error}");
    let refused = |input: Value| dispatch_json("history.landscape.v1", &input.to_string()).is_err();
    let span = json!({"start": DAY.0, "end": DAY.1});
    assert!(refused(json!({"spans": [span]})));
    assert!(refused(
        json!({"spans": [span], "history": [], "now": DAY.0})
    ));
    assert!(refused(
        json!({"spans": [{"start": DAY.0, "end": DAY.1, "day": 1}], "history": []})
    ));
    assert!(refused(json!([])));
}

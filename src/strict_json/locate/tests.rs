//! Decision rules of `operation_error` with scripted operations, for cases
//! that the fixture operations do not separate: a rerun that answers
//! differently, a change that only one of the two fills moves, one fault in
//! two array elements, a decoy that answers the opposite fault (also under a
//! root label), an invalid field identifier, a shape-validator answer at the
//! field's own path, a wrapper that is not a recovery wrapper, and text
//! positions in an answer.
use serde::de::{Error as _, Unexpected};
use serde_json::{Value, json};

use super::{answer_text, operation_error};
use crate::CoreError;

const MISSING_X: &str = "invalid shared-core JSON: missing field `x`";

fn missing_x() -> CoreError {
    CoreError::Json(serde_json::Error::missing_field("x"))
}

fn answer(input: &Value, retry: &dyn Fn(&Value) -> Option<String>) -> String {
    answer_for(input, missing_x(), retry)
}

fn answer_for(input: &Value, error: CoreError, retry: &dyn Fn(&Value) -> Option<String>) -> String {
    operation_error(&input.to_string(), error, retry).to_string()
}

fn has_x(object: &Value) -> bool {
    object.get("x").is_some()
}

#[test]
fn a_fault_the_rerun_does_not_reproduce_keeps_serde_text() {
    // The operation answers another error for the unchanged input, and
    // succeeds once `a.x` exists.
    let retry = |value: &Value| (!has_x(&value["a"])).then(|| "another answer".to_owned());
    assert_eq!(answer(&json!({"a": {}}), &retry), MISSING_X);
}

#[test]
fn the_reproduced_fault_is_named_by_its_path() {
    let retry = |value: &Value| (!has_x(&value["a"])).then(|| MISSING_X.to_owned());
    assert_eq!(
        answer(&json!({"a": {}}), &retry),
        "invalid shared-core input: missing required JSON field a.x"
    );
}

#[test]
fn a_candidate_that_still_fails_with_an_empty_string_does_not_own_the_field() {
    // A null `a.x` succeeds, but a string `a.x` answers the original fault,
    // so the field is not decoded from `a`.
    let retry = |value: &Value| match value["a"].get("x") {
        Some(Value::Null) => None,
        _ => Some(MISSING_X.to_owned()),
    };
    assert_eq!(answer(&json!({"a": {}}), &retry), MISSING_X);
}

#[test]
fn array_elements_missing_the_same_field_are_changed_together() {
    // The fault stays until every element holds `x`.
    let retry = |value: &Value| {
        let items = value["items"].as_array().unwrap();
        (!items.iter().all(has_x)).then(|| MISSING_X.to_owned())
    };
    assert_eq!(
        answer(&json!({"items": [{}, {}]}), &retry),
        "invalid shared-core input: missing required JSON field items[].x"
    );
}

#[test]
fn a_decoy_that_answers_the_opposite_fault_does_not_own_the_field() {
    // Adding `a.x` answers "unknown field `x`"; adding `b.x` answers a new
    // error, so `b` is the only candidate left.
    let retry = |value: &Value| {
        let text = if has_x(&value["a"]) {
            "invalid shared-core JSON: unknown field `x`, expected `y`"
        } else if has_x(&value["b"]) {
            "invalid shared-core input: another answer"
        } else {
            MISSING_X
        };
        Some(text.to_owned())
    };
    assert_eq!(
        answer(&json!({"a": {}, "b": {}}), &retry),
        "invalid shared-core input: missing required JSON field b.x"
    );
}

#[test]
fn a_shape_answer_at_the_field_path_names_the_owner() {
    // Adding `a.x` answers the shape validator's error for `a.x`; adding
    // `b.x` answers a new error, which only wins when nothing names the field.
    let retry = |value: &Value| {
        let text = if has_x(&value["a"]) {
            "invalid shared-core input: a.x must be a JSON string"
        } else if has_x(&value["b"]) {
            "invalid shared-core input: another answer"
        } else {
            MISSING_X
        };
        Some(text.to_owned())
    };
    assert_eq!(
        answer(&json!({"a": {}, "b": {}}), &retry),
        "invalid shared-core input: missing required JSON field a.x"
    );
}

fn invalid_identifier() -> CoreError {
    CoreError::Json(serde_json::Error::invalid_value(
        Unexpected::Str("k"),
        &"a field name",
    ))
}

#[test]
fn an_invalid_identifier_is_named_only_when_removing_it_succeeds() {
    let input = json!({"a": {"k": 1}});
    let original = invalid_identifier().to_string();
    // Removing `a.k` answers a new error: the same text also reports a bad
    // string value, so the key is not named.
    let other = |value: &Value| match value["a"].get("k") {
        Some(_) => Some(original.clone()),
        None => Some("invalid shared-core input: another answer".to_owned()),
    };
    assert_eq!(answer_for(&input, invalid_identifier(), &other), original);
    let succeeds = |value: &Value| value["a"].get("k").map(|_| original.clone());
    assert_eq!(
        answer_for(&input, invalid_identifier(), &succeeds),
        "invalid shared-core input: unknown JSON field a.k"
    );
}

#[test]
fn a_decoy_that_answers_the_opposite_fault_under_a_root_label_does_not_own_the_field() {
    // Adding `a.x` answers the shape validator's unknown field with the input
    // root named `plan.`; adding `b.x` answers a new error.
    let retry = |value: &Value| {
        let text = if has_x(&value["a"]) {
            "invalid shared-core input: unknown JSON field plan.a.x"
        } else if has_x(&value["b"]) {
            "invalid shared-core input: another answer"
        } else {
            MISSING_X
        };
        Some(text.to_owned())
    };
    assert_eq!(
        answer(&json!({"a": {}, "b": {}, "x": 0}), &retry),
        "invalid shared-core input: missing required JSON field b.x"
    );
}

#[test]
fn only_a_recovery_wrapper_around_serde_text_is_shaped() {
    let input = json!({"a": {}});
    let wrapped = |wrapper: &str| CoreError::InvalidInput(format!("{wrapper}{MISSING_X}"));
    let retry = |wrapper: &'static str| {
        move |value: &Value| (!has_x(&value["a"])).then(|| wrapped(wrapper).to_string())
    };
    let plain = "plan rejected: ";
    assert_eq!(
        answer_for(&input, wrapped(plain), &retry(plain)),
        wrapped(plain).to_string()
    );
    let recovery = "projection requires recovery: ";
    assert_eq!(
        answer_for(&input, wrapped(recovery), &retry(recovery)),
        "invalid shared-core input: projection requires recovery: invalid shared-core input: \
         missing required JSON field a.x"
    );
}

#[test]
fn only_a_numeric_text_position_is_cut_from_an_answer() {
    let text = |message: &str| answer_text(&CoreError::InvalidInput(message.to_owned()));
    assert_eq!(
        text("bad at line 3 column 14"),
        "invalid shared-core input: bad"
    );
    for kept in [
        "bad at line x column 14",
        "bad at line 3 column y",
        "bad at line  column 14",
        "bad at line 3 column ",
        "bad at line 3",
    ] {
        assert_eq!(text(kept), format!("invalid shared-core input: {kept}"));
    }
}

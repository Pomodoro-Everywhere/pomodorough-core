//! What `operation_error` decides before it parses the input, with counting
//! scripted operations: a fault Serde reports at a root key keeps Serde's
//! text without a run, while a nested key, a position on another key, a root
//! key quoted again below the root, a recovery wrapper and a missing
//! field are still located; a fault that only the root can hold keeps
//! Serde's text after the parse, without a run; an input past
//! `memory::LOCATED_INPUT_LIMIT` keeps Serde's text without a run, and one
//! that passes only the byte-weight bound is still located.
use std::cell::Cell;

use serde::Deserialize;
use serde_json::Value;

use super::{Fault, answer_text, memory, operation_error, scan, split_fault, worth_parsing};
use crate::CoreError;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Inner {
    b: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Root {
    title: String,
    a: Option<Inner>,
}

/// Serde's own error, with its text position, for decoding `input`.
fn decoded(input: &str) -> CoreError {
    CoreError::Json(serde_json::from_str::<Root>(input).unwrap_err())
}

/// Answers `fault` until the object at `owner` (`""` for the root) no
/// longer holds `zz`, counting runs.
fn holds_zz<'a>(
    owner: &'a str,
    fault: &'a str,
    runs: &'a Cell<usize>,
) -> impl Fn(&Value) -> Option<String> + 'a {
    move |value| {
        runs.set(runs.get() + 1);
        let object = if owner.is_empty() {
            value
        } else {
            &value[owner]
        };
        object.get("zz").map(|_| fault.to_owned())
    }
}

const UNKNOWN_ZZ: &str = "invalid shared-core JSON: unknown field `zz`, expected `title` or `a`";
const UNKNOWN_ZZ_IN_A: &str = "invalid shared-core JSON: unknown field `zz`, expected `b`";

#[test]
fn a_fault_serde_reports_at_a_root_key_keeps_its_text_without_a_run() {
    for input in [
        r#"{"title":"x","zz":[1,2]}"#,
        "{\"title\":\"x\",\n \"zz\" : {\"yy\":1}}",
        // Only the quoted key counts as a copy, not text that contains it.
        r#"{"title":"zzz","zz":[1]}"#,
    ] {
        let error = decoded(input);
        let text = error.to_string();
        assert!(text.starts_with(UNKNOWN_ZZ), "{text}");
        let runs = Cell::new(0);
        let answer = operation_error(input, error, &holds_zz("", UNKNOWN_ZZ, &runs));
        assert_eq!(answer.to_string(), text);
        assert_eq!(runs.get(), 0);
    }
}

#[test]
fn a_root_key_named_only_inside_other_text_skips_the_parse() {
    // The walk would keep Serde's text too, so only the skipped parse shows
    // that text containing the key unquoted is not a copy of it.
    let input = r#"{"title":"zzz","zz":[1]}"#;
    let error = decoded(input);
    let original = answer_text(&error);
    let (wrapper, serde) = split_fault(&original).unwrap();
    let fault = Fault::parse(serde).unwrap();
    assert!(!worth_parsing(input, &error, wrapper, &fault, serde));
    let nested = r#"{"title":"x","zz":[1],"a":{"zz":1}}"#;
    assert!(worth_parsing(
        nested,
        &decoded(nested),
        wrapper,
        &fault,
        serde
    ));
}

#[test]
fn a_fault_only_the_root_can_hold_keeps_its_text_without_a_run() {
    // Decoded from a `Value`, Serde's text has no position to skip the
    // parse by, as for operations that decode their input in stages.
    for (input, fault) in [
        (r#"{"zz":1,"title":"x"}"#, UNKNOWN_ZZ),
        ("{}", "invalid shared-core JSON: missing field `title`"),
    ] {
        let parsed: Value = serde_json::from_str(input).unwrap();
        let error = CoreError::Json(serde_json::from_value::<Root>(parsed).unwrap_err());
        let text = error.to_string();
        assert_eq!(text, fault);
        let runs = Cell::new(0);
        let answer = operation_error(input, error, &holds_zz("", fault, &runs));
        assert_eq!(answer.to_string(), text);
        assert_eq!(runs.get(), 0);
    }
}

#[test]
fn a_nested_key_at_serde_position_is_located() {
    let input = r#"{"title":"x","a":{"zz":1}}"#;
    let runs = Cell::new(0);
    let answer = operation_error(
        input,
        decoded(input),
        &holds_zz("a", UNKNOWN_ZZ_IN_A, &runs),
    );
    assert_eq!(
        answer.to_string(),
        "invalid shared-core input: unknown JSON field a.zz"
    );
    assert_eq!(runs.get(), 2);
}

#[test]
fn a_position_on_a_root_key_the_fault_does_not_name_is_located() {
    // Serde decoded other text, whose position lands on the root key `yy`.
    let error = decoded(r#"{"zz":1}"#);
    assert!(error.to_string().ends_with(" at line 1 column 5"));
    let input = r#"{"yy":1,"a":{"zz":1}}"#;
    assert_eq!(scan::root_key_before(input, 1, 5).as_deref(), Some("yy"));
    let runs = Cell::new(0);
    let answer = operation_error(input, error, &holds_zz("a", UNKNOWN_ZZ, &runs));
    assert_eq!(
        answer.to_string(),
        "invalid shared-core input: unknown JSON field a.zz"
    );
    assert_eq!(runs.get(), 2);
}

#[test]
fn a_root_key_quoted_again_below_the_root_is_located() {
    // Serde decoded a substring, whose first key lines up with the root's
    // first key `zz`; the nested `a.zz` is the one it reported (R55-C13 L2).
    let error = decoded(r#"{"zz":1}"#);
    let input = r#"{"zz":1,"a":{"zz":1}}"#;
    assert_eq!(scan::root_key_before(input, 1, 5).as_deref(), Some("zz"));
    let runs = Cell::new(0);
    let answer = operation_error(input, error, &holds_zz("a", UNKNOWN_ZZ, &runs));
    assert_eq!(
        answer.to_string(),
        "invalid shared-core input: unknown JSON field a.zz"
    );
    assert_eq!(runs.get(), 3);
}

#[test]
fn a_root_key_written_with_escapes_below_the_root_is_located() {
    // The nested copy decodes to `zz` though its text differs, so the root
    // key is not the only one the fault can name (R55-C13 r4 verification,
    // L1).
    let error = decoded(r#"{"zz":1}"#);
    let input = r#"{"zz":1,"a":{"z\u007a":1}}"#;
    assert_eq!(scan::root_key_before(input, 1, 5).as_deref(), Some("zz"));
    let runs = Cell::new(0);
    let answer = operation_error(input, error, &holds_zz("a", UNKNOWN_ZZ, &runs));
    assert_eq!(
        answer.to_string(),
        "invalid shared-core input: unknown JSON field a.zz"
    );
    assert_eq!(runs.get(), 3);
}

#[test]
fn a_root_key_named_again_only_as_a_value_keeps_its_text_after_the_walk() {
    // Any other quoted copy, here a string value, costs a parse; the walk
    // then finds only the root holding `zz` and keeps Serde's text.
    let input = r#"{"title":"zz","zz":1}"#;
    let error = decoded(input);
    let text = error.to_string();
    assert!(text.starts_with(UNKNOWN_ZZ), "{text}");
    let runs = Cell::new(0);
    let answer = operation_error(input, error, &holds_zz("", UNKNOWN_ZZ, &runs));
    assert_eq!(answer.to_string(), text);
    assert_eq!(runs.get(), 0);
}

#[test]
fn a_recovery_wrapper_runs_even_at_a_root_key_position() {
    // A wrapped answer came from a decode of other text, so its position
    // says nothing about this input. `a` holds `zz` too, so the root is not
    // the only candidate.
    let input = r#"{"title":"x","zz":1,"a":{"zz":1}}"#;
    let wrapped = |serde: CoreError| {
        CoreError::InvalidInput(format!("bootstrap workspace requires recovery: {serde}"))
    };
    let error = wrapped(decoded(input));
    let text = error.to_string();
    let fault =
        format!("invalid shared-core input: bootstrap workspace requires recovery: {UNKNOWN_ZZ}");
    let runs = Cell::new(0);
    let answer = operation_error(input, error, &holds_zz("", &fault, &runs));
    assert_eq!(answer.to_string(), text);
    // The reproducing rerun, the root's removal, which owns the fault, and
    // the removal of `a.zz`, which does not.
    assert_eq!(runs.get(), 3);
}

#[test]
fn a_missing_field_at_the_root_end_still_runs() {
    // Serde reports a missing field past the closing brace of what it read,
    // which says nothing about the object that lacks the field.
    let input = r#"{"a":{"b":1}}"#;
    let error = decoded(input);
    assert!(error.to_string().ends_with(" at line 1 column 13"));
    let runs = Cell::new(0);
    let retry = |value: &Value| {
        runs.set(runs.get() + 1);
        value
            .get("title")
            .is_none()
            .then(|| "invalid shared-core JSON: missing field `title`".to_owned())
    };
    let text = error.to_string();
    assert_eq!(operation_error(input, error, &retry).to_string(), text);
    // The reproducing rerun, `a.title`'s null fill, and the root's null fill
    // with its two confirmations: the root owns the field.
    assert_eq!(runs.get(), 5);
}

/// `{"pad":[pad,...],"a":{"zz":1}}` with `count` padding values that cannot
/// hold the fault.
fn padded(pad: &str, count: usize) -> String {
    format!(
        r#"{{"pad":[{}],"a":{{"zz":1}}}}"#,
        vec![pad; count].join(",")
    )
}

#[test]
fn an_input_past_the_length_limit_keeps_serde_text_without_a_run() {
    let error = || CoreError::Json(serde::de::Error::unknown_field("zz", &["b"]));
    let limit = memory::LOCATED_INPUT_LIMIT;
    // One-key objects of 416 bytes each, seven text bytes apiece: dense,
    // yet within the peak budget up to the limit.
    let base = padded(r#"{"":0}"#, 1).len();
    let count = 1 + (limit - base) / 7;
    let at = padded(r#"{"":0}"#, count);
    assert!(at.len() <= limit && at.len() + 7 > limit);
    let runs = Cell::new(0);
    let answer = operation_error(&at, error(), &holds_zz("a", UNKNOWN_ZZ_IN_A, &runs));
    assert_eq!(
        answer.to_string(),
        "invalid shared-core input: unknown JSON field a.zz"
    );
    assert_eq!(runs.get(), 2);
    let over = padded(r#"{"":0}"#, count + 1);
    runs.set(0);
    let answer = operation_error(&over, error(), &holds_zz("a", UNKNOWN_ZZ_IN_A, &runs));
    assert_eq!(answer.to_string(), UNKNOWN_ZZ_IN_A);
    assert_eq!(runs.get(), 0);
}

#[test]
fn an_input_past_only_the_byte_bound_is_still_located() {
    // Colons inside a string cost one byte once parsed, but the bound
    // charges each as an object member's share.
    let input = format!(r#"{{"pad":"{}","a":{{"zz":1}}}}"#, ":".repeat(90_000));
    let bound = scan::value_bytes_bound(&input);
    assert!(21 * bound > memory::LOCATED_PEAK_BUDGET);
    assert!(scan::value_bytes(&input, usize::MAX) < 100_000);
    let error = CoreError::Json(serde::de::Error::unknown_field("zz", &["b"]));
    let runs = Cell::new(0);
    let answer = operation_error(&input, error, &holds_zz("a", UNKNOWN_ZZ_IN_A, &runs));
    assert_eq!(
        answer.to_string(),
        "invalid shared-core input: unknown JSON field a.zz"
    );
    assert_eq!(runs.get(), 2);
}

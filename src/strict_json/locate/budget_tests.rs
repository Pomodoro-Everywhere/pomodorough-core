//! Cost bounds of `operation_error` with counting scripted operations: the
//! candidate limit stops the walk before any rerun, the input length limit,
//! the byte budget (rerun text, changed objects and rendered paths) and the
//! located-peak budget keep Serde's text before any rerun, and each candidate costs only the
//! runs that can still decide the owner. No test reads a clock.
use std::cell::RefCell;

use serde::de::Error as _;
use serde_json::{Map, Value, json};

use super::candidates::{Bounds, Stop, find};
use super::{
    CANDIDATE_LIMIT, Cost, FILLED_OBJECT_BYTES, Fault, LOCATE_BUDGET, REMOVED_OBJECT_BYTES,
    WALK_BOUNDS, memory, operation_error, text_len, within_budget,
};
use crate::CoreError;

const MISSING_X: &str = "invalid shared-core JSON: missing field `x`";
const UNKNOWN_X: &str = "invalid shared-core JSON: unknown field `x`, expected `y`";

fn missing_x() -> CoreError {
    CoreError::Json(serde_json::Error::missing_field("x"))
}

fn unknown_x() -> CoreError {
    CoreError::Json(serde_json::Error::unknown_field("x", &["y"]))
}

/// Every input the operation was run on, in order.
#[derive(Default)]
struct Runs(RefCell<Vec<Value>>);

impl Runs {
    fn record(&self, value: &Value) {
        self.0.borrow_mut().push(value.clone());
    }

    fn count(&self) -> usize {
        self.0.borrow().len()
    }

    fn inputs(&self) -> Vec<Value> {
        self.0.borrow().clone()
    }
}

/// `{"k00": object, "k01": object, ...}` with `count` keys.
fn keyed(count: usize, object: &Value) -> Value {
    let keys = (0..count).map(|index| (format!("k{index:02}"), object.clone()));
    Value::Object(keys.collect::<Map<_, _>>())
}

/// `keyed(count, {})` whose root holds `x`, so that a missing `x` has exactly
/// `count` candidate paths (the root lacking `x` would be one more).
fn missing_below_root(count: usize) -> Value {
    let mut input = keyed(count, &json!({}));
    input["x"] = json!(0);
    input
}

/// Fails with `fault` until the object at `owner` holds `x` (missing) or no
/// longer holds it (unknown).
fn owned_by<'a>(
    owner: &'a str,
    fault: &'a str,
    runs: &'a Runs,
) -> impl Fn(&Value) -> Option<String> + 'a {
    move |value| {
        runs.record(value);
        let holds = value[owner].get("x").is_some();
        let fixed = if fault == MISSING_X { holds } else { !holds };
        (!fixed).then(|| fault.to_owned())
    }
}

/// The candidate paths of a missing `x` in `input` within `bounds`.
fn missing_paths(input: &Value, bounds: &Bounds) -> Result<Vec<String>, Stop> {
    let fault = Fault::Missing("x");
    let found = find(input, &fault, "missing field `x`", bounds)?;
    Ok(found
        .list
        .into_iter()
        .map(|candidate| candidate.path)
        .collect())
}

#[test]
fn the_walk_stops_at_the_first_path_past_the_limit() {
    let input = json!({"a": {}, "b": {}, "c": {}, "x": 0});
    let bounds = |paths| Bounds {
        paths,
        rendered: LOCATE_BUDGET,
    };
    assert_eq!(missing_paths(&input, &bounds(2)), Err(Stop::PastLimit));
    assert_eq!(
        missing_paths(&input, &bounds(3)),
        Ok(vec!["a.x".to_owned(), "b.x".to_owned(), "c.x".to_owned()])
    );
}

#[test]
fn candidate_paths_stop_one_path_past_the_limit() {
    let limit = missing_paths(&missing_below_root(CANDIDATE_LIMIT), &WALK_BOUNDS);
    assert_eq!(limit.map(|paths| paths.len()), Ok(CANDIDATE_LIMIT));
    let past = missing_paths(&missing_below_root(CANDIDATE_LIMIT + 1), &WALK_BOUNDS);
    assert_eq!(past, Err(Stop::PastLimit));
    // Array elements share one path, so they never reach the limit: the
    // paths are `items[].x` and the root's `x`.
    let items = json!({"items": vec![json!({}); 5000]});
    assert_eq!(
        missing_paths(&items, &WALK_BOUNDS).map(|paths| paths.len()),
        Ok(2)
    );
}

#[test]
fn rendered_bytes_stop_the_walk_before_the_path_limit() {
    // Each new path renders as `kNN.x`: five bytes.
    let input = missing_below_root(3);
    let bounds = |rendered| Bounds {
        paths: CANDIDATE_LIMIT,
        rendered,
    };
    assert_eq!(
        missing_paths(&input, &bounds(15)).map(|paths| paths.len()),
        Ok(3)
    );
    assert_eq!(missing_paths(&input, &bounds(14)), Err(Stop::OverBudget));
}

/// Sixty-three paths `k00.x` to `k62.x` followed by `last`, whose first
/// object adds the 64th path and whose later object repeats it.
fn limit_then_repeat(last: &[(&str, Value)]) -> Value {
    let mut input = missing_below_root(CANDIDATE_LIMIT - 1);
    for (key, value) in last {
        input[*key] = value.clone();
    }
    input
}

#[test]
fn a_repeat_path_after_the_limit_joins_its_candidate() {
    // The second element of `k63` repeats `k63[].x` at the same node; the
    // dotted key `k63.a` repeats `k63.a.x` from another node.
    let inputs = [
        limit_then_repeat(&[("k63", json!([{}, {}]))]),
        limit_then_repeat(&[("k63", json!({"a": {}, "x": 0})), ("k63.a", json!({}))]),
    ];
    for (input, last) in inputs.iter().zip(["k63[].x", "k63.a.x"]) {
        let paths = missing_paths(input, &WALK_BOUNDS).unwrap();
        assert_eq!(paths.len(), CANDIDATE_LIMIT);
        assert_eq!(paths[CANDIDATE_LIMIT - 1], last);
        let runs = Runs::default();
        let retry = owned_by("k17", MISSING_X, &runs);
        assert_eq!(
            operation_error(&input.to_string(), missing_x(), &retry).to_string(),
            "invalid shared-core input: missing required JSON field k17.x"
        );
        assert_eq!(runs.count(), 1 + CANDIDATE_LIMIT + 2);
    }
}

#[test]
fn thousands_of_candidate_paths_keep_serde_text_without_a_rerun() {
    let runs = Runs::default();
    let input = missing_below_root(5000).to_string();
    let error = operation_error(&input, missing_x(), &owned_by("k17", MISSING_X, &runs));
    assert_eq!(error.to_string(), MISSING_X);
    assert_eq!(runs.count(), 0);
}

#[test]
fn exactly_the_candidate_limit_is_shaped_and_one_more_is_not() {
    let runs = Runs::default();
    let retry = owned_by("k17", MISSING_X, &runs);
    assert_eq!(CANDIDATE_LIMIT, 64);
    let limit = missing_below_root(64).to_string();
    assert_eq!(
        operation_error(&limit, missing_x(), &retry).to_string(),
        "invalid shared-core input: missing required JSON field k17.x"
    );
    // The reproducing rerun, 64 null fills, and the owner's two confirmations.
    assert_eq!(runs.count(), 1 + CANDIDATE_LIMIT + 2);
    let past = missing_below_root(CANDIDATE_LIMIT + 1).to_string();
    assert_eq!(
        operation_error(&past, missing_x(), &retry).to_string(),
        MISSING_X
    );
    assert_eq!(runs.count(), 1 + CANDIDATE_LIMIT + 2);
}

/// `input` followed by spaces up to `bytes` bytes. Spaces count only in
/// the check before parsing; the rerun text has none.
fn padded(input: &Value, bytes: usize) -> String {
    let mut text = input.to_string();
    let padding = bytes - text.len();
    text.extend(std::iter::repeat_n(' ', padding));
    text
}

/// `input` with a root `pad` string that makes its JSON text `bytes` long.
fn sized(input: &Value, bytes: usize) -> String {
    let mut input = input.clone();
    input["pad"] = json!("");
    let padding = bytes - input.to_string().len();
    input["pad"] = Value::String("p".repeat(padding));
    let text = input.to_string();
    assert_eq!(text.len(), bytes);
    text
}

/// The longest rerun text that `runs` runs may take next to `fixed` bytes
/// of changed objects and rendered paths.
fn text_budget(runs: usize, fixed: usize) -> usize {
    (LOCATE_BUDGET - fixed) / runs
}

/// The bytes the changes and rendered paths of a missing `x` with `paths`
/// candidate paths `kNN.x` allocate: three fills per path.
fn missing_fixed(paths: usize) -> usize {
    paths * (3 * (FILLED_OBJECT_BYTES + 1) + "k00.x".len())
}

#[test]
fn a_missing_field_is_located_only_within_the_byte_budget() {
    // Forty candidate paths plan 1 + 3 * 40 = 121 runs, whose rerun text
    // alone reaches the budget below the input length limit.
    let input = missing_below_root(40);
    let longest = text_budget(121, missing_fixed(40));
    assert!(longest < memory::LOCATED_INPUT_LIMIT);
    let under = sized(&input, longest);
    let runs = Runs::default();
    let retry = owned_by("k01", MISSING_X, &runs);
    assert_eq!(
        operation_error(&under, missing_x(), &retry).to_string(),
        "invalid shared-core input: missing required JSON field k01.x"
    );
    assert!(runs.count() > 0);
    let over = sized(&input, longest + 1);
    let runs = Runs::default();
    let retry = owned_by("k01", MISSING_X, &runs);
    assert_eq!(
        operation_error(&over, missing_x(), &retry).to_string(),
        MISSING_X
    );
    assert_eq!(runs.count(), 0);
}

#[test]
fn a_cost_of_exactly_the_budget_is_located() {
    // Forty-five candidate paths plan 136 runs; their fills and rendered
    // paths leave a remainder divisible by 136, so the rerun text fills the
    // budget to the byte.
    let fixed = missing_fixed(45);
    let text = sized(&missing_below_root(45), (LOCATE_BUDGET - fixed) / 136);
    assert_eq!(136 * text.len() + fixed, LOCATE_BUDGET);
    let runs = Runs::default();
    let retry = owned_by("k30", MISSING_X, &runs);
    assert_eq!(
        operation_error(&text, missing_x(), &retry).to_string(),
        "invalid shared-core input: missing required JSON field k30.x"
    );
    assert!(runs.count() > 0);
}

#[test]
fn an_unknown_field_is_located_up_to_the_input_length_limit() {
    // Thirty-one candidate paths plan 32 runs, which the byte budget allows
    // at the limit: the limit decides, before the parse.
    let input = keyed(31, &json!({"x": 1}));
    let limit = memory::LOCATED_INPUT_LIMIT;
    assert!(32 * limit + 31 * (REMOVED_OBJECT_BYTES + 5) < LOCATE_BUDGET);
    let runs = Runs::default();
    let retry = owned_by("k05", UNKNOWN_X, &runs);
    assert_eq!(
        operation_error(&sized(&input, limit), unknown_x(), &retry).to_string(),
        "invalid shared-core input: unknown JSON field k05.x"
    );
    assert_eq!(runs.count(), 32);
    let over = sized(&input, limit + 1);
    assert_eq!(
        operation_error(&over, unknown_x(), &retry).to_string(),
        UNKNOWN_X
    );
    assert_eq!(runs.count(), 32);
}

#[test]
fn one_candidate_path_is_located_up_to_the_input_length_limit() {
    // Whitespace counts: the limit is on the input, not its rerun text.
    let input = json!({"a": {}, "x": 0});
    let runs = Runs::default();
    let retry = owned_by("a", MISSING_X, &runs);
    let at = padded(&input, memory::LOCATED_INPUT_LIMIT);
    assert_eq!(
        operation_error(&at, missing_x(), &retry).to_string(),
        "invalid shared-core input: missing required JSON field a.x"
    );
    assert_eq!(runs.count(), 4);
    let over = padded(&input, memory::LOCATED_INPUT_LIMIT + 1);
    assert_eq!(
        operation_error(&over, missing_x(), &retry).to_string(),
        MISSING_X
    );
    assert_eq!(runs.count(), 4);
}

#[test]
fn the_densest_input_at_the_length_limit_fits_the_peak_budget() {
    // Objects nested under `""` cost a B-tree leaf per five bytes of text,
    // the densest shape measured (R55-C13 rework 5 self-search). Charged by
    // shape at the limit, it still fits: the limit, not the peak, binds.
    let chain = format!("{}{{}}{}", "{\"\":".repeat(120), "}".repeat(120));
    let count = (memory::LOCATED_INPUT_LIMIT - 1) / (chain.len() + 1);
    let text = format!("[{}]", vec![chain; count].join(","));
    let value: Value = serde_json::from_str(&text).unwrap();
    assert!(text.len() > memory::LOCATED_INPUT_LIMIT - 1000);
    assert!(memory::parse_fits(&text));
    let fixed = REMOVED_OBJECT_BYTES + "[].x".len();
    assert!(memory::rerun_fits(&text, fixed, value.to_string().len()));
}

#[test]
fn a_rerun_text_longer_than_the_input_is_charged_after_the_parse() {
    // `1e15` reserializes as `1000000000000000.0`, so the rerun text is
    // over three times the input, and still fits at the limit.
    let numbers = vec!["1e15"; 19_000].join(",");
    let text = format!(r#"{{"ab":{{"x":1}},"pad":[{numbers}]}}"#);
    assert!(text.len() <= memory::LOCATED_INPUT_LIMIT);
    let rerun = serde_json::from_str::<Value>(&text)
        .unwrap()
        .to_string()
        .len();
    assert!(rerun > 3 * text.len());
    assert!(memory::parse_fits(&text));
    let fixed = REMOVED_OBJECT_BYTES + "ab.x".len();
    assert!(memory::rerun_fits(&text, fixed, rerun));
    let runs = Runs::default();
    let retry = owned_by("ab", UNKNOWN_X, &runs);
    assert_eq!(
        operation_error(&text, unknown_x(), &retry).to_string(),
        "invalid shared-core input: unknown JSON field ab.x"
    );
    assert_eq!(runs.count(), 2);
}

/// `{"x": 0, "items": [{}, ...], "pad": pad}` with `items` empty objects:
/// `items[].x` is the only candidate path, and every change fills all
/// `items` objects.
fn crowded(items: usize, pad: Value) -> Value {
    json!({"x": 0, "items": vec![json!({}); items], "pad": pad})
}

/// `{"x": {"x": ... {"x": null}}}` nested `depth` deep. Every object holds
/// `x`, so a pad of these adds value bytes but no candidate path.
fn holding_x(depth: usize) -> Value {
    (0..depth).fold(json!({"x": null}), |inner, _| json!({ "x": inner }))
}

/// Chains of `holding_x(100)` that fill all but about 8 KB of the input
/// length limit, the room 2500 empty `items` take.
fn dense_pad() -> Value {
    let chain = holding_x(100);
    let chains = (memory::LOCATED_INPUT_LIMIT - 8000) / (chain.to_string().len() + 1);
    json!(vec![chain; chains])
}

/// Fails with a missing `x` until every object in `items` holds `x`.
fn items_own_x(runs: &Runs) -> impl Fn(&Value) -> Option<String> + '_ {
    move |value| {
        runs.record(value);
        let items = value["items"].as_array()?;
        let fixed = items.iter().all(|item| item.get("x").is_some());
        (!fixed).then(|| MISSING_X.to_owned())
    }
}

/// The cost `shaped` charges after the parse, and whether it fits.
fn charged_after_parse(text: &str) -> (Cost, bool) {
    let value: Value = serde_json::from_str(text).unwrap();
    let fault = Fault::Missing("x");
    let found = find(&value, &fault, "missing field `x`", &WALK_BOUNDS).unwrap();
    assert_eq!(found.list.len(), 1);
    let cost = within_budget(&fault, &found, || text_len(&value)).unwrap();
    let fits = memory::rerun_fits(text, cost.fixed, cost.text);
    (cost, fits)
}

#[test]
fn many_filled_objects_next_to_a_dense_value_keep_serde_text_after_the_parse() {
    // R55-C13 rework 5 verification, L1: 2500 filled objects charge about
    // 4.8 MB of changes, which the check before the parse cannot see. Next
    // to a dense pad that holds the field everywhere, the shape charge,
    // 20 times value plus changes, exceeds the budget only after the parse
    // (about 139 MB before it, 240 MB after).
    let text = crowded(2500, dense_pad()).to_string();
    assert!(text.len() > memory::LOCATED_INPUT_LIMIT - 1000);
    assert!(text.len() <= memory::LOCATED_INPUT_LIMIT);
    assert!(memory::parse_fits(&text));
    let (cost, fits) = charged_after_parse(&text);
    assert!(cost.fixed > 2500 * 3 * FILLED_OBJECT_BYTES);
    assert!(!fits);
    let runs = Runs::default();
    let error = operation_error(&text, missing_x(), &items_own_x(&runs));
    assert_eq!(error.to_string(), MISSING_X);
    assert_eq!(runs.count(), 0);
}

#[test]
fn many_filled_objects_next_to_a_sparse_value_are_located() {
    // The twin of the dense case at the same length: a string pad adds
    // almost no value bytes, so the same changes fit after the parse
    // (about 107 MB).
    let length = crowded(2500, dense_pad()).to_string().len();
    let text = sized(&crowded(2500, json!("")), length);
    assert!(memory::parse_fits(&text));
    let (cost, fits) = charged_after_parse(&text);
    assert!(cost.fixed > 2500 * 3 * FILLED_OBJECT_BYTES);
    assert!(fits);
    let runs = Runs::default();
    let error = operation_error(&text, missing_x(), &items_own_x(&runs));
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: missing required JSON field items[].x"
    );
    assert!(runs.count() > 1);
}

#[test]
fn each_rerun_changes_one_candidate_and_restores_the_input() {
    let runs = Runs::default();
    let input = json!({"a": {"n": 1}, "b": {}, "x": 0});
    let error = operation_error(
        &input.to_string(),
        missing_x(),
        &owned_by("b", MISSING_X, &runs),
    );
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: missing required JSON field b.x"
    );
    assert_eq!(
        runs.inputs(),
        [
            input.clone(),
            json!({"a": {"n": 1, "x": null}, "b": {}, "x": 0}),
            json!({"a": {"n": 1}, "b": {"x": null}, "x": 0}),
            json!({"a": {"n": 1}, "b": {"x": ""}, "x": 0}),
            json!({"a": {"n": 1}, "b": {"\u{1}locate": null}, "x": 0}),
        ]
    );
}

#[test]
fn an_unknown_field_costs_one_rerun_per_candidate() {
    let runs = Runs::default();
    let input = json!({"a": {"x": 1}, "b": {"x": 2}});
    let error = operation_error(
        &input.to_string(),
        unknown_x(),
        &owned_by("a", UNKNOWN_X, &runs),
    );
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: unknown JSON field a.x"
    );
    assert_eq!(
        runs.inputs(),
        [
            input.clone(),
            json!({"a": {}, "b": {"x": 2}}),
            json!({"a": {"x": 1}, "b": {}}),
        ]
    );
}

/// Answers by the first candidate holding `x`: `answers[index]`, or the
/// missing-field fault when none holds it.
fn scripted<'a>(
    answers: &'a [Option<&'a str>],
    runs: &'a Runs,
) -> impl Fn(&Value) -> Option<String> + 'a {
    move |value| {
        runs.record(value);
        let holder =
            (0..answers.len()).find(|index| value[format!("k{index:02}")].get("x").is_some());
        match holder {
            Some(index) => answers[index].map(str::to_owned),
            None => Some(MISSING_X.to_owned()),
        }
    }
}

const ANOTHER: Option<&str> = Some("invalid shared-core input: another answer");

#[test]
fn a_change_that_cannot_decide_the_owner_is_not_confirmed() {
    // `k00` succeeds; `k01` and `k02` answer a new error, which cannot win
    // over a named owner, so their fills are not confirmed.
    let runs = Runs::default();
    let input = missing_below_root(3).to_string();
    let error = operation_error(
        &input,
        missing_x(),
        &scripted(&[None, ANOTHER, ANOTHER], &runs),
    );
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: missing required JSON field k00.x"
    );
    assert_eq!(runs.count(), 1 + 3 + 2);
}

#[test]
fn a_second_named_candidate_ends_the_search() {
    let runs = Runs::default();
    let input = missing_below_root(3).to_string();
    let error = operation_error(&input, missing_x(), &scripted(&[None, None, None], &runs));
    assert_eq!(error.to_string(), MISSING_X);
    assert_eq!(runs.count(), 1 + 3 + 3);
}

#[test]
fn two_new_errors_and_no_named_candidate_keep_serde_text() {
    // The third new error is not confirmed: two already leave no owner.
    let runs = Runs::default();
    let input = missing_below_root(3).to_string();
    let answers = [ANOTHER, ANOTHER, ANOTHER];
    let error = operation_error(&input, missing_x(), &scripted(&answers, &runs));
    assert_eq!(error.to_string(), MISSING_X);
    assert_eq!(runs.count(), 1 + 3 + 3 + 1);
}

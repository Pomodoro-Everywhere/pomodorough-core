//! Work of the candidate walk and of each change, pinned by deterministic
//! counts instead of a clock: interned path nodes, node steps, rendered path
//! bytes and candidate objects for deep and wide inputs, the walk's rendered
//! bound, when the rerun text is measured, the fill budget for many small
//! objects, and a change whose later object an earlier removal hid.
use std::cell::{Cell, RefCell};

use serde::de::Error as _;
use serde_json::{Map, Value, json};

use super::candidates::{Candidates, Stop, find};
use super::{
    FILLED_OBJECT_BYTES, Fault, LOCATE_BUDGET, WALK_BOUNDS, memory, operation_error, within_budget,
};
use crate::CoreError;
use crate::strict_json::shape::child;

const MISSING_X: &str = "invalid shared-core JSON: missing field `x`";

fn missing_x() -> CoreError {
    CoreError::Json(serde_json::Error::missing_field("x"))
}

fn missing(input: &Value) -> Candidates {
    let fault = Fault::Missing("x");
    let Ok(found) = find(input, &fault, "missing field `x`", &WALK_BOUNDS) else {
        panic!("the walk stopped early");
    };
    found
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

/// The key of chain level `level`: one letter repeated `length` times.
fn chain_key(level: usize, length: usize) -> String {
    let letter = char::from(b'a' + u8::try_from(level % 26).unwrap());
    letter.to_string().repeat(length)
}

/// `depth` nested objects that hold `x`, keyed by `chain_key`, around an
/// array of `objects` empty objects: the only objects lacking `x`.
fn chain(depth: usize, length: usize, objects: usize) -> Value {
    let mut value = Value::Array(vec![json!({}); objects]);
    for level in (0..depth).rev() {
        let mut object = Map::new();
        object.insert(chain_key(level, length), value);
        object.insert("x".to_owned(), json!(0));
        value = Value::Object(object);
    }
    value
}

/// The array at the bottom of `chain`.
fn chain_bottom(value: &Value, depth: usize, length: usize) -> &Value {
    (0..depth).fold(value, |value, level| &value[chain_key(level, length)])
}

fn chain_path(depth: usize, length: usize) -> String {
    let keys = (0..depth).map(|level| chain_key(level, length));
    let path = keys.fold(String::new(), |path, key| child(&path, &key));
    child(&format!("{path}[]"), "x")
}

#[test]
fn a_deep_chain_interns_each_node_once_and_renders_one_path() {
    let (depth, length, objects) = (100, 1000, 20_000);
    let found = missing(&chain(depth, length, objects));
    // The root, one node per chain key, and one node for every element.
    assert_eq!(found.nodes.len(), 1 + depth + 1);
    assert_eq!(found.list.len(), 1);
    assert_eq!(found.list[0].objects, objects);
    assert_eq!(found.list[0].path, chain_path(depth, length));
    assert_eq!(found.rendered, chain_path(depth, length).len());
}

/// Fails with a missing `x` until every element at the chain bottom holds it.
fn owned_by_chain<'a>(
    depth: usize,
    length: usize,
    runs: &'a Runs,
) -> impl Fn(&Value) -> Option<String> + 'a {
    move |value| {
        runs.record(value);
        let items = chain_bottom(value, depth, length).as_array().unwrap();
        let fixed = items.iter().all(|item| item.get("x").is_some());
        (!fixed).then(|| MISSING_X.to_owned())
    }
}

#[test]
fn a_deep_chain_with_many_objects_keeps_serde_text_without_a_rerun() {
    // 20000 fills cost far more than the budget, though the text is small.
    let (depth, length) = (100, 300);
    let input = chain(depth, length, 20_000).to_string();
    assert!(input.len() <= memory::LOCATED_INPUT_LIMIT);
    let runs = Runs::default();
    let error = operation_error(&input, missing_x(), &owned_by_chain(depth, length, &runs));
    assert_eq!(error.to_string(), MISSING_X);
    assert_eq!(runs.count(), 0);
}

#[test]
fn a_deep_chain_with_few_objects_names_its_full_path() {
    let (depth, length) = (100, 900);
    let input = chain(depth, length, 100).to_string();
    assert!(input.len() <= memory::LOCATED_INPUT_LIMIT);
    let runs = Runs::default();
    let error = operation_error(&input, missing_x(), &owned_by_chain(depth, length, &runs));
    assert_eq!(
        error.to_string(),
        format!(
            "invalid shared-core input: missing required JSON field {}",
            chain_path(depth, length)
        )
    );
    // The reproducing rerun, the null fill and its two confirmations: these
    // reruns make a small deep located answer 16 to 18 times slower than
    // Serde's text (`CANDIDATE_LIMIT`).
    assert_eq!(runs.count(), 4);
}

/// `{"items": [{}, ...], "x": 0}` with `objects` elements.
fn items(objects: usize) -> Value {
    json!({"items": vec![json!({}); objects], "x": 0})
}

/// What locating a missing `x` in `items(objects)` costs: four runs of its
/// text, three fills of every element, and the one rendered path.
fn items_cost(objects: usize) -> usize {
    4 * items(objects).to_string().len()
        + 3 * objects * (FILLED_OBJECT_BYTES + 1)
        + "items[].x".len()
}

/// The most elements whose fills fit the budget.
fn most_items() -> usize {
    let (mut low, mut high) = (0, LOCATE_BUDGET / FILLED_OBJECT_BYTES);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if items_cost(middle) <= LOCATE_BUDGET {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    low
}

/// Fails with a missing `x` until every element of `items` holds it.
fn owned_by_items(runs: &Runs) -> impl Fn(&Value) -> Option<String> + '_ {
    move |value| {
        runs.record(value);
        let items = value["items"].as_array().unwrap();
        let fixed = items.iter().all(|item| item.get("x").is_some());
        (!fixed).then(|| MISSING_X.to_owned())
    }
}

#[test]
fn empty_objects_are_located_only_while_their_fills_fit_the_budget() {
    let most = most_items();
    // The fills, not the text, decide: the text alone fits many times over.
    assert!(4 * items(most + 1).to_string().len() < LOCATE_BUDGET / 4);
    let found = missing(&items(most));
    assert_eq!(found.nodes.len(), 3);
    assert_eq!(found.list[0].objects, most);
    let runs = Runs::default();
    let error = operation_error(
        &items(most).to_string(),
        missing_x(),
        &owned_by_items(&runs),
    );
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: missing required JSON field items[].x"
    );
    assert_eq!(runs.count(), 4);
    let runs = Runs::default();
    let over = items(most + 1).to_string();
    let error = operation_error(&over, missing_x(), &owned_by_items(&runs));
    assert_eq!(error.to_string(), MISSING_X);
    assert_eq!(runs.count(), 0);
}

#[test]
fn nodes_that_render_one_path_join_one_candidate() {
    // `"".""` renders `x` like the root would, and the dotted key `a.b`
    // renders `a.b.x` like `a` then `b`.
    let input = json!({"": {"": {}}, "a": {"b": {}}, "a.b": {}, "x": 0});
    let found = missing(&input);
    let summary: Vec<_> = found
        .list
        .iter()
        .map(|candidate| {
            (
                candidate.path.as_str(),
                candidate.objects,
                candidate.nodes.len(),
            )
        })
        .collect();
    assert_eq!(summary, [("x", 2, 2), ("a.x", 1, 1), ("a.b.x", 2, 2)]);
    assert!(found.list.iter().all(|candidate| !candidate.at_root));
    assert_eq!(
        found.rendered,
        "x".len() * 2 + "a.x".len() + "a.b.x".len() * 2
    );
    assert!(missing(&json!({"a": {}})).list[0].at_root);
}

const UNKNOWN_EMPTY: &str = "invalid shared-core JSON: unknown field ``, expected `y`";

#[test]
fn a_change_that_hides_its_own_later_object_answers_the_unchanged_input() {
    // The root and `""` both render the path `` for an unknown field ``:
    // removing the root's `""` hides the other object, so that change runs
    // the unchanged input and moves nothing. Only `a.` owns the field.
    let input = json!({"": {"": 1}, "a": {"": 2}});
    let runs = Runs::default();
    let retry = |value: &Value| {
        runs.record(value);
        value["a"].get("").map(|_| UNKNOWN_EMPTY.to_owned())
    };
    let error = CoreError::Json(serde_json::Error::unknown_field("", &["y"]));
    let error = operation_error(&input.to_string(), error, &retry);
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: unknown JSON field a."
    );
    assert_eq!(
        runs.inputs(),
        [input.clone(), input.clone(), json!({"": {"": 1}, "a": {}})]
    );
    assert_eq!(runs.count(), 3);
}

#[test]
fn the_walk_looks_up_each_step_to_an_object_once() {
    // A deep chain: every chain key once, then one element step per object.
    // Two-letter keys never collide with `x`.
    let (depth, objects) = (100, 20_000);
    assert_eq!(missing(&chain(depth, 2, objects)).steps, depth + objects);
    // A wide array: the `items` key once, then one element step per object.
    assert_eq!(missing(&items(objects)).steps, 1 + objects);
}

/// The root and `levels` objects nested in it under `chain_key(level,
/// length)`, none of which holds `x`: one candidate path per object, each
/// longer than the last.
fn bare_chain(levels: usize, length: usize) -> Value {
    (0..levels).rev().fold(json!({}), |value, level| {
        Value::Object(Map::from_iter([(chain_key(level, length), value)]))
    })
}

#[test]
fn the_walk_stops_once_its_rendered_paths_pass_the_locate_budget() {
    // The root renders `x`; the object `level` keys deep renders those keys,
    // a dot after each and `x`. 63 levels hold 2016 keys in all.
    let rendered = |length: usize| 2016 * (length + 1) + 64;
    let fits = (LOCATE_BUDGET - 64) / 2016 - 1;
    assert!(rendered(fits) <= LOCATE_BUDGET && rendered(fits + 1) > LOCATE_BUDGET);
    let fault = Fault::Missing("x");
    let walk = |length| {
        find(
            &bare_chain(63, length),
            &fault,
            "missing field `x`",
            &WALK_BOUNDS,
        )
    };
    let found = walk(fits).ok().unwrap();
    assert_eq!((found.list.len(), found.rendered), (64, rendered(fits)));
    assert!(matches!(walk(fits + 1), Err(Stop::OverBudget)));
}

#[test]
fn the_rerun_text_is_measured_only_once_changes_and_paths_fit() {
    // 5000 objects cost three fills each: over the budget, and under twice it.
    let fixed = 3 * 5000 * (FILLED_OBJECT_BYTES + 1) + "items[].x".len();
    assert!(LOCATE_BUDGET < fixed && fixed < 2 * LOCATE_BUDGET);
    let measured = Cell::new(0);
    let text_len = || {
        measured.set(measured.get() + 1);
        Some(0)
    };
    assert!(within_budget(&Fault::Missing("x"), &missing(&items(5000)), text_len).is_none());
    assert_eq!(measured.get(), 0);
    assert!(within_budget(&Fault::Missing("x"), &missing(&items(100)), text_len).is_some());
    assert_eq!(measured.get(), 1);
}

#[test]
fn a_root_joined_by_a_later_node_keeps_serde_text() {
    // The root and its `""` object both render `x`; the root comes first,
    // so the joined candidate stays at the root once `""` joins it.
    let input = json!({"": {}});
    let found = missing(&input);
    let joined: Vec<_> = found
        .list
        .iter()
        .map(|candidate| (candidate.nodes.len(), candidate.at_root))
        .collect();
    assert_eq!(joined, [(2, true)]);
    let runs = Runs::default();
    let retry = |value: &Value| {
        runs.record(value);
        let fixed = value.get("x").is_some() && value[""].get("x").is_some();
        (!fixed).then(|| MISSING_X.to_owned())
    };
    let error = operation_error(&input.to_string(), missing_x(), &retry);
    assert_eq!(error.to_string(), MISSING_X);
    // Every candidate holds the root, so no rerun can name another owner.
    assert_eq!(runs.count(), 0);
}

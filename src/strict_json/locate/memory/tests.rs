//! The located-peak charge: input copies, the parsed `Value`, the fixed
//! bytes and one rerun charged by shape or by length, whichever is larger,
//! and the input length limit, each at the exact byte where it stops
//! fitting.
use super::{
    INPUT_COPIES, LOCATED_INPUT_LIMIT, LOCATED_PEAK_BUDGET, Located, RERUN_CLONE_FACTOR,
    RERUN_FLOOR_PER_TEXT_BYTE, parse_fits, rerun_fits,
};
use crate::strict_json::locate::scan::{value_bytes, value_bytes_bound};

/// A JSON string literal `bytes` long.
fn string(bytes: usize) -> String {
    format!("\"{}\"", "p".repeat(bytes - 2))
}

fn located(input: usize, value: usize, fixed: usize, text: usize) -> Located {
    Located {
        input,
        value,
        fixed,
        text,
    }
}

#[test]
fn the_constants_are_the_measured_ones() {
    // Mutants that move a constant by one show up here before anywhere else.
    assert_eq!(LOCATED_PEAK_BUDGET, 201_326_592);
    assert_eq!(LOCATED_INPUT_LIMIT, 98_304);
    assert_eq!(RERUN_CLONE_FACTOR, 20);
    assert_eq!(RERUN_FLOOR_PER_TEXT_BYTE, 72);
    assert_eq!(INPUT_COPIES, 2);
}

#[test]
fn a_short_text_with_a_dense_value_is_charged_by_shape() {
    // 20 * (5000 + 300) + 1000 = 107000 beats the floor, 72 * 1000.
    let peak = located(1000, 5000, 300, 1000).peak();
    assert_eq!(peak, Some(2 * 1000 + 5000 + 300 + 107_000));
}

#[test]
fn a_long_text_with_a_sparse_value_is_charged_by_length() {
    // 72 * 10000 = 720000 beats 20 * (100 + 50) + 10000 = 13000.
    let peak = located(9000, 100, 50, 10_000).peak();
    assert_eq!(peak, Some(2 * 9000 + 100 + 50 + 720_000));
}

#[test]
fn each_charged_byte_moves_the_peak_by_its_own_weight() {
    let base = located(4000, 19_000, 700, 3000).peak().unwrap();
    let step = |change: Located| change.peak().unwrap() - base;
    assert_eq!(step(located(4001, 19_000, 700, 3000)), INPUT_COPIES);
    // Value and fixed bytes are kept once and cloned by the rerun.
    assert_eq!(
        step(located(4000, 19_001, 700, 3000)),
        1 + RERUN_CLONE_FACTOR
    );
    assert_eq!(
        step(located(4000, 19_000, 701, 3000)),
        1 + RERUN_CLONE_FACTOR
    );
    // Shape branch: a text byte is the rerun's own copy only.
    assert_eq!(step(located(4000, 19_000, 700, 3001)), 1);
    let sparse = located(4000, 10, 0, 3000).peak().unwrap();
    assert_eq!(
        located(4000, 10, 0, 3001).peak().unwrap() - sparse,
        RERUN_FLOOR_PER_TEXT_BYTE
    );
}

#[test]
fn the_branches_meet_where_both_charge_the_same() {
    // 72 t = 20 (v + f) + t at v + f = 71 t / 20: t = 20, v + f = 71.
    let meet = located(0, 71, 0, 20).peak();
    assert_eq!(meet, Some(71 + 72 * 20));
    assert_eq!(located(0, 70, 1, 20).peak(), meet);
    assert_eq!(located(0, 72, 0, 20).peak(), Some(72 + 20 * 72 + 20));
}

#[test]
fn a_charge_past_usize_is_no_fit() {
    for counts in [
        located(usize::MAX, 0, 0, 0),
        located(0, usize::MAX, 0, 0),
        located(0, 0, usize::MAX, 0),
        located(0, 0, 0, usize::MAX),
        located(0, usize::MAX / RERUN_CLONE_FACTOR, 0, 0),
        located(0, 0, 0, usize::MAX / RERUN_FLOOR_PER_TEXT_BYTE + 1),
    ] {
        assert_eq!(counts.peak(), None);
        assert!(!counts.fits());
    }
}

#[test]
fn a_charge_of_exactly_the_budget_fits() {
    // Shape branch: 21 v = budget at v = budget / 21 with a remainder.
    let value = LOCATED_PEAK_BUDGET / (1 + RERUN_CLONE_FACTOR);
    let rest = LOCATED_PEAK_BUDGET - (1 + RERUN_CLONE_FACTOR) * value;
    assert!(located(rest / 2, value, 0, rest % 2).fits());
    assert!(!located(rest / 2, value, 0, rest % 2 + 1).fits());
    // Length branch: 72 t + 2 i = budget.
    let text = LOCATED_PEAK_BUDGET / RERUN_FLOOR_PER_TEXT_BYTE;
    let spare = LOCATED_PEAK_BUDGET - RERUN_FLOOR_PER_TEXT_BYTE * text;
    assert!(located(spare / 2, 0, spare % 2, text).fits());
    assert!(!located(spare / 2 + 1, 0, spare % 2, text).fits());
}

#[test]
fn the_input_length_limit_holds_for_the_cheapest_input() {
    // A string costs one allocation once parsed, far inside the budget.
    let at = string(LOCATED_INPUT_LIMIT);
    assert!(parse_fits(&at));
    assert!(!parse_fits(&string(LOCATED_INPUT_LIMIT + 1)));
    assert!(!parse_fits(&format!("{at} ")));
}

#[test]
fn a_rerun_is_charged_by_the_shape_of_the_parsed_input() {
    // One-key objects cost a B-tree leaf each: the clone term binds.
    let dense = format!("[{}{{\"\":0}}]", "{\"\":0},".repeat(9_999));
    let value = value_bytes(&dense, usize::MAX);
    let input = dense.len();
    // Input copies and the rerun text, then the value and fixed bytes kept
    // once and cloned 20 times.
    let room = LOCATED_PEAK_BUDGET - (INPUT_COPIES + 1) * input;
    let fixed = room / (1 + RERUN_CLONE_FACTOR) - value;
    assert!(RERUN_CLONE_FACTOR * (value + fixed) > RERUN_FLOOR_PER_TEXT_BYTE * input);
    assert!(rerun_fits(&dense, fixed, input));
    assert!(!rerun_fits(&dense, fixed + 1, input));
    assert!(parse_fits(&dense));
}

#[test]
fn a_rerun_of_a_sparse_input_is_charged_per_text_byte() {
    let input = string(1000);
    let value = value_bytes(&input, usize::MAX);
    let room = LOCATED_PEAK_BUDGET - INPUT_COPIES * input.len() - value - 100;
    let longest = room / RERUN_FLOOR_PER_TEXT_BYTE;
    assert!(rerun_fits(&input, 100, longest));
    assert!(!rerun_fits(&input, 100, longest + 1));
    // The fixed bytes count byte for byte beside a rerun charged by length.
    let spare = room - longest * RERUN_FLOOR_PER_TEXT_BYTE;
    assert!(rerun_fits(&input, 100 + spare, longest));
    assert!(!rerun_fits(&input, 100 + spare + 1, longest));
    assert!(!rerun_fits(&input, usize::MAX, 0));
    assert!(!rerun_fits(&input, 0, usize::MAX));
}

#[test]
fn the_cheap_bound_only_skips_the_count() {
    // Colons inside a string raise the bound 501 times, not the count.
    let colons = format!("\"{}\"", ":".repeat(90_000));
    let bound = located(colons.len(), value_bytes_bound(&colons), 0, colons.len());
    assert!(!bound.fits());
    assert!(parse_fits(&colons));
}

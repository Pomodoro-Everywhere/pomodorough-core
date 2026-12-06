//! The pre-parse scan: wasm32 bytes per token shape, the early stop, the
//! nesting limit, the byte-weight bound above the count, and root keys found
//! from real Serde error positions.
use serde::Deserialize;

use super::{
    NESTING_LIMIT, allocation, decoded_copies, root_key_before, value_bytes, value_bytes_bound,
};
use crate::strict_json::parse;

fn bytes(input: &str) -> usize {
    value_bytes(input, usize::MAX)
}

#[test]
fn allocations_follow_the_wasm32_allocator_layout() {
    let sizes = [0, 1, 12, 13, 96, 192, 408, 456].map(allocation);
    assert_eq!(sizes, [16, 16, 16, 24, 104, 200, 416, 464]);
}

#[test]
fn scalars_and_empty_containers_live_inside_their_value() {
    for input in ["0", "-1.5e3", "true", "null", "\"\"", "{}", "[]", " [ ] "] {
        assert_eq!(bytes(input), 0, "{input}");
    }
}

#[test]
fn strings_and_keys_cost_one_allocation_of_their_raw_bytes() {
    assert_eq!(bytes(r#""ab""#), 16);
    // The escape counts as its two raw bytes.
    assert_eq!(bytes(r#""a\"b""#), 16);
    assert_eq!(bytes(&format!("\"{}\"", "x".repeat(12))), 16);
    assert_eq!(bytes(&format!("\"{}\"", "x".repeat(13))), 24);
    // A key and its value: one leaf and two strings.
    assert_eq!(bytes(r#"{"ab":"cd"}"#), 416 + 16 + 16);
    assert_eq!(bytes(r#"{"":0}"#), 416);
    // An escaped quote does not end a key.
    assert_eq!(bytes(r#"{"a\"b":"c"}"#), 416 + 16 + 16);
}

#[test]
fn arrays_count_every_capacity_they_grow_through() {
    let array = |elements: usize| format!("[{}]", vec!["0"; elements].join(","));
    assert_eq!(bytes(&array(1)), 104);
    assert_eq!(bytes(&array(4)), 104);
    assert_eq!(bytes(&array(5)), 104 + 200);
    assert_eq!(bytes(&array(9)), 104 + 200 + allocation(16 * 24));
    // Nested arrays, strings and whitespace.
    assert_eq!(bytes(r#"[ [ ] , [ "ab" , 1 ] ]"#), 104 + 104 + 16);
}

#[test]
fn objects_count_one_node_per_split_past_one_leaf() {
    let object = |members: usize| {
        let pairs: Vec<String> = (0..members)
            .map(|index| format!("\"{index:02}\":0"))
            .collect();
        format!("{{{}}}", pairs.join(","))
    };
    assert_eq!(bytes(&object(11)), 416 + 11 * 16);
    assert_eq!(bytes(&object(12)), 416 + 2 * 464 + 12 * 16);
    assert_eq!(bytes(&object(30)), 416 + 6 * 464 + 30 * 16);
}

#[test]
fn the_count_stops_soon_after_passing_its_limit() {
    let input = format!("[{}]", vec![r#"{"":0}"#; 100_000].join(","));
    assert!(bytes(&input) > 100_000 * 416);
    let stopped = value_bytes(&input, 4160);
    // Eleven objects pass the limit; the array closes too late to count.
    assert_eq!(stopped, 11 * 416);
    assert_eq!(value_bytes(&input, 0), 416);
}

#[test]
fn nesting_past_serde_limit_counts_as_too_large() {
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    let deepest = nested(NESTING_LIMIT);
    assert!(parse(&deepest).is_ok());
    assert_eq!(bytes(&deepest), 104 * (NESTING_LIMIT - 1));
    let past = nested(NESTING_LIMIT + 1);
    assert!(parse(&past).is_err());
    assert_eq!(bytes(&past), usize::MAX);
}

/// JSON texts of every shape the count charges, at its rounding edges: arrays
/// just past each capacity, objects around the first split, strings around
/// the 16-byte minimum, escapes, nesting, and dense one-key objects.
fn shapes() -> Vec<String> {
    let array = |element: &str, count: usize| format!("[{}]", vec![element; count].join(","));
    let object = |members: usize| {
        let pairs: Vec<String> = (0..members).map(|index| format!("\"{index}\":0")).collect();
        format!("{{{}}}", pairs.join(","))
    };
    let mut shapes = Vec::new();
    for count in [1, 2, 4, 5, 8, 9, 16, 17, 1024, 1025] {
        shapes.extend([
            array("0", count),
            array("[0]", count),
            array(r#"{"":0}"#, count),
        ]);
        shapes.extend([array("{}", count), array("\"\"", count)]);
    }
    shapes.extend([1, 5, 11, 12, 15, 16, 30, 100, 1001].map(object));
    shapes.extend((0..=20).map(|length| format!("\"{}\"", "x".repeat(length))));
    shapes.extend([
        r#"{"a\"b":"c\\"}"#.to_owned(),
        r#"[[],{},[[]],{"":{}}]"#.to_owned(),
    ]);
    shapes.push(format!(
        "{}{}",
        "[".repeat(NESTING_LIMIT),
        "]".repeat(NESTING_LIMIT)
    ));
    shapes
}

#[test]
fn the_byte_bound_is_never_below_the_count() {
    for input in shapes() {
        assert!(parse(&input).is_ok(), "{input}");
        let (bound, count) = (value_bytes_bound(&input), bytes(&input));
        assert!(bound >= count, "{bound} < {count}: {input}");
    }
}

#[test]
fn the_byte_bound_charges_each_structural_byte_its_weight() {
    assert_eq!(value_bytes_bound(""), 0);
    assert_eq!(value_bytes_bound("0 {}]}"), 6);
    assert_eq!(value_bytes_bound(r#""ab""#), 4 + 2 * 8);
    assert_eq!(value_bytes_bound(r#"{"":0}"#), 6 + 2 * 8 + 500);
    assert_eq!(value_bytes_bound("[0,0]"), 5 + 208 + 104);
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Inner {
    b: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Root {
    title: String,
    a: Option<Inner>,
}

/// The root key before the position of Serde's error decoding `input`.
fn root_key(input: &str) -> Option<String> {
    let error = serde_json::from_str::<Root>(input).unwrap_err();
    root_key_before(input, error.line(), error.column())
}

#[test]
fn a_root_key_is_found_from_serde_own_position() {
    let keys = [
        r#"{"title":"x","zz":[1,2]}"#,
        r#"{"title":"x","zz"  :  [1,2]}"#,
        "{\"title\":\"x\",\n \"zz\" : 1}",
        r#"{"title":"x","zz":1}"#,
        r#"{"title":"x","zz":1,"zz":2}"#,
    ];
    for input in keys {
        assert_eq!(root_key(input).as_deref(), Some("zz"), "{input}");
    }
}

#[test]
fn a_nested_key_or_another_fault_names_no_root_key() {
    let elsewhere = [
        r#"{"title":"x","a":{"zz":1}}"#,
        r#"{"title":"x","a":{}}"#,
        r#"{"a":{"b":1}}"#,
        r#"{"title":"x","a":{"b":"zz"}}"#,
        r#"{"title":["zz"]}"#,
    ];
    for input in elsewhere {
        assert_eq!(root_key(input), None, "{input}");
    }
}

#[test]
fn a_position_off_a_colon_or_past_the_text_names_no_root_key() {
    let input = r#"{"zz":{"yy":1}}"#;
    assert_eq!(root_key_before(input, 1, 5).as_deref(), Some("zz"));
    for (line, column) in [(1, 0), (1, 4), (1, 6), (1, 11), (1, 99), (2, 0), (0, 5)] {
        assert_eq!(
            root_key_before(input, line, column),
            None,
            "{line}:{column}"
        );
    }
    // A colon after a value string is not JSON; the parse that follows fails.
    assert_eq!(root_key_before(r#"["zz":1]"#, 1, 5), None);
}

#[test]
fn copies_of_a_key_count_every_string_that_decodes_to_it() {
    assert_eq!(decoded_copies(r#"{"zz":1}"#, "zz"), 1);
    // Keys and values alike, counted up to two.
    assert_eq!(decoded_copies(r#"{"zz":"zz","a":"zz"}"#, "zz"), 2);
    // Text that only contains the key is not a copy.
    assert_eq!(decoded_copies(r#"{"zz":"zzz","a":"xzz"}"#, "zz"), 1);
    // An escaped copy decodes to the key; so does an escaped quote.
    assert_eq!(decoded_copies(r#"{"zz":1,"a":{"zz":1}}"#, "zz"), 2);
    assert_eq!(decoded_copies(r#"{"a\"b":1,"x":"a\"b"}"#, "a\"b"), 2);
    // An escape that does not decode is no copy.
    assert_eq!(decoded_copies(r#"{"zz":1,"a":{"z\q":1}}"#, "zz"), 1);
    assert_eq!(decoded_copies(r#"{"zz":1}"#, "z"), 0);
}

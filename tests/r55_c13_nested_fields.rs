use pomodorough_core::{CoreError, dispatch_envelope_json, dispatch_json};
use serde_json::Value;
use std::collections::BTreeSet;
use std::panic::catch_unwind;

// R55-C13: a required field missing from, or an unknown field added to, an
// object nested inside a request answered with raw Serde text such as
// "invalid shared-core JSON: missing field `commandId`" in 28 of the 32
// operations (the first known case was workspace.intent.v1 with
// `durability: {}`). Every fixture row is one complete public request:
// `missing` and `unknown` rows pin the Core message, which names the field
// from the operation input root; `precedence` rows pin which fault answers
// first when a stored display context has an extra field and no
// `projectionPending` (VL2); `root` rows keep their raw Serde text by the
// R55-C07 contract; `unshaped` rows put an integer in a string map, a leaf
// type fault outside this fix; `control` rows are byte-identical ok bases.

/// VL2: legacyDependencyPlan validates the stored display context fields
/// before it asks for `projectionPending`; every other reader asks first.
const PRECEDENCE: [(&str, &str); 7] = [
    (
        "reconcile.rebase.v3",
        "missing displayContext.projectionPending",
    ),
    (
        "workspace.project.v1",
        "missing displayContext.projectionPending",
    ),
    (
        "workspace.readModel.v1",
        "missing displayContext.projectionPending",
    ),
    (
        "workspace.completionMutation.v1",
        "missing displayContext.projectionPending",
    ),
    (
        "workspace.intent.v1",
        "missing displayContext.projectionPending",
    ),
    (
        "workspace.legacyDependencyPlan.v1",
        "unknown JSON field workspace.displayContext.x",
    ),
    (
        "workspace.legacyPreferences.v1",
        "missing displayContext.projectionPending",
    ),
];

/// A recovery-wrapped answer keeps its prefix in front of the shaped reason.
const WRAPPER: &str = "bootstrap workspace requires recovery: invalid shared-core input: ";

fn fixture_rows() -> Vec<Value> {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/r55-c13-nested-fields-v1.json")).unwrap();
    fixture["rows"].as_array().unwrap().clone()
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap()
}

fn rows_of(kind: &str) -> Vec<Value> {
    fixture_rows()
        .into_iter()
        .filter(|row| row["kind"] == kind)
        .collect()
}

fn reason(row: &Value) -> String {
    let name = text(row, "name");
    let error = dispatch_json(text(row, "operation"), text(row, "input")).unwrap_err();
    let CoreError::InvalidInput(reason) = error else {
        panic!("{name}: expected InvalidInput, got {error:?}");
    };
    reason
}

#[test]
fn every_row_returns_its_exact_envelope_without_unwinding() {
    for row in fixture_rows() {
        let name = text(&row, "name");
        let envelope =
            catch_unwind(|| dispatch_envelope_json(text(&row, "operation"), text(&row, "input")))
                .unwrap_or_else(|_| panic!("{name} unwound"));
        assert_eq!(envelope, text(&row, "expected"), "{name}");
    }
}

#[test]
fn nested_field_faults_name_their_path_instead_of_serde_text() {
    for (kind, label) in [
        ("missing", "missing required JSON field"),
        ("unknown", "unknown JSON field"),
    ] {
        for row in rows_of(kind) {
            let name = text(&row, "name");
            assert!(
                text(&row, "before").contains("invalid shared-core JSON: "),
                "{name} did not leak raw Serde text before R55-C13"
            );
            let reason = reason(&row);
            assert_eq!(reason, text(&row, "message"), "{name}");
            let shaped = reason.strip_prefix(WRAPPER).unwrap_or(&reason);
            let prefix = format!("{label} {}.", text(&row, "path"));
            assert!(shaped.starts_with(&prefix), "{name}: {shaped}");
        }
    }
}

#[test]
fn display_context_extra_field_and_missing_pending_keep_their_order() {
    let rows = rows_of("precedence");
    assert_eq!(rows.len(), PRECEDENCE.len());
    for (operation, message) in PRECEDENCE {
        let row = rows.iter().find(|row| row["operation"] == operation);
        let row = row.unwrap_or_else(|| panic!("{operation} precedence row"));
        assert_eq!(reason(row), message, "{operation}");
        assert_eq!(text(row, "message"), message, "{operation}");
    }
}

#[test]
fn root_and_leaf_type_faults_keep_their_stack_envelope() {
    for kind in ["root", "unshaped"] {
        for row in rows_of(kind) {
            let name = text(&row, "name");
            assert_eq!(text(&row, "expected"), text(&row, "before"), "{name}");
            assert!(
                text(&row, "expected").contains("invalid shared-core JSON: "),
                "{name}"
            );
        }
    }
    for row in rows_of("control") {
        let name = text(&row, "name");
        assert_eq!(text(&row, "expected"), text(&row, "before"), "{name}");
        assert!(
            text(&row, "expected").starts_with("{\"ok\":true,"),
            "{name}"
        );
    }
}

#[test]
fn case_matrix_covers_every_operation_with_a_nested_fault() {
    let rows = fixture_rows();
    let count = |kind: &str| rows.iter().filter(|row| row["kind"] == kind).count();
    let kinds = [
        "missing",
        "unknown",
        "precedence",
        "root",
        "unshaped",
        "control",
    ];
    assert_eq!(kinds.map(count), [29, 17, 7, 6, 3, 28]);
    let operations = |kinds: &[&str]| -> BTreeSet<&str> {
        rows.iter()
            .filter(|row| kinds.contains(&text(row, "kind")))
            .map(|row| text(row, "operation"))
            .collect()
    };
    let shaped = operations(&["missing", "unknown"]);
    assert_eq!(shaped.len(), 28);
    assert_eq!(shaped, operations(&["control"]));
    assert!(
        rows.iter()
            .any(|row| row["name"] == "workspace.intent.v1-durability-empty")
    );
}

#[test]
fn a_desktop_clock_without_state_mode_names_the_sample_field_serde_reports() {
    // VL5: `state.mode` has a Serde default, so removing it from a local-mode
    // state is not a missing-field fault: the state decodes as the default
    // Monotonic mode, which reads the stored sample, and the real fault is
    // the sample's own missing `uncertaintyMs`.
    let input = |state: &str| {
        format!(
            r#"{{"schemaVersion":1,"compatibility":"desktopTrustedClock","action":"current","state":{state},"reading":{{"wallMs":1000000,"monotonicMs":20000}}}}"#
        )
    };
    let local = input(r#"{"mode":"local","sample":{"offsetMs":100}}"#);
    assert!(dispatch_json("clock.observe.v1", &local).is_ok());
    let defaulted = input(r#"{"sample":{"offsetMs":100}}"#);
    let error = dispatch_json("clock.observe.v1", &defaulted).unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: missing required JSON field state.sample.uncertaintyMs"
    );
}

#[test]
fn a_clock_state_key_that_lines_up_with_a_root_key_is_still_located() {
    // R55-C13 L2: clock.observe.v1 decodes `state` as its own text, so a
    // first `state` key reports the column of the root's first key. When
    // both keys share a name, the root-fault skip must not take it for the
    // root's fault: the answer names the nested key, as rework 2 did.
    let input = |first: &str, state_key: &str| {
        format!(
            r#"{{{first},"action":"sample","state":{{"{state_key}":1,"sample":{{"offsetMs":100,"uncertaintyMs":1,"acquiredPhysicalMs":1000000,"acquiredMonotonicMs":20000,"acquiredTrustedMs":1000100}},"anchor":{{"offsetMs":100,"uncertaintyMs":1,"acquiredPhysicalMs":1000000,"acquiredMonotonicMs":20000,"acquiredTrustedMs":1000100}}}},"reading":{{"wallMs":1000000,"monotonicMs":20000}},"server":{{"serverTimeMs":2000000,"requestWallMs":null,"responseWallMs":null,"requestMonotonicMs":null,"responseMonotonicMs":null}}}}"#
        )
    };
    let version_first = r#""schemaVersion":1,"compatibility":"desktopTrustedClock""#;
    let compatibility_first = r#""compatibility":"desktopTrustedClock","schemaVersion":1"#;
    for (first, key) in [
        (version_first, "schemaVersion"),
        (compatibility_first, "compatibility"),
    ] {
        let error = dispatch_json("clock.observe.v1", &input(first, key)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("invalid shared-core input: unknown JSON field state.{key}")
        );
    }
}

/// Core's located-input length limit (`LOCATED_INPUT_LIMIT`), in bytes.
const LOCATED_INPUT_LIMIT: usize = 96 * 1024;

/// The valid rebase control row with `history` empty objects, each missing
/// `id`, and `pad` as the free-form `local.extension`.
fn crowded_rebase(history: usize, pad: Value) -> String {
    let control = rows_of("control")
        .into_iter()
        .find(|row| row["name"] == "reconcile.rebase.v3-valid")
        .unwrap();
    let mut input: Value = serde_json::from_str(text(&control, "input")).unwrap();
    input["response"]["history"] = Value::Array(vec![serde_json::json!({}); history]);
    input["local"]["extension"] = pad;
    input.to_string()
}

/// `{"id": {"id": ... {"id": null}}}` nested 100 deep, as many as fit the
/// length limit next to 2500 history entries. Every object holds `id`, so
/// the pad adds parsed-value bytes but no candidate path.
fn dense_id_pad() -> Value {
    let chain = (0..100).fold(
        serde_json::json!({"id": null}),
        |inner, _| serde_json::json!({ "id": inner }),
    );
    let room = LOCATED_INPUT_LIMIT - crowded_rebase(2500, Value::Null).len();
    let chains = room / (chain.to_string().len() + 1);
    Value::Array(vec![chain; chains])
}

#[test]
fn a_rebase_with_many_filled_entries_and_a_dense_pad_keeps_serde_text() {
    // R55-C13 rework 5 verification, L1 (97626-byte witness): the check
    // before the parse passes, but 2500 filled history entries next to the
    // dense pad exceed the located-peak budget after the parse, so the
    // answer is Serde's text. The string-padded twin of the same length is
    // located.
    let dense = crowded_rebase(2500, dense_id_pad());
    assert!(dense.len() > LOCATED_INPUT_LIMIT - 1000);
    assert!(dense.len() <= LOCATED_INPUT_LIMIT);
    let error = dispatch_json("reconcile.rebase.v3", &dense).unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid shared-core JSON: missing field `id`"
    );
    let base = crowded_rebase(2500, Value::String(String::new())).len();
    let pad = "p".repeat(dense.len() - base);
    let sparse = crowded_rebase(2500, Value::String(pad));
    assert_eq!(sparse.len(), dense.len());
    let error = dispatch_json("reconcile.rebase.v3", &sparse).unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid shared-core input: missing required JSON field response.history[].id"
    );
}

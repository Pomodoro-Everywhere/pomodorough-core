//! Balanced integration test shard 1 of 4.
//!
//! Splitting the 120 integration modules across 4 binaries lets rustc run
//! frontends in parallel across CPU cores while avoiding 120 redundant links.
//! Four externally referenced targets remain standalone in `Cargo.toml`.

mod bootstrap_workspace_validation;
mod c2_round5_recursive_json_validation;
mod completion_lifecycle;
mod completion_plan;
mod convergence;
mod day_plan;
mod dispatch;
mod hlc_head;
mod input_bounds;
mod legacy_dependency_residual;
mod production_projection;
mod production_timer;
mod projection_checkpoint;
mod projection_delta;
mod projection_validation;
mod pwa_ownership_plan;
mod r48_c01_completion_boundary;
mod r51_c02_troll_civil_days;
mod r54_c02_extreme_years;
mod r55_c01_malformed_envelopes;
mod r55_c02_fixture_offsets;
mod r56_c01_checkpoint_validation;
mod reconciliation_clock_boundaries;
mod reconciliation_duration_map;
mod reconciliation_terminal_provenance;
mod retarget_and_replay_pages;
mod start_parse;
mod sync_simulator;
mod trusted_clock;
mod unit_negative;
mod unit_positive;

#[test]
fn all_top_level_rust_tests_are_wired() {
    use std::collections::BTreeSet;
    use std::path::Path;

    let (wired, duplicates) = wired_test_modules();
    let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let actual: BTreeSet<String> = std::fs::read_dir(&tests_dir)
        .expect("tests directory must be readable")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension()?.to_str()? == "rs")
                .then(|| path.file_stem()?.to_str().map(str::to_owned))?
        })
        .collect();
    let missing: Vec<_> = actual.difference(&wired).cloned().collect();
    assert!(
        duplicates.is_empty(),
        "duplicate wired test modules: {duplicates:?}"
    );
    assert!(missing.is_empty(), "unwired tests/*.rs files: {missing:?}");
}

fn wired_test_modules() -> (std::collections::BTreeSet<String>, Vec<String>) {
    let shards = [
        include_str!("integration.rs"),
        include_str!("integration_2.rs"),
        include_str!("integration_3.rs"),
        include_str!("integration_4.rs"),
    ];
    let mut wired = std::collections::BTreeSet::new();
    let mut duplicates = Vec::new();
    for source in shards {
        for name in source
            .lines()
            .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        {
            if !wired.insert(name.to_owned()) {
                duplicates.push(name.to_owned());
            }
        }
    }
    for standalone in [
        "integration",
        "integration_2",
        "integration_3",
        "integration_4",
        "r49_c01_monotonic_retarget",
        "r49_c02_causal_break",
        "wasm_contract",
        "c4_wasm_allocation_contract",
    ] {
        wired.insert(standalone.to_owned());
    }
    (wired, duplicates)
}

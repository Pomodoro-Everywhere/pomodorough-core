//! Balanced integration test shard 4 of 4.
//!
//! Splitting the 120 integration modules across 4 binaries lets rustc run
//! frontends in parallel across CPU cores while avoiding 120 redundant links.

mod binding_envelope;
mod bootstrap_android_horizon;
mod bootstrap_projection_profiles;
mod c3_reconciliation_projection_roundtrip;
mod completion_clear;
mod completion_generated_break;
mod completion_sent;
mod completion_state;
mod confirmed_compaction;
mod durable_intent_admission;
mod history_carry;
mod history_segment_archive;
mod history_segment_validation;
mod history_segments;
mod legacy_dependency_checker;
mod public_terminal_pair;
mod pwa_natural_checker;
mod pwa_natural_completion;
mod pwa_ownership_release;
mod pwa_selection_intent;
mod r48_c03_frozen_decimal;
mod r48_c04_delayed_natural;
mod r49_c02_causal_gaps;
mod r51_c01_history_ownership;
mod r54_c01_leap_seconds;
mod r55_c05_non_object_roots;
mod r55_c06_fixture_duplicate_ids;
mod r55_c10_nested_last_intent;
mod r55_c11_display_and_arrays;
mod r55_c13_nested_fields;
mod start_options;
mod task_identity;
mod task_rename_fixture;
mod today_fixture;
mod wire_semantics;
mod workspace_terminal;

//! Balanced integration test shard 3 of 4.
//!
//! Splitting the 115 integration modules across 4 binaries lets rustc run
//! frontends in parallel across CPU cores while avoiding 115 redundant links.

mod bootstrap_workspace;
mod break_length;
mod c24_c28_review;
mod c29_c31_review;
mod clock_identity;
mod completion_mutation;
mod duration_validation;
mod immutable_ordering;
mod integration_negative;
mod legacy_dependencies;
mod legacy_preferences_numeric;
mod production_projection_v2;
mod projection;
mod pwa_cycle_repair;
mod pwa_display_admission;
mod pwa_display_context;
mod pwa_ownership_shapes;
mod r43_c01_immutable_json;
mod r48_c05_head_shape;
mod r48_c06_batch_shape;
mod r49_c01_attribution_chain;
mod r49_c01_replay_boundaries;
mod r50_c01_jumped_retarget_completion;
mod r51_sweep_invalid_input;
mod r56_c02_rfc3339_year_range;
mod read_model_recorded_schema;
mod reconciliation_terminal_dependencies;
mod workspace_intent;
mod workspace_intent_mutations;
mod workspace_terminal_checker;

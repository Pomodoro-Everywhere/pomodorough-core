//! Balanced integration test shard 2 of 4.
//!
//! Splitting the 120 integration modules across 4 binaries lets rustc run
//! frontends in parallel across CPU cores while avoiding 120 redundant links.

mod bootstrap_plan_v1;
mod bootstrap_workspace_queues;
mod c2_round4_duplicate_validation;
mod history_elapsed;
mod history_landscape;
mod integration_positive;
mod legacy_preferences;
mod open_ended_focus;
mod production_reconciliation;
mod r43_c02_timer_history_collision;
mod r43_c03_batch_plan;
mod r43_c03_batch_reconciliation;
mod r48_c02_monotonic_mutation;
mod r49_c01_observation_gaps;
mod r50_c02_full_history;
mod r50_c03_overnight_read_fallback;
mod r55_c06_entry_point_duplicates;
mod r55_c07_non_object_roots;
mod r55_c08_nested_objects;
mod r55_c14_canonical_head;
mod read_model;
mod reconciliation_raw_duplicate_fields;
mod reconciliation_terminal;
mod selected_task;
mod task_list_order;
mod task_plans;
mod trusted_clock_checker;
mod trusted_clock_oracle_fixtures;
mod workspace_intent_desktop_known_tasks;
mod workspace_intent_rename;
mod workspace_projection;

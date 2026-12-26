use crate::{CoreError, check_input_len};

mod merge;
pub(crate) mod model;
mod project;
mod reducer;
mod validate;

#[cfg(test)]
mod tests;

use model::{
    CompactInput, CompactOutput, EventLogSnapshot, MAX_SAFE_INTEGER, MergeSnapshotsInput,
    PlanPeerDeltaInput, ReduceInput,
};

pub(crate) fn reduce_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: ReduceInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    let base = match input.snapshot {
        Some(snapshot) => {
            validate::validate_snapshot(&snapshot)?;
            snapshot
        }
        None => EventLogSnapshot::default(),
    };
    let events = validate::validate_and_dedup_events(input.events)?;
    let reduced = reducer::apply_events(base, events, input.now_ms);
    let output = project::project_reduced(reduced)?;
    Ok(serde_json::to_string(&output)?)
}

pub(crate) fn compact_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: CompactInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    if !(0..=MAX_SAFE_INTEGER).contains(&input.compacted_up_to_seq) {
        return Err(CoreError::InvalidInput("invalid compactedUpToSeq".into()));
    }
    let base = match input.snapshot {
        Some(snapshot) => {
            validate::validate_snapshot(&snapshot)?;
            snapshot
        }
        None => EventLogSnapshot::default(),
    };
    let events = validate::validate_and_dedup_events(input.events)?;
    let compaction_horizon = events
        .iter()
        .map(|ev| ev.at_ms)
        .max()
        .unwrap_or(base.compacted_at_ms)
        .max(base.compacted_at_ms);
    let mut reduced = reducer::apply_events(base, events, compaction_horizon);
    reduced.state.compacted_up_to_seq = reduced
        .state
        .compacted_up_to_seq
        .max(input.compacted_up_to_seq);
    reduced.state.compacted_at_ms = reduced.state.compacted_at_ms.max(compaction_horizon);
    Ok(serde_json::to_string(&CompactOutput {
        snapshot: reduced.state,
    })?)
}

pub(crate) fn merge_snapshots_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: MergeSnapshotsInput = serde_json::from_str(raw)?;
    validate::validate_snapshot(&input.left)?;
    validate::validate_snapshot(&input.right)?;
    let snapshot = merge::merge_snapshots(input.left, input.right);
    Ok(serde_json::to_string(&CompactOutput { snapshot })?)
}

pub(crate) fn plan_peer_delta_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: PlanPeerDeltaInput = serde_json::from_str(raw)?;
    validate::validate_vector_clock(&input.local_clock)?;
    validate::validate_vector_clock(&input.local_compacted_clock)?;
    validate::validate_vector_clock(&input.remote_clock)?;
    validate::validate_vector_clock(&input.remote_compacted_clock)?;
    let output = merge::plan_peer_delta(input);
    Ok(serde_json::to_string(&output)?)
}

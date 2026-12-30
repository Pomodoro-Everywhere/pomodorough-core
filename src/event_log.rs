use std::collections::BTreeMap;

use crate::{CoreError, check_input_len};

mod batch_validate;
mod engine;
mod merge;
pub(crate) mod model;
mod project;
mod reducer;
mod segments;
mod timeline;
mod validate;

pub(crate) fn dispatch_event_log_operation(
    operation: &str,
    input: &str,
) -> Option<Result<String, CoreError>> {
    match operation {
        "eventLog.reduce.v1" => Some(reduce_v1_json(input)),
        "eventLog.compact.v1" => Some(compact_v1_json(input)),
        "eventLog.mergeSnapshots.v1" => Some(merge_snapshots_v1_json(input)),
        "eventLog.planPeerDelta.v1" => Some(plan_peer_delta_v1_json(input)),
        "eventLog.validateBatch.v1" => Some(batch_validate::validate_batch_v1_json(input)),
        "eventLog.projectSegments.v1" => Some(segments::project_segments_v1_json(input)),
        _ => engine::dispatch_engine_operation(operation, input),
    }
}

#[cfg(test)]
mod tests;

use model::{
    CompactInput, CompactOutput, Event, EventAction, EventLogSnapshot, EventOutcome,
    MAX_SAFE_INTEGER, MAX_SNAPSHOT_BYTES, MergeSnapshotsInput, PlanPeerDeltaInput, ReduceInput,
    VectorClock,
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
    let (_, complete) = contiguous_clock(&base.vector_clock, &events);
    let fingerprint = if input.include_fingerprint && complete {
        Some(projection_fingerprint(&base, &events)?)
    } else {
        None
    };
    let reduced = replay(base, events, input.now_ms);
    let mut output = project::project_reduced(reduced)?;
    output.fingerprint = fingerprint;
    Ok(serde_json::to_string(&output)?)
}

pub(crate) fn contiguous_clock(base: &VectorClock, events: &[Event]) -> (VectorClock, bool) {
    let mut by_device: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    for event in events {
        by_device
            .entry(event.device_id.as_str())
            .or_default()
            .push(event.origin_seq);
    }
    let mut clock = base.clone();
    let mut complete = true;
    for (device_id, mut seqs) in by_device {
        seqs.sort_unstable();
        seqs.dedup();
        let mut head = clock.get(device_id).copied().unwrap_or(0);
        for seq in seqs {
            if seq <= head {
                continue;
            }
            if seq == head + 1 {
                head = seq;
            } else {
                complete = false;
                break;
            }
        }
        if head > 0 {
            clock.insert(device_id.to_owned(), head);
        }
    }
    (clock, complete)
}

fn projection_fingerprint(base: &EventLogSnapshot, events: &[Event]) -> Result<String, CoreError> {
    use sha2::{Digest, Sha256};

    // Local time can complete a timer on only one peer. Compare at the shared frontier.
    let horizon = events
        .iter()
        .map(|event| event.at_ms)
        .fold(base.compacted_at_ms, i64::max);
    let reduced = replay(base.clone(), events.to_vec(), horizon);
    let mut projection = project::project_reduced(reduced)?;
    // A compacted peer has no per-event outcomes for its prefix.
    projection.outcomes.clear();
    let digest = Sha256::digest(serde_json::to_vec(&projection)?);
    if base.history_sealed_before_ms > 0 || !base.history_segments.is_empty() {
        let mut layout = Sha256::new();
        for seg_ref in base.history_segments.values() {
            layout.update(seg_ref.segment_id.as_bytes());
            layout.update(b":");
            layout.update(seg_ref.sha256.as_bytes());
            layout.update(b"\n");
        }
        let layout_hex = format!("{:x}", layout.finalize());
        Ok(format!(
            "{}-sealed-{}-{}:{digest:x}",
            env!("CARGO_PKG_VERSION"),
            base.history_sealed_before_ms,
            &layout_hex[..16]
        ))
    } else {
        Ok(format!("{}:{digest:x}", env!("CARGO_PKG_VERSION")))
    }
}

pub(crate) fn compact_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: CompactInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    if !(0..=MAX_SAFE_INTEGER).contains(&input.compacted_up_to_seq) {
        return Err(CoreError::InvalidInput("invalid compactedUpToSeq".into()));
    }
    if let Some(seal_before_ms) = input.seal_history_before_ms {
        validate::validate_timestamp_ms(seal_before_ms, "sealHistoryBeforeMs")?;
    }
    let base = match input.snapshot {
        Some(snapshot) => {
            validate::validate_snapshot(&snapshot)?;
            snapshot
        }
        None => EventLogSnapshot::default(),
    };
    let output = compact_prefix_checked_with_seal(
        &base,
        input.events,
        input.compacted_up_to_seq,
        input.seal_history_before_ms,
    )?;
    Ok(serde_json::to_string(&output)?)
}

pub(crate) fn compact_prefix_checked(
    base: &EventLogSnapshot,
    raw_events: Vec<Event>,
    compacted_up_to_seq: i64,
) -> Result<CompactOutput, CoreError> {
    compact_prefix_checked_with_seal(base, raw_events, compacted_up_to_seq, None)
}

fn compact_prefix_checked_with_seal(
    base: &EventLogSnapshot,
    raw_events: Vec<Event>,
    compacted_up_to_seq: i64,
    seal_history_before_ms: Option<i64>,
) -> Result<CompactOutput, CoreError> {
    let events = compaction_candidates(base, raw_events)?;
    let budget = checkpoint_budget(base)?;
    let mut limit = events.len();
    loop {
        let mut output = compact_prefix(
            base,
            events[..limit].to_vec(),
            compacted_up_to_seq,
            seal_history_before_ms,
        )?;
        output
            .uncompacted_event_ids
            .extend(events[limit..].iter().map(|ev| ev.id.clone()));
        output.uncompacted_event_ids.sort();
        if compact_output_fits(&output, budget)? {
            return Ok(output);
        }
        if limit == 0 {
            return Err(snapshot_size_error());
        }
        // A shorter prefix may reopen a sequence gap or lose a dependency.
        limit /= 2;
    }
}

/// Compacts every candidate or fails. Unlike `compact_prefix_checked`, it never retries a shorter
/// prefix, so a caller near the size budget pays for one attempt only.
pub(crate) fn compact_whole_prefix(
    base: &EventLogSnapshot,
    raw_events: Vec<Event>,
    compacted_up_to_seq: i64,
) -> Result<CompactOutput, CoreError> {
    let events = compaction_candidates(base, raw_events)?;
    let output = compact_prefix(base, events, compacted_up_to_seq, None)?;
    if serde_json::to_vec(&output)?.len() > checkpoint_budget(base)? {
        return Err(snapshot_size_error());
    }
    Ok(output)
}

fn compaction_candidates(
    base: &EventLogSnapshot,
    raw_events: Vec<Event>,
) -> Result<Vec<Event>, CoreError> {
    let mut events = validate::validate_and_dedup_events(raw_events)?;
    events.retain(|ev| ev.origin_seq > base.vector_clock.get(&ev.device_id).copied().unwrap_or(0));
    events.sort_by_key(|ev| {
        ev.origin_seq - base.vector_clock.get(&ev.device_id).copied().unwrap_or(0)
    });
    Ok(events)
}

fn compact_output_fits(output: &CompactOutput, budget: usize) -> Result<bool, CoreError> {
    let persisted = serde_json::to_vec(&CompactOutput {
        snapshot: output.snapshot.clone(),
        uncompacted_event_ids: output.uncompacted_event_ids.clone(),
        emitted_segments: Vec::new(),
    })?
    .len();
    if persisted > budget {
        return Ok(false);
    }
    if output.emitted_segments.is_empty() {
        return Ok(true);
    }
    Ok(serde_json::to_vec(output)?.len() <= crate::MAX_INPUT_BYTES)
}

fn checkpoint_budget(base: &EventLogSnapshot) -> Result<usize, CoreError> {
    // Do not strand a legacy checkpoint that already exceeds the peer-pair budget.
    let size = serde_json::to_vec(base)?.len();
    let needs_upgrade_space = base.version == 1
        && serde_json::to_vec(&compact_prefix(
            base,
            Vec::new(),
            base.compacted_up_to_seq,
            None,
        )?)?
        .len()
            > MAX_SNAPSHOT_BYTES;
    Ok(
        if needs_upgrade_space || size + br#"{"snapshot":}"#.len() > MAX_SNAPSHOT_BYTES {
            12 * 1024 * 1024
        } else {
            MAX_SNAPSHOT_BYTES
        },
    )
}

fn replay(mut base: EventLogSnapshot, events: Vec<Event>, now: i64) -> reducer::ReducedLog {
    if base.dependent_events.is_empty() {
        return reducer::apply_events(base, events, now);
    }
    let pending = std::mem::take(&mut base.dependent_events);
    reducer::apply_with_dependencies(base, events, now, pending)
}

fn dependent_timer(action: &EventAction) -> Option<&str> {
    match action {
        EventAction::TimerStart {
            timer_id,
            after_timer_id: Some(_),
            ..
        }
        | EventAction::TimerPause { timer_id, .. }
        | EventAction::TimerResume { timer_id, .. }
        | EventAction::TimerFinish { timer_id }
        | EventAction::TimerCancel { timer_id, .. }
        | EventAction::TimerClear { timer_id }
        | EventAction::TimerRetarget { timer_id, .. } => Some(timer_id),
        _ => None,
    }
}

fn compact_prefix(
    base: &EventLogSnapshot,
    events: Vec<Event>,
    up_to: i64,
    seal_history_before_ms: Option<i64>,
) -> Result<CompactOutput, CoreError> {
    let (safe_clock, compactable, uncompacted_event_ids, unresolved_ids) =
        partition_safe_compaction_prefix(base, events);
    let compaction_horizon = compactable
        .iter()
        .map(|ev| ev.at_ms)
        .max()
        .unwrap_or(base.compacted_at_ms)
        .max(base.compacted_at_ms);
    let (state, independent) = split_dependent_events(base, compactable, &unresolved_ids);
    let mut reduced = reducer::apply_events(state, independent, compaction_horizon);
    reduced.state.vector_clock = safe_clock;
    reduced.state.compacted_up_to_seq = reduced.state.compacted_up_to_seq.max(up_to);
    reduced.state.compacted_at_ms = reduced.state.compacted_at_ms.max(compaction_horizon);
    let emitted_segments = match seal_history_before_ms {
        Some(cutoff) => segments::seal_closed_sessions(&mut reduced.state, cutoff)?,
        None => Vec::new(),
    };
    reduced.state.version = model::snapshot_version_for(&reduced.state);
    Ok(CompactOutput {
        snapshot: reduced.state,
        uncompacted_event_ids,
        emitted_segments,
    })
}

fn split_dependent_events(
    base: &EventLogSnapshot,
    compactable: Vec<Event>,
    unresolved_ids: &std::collections::BTreeSet<String>,
) -> (EventLogSnapshot, Vec<Event>) {
    // A late parent pause can invalidate the child. Keep only its own timeline replayable.
    // Unresolved controls dated before history sealing are also kept so a late start still replays them.
    let mut state = base.clone();
    let children: std::collections::BTreeSet<_> = state
        .dependent_events
        .values()
        .chain(&compactable)
        .filter_map(|e| match &e.action {
            EventAction::TimerStart {
                timer_id,
                after_timer_id: Some(_),
                ..
            } => Some(timer_id.clone()),
            _ => None,
        })
        .collect();
    let mut independent = Vec::new();
    for event in compactable {
        let keep_dependent = dependent_timer(&event.action)
            .is_some_and(|id| children.contains(id) || unresolved_ids.contains(&event.id));
        if keep_dependent {
            state.dependent_events.insert(event.id.clone(), event);
        } else {
            independent.push(event);
        }
    }
    state.recovered_children.extend(merge::separate_children(
        &mut state.sessions,
        &state.dependent_events,
    ));
    (state, independent)
}

pub(crate) fn merge_snapshots_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: MergeSnapshotsInput = serde_json::from_str(raw)?;
    let snapshot = merge_snapshots_checked(input.left, input.right)?;
    Ok(serde_json::to_string(&CompactOutput {
        snapshot,
        uncompacted_event_ids: Vec::new(),
        emitted_segments: Vec::new(),
    })?)
}

pub(crate) fn merge_snapshots_checked(
    left: EventLogSnapshot,
    right: EventLogSnapshot,
) -> Result<EventLogSnapshot, CoreError> {
    validate::validate_snapshot(&left)?;
    validate::validate_snapshot(&right)?;
    segments::validate_segment_merge(&left, &right)?;
    for (id, event) in &left.dependent_events {
        if right
            .dependent_events
            .get(id)
            .is_some_and(|other| !validate::same_canonical_event(event, other))
        {
            return Err(CoreError::InvalidInput(
                "conflicting dependent event".into(),
            ));
        }
    }
    let budget = checkpoint_budget(&left)?.max(checkpoint_budget(&right)?);
    let snapshot = if merge::is_sealed(&left) || merge::is_sealed(&right) {
        merge::merge_sealed_snapshots(left, right)?
    } else {
        merge::merge_snapshots(left, right)
    };
    let encoded_len = serde_json::to_vec(&CompactOutput {
        snapshot: snapshot.clone(),
        uncompacted_event_ids: Vec::new(),
        emitted_segments: Vec::new(),
    })?
    .len();
    if encoded_len > budget {
        return Err(snapshot_size_error());
    }
    Ok(snapshot)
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

fn snapshot_size_error() -> CoreError {
    CoreError::InvalidInput("compacted snapshot exceeds maximum reopenable size".into())
}

fn partition_safe_compaction_prefix(
    base: &EventLogSnapshot,
    events: Vec<Event>,
) -> (
    VectorClock,
    Vec<Event>,
    Vec<String>,
    std::collections::BTreeSet<String>,
) {
    let empty_outcomes = BTreeMap::new();
    let mut safe_clock = compute_contiguous_safe_clock(
        &base.vector_clock,
        base.history_sealed_before_ms,
        &events,
        &empty_outcomes,
    );
    let last_outcomes = loop {
        let candidate: Vec<Event> = events
            .iter()
            .filter(|ev| is_in_clock_prefix(&base.vector_clock, &safe_clock, ev))
            .cloned()
            .collect();
        let probe_horizon = candidate
            .iter()
            .map(|ev| ev.at_ms)
            .max()
            .unwrap_or(base.compacted_at_ms)
            .max(base.compacted_at_ms);
        let probe = replay(base.clone(), candidate.clone(), probe_horizon);
        let next_clock = compute_contiguous_safe_clock(
            &base.vector_clock,
            base.history_sealed_before_ms,
            &candidate,
            &probe.outcomes,
        );
        if next_clock == safe_clock {
            break probe.outcomes;
        }
        safe_clock = next_clock;
    };
    let unresolved_ids = last_outcomes
        .into_iter()
        .filter(|(_, outcome)| reducer::is_unresolved_dependency(Some(outcome)))
        .map(|(id, _)| id)
        .collect();
    let (compactable, uncompacted): (Vec<Event>, Vec<Event>) = events
        .into_iter()
        .partition(|ev| is_in_clock_prefix(&base.vector_clock, &safe_clock, ev));
    let uncompacted_ids = uncompacted.into_iter().map(|ev| ev.id).collect();
    (safe_clock, compactable, uncompacted_ids, unresolved_ids)
}

fn is_in_clock_prefix(base: &VectorClock, safe: &VectorClock, ev: &Event) -> bool {
    let base_seq = base.get(&ev.device_id).copied().unwrap_or(0);
    let safe_seq = safe.get(&ev.device_id).copied().unwrap_or(0);
    ev.origin_seq <= base_seq || ev.origin_seq <= safe_seq
}

fn compute_contiguous_safe_clock(
    base_clock: &VectorClock,
    sealed_before_ms: i64,
    events: &[Event],
    outcomes: &BTreeMap<String, EventOutcome>,
) -> VectorClock {
    let mut by_device: BTreeMap<&str, Vec<&Event>> = BTreeMap::new();
    for ev in events {
        by_device.entry(ev.device_id.as_str()).or_default().push(ev);
    }
    let mut safe_clock = base_clock.clone();
    for (device_id, mut list) in by_device {
        list.sort_by_key(|ev| ev.origin_seq);
        let mut head = safe_clock.get(device_id).copied().unwrap_or(0);
        for ev in list {
            if ev.origin_seq <= head {
                continue;
            }
            let unresolved =
                sealed_before_ms == 0 && reducer::is_unresolved_dependency(outcomes.get(&ev.id));
            if ev.origin_seq != head + 1 || matches!(ev.action, EventAction::Unknown) || unresolved
            {
                break;
            }
            head = ev.origin_seq;
        }
        if head > 0 {
            safe_clock.insert(device_id.to_owned(), head);
        }
    }
    safe_clock
}

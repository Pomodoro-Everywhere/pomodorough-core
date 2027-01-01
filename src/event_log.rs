use std::collections::{BTreeMap, BTreeSet};

use crate::{CoreError, check_input_len};

mod archive;
mod batch_validate;
mod engine;
mod merge;
pub(crate) mod model;
mod project;
mod reducer;
mod restore;
mod sealing;
mod seed;
mod segments;
mod task_renames;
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
        "eventLog.seedSnapshot.v1" => Some(seed::seed_snapshot_v1_json(input)),
        "eventLog.projectSegments.v1" => Some(segments::project_segments_v1_json(input)),
        _ => engine::dispatch_engine_operation(operation, input),
    }
}

#[cfg(test)]
mod tests;

use archive::SegmentPool;
use model::{
    CompactInput, CompactOutput, Event, EventAction, EventLogSnapshot, EventOutcome,
    MAX_SAFE_INTEGER, MAX_SNAPSHOT_BYTES, MergeSnapshotsInput, PlanPeerDeltaInput, ReduceInput,
    VectorClock,
};
use restore::Restoration;
use sealing::SealRequest;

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
    let pool = input.segments.map(SegmentPool::verified).transpose()?;
    let restoration = Restoration::of(base, pool.as_ref())?;
    let events = validate::validate_and_dedup_events(input.events)?;
    let required_segment_ids = restoration.required_segment_ids(&events);
    let base = restoration.base;
    let (_, complete) = contiguous_clock(&base.vector_clock, &events);
    let fingerprint = if input.include_fingerprint && complete {
        Some(projection_fingerprint(&base, &events)?)
    } else {
        None
    };
    let reduced = replay(base, events, input.now_ms);
    let mut output = project::project_reduced(reduced)?;
    // A held event is missing from the projection, so peers could not compare it.
    output.fingerprint = fingerprint.filter(|_| output.history_required_event_ids.is_empty());
    output.history_required_segment_ids = required_segment_ids;
    Ok(serde_json::to_string(&output)?)
}

pub(crate) fn contiguous_clock<'a>(
    base: &VectorClock,
    events: impl IntoIterator<Item = &'a Event>,
) -> (VectorClock, bool) {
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
    let pool = input.segments.map(SegmentPool::verified).transpose()?;
    let output = compact_with_segments(
        base,
        input.events,
        input.compacted_up_to_seq,
        input.seal_history_before_ms,
        pool.as_ref(),
    )?;
    Ok(serde_json::to_string(&output)?)
}

pub(crate) fn compact_prefix_checked(
    base: &EventLogSnapshot,
    raw_events: Vec<Event>,
    compacted_up_to_seq: i64,
) -> Result<CompactOutput, CoreError> {
    let budget = checkpoint_budget(base)?;
    compact_within_budget(base, raw_events, compacted_up_to_seq, None, &[], budget)
}

/// Compacts a snapshot after restoring sealed sessions from `pool`, then seals them again.
fn compact_with_segments(
    stored: EventLogSnapshot,
    raw_events: Vec<Event>,
    compacted_up_to_seq: i64,
    seal_history_before_ms: Option<i64>,
    pool: Option<&SegmentPool>,
) -> Result<CompactOutput, CoreError> {
    let budget = checkpoint_budget(&stored)?;
    let floor_ms = stored.history_sealed_before_ms;
    let restoration = Restoration::of(stored, pool)?;
    let required_segment_ids = restoration.required_segment_ids(&raw_events);
    let base = restoration.base;
    let restored = base.history_sealed_before_ms < floor_ms;
    let request =
        seal_history_before_ms
            .or(restored.then_some(floor_ms))
            .map(|requested_before_ms| SealRequest {
                requested_before_ms,
                floor_ms,
                restored: pool.filter(|_| restored),
            });
    compact_within_budget(
        &base,
        raw_events,
        compacted_up_to_seq,
        request.as_ref(),
        &required_segment_ids,
        budget,
    )
}

fn compact_within_budget(
    base: &EventLogSnapshot,
    raw_events: Vec<Event>,
    compacted_up_to_seq: i64,
    seal: Option<&SealRequest>,
    required_segment_ids: &[String],
    budget: usize,
) -> Result<CompactOutput, CoreError> {
    let events = compaction_candidates(base, raw_events)?;
    let mut limit = events.len();
    loop {
        let mut output = compact_prefix(base, events.clone(), limit, compacted_up_to_seq, seal)?;
        output.uncompacted_event_ids.sort();
        output.history_required_segment_ids = required_segment_ids.to_vec();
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
    let limit = events.len();
    let output = compact_prefix(base, events, limit, compacted_up_to_seq, None)?;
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
        history_required_segment_ids: Vec::new(),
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
            0,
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
    mut candidates: Vec<Event>,
    limit: usize,
    up_to: i64,
    seal: Option<&SealRequest>,
) -> Result<CompactOutput, CoreError> {
    let beyond_limit = candidates.split_off(limit);
    let (safe_clock, compactable, mut held) = partition_safe_compaction_prefix(base, candidates);
    held.extend(beyond_limit);
    let compaction_horizon = compactable
        .iter()
        .map(|ev| ev.at_ms)
        .max()
        .unwrap_or(base.compacted_at_ms)
        .max(base.compacted_at_ms);
    let (state, independent) = split_dependent_events(base, compactable);
    let mut reduced = reducer::apply_events(state, independent, compaction_horizon);
    reduced.state.vector_clock = safe_clock;
    reduced.state.compacted_up_to_seq = reduced.state.compacted_up_to_seq.max(up_to);
    reduced.state.compacted_at_ms = reduced.state.compacted_at_ms.max(compaction_horizon);
    let emitted_segments = match seal {
        Some(request) => sealing::seal_closed_sessions(&mut reduced.state, request, &held)?,
        None => Vec::new(),
    };
    reduced.state.version = model::snapshot_version_for(&reduced.state);
    if merge::is_sealed(&reduced.state) {
        let requested = reduced.state.compacted_up_to_seq;
        reduced.state.compacted_up_to_seq = covered_up_to_seq(requested, &held);
    }
    Ok(CompactOutput {
        snapshot: reduced.state,
        uncompacted_event_ids: held.into_iter().map(|ev| ev.id).collect(),
        emitted_segments,
        history_required_segment_ids: Vec::new(),
    })
}

/// The highest requested server `seq` below every event the checkpoint does not include.
///
/// The first sealing can lower it, because an unsealed checkpoint may report a `seq` past an event
/// that it holds back. A sealed checkpoint never does, so later sealings only raise it.
fn covered_up_to_seq(requested: i64, held: &[Event]) -> i64 {
    held.iter()
        .filter_map(|event| event.seq)
        .map(|seq| seq - 1)
        .fold(requested, i64::min)
        .max(0)
}

fn split_dependent_events(
    base: &EventLogSnapshot,
    compactable: Vec<Event>,
) -> (EventLogSnapshot, Vec<Event>) {
    // A late parent pause can invalidate the child. Keep only its own timeline replayable.
    let mut state = base.clone();
    let children: BTreeSet<_> = state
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
        if dependent_timer(&event.action).is_some_and(|id| children.contains(id)) {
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
    let output = match input.segments {
        Some(segments) => {
            let pool = SegmentPool::verified(segments)?;
            merge_with_segments(input.left, input.right, &pool)?
        }
        None => CompactOutput {
            snapshot: merge_snapshots_checked(input.left, input.right)?,
            uncompacted_event_ids: Vec::new(),
            emitted_segments: Vec::new(),
            history_required_segment_ids: Vec::new(),
        },
    };
    Ok(serde_json::to_string(&output)?)
}

pub(crate) fn merge_snapshots_checked(
    left: EventLogSnapshot,
    right: EventLogSnapshot,
) -> Result<EventLogSnapshot, CoreError> {
    let budget = validate_merge(&left, &right)?;
    let snapshot = if merge::is_sealed(&left) || merge::is_sealed(&right) {
        merge::merge_sealed_snapshots(left, right)?
    } else {
        merge::merge_snapshots(left, right)
    };
    let output = CompactOutput {
        snapshot,
        uncompacted_event_ids: Vec::new(),
        emitted_segments: Vec::new(),
        history_required_segment_ids: Vec::new(),
    };
    if serde_json::to_vec(&output)?.len() > budget {
        return Err(snapshot_size_error());
    }
    Ok(output.snapshot)
}

/// Joins sealed snapshots like unsealed ones, then seals the result at the later cutoff.
fn merge_with_segments(
    left: EventLogSnapshot,
    right: EventLogSnapshot,
    pool: &SegmentPool,
) -> Result<CompactOutput, CoreError> {
    let budget = validate_merge(&left, &right)?;
    pool.require_all_used(&[&left, &right])?;
    let floor_ms = left
        .history_sealed_before_ms
        .max(right.history_sealed_before_ms);
    let sealed_up_to_seq = merge::sealed_up_to_seq(&left, &right);
    let left = archive::hydrate(left, pool)?;
    let right = archive::hydrate(right, pool)?;
    validate_dependent_events(&left, &right)?;
    let mut snapshot = merge::merge_snapshots(left, right);
    let request = SealRequest {
        requested_before_ms: floor_ms,
        floor_ms,
        restored: Some(pool),
    };
    let emitted_segments = sealing::seal_closed_sessions(&mut snapshot, &request, &[])?;
    if merge::is_sealed(&snapshot) {
        snapshot.compacted_up_to_seq = sealed_up_to_seq;
    }
    let output = CompactOutput {
        snapshot,
        uncompacted_event_ids: Vec::new(),
        emitted_segments,
        history_required_segment_ids: Vec::new(),
    };
    if !compact_output_fits(&output, budget)? {
        return Err(snapshot_size_error());
    }
    Ok(output)
}

/// Checks both sides and returns the size budget for the joined snapshot.
fn validate_merge(left: &EventLogSnapshot, right: &EventLogSnapshot) -> Result<usize, CoreError> {
    validate::validate_snapshot(left)?;
    validate::validate_snapshot(right)?;
    segments::validate_segment_merge(left, right)?;
    validate_dependent_events(left, right)?;
    Ok(checkpoint_budget(left)?.max(checkpoint_budget(right)?))
}

fn validate_dependent_events(
    left: &EventLogSnapshot,
    right: &EventLogSnapshot,
) -> Result<(), CoreError> {
    let conflicting = left.dependent_events.iter().any(|(id, event)| {
        right
            .dependent_events
            .get(id)
            .is_some_and(|other| !validate::same_canonical_event(event, other))
    });
    if conflicting {
        return Err(CoreError::InvalidInput(
            "conflicting dependent event".into(),
        ));
    }
    Ok(())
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
) -> (VectorClock, Vec<Event>, Vec<Event>) {
    let empty_outcomes = BTreeMap::new();
    let mut safe_clock =
        compute_contiguous_safe_clock(&base.vector_clock, &events, &empty_outcomes);
    loop {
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
        let next_clock =
            compute_contiguous_safe_clock(&base.vector_clock, &candidate, &probe.outcomes);
        if next_clock == safe_clock {
            break;
        }
        safe_clock = next_clock;
    }
    let (compactable, held) = events
        .into_iter()
        .partition(|ev| is_in_clock_prefix(&base.vector_clock, &safe_clock, ev));
    (safe_clock, compactable, held)
}

fn is_in_clock_prefix(base: &VectorClock, safe: &VectorClock, ev: &Event) -> bool {
    let base_seq = base.get(&ev.device_id).copied().unwrap_or(0);
    let safe_seq = safe.get(&ev.device_id).copied().unwrap_or(0);
    ev.origin_seq <= base_seq || ev.origin_seq <= safe_seq
}

fn compute_contiguous_safe_clock(
    base_clock: &VectorClock,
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
            if ev.origin_seq != head + 1
                || matches!(ev.action, EventAction::Unknown)
                || reducer::is_unresolved_dependency(outcomes.get(&ev.id))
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

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{CoreError, check_input_len};

use super::super::model::{Event, PlanPeerDeltaInput, VectorClock};
use super::super::{
    compact_prefix_checked, contiguous_clock, merge, merge_snapshots_checked, validate,
};
use super::http::{advance_origin_seq, prune_covered, snapshot_clock};
use super::model::{
    DEFAULT_ACTIVE_WINDOW_MS, DEFAULT_COMPACT_TRIGGER, DEFAULT_MAX_UNCOMPACTED, DEFAULT_MIN_TAIL,
    EngineCompactionPolicy, EngineState, IrohDelta, IrohHello, PeerCursor,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VectorClockInput {
    state: EngineState,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VectorClockOutput {
    vector_clock: VectorClock,
    compacted_clock: VectorClock,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildIrohHelloInput {
    state: EngineState,
    room_id: String,
    #[serde(default)]
    key_epoch: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BuildIrohHelloOutput {
    hello: IrohHello,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildIrohDeltaInput {
    state: EngineState,
    room_id: String,
    remote_hello: IrohHello,
    #[serde(default)]
    key_epoch: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BuildIrohDeltaOutput {
    delta: IrohDelta,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApplyIrohDeltaInput {
    state: EngineState,
    delta: IrohDelta,
    now_ms: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApplyIrohDeltaOutput {
    state: EngineState,
    accepted_count: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MaybeCompactInput {
    state: EngineState,
    now_ms: i64,
    #[serde(default)]
    policy: Option<EngineCompactionPolicy>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MaybeCompactOutput {
    state: EngineState,
    compacted: bool,
}

pub(crate) fn vector_clock_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: VectorClockInput = serde_json::from_str(raw)?;
    let compacted_clock = snapshot_clock(&input.state.snapshot);
    let vector_clock = current_vector_clock(&input.state);
    Ok(serde_json::to_string(&VectorClockOutput {
        vector_clock,
        compacted_clock,
    })?)
}

pub(crate) fn build_iroh_hello_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: BuildIrohHelloInput = serde_json::from_str(raw)?;
    let hello = IrohHello {
        msg_type: "event_log_hello".into(),
        room_id: input.room_id,
        device_id: input.state.device_id.clone(),
        vector_clock: current_vector_clock(&input.state),
        compacted_clock: snapshot_clock(&input.state.snapshot),
        key_epoch: input.key_epoch,
    };
    Ok(serde_json::to_string(&BuildIrohHelloOutput { hello })?)
}

pub(crate) fn build_iroh_delta_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: BuildIrohDeltaInput = serde_json::from_str(raw)?;
    validate::validate_vector_clock(&input.remote_hello.vector_clock)?;
    validate::validate_vector_clock(&input.remote_hello.compacted_clock)?;
    let local_clock = current_vector_clock(&input.state);
    let local_compacted = snapshot_clock(&input.state.snapshot);
    let remote_clock = input.remote_hello.vector_clock.clone();
    let plan = merge::plan_peer_delta(PlanPeerDeltaInput {
        local_clock: local_clock.clone(),
        local_compacted_clock: local_compacted.clone(),
        remote_clock: input.remote_hello.vector_clock,
        remote_compacted_clock: input.remote_hello.compacted_clock,
    });
    let mut events: Vec<Event> = merged_events(&input.state)
        .into_iter()
        .filter(|ev| {
            let floor = plan
                .send_after
                .get(&ev.device_id)
                .copied()
                .unwrap_or_else(|| remote_clock.get(&ev.device_id).copied().unwrap_or(0));
            ev.origin_seq > floor
        })
        .collect();
    events.sort_by(|a, b| {
        a.device_id
            .cmp(&b.device_id)
            .then_with(|| a.origin_seq.cmp(&b.origin_seq))
            .then_with(|| a.id.cmp(&b.id))
    });
    let delta = IrohDelta {
        msg_type: "event_log_delta".into(),
        room_id: input.room_id,
        device_id: input.state.device_id,
        snapshot: if plan.send_snapshot {
            input.state.snapshot
        } else {
            None
        },
        events,
        vector_clock: local_clock,
        compacted_clock: local_compacted,
        key_epoch: input.key_epoch,
    };
    Ok(serde_json::to_string(&BuildIrohDeltaOutput { delta })?)
}

pub(crate) fn apply_iroh_delta_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: ApplyIrohDeltaInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    validate::validate_vector_clock(&input.delta.vector_clock)?;
    validate::validate_vector_clock(&input.delta.compacted_clock)?;
    if let Some(incoming) = input.delta.snapshot {
        validate::validate_snapshot(&incoming)?;
        input.state.snapshot = Some(match input.state.snapshot.take() {
            Some(existing) => merge_snapshots_checked(existing, incoming)?,
            None => incoming,
        });
        if let Some(snap) = &input.state.snapshot {
            input.state.max_at_ms = input.state.max_at_ms.max(snap.compacted_at_ms);
        }
        prune_covered(&mut input.state, false);
    }
    let accepted_count = merge_incoming_peer_events(&mut input.state, input.delta.events)?;
    if !input.delta.device_id.is_empty() {
        input.state.peer_cursors.insert(
            input.delta.device_id,
            PeerCursor {
                vector_clock: input.delta.vector_clock,
                last_seen_at_ms: input.now_ms,
            },
        );
    }
    advance_origin_seq(&mut input.state, None);
    Ok(serde_json::to_string(&ApplyIrohDeltaOutput {
        state: input.state,
        accepted_count,
    })?)
}

fn merge_incoming_peer_events(
    state: &mut EngineState,
    events: Vec<Event>,
) -> Result<usize, CoreError> {
    let compacted = snapshot_clock(&state.snapshot);
    let mut accepted_count = 0usize;
    for mut ev in events {
        validate::validate_event(&ev)?;
        if ev.origin_seq <= compacted.get(&ev.device_id).copied().unwrap_or(0) {
            continue;
        }
        if let Some(existing) = state.synced_events.get(&ev.id) {
            if !validate::same_canonical_event(existing, &ev) {
                return Err(CoreError::InvalidInput(format!(
                    "conflicting duplicate peer event id: {}",
                    ev.id
                )));
            }
            // Preserve server-assigned seq if already confirmed over HTTP.
            ev.seq = existing.seq.or(ev.seq);
        } else {
            accepted_count += 1;
        }
        state.max_at_ms = state.max_at_ms.max(ev.at_ms);
        state.synced_events.insert(ev.id.clone(), ev);
    }
    Ok(accepted_count)
}

pub(crate) fn maybe_compact_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: MaybeCompactInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    let candidates =
        select_compaction_candidates(&input.state, input.now_ms, input.policy.as_ref());
    if candidates.is_empty() {
        return Ok(serde_json::to_string(&MaybeCompactOutput {
            state: input.state,
            compacted: false,
        })?);
    }
    let base = match input.state.snapshot.clone() {
        Some(snap) => {
            validate::validate_snapshot(&snap)?;
            snap
        }
        None => Default::default(),
    };
    let up_to_seq = safe_compacted_seq(&base, &input.state, &candidates);
    let out = compact_prefix_checked(&base, candidates, up_to_seq)?;
    if out.snapshot.vector_clock == base.vector_clock {
        return Ok(serde_json::to_string(&MaybeCompactOutput {
            state: input.state,
            compacted: false,
        })?);
    }
    input.state.snapshot = Some(out.snapshot);
    prune_covered(&mut input.state, false);
    Ok(serde_json::to_string(&MaybeCompactOutput {
        state: input.state,
        compacted: true,
    })?)
}

fn select_compaction_candidates(
    state: &EngineState,
    now_ms: i64,
    pol: Option<&EngineCompactionPolicy>,
) -> Vec<Event> {
    let trigger = pol
        .and_then(|p| p.trigger_row_count)
        .unwrap_or(DEFAULT_COMPACT_TRIGGER);
    let min_tail = pol
        .and_then(|p| p.min_tail_events)
        .unwrap_or(DEFAULT_MIN_TAIL);
    let hard_cap = pol
        .and_then(|p| p.max_uncompacted_rows)
        .unwrap_or(DEFAULT_MAX_UNCOMPACTED);
    let active_window = pol
        .and_then(|p| p.active_window_ms)
        .unwrap_or(DEFAULT_ACTIVE_WINDOW_MS);
    let mut synced: Vec<Event> = state.synced_events.values().cloned().collect();
    if synced.len() < trigger || synced.len() <= min_tail {
        return Vec::new();
    }
    synced.sort_by(|a, b| a.at_ms.cmp(&b.at_ms).then_with(|| a.id.cmp(&b.id)));
    let force = synced.len() >= hard_cap;
    let safe_clock = (!force).then(|| peer_safe_clock(state, now_ms, active_window));
    synced
        .into_iter()
        .take(state.synced_events.len() - min_tail)
        .filter(|ev| {
            force
                || ev.origin_seq
                    <= safe_clock
                        .as_ref()
                        .and_then(|c| c.get(&ev.device_id))
                        .copied()
                        .unwrap_or(0)
        })
        .collect()
}

fn safe_compacted_seq(
    base: &super::super::model::EventLogSnapshot,
    state: &EngineState,
    candidates: &[Event],
) -> i64 {
    let candidate_ids: BTreeSet<&str> = candidates.iter().map(|ev| ev.id.as_str()).collect();
    let min_remaining_seq = state
        .synced_events
        .values()
        .filter(|ev| !candidate_ids.contains(ev.id.as_str()))
        .filter_map(|ev| ev.seq)
        .min()
        .unwrap_or(i64::MAX);
    let max_candidate_seq = candidates
        .iter()
        .filter_map(|ev| ev.seq)
        .filter(|&seq| seq < min_remaining_seq)
        .max()
        .unwrap_or(0);
    base.compacted_up_to_seq.max(max_candidate_seq)
}

fn peer_safe_clock(state: &EngineState, now_ms: i64, active_window: i64) -> VectorClock {
    let cutoff = now_ms.saturating_sub(active_window);
    let active: Vec<&PeerCursor> = state
        .peer_cursors
        .values()
        .filter(|cursor| cursor.last_seen_at_ms >= cutoff)
        .collect();
    current_vector_clock(state)
        .into_iter()
        .map(|(dev, seq)| {
            let bound = active.iter().fold(seq, |acc, peer| {
                acc.min(peer.vector_clock.get(&dev).copied().unwrap_or(0))
            });
            (dev, bound)
        })
        .collect()
}

fn current_vector_clock(state: &EngineState) -> VectorClock {
    let base = snapshot_clock(&state.snapshot);
    let events = merged_events(state);
    contiguous_clock(&base, &events).0
}

fn merged_events(state: &EngineState) -> Vec<Event> {
    let mut by_id: BTreeMap<&str, &Event> = BTreeMap::new();
    for ev in state.synced_events.values() {
        by_id.insert(ev.id.as_str(), ev);
    }
    for ev in state.pending_events.values() {
        by_id.insert(ev.id.as_str(), ev);
    }
    by_id.into_values().cloned().collect()
}

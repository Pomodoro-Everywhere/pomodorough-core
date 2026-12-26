use std::collections::BTreeMap;

use super::model::{
    EventLogSnapshot, PlanPeerDeltaInput, PlanPeerDeltaOutput, SNAPSHOT_VERSION, SnapshotSession,
    VectorClock, VersionKey,
};

/// Commutative, associative, idempotent CRDT join of two compacted snapshots.
pub(crate) fn merge_snapshots(left: EventLogSnapshot, right: EventLogSnapshot) -> EventLogSnapshot {
    let vector_clock = merge_clocks(&left.vector_clock, &right.vector_clock);
    let sessions = merge_sessions(left.sessions, right.sessions);
    let current_cleared_version = left
        .current_cleared_version
        .max(right.current_cleared_version);
    let current_timer_id = select_current_timer(
        left.current_timer_id,
        right.current_timer_id,
        &sessions,
        &current_cleared_version,
    );
    EventLogSnapshot {
        version: SNAPSHOT_VERSION,
        compacted_up_to_seq: left.compacted_up_to_seq.max(right.compacted_up_to_seq),
        compacted_at_ms: left.compacted_at_ms.max(right.compacted_at_ms),
        vector_clock,
        current_timer_id,
        current_cleared_version,
        tasks: merge_lww_map(left.tasks, right.tasks, |item| &item.version),
        renames: merge_lww_map(left.renames, right.renames, |item| &item.version),
        completions: merge_lww_map(left.completions, right.completions, |item| &item.version),
        plans: merge_lww_map(left.plans, right.plans, |item| &item.version),
        durations: merge_lww_map(left.durations, right.durations, |item| &item.version),
        auto_start: pick_newer(left.auto_start, right.auto_start, |item| &item.version),
        selected_task: pick_newer(left.selected_task, right.selected_task, |item| {
            &item.version
        }),
        sessions,
    }
}

pub(crate) fn plan_peer_delta(input: PlanPeerDeltaInput) -> PlanPeerDeltaOutput {
    let send_snapshot = input
        .local_compacted_clock
        .iter()
        .any(|(device_id, &seq)| seq > input.remote_clock.get(device_id).copied().unwrap_or(0));
    let request_snapshot = input
        .remote_compacted_clock
        .iter()
        .any(|(device_id, &seq)| seq > input.local_clock.get(device_id).copied().unwrap_or(0));
    let mut send_after = BTreeMap::new();
    for (device_id, &local_seq) in &input.local_clock {
        let remote_seq = input.remote_clock.get(device_id).copied().unwrap_or(0);
        if local_seq <= remote_seq {
            continue;
        }
        let compacted_seq = input
            .local_compacted_clock
            .get(device_id)
            .copied()
            .unwrap_or(0);
        let floor = if send_snapshot {
            remote_seq.max(compacted_seq)
        } else {
            remote_seq
        };
        if local_seq > floor {
            send_after.insert(device_id.clone(), floor);
        }
    }
    PlanPeerDeltaOutput {
        send_snapshot,
        send_after,
        request_snapshot,
    }
}

fn merge_clocks(left: &VectorClock, right: &VectorClock) -> VectorClock {
    let mut merged = left.clone();
    for (device_id, &seq) in right {
        let entry = merged.entry(device_id.clone()).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
    }
    merged
}

fn merge_lww_map<V>(
    mut left: BTreeMap<String, V>,
    right: BTreeMap<String, V>,
    version: impl Fn(&V) -> &VersionKey,
) -> BTreeMap<String, V> {
    for (key, candidate) in right {
        let replace = left
            .get(&key)
            .is_none_or(|existing| version(&candidate) > version(existing));
        if replace {
            left.insert(key, candidate);
        }
    }
    left
}

fn pick_newer<V>(left: V, right: V, version: impl Fn(&V) -> &VersionKey) -> V {
    if version(&right) > version(&left) {
        right
    } else {
        left
    }
}

fn merge_sessions(
    mut left: BTreeMap<String, SnapshotSession>,
    right: BTreeMap<String, SnapshotSession>,
) -> BTreeMap<String, SnapshotSession> {
    for (timer_id, candidate) in right {
        let replace = left
            .get(&timer_id)
            .is_none_or(|existing| session_rank(&candidate) > session_rank(existing));
        if replace {
            left.insert(timer_id, candidate);
        }
    }
    left
}

fn session_rank(session: &SnapshotSession) -> (&VersionKey, u8, i64) {
    let terminal_rank = match session.status.as_str() {
        "completed" => 3,
        "cancelled" => 2,
        "superseded" => 1,
        _ => 0,
    };
    (
        &session.last_version,
        terminal_rank,
        session.elapsed_at_anchor_ms,
    )
}

fn select_current_timer(
    left_id: Option<String>,
    right_id: Option<String>,
    sessions: &BTreeMap<String, SnapshotSession>,
    cleared_version: &VersionKey,
) -> Option<String> {
    [left_id, right_id]
        .into_iter()
        .flatten()
        .filter_map(|id| {
            let session = sessions.get(&id)?;
            (session.last_version > *cleared_version).then_some((session.last_version.clone(), id))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, id)| id)
}

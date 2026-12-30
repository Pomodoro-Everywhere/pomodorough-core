use std::collections::{BTreeMap, BTreeSet};

use crate::CoreError;

use super::dependent_timer;
use super::model::{
    Event, EventAction, EventLogSnapshot, PlanPeerDeltaInput, PlanPeerDeltaOutput,
    SnapshotSelectedTask, SnapshotSession, VectorClock, VersionKey, snapshot_version_for,
    strip_unsealed_v3_provenance,
};
use super::reducer::{effective_activation_version, effective_task_version, resolve_rename_target};
use super::timeline::Replay;

struct SealedIndex {
    sealed: bool,
    clock: VectorClock,
    sessions: BTreeSet<String>,
    dep_events: BTreeSet<String>,
    dep_timers: BTreeSet<String>,
    recovered_timers: BTreeSet<String>,
}

impl SealedIndex {
    fn from_snapshot(snapshot: &EventLogSnapshot) -> Self {
        let dep_timers = snapshot
            .dependent_events
            .values()
            .filter_map(|ev| dependent_timer(&ev.action).map(str::to_owned))
            .collect();
        let recovered_timers = snapshot
            .recovered_children
            .values()
            .map(|session| session.timer_id.clone())
            .collect();
        Self {
            sealed: snapshot.history_sealed_before_ms > 0,
            clock: snapshot.vector_clock.clone(),
            sessions: snapshot.sessions.keys().cloned().collect(),
            dep_events: snapshot.dependent_events.keys().cloned().collect(),
            dep_timers,
            recovered_timers,
        }
    }

    fn sealed_session(
        &self,
        session: &SnapshotSession,
        peer_clock: &VectorClock,
    ) -> Result<bool, CoreError> {
        if !self.sealed
            || self.sessions.contains(&session.timer_id)
            || self.dep_timers.contains(&session.timer_id)
            || self.recovered_timers.contains(&session.timer_id)
        {
            return Ok(false);
        }
        let start_seen = origin_seen(
            &self.clock,
            peer_clock,
            &session.started_version.device_id,
            session.started_origin_seq,
            "startedOriginSeq",
        )?;
        if !start_seen {
            return Ok(false);
        }
        if !session.explicitly_finished() {
            return Ok(true);
        }
        let finish_seen = origin_seen(
            &self.clock,
            peer_clock,
            &session.last_version.device_id,
            session.finish_origin_seq,
            "finishOriginSeq",
        )?;
        if !finish_seen {
            return Err(CoreError::InvalidInput(
                "cannot merge unseen explicit finish for already-sealed timer".into(),
            ));
        }
        Ok(true)
    }

    fn sealed_dependent_event(&self, ev: &Event) -> bool {
        self.sealed
            && !self.dep_events.contains(&ev.id)
            && dependent_timer(&ev.action).is_none_or(|tid| !self.sessions.contains(tid))
            && ev.origin_seq <= self.clock.get(&ev.device_id).copied().unwrap_or(0)
    }

    fn sealed_dependent_event_ids(
        &self,
        peer: &EventLogSnapshot,
    ) -> Result<BTreeSet<String>, CoreError> {
        if !self.sealed || peer.dependent_events.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut dropped = BTreeSet::new();
        for comp in dependent_event_components(&peer.dependent_events) {
            let covered = comp
                .iter()
                .filter(|id| self.sealed_dependent_event(&peer.dependent_events[*id]))
                .count();
            if covered == comp.len() {
                dropped.extend(comp);
                continue;
            }
            let drops_parent = comp
                .iter()
                .any(|id| match &peer.dependent_events[id].action {
                    EventAction::TimerStart {
                        after_timer_id: Some(parent_id),
                        ..
                    } => peer.sessions.get(parent_id).is_some_and(|p| {
                        self.sealed_session(p, &peer.vector_clock).unwrap_or(false)
                    }),
                    _ => false,
                });
            if covered > 0 || drops_parent {
                return Err(CoreError::InvalidInput(
                    "cannot merge partially sealed dependent timer component".into(),
                ));
            }
        }
        Ok(dropped)
    }
}

fn dependent_event_components(deps: &BTreeMap<String, Event>) -> Vec<Vec<String>> {
    let mut by_timer: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (id, ev) in deps {
        if let Some(tid) = dependent_timer(&ev.action) {
            by_timer.entry(tid).or_default().push(id.as_str());
            adj.entry(tid).or_default();
        }
        if let EventAction::TimerStart {
            timer_id,
            after_timer_id: Some(parent_id),
            ..
        } = &ev.action
        {
            adj.entry(timer_id.as_str())
                .or_default()
                .insert(parent_id.as_str());
            adj.entry(parent_id.as_str())
                .or_default()
                .insert(timer_id.as_str());
        }
    }
    let mut visited = BTreeSet::new();
    let mut out = Vec::new();
    for &start in adj.keys() {
        if !visited.insert(start) {
            continue;
        }
        let mut stack = vec![start];
        let mut ids = Vec::new();
        while let Some(tid) = stack.pop() {
            if let Some(ev_ids) = by_timer.get(tid) {
                ids.extend(ev_ids.iter().map(|s| (*s).to_owned()));
            }
            if let Some(neighbors) = adj.get(tid) {
                for &next in neighbors {
                    if visited.insert(next) {
                        stack.push(next);
                    }
                }
            }
        }
        if !ids.is_empty() {
            out.push(ids);
        }
    }
    out
}

fn origin_seen(
    sealed_clock: &VectorClock,
    peer_clock: &VectorClock,
    device_id: &str,
    origin_seq: Option<i64>,
    field: &str,
) -> Result<bool, CoreError> {
    let sealed_seq = sealed_clock.get(device_id).copied().unwrap_or(0);
    if let Some(seq) = origin_seq {
        return Ok(seq <= sealed_seq);
    }
    if sealed_seq == 0 {
        return Ok(false);
    }
    let peer_seq = peer_clock.get(device_id).copied().unwrap_or(0);
    if peer_seq <= sealed_seq {
        return Ok(true);
    }
    Err(CoreError::InvalidInput(format!(
        "cannot merge sealed snapshot with ambiguous legacy session missing {field}"
    )))
}

pub(crate) fn validate_sealed_merge(
    left: &EventLogSnapshot,
    right: &EventLogSnapshot,
) -> Result<(), CoreError> {
    let left_idx = SealedIndex::from_snapshot(left);
    let right_idx = SealedIndex::from_snapshot(right);
    for session in left
        .sessions
        .values()
        .chain(left.recovered_children.values())
    {
        right_idx.sealed_session(session, &left.vector_clock)?;
    }
    for session in right
        .sessions
        .values()
        .chain(right.recovered_children.values())
    {
        left_idx.sealed_session(session, &right.vector_clock)?;
    }
    right_idx.sealed_dependent_event_ids(left)?;
    left_idx.sealed_dependent_event_ids(right)?;
    Ok(())
}

/// Commutative, associative, idempotent CRDT join of two compacted snapshots.
pub(crate) fn merge_snapshots(left: EventLogSnapshot, right: EventLogSnapshot) -> EventLogSnapshot {
    let left_idx = SealedIndex::from_snapshot(&left);
    let right_idx = SealedIndex::from_snapshot(&right);
    let dropped_left_deps = right_idx
        .sealed_dependent_event_ids(&left)
        .unwrap_or_default();
    let dropped_right_deps = left_idx
        .sealed_dependent_event_ids(&right)
        .unwrap_or_default();
    let vector_clock = merge_clocks(&left.vector_clock, &right.vector_clock);
    let renames = merge_lww_map(left.renames, right.renames, |item| &item.version);
    let current_cleared_version = left
        .current_cleared_version
        .max(right.current_cleared_version);
    let selected_task = merge_selected_task(left.selected_task, right.selected_task, &renames);
    let mut dependent_events: BTreeMap<String, Event> = left
        .dependent_events
        .into_iter()
        .filter(|(id, _)| !dropped_left_deps.contains(id))
        .collect();
    for (id, event) in right.dependent_events {
        if dropped_right_deps.contains(&id) {
            continue;
        }
        dependent_events
            .entry(id)
            .and_modify(|stored| stored.seq = stored.seq.max(event.seq))
            .or_insert(event);
    }
    let mut a: BTreeMap<String, SnapshotSession> = left
        .sessions
        .into_iter()
        .filter(|(_, session)| {
            !right_idx
                .sealed_session(session, &left.vector_clock)
                .unwrap_or(false)
        })
        .collect();
    let mut b: BTreeMap<String, SnapshotSession> = right
        .sessions
        .into_iter()
        .filter(|(_, session)| {
            !left_idx
                .sealed_session(session, &right.vector_clock)
                .unwrap_or(false)
        })
        .collect();
    let left_rec = left
        .recovered_children
        .into_iter()
        .filter(|(_, session)| {
            !right_idx
                .sealed_session(session, &left.vector_clock)
                .unwrap_or(false)
        })
        .collect();
    let right_rec = right
        .recovered_children
        .into_iter()
        .filter(|(_, session)| {
            !left_idx
                .sealed_session(session, &right.vector_clock)
                .unwrap_or(false)
        })
        .collect();
    let mut recovered = merge_sessions(left_rec, right_rec);
    for sessions in [&mut a, &mut b] {
        recovered = merge_sessions(recovered, separate_children(sessions, &dependent_events));
    }
    let mut history_segments = left.history_segments;
    for (id, seg_ref) in right.history_segments {
        history_segments.entry(id).or_insert(seg_ref);
    }
    let history_sealed_before_ms = left
        .history_sealed_before_ms
        .max(right.history_sealed_before_ms);
    let mut snapshot = EventLogSnapshot {
        version: 2,
        compacted_up_to_seq: left.compacted_up_to_seq.max(right.compacted_up_to_seq),
        compacted_at_ms: left.compacted_at_ms.max(right.compacted_at_ms),
        vector_clock,
        current_timer_id: None,
        current_timer_version: VersionKey::default(),
        current_cleared_version,
        tasks: merge_lww_map(left.tasks, right.tasks, |item| &item.version),
        renames,
        completions: merge_lww_map(left.completions, right.completions, |item| &item.version),
        plans: merge_lww_map(left.plans, right.plans, |item| &item.version),
        durations: merge_lww_map(left.durations, right.durations, |item| &item.version),
        auto_start: pick_newer(left.auto_start, right.auto_start, |item| &item.version),
        selected_task,
        sessions: merge_sessions(a, b),
        recovered_children: recovered,
        dependent_events,
        history_sealed_before_ms,
        history_segments,
    };
    snapshot.version = snapshot_version_for(&snapshot);
    strip_unsealed_v3_provenance(&mut snapshot);
    let mut merged = Replay::new(snapshot);
    merged.reconcile();
    merged.into_log()
}

pub(super) fn separate_children(
    sessions: &mut BTreeMap<String, SnapshotSession>,
    pending: &BTreeMap<String, super::model::Event>,
) -> BTreeMap<String, SnapshotSession> {
    let mut children = BTreeMap::new();
    let mut starts: Vec<_> = pending.values().collect();
    starts.sort_by_cached_key(|e| std::cmp::Reverse(VersionKey::from_event(e)));
    for event in starts {
        let super::model::EventAction::TimerStart {
            timer_id,
            after_timer_id: Some(_),
            ..
        } = &event.action
        else {
            continue;
        };
        if sessions
            .get(timer_id)
            .is_some_and(|s| s.started_version == VersionKey::from_event(event))
        {
            if let Some(mut child) = sessions.remove(timer_id) {
                if let Some(mut previous) = child.replaced_sessions.pop() {
                    previous.replaced_sessions = std::mem::take(&mut child.replaced_sessions);
                    let previous = super::reducer::recover_previous(&mut child, previous);
                    sessions.insert(timer_id.clone(), previous);
                }
                children.insert(event.id.clone(), child);
            }
        }
    }
    children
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

fn merge_selected_task(
    left: SnapshotSelectedTask,
    right: SnapshotSelectedTask,
    renames: &BTreeMap<String, super::model::SnapshotRename>,
) -> SnapshotSelectedTask {
    let mut winner = if right.version > left.version {
        right
    } else if left.version > right.version {
        left
    } else if right.task_id > left.task_id {
        right
    } else {
        left
    };
    if let Some(id) = winner.task_id.as_deref() {
        winner.task_id = Some(resolve_rename_target(renames, id).to_owned());
    }
    winner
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
        let merged = match left.remove(&timer_id) {
            Some(existing) => join_session_pair(existing, candidate),
            None => candidate,
        };
        left.insert(timer_id, merged);
    }
    left
}

fn restore_after_finish(old: &mut SnapshotSession, start: &SnapshotSession) {
    if old.explicitly_finished() && old.last_version <= start.started_version {
        old.later_finishes
            .retain(|key| key > &start.started_version);
        if let Some(finish) = old.later_finishes.pop_first() {
            old.anchor_at_ms = finish.at_ms;
            old.ended_at_ms = Some(finish.at_ms);
            old.terminal_event_id = Some(finish.id.clone());
            old.finish_origin_seq = None;
            old.last_version = finish;
        } else if let Some((key, elapsed, _)) = old.observations.last().cloned() {
            if key <= start.started_version {
                return;
            }
            old.last_version = key.clone();
            old.finish_origin_seq = None;
            old.terminal_event_id = None;
            old.ended_at_ms = None;
            if old.cancellations.contains(&key) {
                old.status = "cancelled".to_owned();
                old.last_intent_type = Some("cancel".to_owned());
                old.terminal_event_id = Some(key.id);
                old.ended_at_ms = Some(key.at_ms);
                old.anchor_at_ms = key.at_ms;
                old.elapsed_at_anchor_ms = elapsed;
            } else {
                old.last_activation_version = key;
                old.last_intent_type = None;
            }
        }
    }
}

fn preserve_interruptions(old: &mut SnapshotSession, start: &SnapshotSession) {
    old.retain_legacy_anchor();
    old.prior_starts.insert(old.started_version.clone());
    old.prior_limits
        .insert((old.started_version.clone(), old.elapsed_limit_ms()));
    if !old.legacy_pauses.is_empty()
        || old.inferred_elapsed_ms.is_some()
        || old.incomplete_legacy_terminal()
    {
        old.prior_paused_starts.insert(old.started_version.clone());
    }
    // Legacy finished sessions retain the activation key without its observation.
    if old.last_activation_version > old.started_version
        && old.last_activation_version < start.started_version
    {
        old.prior_controls
            .insert(old.last_activation_version.clone());
    }
    for (key, elapsed, running) in &old.observations {
        if key >= &start.started_version {
            break;
        }
        old.prior_controls.insert(key.clone());
        if *running {
            old.prior_resumes.insert((key.clone(), *elapsed));
        } else {
            old.prior_stops
                .insert((key.clone(), *elapsed, old.cancellations.contains(key)));
        }
    }
    if old.explicitly_finished() && old.last_version < start.started_version {
        old.prior_controls.insert(old.last_version.clone());
        old.prior_finishes.insert(old.last_version.clone());
        for key in old.later_finishes.range(..start.started_version.clone()) {
            old.prior_finishes.insert(key.clone());
            old.prior_controls.insert(key.clone());
        }
    }
    old.task_edits.retain(|(v, _)| v > &start.started_version);
    if !old.task_edits.is_empty() && start.task_edits.is_empty() {
        old.task_edits
            .insert((start.started_version.clone(), start.task_id.clone()));
    }
}

fn retain_replaced_session(old: &mut SnapshotSession) {
    let mut earlier = std::mem::take(&mut old.replaced_sessions);
    let mut previous = old.clone();
    previous.prior_starts.clear();
    previous.prior_limits.clear();
    previous.prior_paused_starts.clear();
    previous.prior_controls.clear();
    previous.prior_finishes.clear();
    previous.prior_resumes.clear();
    previous.prior_stops.clear();
    earlier.push(previous);
    old.replaced_sessions = earlier;
}

fn rebase_controls(old: &mut SnapshotSession, start: &SnapshotSession) {
    old.retain_legacy_anchor();
    retain_replaced_session(old);
    preserve_interruptions(old, start);
    // Retargets apply only to focus sessions, even when ordered after the restart.
    if start.phase != "focus" || old.task_version.is_empty() {
        old.task_id.clone_from(&start.task_id);
        old.task_version = effective_task_version(start);
    }
    restore_after_finish(old, start);
    if old.last_version <= start.started_version {
        return;
    }
    old.retain_legacy_anchor();
    old.started_origin_seq = start.started_origin_seq;
    old.started_version = start.started_version.clone();
    old.legacy_pauses.clear();
    old.inferred_elapsed_ms = None;
    old.started_at_ms = start.started_at_ms;
    old.started_by_device_id
        .clone_from(&start.started_by_device_id);
    old.phase.clone_from(&start.phase);
    old.planned_duration_ms = start.planned_duration_ms;
    old.open_ended = start.open_ended;
    old.observations
        .retain(|(key, _, _)| key > &start.started_version);
    old.cancellations.retain(|key| key > &start.started_version);
    old.legacy_cancellations
        .retain(|key| key > &start.started_version);
    if old.last_activation_version < start.started_version {
        old.last_activation_version = start.started_version.clone();
        if old.status == "superseded" {
            old.last_intent_type = Some("start".to_owned());
        }
    }
    if old.explicitly_finished() {
        old.resolve_finish();
    } else if old.status == "cancelled" {
        old.elapsed_at_anchor_ms = old
            .observations
            .iter()
            .next_back()
            .map_or(old.elapsed_at_anchor_ms, |(_, elapsed, _)| *elapsed)
            .min(old.elapsed_limit_ms());
    } else {
        old.pre_auto_anchor_at_ms = None;
        old.pre_auto_elapsed_ms = None;
        super::reducer::restore_displaced(old);
    }
}

fn align_session_edits(left: &mut SnapshotSession, right: &mut SnapshotSession) {
    // Recover v1 retargets before rebasing filters edits from an earlier session.
    for session in [&mut *left, &mut *right] {
        if session.task_edits.is_empty() && session.task_version > session.started_version {
            session
                .task_edits
                .insert((session.task_version.clone(), session.task_id.clone()));
        }
    }
    match left.started_version.cmp(&right.started_version) {
        std::cmp::Ordering::Greater => rebase_controls(right, left),
        std::cmp::Ordering::Less => rebase_controls(left, right),
        std::cmp::Ordering::Equal => {}
    }
    let needs_baseline = left.started_version == right.started_version
        && (!left.task_edits.is_empty() || !right.task_edits.is_empty());
    for session in [left, right] {
        session.retain_legacy_anchor();
        if needs_baseline
            && session.task_edits.is_empty()
            && effective_task_version(session) == session.started_version
        {
            session
                .task_edits
                .insert((session.started_version.clone(), session.task_id.clone()));
        }
    }
}

pub(super) fn join_session_pair(
    mut left: SnapshotSession,
    mut right: SnapshotSession,
) -> SnapshotSession {
    if left == right {
        return left;
    }
    align_session_edits(&mut left, &mut right);
    let left_task_ver = effective_task_version(&left);
    let right_task_ver = effective_task_version(&right);
    let (task_id, task_version) =
        if (&right_task_ver, &right.task_id) > (&left_task_ver, &left.task_id) {
            (right.task_id.clone(), right_task_ver)
        } else {
            (left.task_id.clone(), left_task_ver)
        };
    let max_act = effective_activation_version(&left).max(effective_activation_version(&right));
    let right_wins = if left.started_version == right.started_version
        && left.explicitly_finished()
        && right.explicitly_finished()
        && left.last_version != right.last_version
    {
        right.last_version < left.last_version
    } else {
        session_rank(&right) > session_rank(&left)
    };
    let (mut winner, mut other) = if right_wins {
        (right, left)
    } else {
        (left, right)
    };
    preserve_displaced_pause(&mut winner, &mut other, &max_act);
    winner.task_id = task_id;
    winner.task_version = task_version;
    merge_observations(&mut winner, other, max_act);
    winner
}

fn preserve_displaced_pause(
    winner: &mut SnapshotSession,
    other: &mut SnapshotSession,
    max_act: &VersionKey,
) {
    if !other.displaced_legacy_pause()
        || winner.started_version != other.started_version
        || winner
            .observations
            .iter()
            .any(|(key, _, _)| key < &winner.last_version)
        || max_act != &winner.started_version
    {
        return;
    }
    if matches!(winner.last_intent_type.as_deref(), Some("start" | "resume")) {
        std::mem::swap(winner, other);
    }
}

fn merge_replaced_sessions(winner: &mut SnapshotSession, other: &mut SnapshotSession) {
    if !other.replaced_sessions.is_empty() {
        let mut previous = BTreeMap::new();
        for session in winner
            .replaced_sessions
            .drain(..)
            .chain(other.replaced_sessions.drain(..))
        {
            let key = session.started_version.clone();
            let merged = match previous.remove(&key) {
                Some(peer) => join_session_pair(peer, session),
                None => session,
            };
            previous.insert(key, merged);
        }
        winner.replaced_sessions = previous.into_values().collect();
    }
    let mut edits = std::collections::BTreeSet::new();
    for previous in &winner.replaced_sessions {
        edits.extend(
            previous
                .task_edits
                .iter()
                .filter(|(key, _)| key > &previous.started_version)
                .cloned(),
        );
    }
    let mut end = &winner.started_version;
    for previous in winner.replaced_sessions.iter_mut().rev() {
        if previous.phase == "focus" {
            for edit in edits.split_off(&(previous.started_version.clone(), None)) {
                if &edit.0 < end {
                    if previous.task_edits.is_empty()
                        && previous.task_version == previous.started_version
                    {
                        previous
                            .task_edits
                            .insert((previous.started_version.clone(), previous.task_id.clone()));
                    }
                    previous.task_edits.insert(edit);
                }
            }
        }
        truncate_replaced_session(previous, end);
        end = &previous.started_version;
    }
}

// Later controls belong to the next incarnation, regardless of merge order.
fn truncate_replaced_session(session: &mut SnapshotSession, end: &VersionKey) {
    super::reducer::restore_natural_completion_if_earlier(session, end.at_ms);
    session.task_edits.retain(|(key, _)| key < end);
    if let Some((version, id)) = session.task_edits.last() {
        session.task_version.clone_from(version);
        session.task_id.clone_from(id);
    } else if &session.task_version >= end {
        session.task_version.clone_from(&session.started_version);
        session.task_id = None;
    }
    if session.task_edits.len() == 1 && session.task_version == session.started_version {
        session.task_edits.clear();
    }
    session.observations.retain(|(key, _, _)| key < end);
    session.cancellations.retain(|key| key < end);
    session.legacy_cancellations.retain(|key| key < end);
    session.later_finishes.retain(|key| key < end);
    if session.last_version >= *end && !session.displaced_legacy_pause() {
        session.inferred_elapsed_ms = session.legacy_elapsed_bound();
        session.pre_auto_anchor_at_ms = None;
        session.pre_auto_elapsed_ms = None;
        session.last_intent_type = None;
        session.last_activation_version = session.observations.last().map_or_else(
            || session.started_version.clone(),
            |(key, _, _)| key.clone(),
        );
        super::reducer::restore_displaced(session);
        if session.cancellations.contains(&session.last_version) {
            session.status = "cancelled".into();
            session.last_intent_type = Some("cancel".into());
            session.terminal_event_id = Some(session.last_version.id.clone());
            session.ended_at_ms = Some(session.last_version.at_ms);
            session.last_activation_version = session
                .observations
                .iter()
                .rev()
                .find(|(key, _, _)| !session.cancellations.contains(key))
                .map_or_else(
                    || session.started_version.clone(),
                    |(key, _, _)| key.clone(),
                );
        }
    }
}

fn merge_finish_evidence(winner: &mut SnapshotSession, other: &SnapshotSession) {
    if other.explicitly_finished() && other.last_version > winner.last_version {
        winner.later_finishes.insert(other.last_version.clone());
    }
    if winner.explicitly_finished() && winner.started_version == other.started_version {
        if !other.legacy_pauses.is_empty() {
            winner.inferred_elapsed_ms = winner.legacy_elapsed_bound();
        }
        winner.retain_inferred_elapsed(other);
    }
}

fn merge_observations(
    winner: &mut SnapshotSession,
    mut other: SnapshotSession,
    max_act: VersionKey,
) {
    merge_replaced_sessions(winner, &mut other);
    merge_finish_evidence(winner, &other);
    let other_finish_seq = (winner.explicitly_finished()
        && other.explicitly_finished()
        && winner.last_version == other.last_version)
        .then_some(other.finish_origin_seq)
        .flatten();
    winner.later_finishes.extend(other.later_finishes);
    winner.prior_starts.extend(other.prior_starts);
    winner.prior_limits.extend(other.prior_limits);
    winner.prior_paused_starts.extend(other.prior_paused_starts);
    winner.prior_resumes.extend(other.prior_resumes);
    winner.prior_stops.extend(other.prior_stops);
    winner.prior_controls.extend(other.prior_controls);
    winner.prior_finishes.extend(other.prior_finishes);
    winner.task_edits.extend(other.task_edits);
    winner.cleared_at = winner.cleared_at.take().max(other.cleared_at);
    if winner.started_version != other.started_version {
        return;
    }
    winner.started_origin_seq = winner.started_origin_seq.or(other.started_origin_seq);
    winner.finish_origin_seq = winner.finish_origin_seq.or(other_finish_seq);
    winner.observations.extend(other.observations);
    winner.legacy_pauses.extend(other.legacy_pauses);
    winner.cancellations.extend(other.cancellations);
    winner
        .legacy_cancellations
        .extend(other.legacy_cancellations);
    if !winner.explicitly_finished() {
        if winner.status != "superseded"
            || !winner.last_activation_version.is_empty()
            || max_act > winner.started_version
        {
            winner.last_activation_version = max_act;
        }
    } else {
        if winner.observations.is_empty()
            && winner.legacy_pauses.is_empty()
            && winner.inferred_elapsed_ms.is_none()
        {
            return;
        }
        winner.resolve_finish();
    }
}

fn session_rank(
    session: &SnapshotSession,
) -> (&VersionKey, bool, &VersionKey, u8, &VersionKey, i64) {
    let terminal_rank = match session.status.as_str() {
        "completed" => 3,
        "cancelled" => 2,
        "superseded" => 1,
        _ => 0,
    };
    (
        &session.started_version,
        session.explicitly_finished(),
        if session.status == "superseded" {
            (&session.last_activation_version).max(&session.started_version)
        } else {
            &session.last_version
        },
        terminal_rank,
        &session.last_activation_version,
        session.elapsed_at_anchor_ms,
    )
}

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::CoreError;

use super::model::{
    Event, EventAction, EventLogSnapshot, HistorySegment, HistorySegmentRef, SegmentEvidence,
    snapshot_version_for,
};
use super::sealing::is_start;
use super::{dependent_timer, segments, validate};

const TIMER_KEY_LEN: usize = 8;

/// Sealed segments that a caller supplied, each checked against its own hash.
pub(super) struct SegmentPool {
    segments: BTreeMap<String, (HistorySegmentRef, HistorySegment)>,
}

impl SegmentPool {
    pub(super) fn verified(supplied: Vec<HistorySegment>) -> Result<Self, CoreError> {
        let mut segments = BTreeMap::new();
        for segment in supplied {
            let seg_ref = segments::verify_single_segment(&segment)?;
            let id = seg_ref.segment_id.clone();
            if segments.insert(id, (seg_ref, segment)).is_some() {
                return Err(invalid("duplicate history segment"));
            }
        }
        Ok(Self { segments })
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &(HistorySegmentRef, HistorySegment)> {
        self.segments.values()
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = &str> {
        self.segments.keys().map(String::as_str)
    }

    pub(super) fn contains(&self, segment_id: &str) -> bool {
        self.segments.contains_key(segment_id)
    }

    /// An unused segment means the caller paired these segments with the wrong snapshot.
    pub(super) fn require_all_used(
        &self,
        snapshots: &[&EventLogSnapshot],
    ) -> Result<(), CoreError> {
        let unused = self.segments.keys().any(|id| {
            !snapshots
                .iter()
                .any(|s| s.history_segments.contains_key(id))
        });
        if unused {
            return Err(invalid("history segment is not referenced by the snapshot"));
        }
        Ok(())
    }
}

/// Puts every sealed session back, so that joining sees the same facts as before sealing.
pub(super) fn hydrate(
    snapshot: EventLogSnapshot,
    pool: &SegmentPool,
) -> Result<EventLogSnapshot, CoreError> {
    if !snapshot.history_segments.keys().all(|id| pool.contains(id)) {
        return Err(invalid("missing history segment"));
    }
    hydrate_supplied(snapshot, pool)
}

/// Puts back the sealed sessions in `pool`. The cutoff moves back to where the other segments end.
pub(super) fn hydrate_supplied(
    mut snapshot: EventLogSnapshot,
    pool: &SegmentPool,
) -> Result<EventLogSnapshot, CoreError> {
    if snapshot.history_segments.is_empty() && snapshot.history_sealed_before_ms == 0 {
        return Ok(snapshot);
    }
    let (refs, remaining) = std::mem::take(&mut snapshot.history_segments)
        .into_iter()
        .partition(|(id, _)| pool.contains(id));
    let mut present = retained_timer_ids(&snapshot);
    snapshot.history_segments = remaining;
    for (id, seg_ref) in &refs {
        let (found, segment) = &pool.segments[id];
        let keys = snapshot.archived_timer_keys.remove(id);
        if found != seg_ref || keys.as_ref() != Some(&timer_keys(&segment.evidence)) {
            return Err(invalid("history segment does not match its reference"));
        }
        claim_archived_timers(&mut present, &segment.evidence)?;
        restore_evidence(&mut snapshot, &segment.evidence)?;
    }
    move_cutoff_back(&mut snapshot);
    validate::validate_snapshot(&snapshot)?;
    Ok(snapshot)
}

fn move_cutoff_back(snapshot: &mut EventLogSnapshot) {
    let sealed_until_ms = snapshot.history_segments.values();
    let sealed_until_ms = sealed_until_ms.map(|item| item.max_ended_at_ms + 1).max();
    snapshot.history_sealed_before_ms = sealed_until_ms.unwrap_or(0);
    snapshot.version = snapshot_version_for(snapshot);
}

/// Keeps only the segments in `still_sealed`, with the cutoff that restoring the others gives.
///
/// The restored sessions are not put back, so only the tasks and renames of a replay are right.
pub(super) fn without_restored_segments(
    mut snapshot: EventLogSnapshot,
    still_sealed: &[HistorySegmentRef],
) -> Result<EventLogSnapshot, CoreError> {
    for seg_ref in still_sealed {
        if snapshot.history_segments.get(&seg_ref.segment_id) != Some(seg_ref) {
            return Err(invalid("historySegments do not match the snapshot"));
        }
    }
    let sealed: BTreeSet<&str> = still_sealed.iter().map(|r| r.segment_id.as_str()).collect();
    if sealed.len() == snapshot.history_segments.len() {
        return Ok(snapshot);
    }
    snapshot
        .history_segments
        .retain(|id, _| sealed.contains(id.as_str()));
    snapshot
        .archived_timer_keys
        .retain(|id, _| sealed.contains(id.as_str()));
    move_cutoff_back(&mut snapshot);
    Ok(snapshot)
}

/// Every timer that the snapshot itself still holds a fact about.
pub(super) fn retained_timer_ids(snapshot: &EventLogSnapshot) -> BTreeSet<String> {
    timer_ids(
        &snapshot.sessions,
        &snapshot.dependent_events,
        &snapshot.recovered_children,
    )
}

/// Adds a segment's timers to `present`. One log keeps a timer in exactly one place.
pub(super) fn claim_archived_timers(
    present: &mut BTreeSet<String>,
    evidence: &SegmentEvidence,
) -> Result<(), CoreError> {
    for timer_id in evidence_timer_ids(evidence) {
        if !present.insert(timer_id) {
            return Err(invalid(
                "timer is archived more than once or still retained",
            ));
        }
    }
    Ok(())
}

fn restore_evidence(
    snapshot: &mut EventLogSnapshot,
    evidence: &SegmentEvidence,
) -> Result<(), CoreError> {
    snapshot.sessions.extend(evidence.sessions.clone());
    for (id, event) in &evidence.dependent_events {
        if snapshot
            .dependent_events
            .insert(id.clone(), event.clone())
            .is_some()
        {
            return Err(invalid("dependent event is archived more than once"));
        }
    }
    snapshot
        .recovered_children
        .extend(evidence.recovered_children.clone());
    Ok(())
}

/// Whether an event can change a sealed session, or be changed by one.
///
/// Every sealed session ended before the cutoff, and before any retained session started. Only a
/// start before the cutoff, or an event that names a sealed timer, can therefore reach one.
pub(super) fn requires_archived_history(state: &EventLogSnapshot, event: &Event) -> bool {
    if state.history_segments.is_empty() {
        return false;
    }
    (is_start(&event.action) && event.at_ms < state.history_sealed_before_ms)
        || named_timers(&event.action).any(|id| segments_with_timer(state, id).next().is_some())
}

/// The timer that an event acts on, and the timer that a break follows.
pub(super) fn named_timers(action: &EventAction) -> impl Iterator<Item = &str> {
    let (timer_id, parent) = match action {
        EventAction::TaskStartFocus { timer_id, .. } => (Some(timer_id.as_str()), None),
        EventAction::TimerStart {
            timer_id,
            after_timer_id,
            ..
        } => (Some(timer_id.as_str()), after_timer_id.as_deref()),
        action => (dependent_timer(action), None),
    };
    timer_id.into_iter().chain(parent)
}

// A key can match an unrelated timer. The event then waits for segments it did not need, and the
// reduction with segments still gives the correct result.
pub(super) fn segments_with_timer(
    state: &EventLogSnapshot,
    timer_id: &str,
) -> impl Iterator<Item = String> {
    let wanted = timer_key(timer_id);
    state
        .archived_timer_keys
        .iter()
        .filter(move |(_, sorted)| contains_key(sorted, &wanted))
        .map(|(id, _)| id.clone())
}

fn contains_key(sorted: &str, wanted: &str) -> bool {
    let (mut low, mut high) = (0, sorted.len() / TIMER_KEY_LEN);
    while low < high {
        let middle = low + (high - low) / 2;
        match sorted[middle * TIMER_KEY_LEN..][..TIMER_KEY_LEN].cmp(wanted) {
            Ordering::Less => low = middle + 1,
            Ordering::Equal => return true,
            Ordering::Greater => high = middle,
        }
    }
    false
}

/// Sorted fixed-width hashes of every timer in one segment.
pub(super) fn timer_keys(evidence: &SegmentEvidence) -> String {
    let keys: BTreeSet<String> = evidence_timer_ids(evidence)
        .iter()
        .map(|id| timer_key(id))
        .collect();
    keys.into_iter().collect()
}

pub(super) fn validate_timer_keys(snapshot: &EventLogSnapshot) -> Result<(), CoreError> {
    if !snapshot
        .archived_timer_keys
        .keys()
        .eq(snapshot.history_segments.keys())
    {
        return Err(invalid("archivedTimerKeys must match historySegments"));
    }
    for (keys, seg_ref) in snapshot
        .archived_timer_keys
        .values()
        .zip(snapshot.history_segments.values())
    {
        let chunks: Vec<&[u8]> = keys.as_bytes().chunks(TIMER_KEY_LEN).collect();
        let hex = keys.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let sorted = chunks.windows(2).all(|pair| pair[0] < pair[1]);
        if keys.is_empty() || keys.len() % TIMER_KEY_LEN != 0 || !hex || !sorted {
            return Err(invalid("invalid archivedTimerKeys"));
        }
        // A wrong index would let an event compact that needs the segment, which cannot be undone.
        if timer_keys_sha256(keys) != seg_ref.timer_keys_sha256 {
            return Err(invalid("archivedTimerKeys do not match their reference"));
        }
    }
    Ok(())
}

pub(super) fn timer_keys_sha256(keys: &str) -> String {
    format!("{:x}", Sha256::digest(keys.as_bytes()))
}

fn timer_key(timer_id: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(timer_id.as_bytes()));
    digest[..TIMER_KEY_LEN].to_owned()
}

pub(super) fn evidence_timer_ids(evidence: &SegmentEvidence) -> BTreeSet<String> {
    timer_ids(
        &evidence.sessions,
        &evidence.dependent_events,
        &evidence.recovered_children,
    )
}

fn timer_ids(
    sessions: &BTreeMap<String, super::model::SnapshotSession>,
    dependent_events: &BTreeMap<String, Event>,
    recovered_children: &BTreeMap<String, super::model::SnapshotSession>,
) -> BTreeSet<String> {
    let controlled = dependent_events
        .values()
        .filter_map(|event| dependent_timer(&event.action));
    sessions
        .keys()
        .map(String::as_str)
        .chain(controlled)
        .chain(recovered_children.values().map(|s| s.timer_id.as_str()))
        .map(str::to_owned)
        .collect()
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidInput(message.into())
}

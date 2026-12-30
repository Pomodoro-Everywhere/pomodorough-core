use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::CoreError;

use super::model::{
    Event, EventAction, EventLogSnapshot, HistorySegment, HistorySegmentRef, SNAPSHOT_VERSION,
    SegmentEvidence,
};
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

/// Puts sealed sessions back, so that reducing and joining see the same facts as before sealing.
pub(super) fn hydrate(
    mut snapshot: EventLogSnapshot,
    pool: &SegmentPool,
) -> Result<EventLogSnapshot, CoreError> {
    if snapshot.history_segments.is_empty() && snapshot.history_sealed_before_ms == 0 {
        return Ok(snapshot);
    }
    let refs = std::mem::take(&mut snapshot.history_segments);
    let keys = std::mem::take(&mut snapshot.archived_timer_keys);
    let mut present = retained_timer_ids(&snapshot);
    for (id, seg_ref) in &refs {
        let (found, segment) = pool
            .segments
            .get(id)
            .ok_or_else(|| invalid("missing history segment"))?;
        if found != seg_ref || keys.get(id) != Some(&timer_keys(&segment.evidence)) {
            return Err(invalid("history segment does not match its reference"));
        }
        claim_archived_timers(&mut present, &segment.evidence)?;
        restore_evidence(&mut snapshot, &segment.evidence)?;
    }
    snapshot.history_sealed_before_ms = 0;
    snapshot.version = SNAPSHOT_VERSION;
    validate::validate_snapshot(&snapshot)?;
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
    let (timer_id, parent, starts) = match &event.action {
        EventAction::TaskStartFocus { timer_id, .. } => (timer_id.as_str(), None, true),
        EventAction::TimerStart {
            timer_id,
            after_timer_id,
            ..
        } => (timer_id.as_str(), after_timer_id.as_deref(), true),
        action => match dependent_timer(action) {
            Some(timer_id) => (timer_id, None, false),
            None => return false,
        },
    };
    (starts && event.at_ms < state.history_sealed_before_ms)
        || is_archived(state, timer_id)
        || parent.is_some_and(|id| is_archived(state, id))
}

// A key can match an unrelated timer. The event then waits for segments it did not need, and the
// reduction with segments still gives the correct result.
fn is_archived(state: &EventLogSnapshot, timer_id: &str) -> bool {
    let wanted = timer_key(timer_id);
    state
        .archived_timer_keys
        .values()
        .any(|sorted| contains_key(sorted, &wanted))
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

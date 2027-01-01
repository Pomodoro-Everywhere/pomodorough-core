use std::collections::{BTreeMap, BTreeSet};

use crate::CoreError;

use super::archive::{self, SegmentPool};
use super::model::{Event, EventAction, EventLogSnapshot, HistorySegment, HistorySegmentRef};
use super::reducer::already_compacted;
use super::sealing::{is_start, session_earliest_start_ms};

/// A checkpoint for reducing, with the sealed sessions that the caller supplied put back.
///
/// Restoring the newest segments gives the checkpoint that an earlier cutoff would have made.
/// That holds only if no restored session started before a session that stays sealed has ended.
pub(super) struct Restoration {
    pub(super) base: EventLogSnapshot,
    refs: BTreeMap<String, HistorySegmentRef>,
    /// The supplied segments, and the segments without which they cannot be restored.
    needed: BTreeSet<String>,
}

impl Restoration {
    /// Supplied segments that need others stay sealed. `required_segment_ids` then names them all.
    pub(super) fn of(
        stored: EventLogSnapshot,
        pool: Option<&SegmentPool>,
    ) -> Result<Self, CoreError> {
        let refs = stored.history_segments.clone();
        let Some(pool) = pool else {
            return Ok(Self {
                base: stored,
                refs,
                needed: BTreeSet::new(),
            });
        };
        pool.require_all_used(&[&stored])?;
        let supplied: BTreeSet<String> = pool.ids().map(str::to_owned).collect();
        let mut needed = supplied.clone();
        for (_, segment) in pool.iter() {
            add_reached_by_sessions(&mut needed, &stored, segment);
        }
        let restorable = needed == supplied && (!supplied.is_empty() || refs.is_empty());
        let base = if restorable {
            archive::hydrate_supplied(stored, pool)?
        } else {
            stored
        };
        Ok(Self { base, refs, needed })
    }

    /// Every segment to supply next time, or none when no event waits for sealed history.
    ///
    /// Each answer names more segments than the caller supplied, so repeated calls end.
    pub(super) fn required_segment_ids<'a>(
        &self,
        events: impl IntoIterator<Item = &'a Event>,
    ) -> Vec<String> {
        let mut required = BTreeSet::new();
        for event in events {
            let waits = archive::requires_archived_history(&self.base, event);
            if waits && !already_compacted(&self.base, event) {
                self.add_reached_by_event(&mut required, event);
            }
        }
        if required.is_empty() {
            return Vec::new();
        }
        required.extend(self.needed.iter().cloned());
        add_newer(&mut required, &self.refs);
        required.into_iter().collect()
    }

    fn add_reached_by_event(&self, required: &mut BTreeSet<String>, event: &Event) {
        for timer_id in archive::named_timers(&event.action) {
            required.extend(archive::segments_with_timer(&self.base, timer_id));
        }
        if is_start(&event.action) {
            required.extend(ending_at_or_after(&self.refs, event.at_ms));
            // The cutoff can be later than the last sealed session. Restoring the newest segment
            // moves the cutoff back to where the older ones end.
            let newest = self.refs.values().max_by_key(|item| item.max_ended_at_ms);
            required.extend(newest.map(|item| item.segment_id.clone()));
        }
    }
}

/// Adds the segments that hold a source of a restored break, or a session that a restored session
/// overlaps.
fn add_reached_by_sessions(
    needed: &mut BTreeSet<String>,
    stored: &EventLogSnapshot,
    segment: &HistorySegment,
) {
    let evidence = &segment.evidence;
    let started = evidence
        .sessions
        .values()
        .chain(evidence.recovered_children.values())
        .map(session_earliest_start_ms);
    let dependent_starts = evidence
        .dependent_events
        .values()
        .filter(|event| is_start(&event.action))
        .map(|event| event.at_ms);
    if let Some(earliest_ms) = started.chain(dependent_starts).min() {
        needed.extend(ending_at_or_after(&stored.history_segments, earliest_ms));
    }
    for event in evidence.dependent_events.values() {
        if let EventAction::TimerStart {
            after_timer_id: Some(parent),
            ..
        } = &event.action
        {
            needed.extend(archive::segments_with_timer(stored, parent));
        }
    }
}

/// Adds every segment that is not entirely older than the ones already chosen.
fn add_newer(chosen: &mut BTreeSet<String>, refs: &BTreeMap<String, HistorySegmentRef>) {
    loop {
        let oldest_ms = chosen
            .iter()
            .filter_map(|id| refs.get(id))
            .map(|item| item.min_ended_at_ms)
            .min();
        let Some(oldest_ms) = oldest_ms else { return };
        let before = chosen.len();
        chosen.extend(ending_at_or_after(refs, oldest_ms));
        if chosen.len() == before {
            return;
        }
    }
}

fn ending_at_or_after(
    refs: &BTreeMap<String, HistorySegmentRef>,
    at_ms: i64,
) -> impl Iterator<Item = String> {
    refs.values()
        .filter(move |item| item.max_ended_at_ms >= at_ms)
        .map(|item| item.segment_id.clone())
}

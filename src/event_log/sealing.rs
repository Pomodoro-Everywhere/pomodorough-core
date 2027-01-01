use std::collections::{BTreeMap, BTreeSet};

use crate::CoreError;

use super::archive::{self, SegmentPool};
use super::model::{
    ArchivedSession, EmittedHistorySegment, Event, EventAction, EventLogSnapshot,
    HistorySegmentRef, MAX_SEGMENT_SESSIONS, SegmentEvidence, SnapshotSession,
    snapshot_version_for,
};
use super::reducer::effective_task_version;
use super::segments::{build_segment_record, evidence_task_version, utc_month_from_ms};
use super::{dependent_timer, replay};

/// How far one compaction may seal.
pub(super) struct SealRequest<'a> {
    pub(super) requested_before_ms: i64,
    /// Cutoff of the stored checkpoint. Sealing never moves backwards.
    pub(super) floor_ms: i64,
    /// Segments that were restored into the snapshot and are being sealed again.
    pub(super) restored: Option<&'a SegmentPool>,
}

/// Moves closed sessions out of the snapshot, with every fact needed to put them back.
/// `held` lists events the checkpoint does not include yet.
pub(super) fn seal_closed_sessions(
    snapshot: &mut EventLogSnapshot,
    request: &SealRequest,
    held: &[Event],
) -> Result<Vec<EmittedHistorySegment>, CoreError> {
    let cutoff_ms = seal_cutoff_ms(request, held);
    let resolved = replay(snapshot.clone(), Vec::new(), snapshot.compacted_at_ms).state;
    let scope = SealScope {
        cutoff_ms,
        protected: protected_timers(snapshot, &resolved, held),
        resolved: &resolved.sessions,
        dependencies: Dependencies::of(snapshot),
    };
    let sealable = collect_sealable_timer_ids(snapshot, &scope);
    let mut rows = archive_rows(snapshot, &scope, &sealable);
    let mut emitted = Vec::new();
    if let Some(pool) = request.restored {
        keep_unchanged_segments(snapshot, pool, &mut rows);
    }
    for record in build_month_segments(rows)? {
        let known = request
            .restored
            .is_some_and(|pool| pool.contains(&record.segment_id));
        reference_segment(snapshot, segment_ref(&record), &record.segment.evidence);
        if !known {
            emitted.push(record);
        }
    }
    snapshot.history_sealed_before_ms = cutoff_ms;
    snapshot.version = snapshot_version_for(snapshot);
    Ok(emitted)
}

/// A held start inside sealed time would need the segments again on every reduction.
fn seal_cutoff_ms(request: &SealRequest, held: &[Event]) -> i64 {
    held.iter()
        .filter(|event| is_start(&event.action))
        .map(|event| event.at_ms)
        .fold(request.requested_before_ms, i64::min)
        .max(request.floor_ms)
}

pub(super) fn is_start(action: &EventAction) -> bool {
    matches!(
        action,
        EventAction::TimerStart { .. } | EventAction::TaskStartFocus { .. }
    )
}

/// Timers that must stay in the snapshot because something can still act on them.
fn protected_timers(
    snapshot: &EventLogSnapshot,
    resolved: &EventLogSnapshot,
    held: &[Event],
) -> BTreeSet<String> {
    let mut protected: BTreeSet<String> = [&snapshot.current_timer_id, &resolved.current_timer_id]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    for event in held {
        match &event.action {
            EventAction::TaskStartFocus { timer_id, .. } => {
                protected.insert(timer_id.clone());
            }
            EventAction::TimerStart {
                timer_id,
                after_timer_id,
                ..
            } => {
                protected.insert(timer_id.clone());
                protected.extend(after_timer_id.clone());
            }
            action => protected.extend(dependent_timer(action).map(str::to_owned)),
        }
    }
    protected
}

struct SealScope<'a> {
    cutoff_ms: i64,
    protected: BTreeSet<String>,
    resolved: &'a BTreeMap<String, SnapshotSession>,
    dependencies: Dependencies,
}

#[derive(Default)]
struct ArchiveRow {
    session: Option<ArchivedSession>,
    evidence: SegmentEvidence,
}

/// Takes the sealable timers out of the snapshot, grouped by the history row that owns them.
fn archive_rows(
    snapshot: &mut EventLogSnapshot,
    scope: &SealScope,
    sealable: &BTreeSet<String>,
) -> BTreeMap<String, ArchiveRow> {
    let mut rows: BTreeMap<String, ArchiveRow> = BTreeMap::new();
    let owner = |timer_id: &str| scope.row_owner(timer_id);
    let sessions = take_matching(&mut snapshot.sessions, |session| {
        sealable.contains(&session.timer_id)
    });
    for (id, session) in sessions {
        let row = rows.entry(owner(&id)).or_default();
        row.evidence.sessions.insert(id, session);
    }
    let events = take_matching(&mut snapshot.dependent_events, |event| {
        dependent_timer(&event.action).is_some_and(|timer_id| sealable.contains(timer_id))
    });
    for (id, event) in events {
        let timer_id = dependent_timer(&event.action).unwrap_or_default();
        let row = rows.entry(owner(timer_id)).or_default();
        row.evidence.dependent_events.insert(id, event);
    }
    let children = take_matching(&mut snapshot.recovered_children, |child| {
        sealable.contains(&child.timer_id)
    });
    for (id, child) in children {
        let row = rows.entry(owner(&child.timer_id)).or_default();
        row.evidence.recovered_children.insert(id, child);
    }
    for (timer_id, row) in &mut rows {
        let resolved = scope.resolved.get(timer_id);
        row.session = resolved.map(|session| archived_from_session(session, &row.evidence));
    }
    rows
}

fn take_matching<V>(
    entries: &mut BTreeMap<String, V>,
    matches: impl Fn(&V) -> bool,
) -> BTreeMap<String, V> {
    let (taken, kept) = std::mem::take(entries)
        .into_iter()
        .partition(|(_, value)| matches(value));
    *entries = kept;
    taken
}

/// Leaves segments alone when nothing in them changed, so clients keep their stored copies.
fn keep_unchanged_segments(
    snapshot: &mut EventLogSnapshot,
    pool: &SegmentPool,
    rows: &mut BTreeMap<String, ArchiveRow>,
) {
    for (seg_ref, segment) in pool.iter() {
        let mut evidence = SegmentEvidence::default();
        let same_rows = segment.sessions.iter().all(|archived| {
            rows.get(&archived.timer_id).is_some_and(|row| {
                evidence.extend(row.evidence.clone());
                row.session.as_ref() == Some(archived)
            })
        });
        if same_rows && evidence == segment.evidence {
            for archived in &segment.sessions {
                rows.remove(&archived.timer_id);
            }
            reference_segment(snapshot, seg_ref.clone(), &segment.evidence);
        }
    }
}

fn reference_segment(
    snapshot: &mut EventLogSnapshot,
    seg_ref: HistorySegmentRef,
    evidence: &SegmentEvidence,
) {
    let id = seg_ref.segment_id.clone();
    snapshot
        .archived_timer_keys
        .insert(id.clone(), archive::timer_keys(evidence));
    snapshot.history_segments.insert(id, seg_ref);
}

fn build_month_segments(
    rows: BTreeMap<String, ArchiveRow>,
) -> Result<Vec<EmittedHistorySegment>, CoreError> {
    let mut by_month: BTreeMap<String, Vec<(ArchivedSession, SegmentEvidence)>> = BTreeMap::new();
    for (timer_id, row) in rows {
        let session = row.session.ok_or_else(|| {
            CoreError::InvalidInput(format!("sealed timer {timer_id} has no history row"))
        })?;
        let month = utc_month_from_ms(session.ended_at_ms)?;
        by_month
            .entry(month)
            .or_default()
            .push((session, row.evidence));
    }
    let mut records = Vec::new();
    for (month, mut rows) in by_month {
        rows.sort_by(|(left, _), (right, _)| {
            left.ended_at_ms
                .cmp(&right.ended_at_ms)
                .then_with(|| left.timer_id.cmp(&right.timer_id))
        });
        for chunk in rows.chunks(MAX_SEGMENT_SESSIONS) {
            let mut evidence = SegmentEvidence::default();
            let mut sessions = Vec::with_capacity(chunk.len());
            for (session, facts) in chunk {
                sessions.push(session.clone());
                evidence.extend(facts.clone());
            }
            records.push(build_segment_record(&month, sessions, evidence)?);
        }
    }
    Ok(records)
}

fn segment_ref(record: &EmittedHistorySegment) -> HistorySegmentRef {
    HistorySegmentRef {
        segment_id: record.segment_id.clone(),
        month: record.month.clone(),
        sha256: record.sha256.clone(),
        timer_keys_sha256: record.timer_keys_sha256.clone(),
        session_count: record.session_count,
        min_ended_at_ms: record.min_ended_at_ms,
        max_ended_at_ms: record.max_ended_at_ms,
    }
}

fn collect_sealable_timer_ids(snapshot: &EventLogSnapshot, scope: &SealScope) -> BTreeSet<String> {
    let dependencies = &scope.dependencies;
    let mut candidates: BTreeSet<&String> = scope.resolved.keys().collect();
    candidates.extend(dependencies.adjacency.keys());
    candidates.extend(dependencies.latest_event_ms.keys());
    let mut visited = BTreeSet::new();
    let mut sealable = BTreeSet::new();
    let mut sealable_components = Vec::new();
    for timer_id in candidates {
        if !visited.insert(timer_id.clone()) {
            continue;
        }
        let component = collect_component(timer_id, &dependencies.adjacency, &mut visited);
        if component.iter().all(|id| scope.is_locally_sealable(id)) {
            sealable.extend(component.iter().cloned());
            sealable_components.push(component);
        }
    }
    prune_overlapping_sealable(
        snapshot,
        scope.resolved,
        &mut sealable_components,
        &mut sealable,
    );
    sealable
}

fn prune_overlapping_sealable(
    snapshot: &EventLogSnapshot,
    resolved: &BTreeMap<String, SnapshotSession>,
    components: &mut Vec<Vec<String>>,
    sealable: &mut BTreeSet<String>,
) {
    let Some(mut frontier) = earliest_retained_start_ms(snapshot, resolved, sealable) else {
        return;
    };
    let dep_starts = dependent_start_min_by_timer(snapshot);
    let mut ordered: Vec<(i64, Option<i64>, Vec<String>)> = components
        .drain(..)
        .map(|comp| component_bounds(comp, resolved, &dep_starts))
        .collect();
    ordered.sort_by_key(|(max_act, _, _)| *max_act);
    while let Some((max_act, _, _)) = ordered.last() {
        if *max_act < frontier {
            break;
        }
        let (_, min_start, comp) = ordered.pop().expect("checked");
        for id in comp {
            sealable.remove(&id);
        }
        if let Some(start) = min_start {
            frontier = frontier.min(start);
        }
    }
}

fn component_bounds(
    comp: Vec<String>,
    resolved: &BTreeMap<String, SnapshotSession>,
    dep_starts: &BTreeMap<&str, i64>,
) -> (i64, Option<i64>, Vec<String>) {
    let max_act = comp
        .iter()
        .filter_map(|id| resolved.get(id).map(session_latest_activity_ms))
        .max()
        .unwrap_or(i64::MIN);
    let min_start = comp
        .iter()
        .filter_map(|id| {
            let s = resolved.get(id).map(session_earliest_start_ms);
            let d = dep_starts.get(id.as_str()).copied();
            match (s, d) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        })
        .min();
    (max_act, min_start, comp)
}

fn dependent_start_min_by_timer(snapshot: &EventLogSnapshot) -> BTreeMap<&str, i64> {
    let mut mins: BTreeMap<&str, i64> = BTreeMap::new();
    let starts = snapshot
        .dependent_events
        .values()
        .filter(|event| is_start(&event.action));
    for ev in starts {
        if let Some(tid) = dependent_timer(&ev.action) {
            mins.entry(tid)
                .and_modify(|m| *m = (*m).min(ev.at_ms))
                .or_insert(ev.at_ms);
        }
    }
    mins
}

fn earliest_retained_start_ms(
    snapshot: &EventLogSnapshot,
    resolved: &BTreeMap<String, SnapshotSession>,
    sealable: &BTreeSet<String>,
) -> Option<i64> {
    let session_min = resolved
        .iter()
        .filter(|(id, _)| !sealable.contains(id.as_str()))
        .map(|(_, session)| session_earliest_start_ms(session))
        .min();
    let dep_min = snapshot
        .dependent_events
        .values()
        .filter(|ev| {
            is_start(&ev.action)
                && dependent_timer(&ev.action).is_none_or(|id| !sealable.contains(id))
        })
        .map(|ev| ev.at_ms)
        .min();
    match (session_min, dep_min) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

pub(super) fn session_earliest_start_ms(session: &SnapshotSession) -> i64 {
    let mut earliest = session.started_at_ms;
    if let Some(first) = session.prior_starts.first() {
        earliest = earliest.min(first.at_ms);
    }
    for replaced in &session.replaced_sessions {
        earliest = earliest.min(replaced.started_at_ms);
    }
    earliest
}

fn session_latest_activity_ms(session: &SnapshotSession) -> i64 {
    session
        .ended_at_ms
        .unwrap_or(session.anchor_at_ms)
        .max(session.last_version.at_ms)
        .max(session.last_activation_version.at_ms)
}

/// Links between dependent breaks and the timers they follow.
#[derive(Default)]
struct Dependencies {
    adjacency: BTreeMap<String, BTreeSet<String>>,
    latest_event_ms: BTreeMap<String, i64>,
    parents: BTreeMap<String, BTreeSet<String>>,
}

impl Dependencies {
    fn of(snapshot: &EventLogSnapshot) -> Self {
        let mut links = Self::default();
        for event in snapshot.dependent_events.values() {
            if let Some(timer_id) = dependent_timer(&event.action) {
                links
                    .latest_event_ms
                    .entry(timer_id.to_owned())
                    .and_modify(|latest| *latest = (*latest).max(event.at_ms))
                    .or_insert(event.at_ms);
            }
            if let EventAction::TimerStart {
                timer_id,
                after_timer_id: Some(parent_id),
                ..
            } = &event.action
            {
                links.connect(timer_id, parent_id);
            }
        }
        links
    }

    fn connect(&mut self, child: &str, parent: &str) {
        self.parents
            .entry(child.to_owned())
            .or_default()
            .insert(parent.to_owned());
        for (from, to) in [(child, parent), (parent, child)] {
            self.adjacency
                .entry(from.to_owned())
                .or_default()
                .insert(to.to_owned());
        }
    }
}

fn collect_component(
    start: &str,
    adjacency: &BTreeMap<String, BTreeSet<String>>,
    visited: &mut BTreeSet<String>,
) -> Vec<String> {
    let mut stack = vec![start.to_owned()];
    let mut component = Vec::new();
    while let Some(id) = stack.pop() {
        component.push(id.clone());
        if let Some(neighbors) = adjacency.get(&id) {
            for next in neighbors {
                if visited.insert(next.clone()) {
                    stack.push(next.clone());
                }
            }
        }
    }
    component
}

impl SealScope<'_> {
    fn is_locally_sealable(&self, timer_id: &str) -> bool {
        let late_event = self
            .dependencies
            .latest_event_ms
            .get(timer_id)
            .is_some_and(|&at_ms| at_ms >= self.cutoff_ms);
        if late_event || self.protected.contains(timer_id) {
            return false;
        }
        match self.resolved.get(timer_id) {
            Some(session) => {
                matches!(
                    session.status.as_str(),
                    "completed" | "cancelled" | "superseded"
                ) && session_latest_activity_ms(session) < self.cutoff_ms
            }
            // A suppressed break needs a parent row to archive it with. A control whose timer
            // start has not arrived yet has none.
            None => self
                .dependencies
                .parents
                .get(timer_id)
                .is_some_and(|parents| {
                    parents
                        .iter()
                        .all(|parent| self.resolved.contains_key(parent))
                }),
        }
    }

    fn row_owner(&self, timer_id: &str) -> String {
        if self.resolved.contains_key(timer_id) {
            return timer_id.to_owned();
        }
        self.dependencies
            .parents
            .get(timer_id)
            .and_then(BTreeSet::first)
            .map_or(timer_id, String::as_str)
            .to_owned()
    }
}

fn archived_from_session(session: &SnapshotSession, evidence: &SegmentEvidence) -> ArchivedSession {
    let assigned = effective_task_version(session);
    let shown = evidence_task_version(&session.timer_id, evidence).unwrap_or_default();
    let hidden = session.task_id.is_some() && assigned != shown;
    ArchivedSession {
        timer_id: session.timer_id.clone(),
        task_id: session.task_id.clone(),
        terminal_event_id: session.terminal_event_id.clone(),
        phase: session.phase.clone(),
        status: session.status.clone(),
        planned_duration_ms: session.planned_duration_ms,
        started_at_ms: session.started_at_ms,
        ended_at_ms: session.ended_at_ms.unwrap_or(session.anchor_at_ms),
        elapsed_ms: session
            .elapsed_at_anchor_ms
            .clamp(0, session.elapsed_limit_ms()),
        open_ended: session.open_ended,
        task_version: hidden.then_some(assigned),
    }
}

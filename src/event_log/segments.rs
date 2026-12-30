use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::sync_projection::DURATION_PHASES;
use crate::timer::HistoryItem;
use crate::{CoreError, check_input_len};

use super::model::{
    ArchivedSession, EmittedHistorySegment, EventAction, EventLogSnapshot, HistorySegment,
    HistorySegmentRef, MAX_OPEN_ENDED_MS, MAX_PLAN_MS, MAX_SAFE_INTEGER, MAX_SEGMENT_SESSIONS,
    MIN_PLAN_MS, SNAPSHOT_VERSION_SEGMENTS, SnapshotSession, snapshot_version_for,
};
use super::project::format_ms;
use super::reducer::resolve_rename_target;
use super::{dependent_timer, replay, validate};

pub(crate) const HISTORY_SEGMENT_VERSION: u32 = 1;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectSegmentsInput {
    #[serde(default)]
    segments: Vec<HistorySegment>,
    #[serde(default)]
    expected_refs: Option<Vec<HistorySegmentRef>>,
    #[serde(default)]
    snapshot: Option<EventLogSnapshot>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectSegmentsOutput {
    history: Vec<HistoryItem>,
    verified_refs: Vec<HistorySegmentRef>,
}

pub(crate) fn seal_closed_sessions(
    snapshot: &mut EventLogSnapshot,
    seal_before_ms: i64,
) -> Result<Vec<EmittedHistorySegment>, CoreError> {
    let cutoff = seal_before_ms.max(snapshot.history_sealed_before_ms);
    let resolved = replay(snapshot.clone(), Vec::new(), snapshot.compacted_at_ms);
    let sealable = collect_sealable_timer_ids(snapshot, &resolved.state.sessions, cutoff);
    let mut by_month: BTreeMap<String, Vec<ArchivedSession>> = BTreeMap::new();
    for timer_id in &sealable {
        if let Some(session) = resolved.state.sessions.get(timer_id) {
            let archived = archived_from_session(session);
            let month = utc_month_from_ms(archived.ended_at_ms)?;
            by_month.entry(month).or_default().push(archived);
        }
    }
    snapshot
        .sessions
        .retain(|timer_id, _| !sealable.contains(timer_id));
    snapshot.dependent_events.retain(|_, ev| {
        dependent_timer(&ev.action).is_none_or(|timer_id| !sealable.contains(timer_id))
    });
    snapshot
        .recovered_children
        .retain(|_, session| !sealable.contains(&session.timer_id));
    let emitted = emit_month_segments(snapshot, by_month)?;
    snapshot.history_sealed_before_ms = cutoff;
    snapshot.version = snapshot_version_for(snapshot);
    Ok(emitted)
}

fn collect_sealable_timer_ids(
    snapshot: &EventLogSnapshot,
    resolved: &BTreeMap<String, SnapshotSession>,
    cutoff: i64,
) -> BTreeSet<String> {
    let (adjacency, dep_max_at, child_parents) = build_dependency_adjacency(snapshot);
    let mut candidates: BTreeSet<String> = resolved.keys().cloned().collect();
    candidates.extend(adjacency.keys().cloned());
    candidates.extend(dep_max_at.keys().cloned());
    let mut visited = BTreeSet::new();
    let mut sealable = BTreeSet::new();
    let mut sealable_components = Vec::new();
    for timer_id in candidates {
        if !visited.insert(timer_id.clone()) {
            continue;
        }
        let component = collect_component(&timer_id, &adjacency, &mut visited);
        if component.iter().all(|id| {
            is_timer_locally_sealable(snapshot, resolved, &dep_max_at, &child_parents, id, cutoff)
        }) {
            sealable.extend(component.iter().cloned());
            sealable_components.push(component);
        }
    }
    prune_overlapping_sealable(snapshot, resolved, &mut sealable_components, &mut sealable);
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
    for ev in snapshot.dependent_events.values() {
        if matches!(
            ev.action,
            EventAction::TimerStart { .. } | EventAction::TaskStartFocus { .. }
        ) && let Some(tid) = dependent_timer(&ev.action)
        {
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
            matches!(
                ev.action,
                EventAction::TimerStart { .. } | EventAction::TaskStartFocus { .. }
            ) && dependent_timer(&ev.action).is_none_or(|id| !sealable.contains(id))
        })
        .map(|ev| ev.at_ms)
        .min();
    match (session_min, dep_min) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn session_earliest_start_ms(session: &SnapshotSession) -> i64 {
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

type DependencyGraph = (
    BTreeMap<String, BTreeSet<String>>,
    BTreeMap<String, i64>,
    BTreeMap<String, BTreeSet<String>>,
);

fn build_dependency_adjacency(snapshot: &EventLogSnapshot) -> DependencyGraph {
    let mut adjacency: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut dep_max_at: BTreeMap<String, i64> = BTreeMap::new();
    let mut child_parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for ev in snapshot.dependent_events.values() {
        if let Some(timer_id) = dependent_timer(&ev.action) {
            dep_max_at
                .entry(timer_id.to_owned())
                .and_modify(|max_ms| *max_ms = (*max_ms).max(ev.at_ms))
                .or_insert(ev.at_ms);
        }
        if let EventAction::TimerStart {
            timer_id,
            after_timer_id: Some(parent_id),
            ..
        } = &ev.action
        {
            child_parents
                .entry(timer_id.clone())
                .or_default()
                .insert(parent_id.clone());
            adjacency
                .entry(timer_id.clone())
                .or_default()
                .insert(parent_id.clone());
            adjacency
                .entry(parent_id.clone())
                .or_default()
                .insert(timer_id.clone());
        }
    }
    (adjacency, dep_max_at, child_parents)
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

fn is_timer_locally_sealable(
    snapshot: &EventLogSnapshot,
    resolved: &BTreeMap<String, SnapshotSession>,
    dep_max_at: &BTreeMap<String, i64>,
    child_parents: &BTreeMap<String, BTreeSet<String>>,
    timer_id: &str,
    cutoff: i64,
) -> bool {
    if snapshot.current_timer_id.as_deref() == Some(timer_id) {
        return false;
    }
    if dep_max_at
        .get(timer_id)
        .is_some_and(|&at_ms| at_ms >= cutoff)
    {
        return false;
    }
    match resolved.get(timer_id) {
        Some(session) => {
            matches!(
                session.status.as_str(),
                "completed" | "cancelled" | "superseded"
            ) && session.ended_at_ms.unwrap_or(session.anchor_at_ms) < cutoff
        }
        // Only drop a suppressed dependent break when its parent resolved in this snapshot.
        // Never drop orphan controls whose timer start has not arrived yet.
        None => child_parents.get(timer_id).is_some_and(|parents| {
            !parents.is_empty() && parents.iter().all(|p| resolved.contains_key(p))
        }),
    }
}

fn archived_from_session(session: &SnapshotSession) -> ArchivedSession {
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
        explicit_finish: session.explicitly_finished(),
        started_version: (!session.started_version.is_empty())
            .then(|| session.started_version.clone()),
        finish_version: (!session.last_version.is_empty()).then(|| session.last_version.clone()),
        last_activation_version: (!session.last_activation_version.is_empty())
            .then(|| session.last_activation_version.clone()),
        observations: session.observations.clone(),
    }
}

fn emit_month_segments(
    snapshot: &mut EventLogSnapshot,
    by_month: BTreeMap<String, Vec<ArchivedSession>>,
) -> Result<Vec<EmittedHistorySegment>, CoreError> {
    let mut emitted = Vec::new();
    for (month, mut sessions) in by_month {
        sessions.sort_by(|left, right| {
            left.ended_at_ms
                .cmp(&right.ended_at_ms)
                .then_with(|| left.timer_id.cmp(&right.timer_id))
        });
        for chunk in sessions.chunks(MAX_SEGMENT_SESSIONS) {
            let record = build_segment_record(&month, chunk.to_vec())?;
            let seg_ref = HistorySegmentRef {
                segment_id: record.segment_id.clone(),
                month: record.month.clone(),
                sha256: record.sha256.clone(),
                session_count: record.session_count,
                min_ended_at_ms: record.min_ended_at_ms,
                max_ended_at_ms: record.max_ended_at_ms,
            };
            if snapshot
                .history_segments
                .insert(seg_ref.segment_id.clone(), seg_ref)
                .is_none()
            {
                emitted.push(record);
            }
        }
    }
    Ok(emitted)
}

fn build_segment_record(
    month: &str,
    sessions: Vec<ArchivedSession>,
) -> Result<EmittedHistorySegment, CoreError> {
    let min_ended_at_ms = sessions
        .iter()
        .map(|s| s.ended_at_ms)
        .min()
        .ok_or_else(|| CoreError::InvalidInput("empty history segment".into()))?;
    let max_ended_at_ms = sessions
        .iter()
        .map(|s| s.ended_at_ms)
        .max()
        .ok_or_else(|| CoreError::InvalidInput("empty history segment".into()))?;
    let session_count = u32::try_from(sessions.len())
        .map_err(|_| CoreError::InvalidInput("history segment too large".into()))?;
    let segment = HistorySegment {
        version: HISTORY_SEGMENT_VERSION,
        month: month.to_owned(),
        sessions,
    };
    let digest = Sha256::digest(serde_json::to_vec(&segment)?);
    let sha256 = format!("{digest:x}");
    let segment_id = format!("{month}:{}", &sha256[..16]);
    Ok(EmittedHistorySegment {
        segment_id,
        month: month.to_owned(),
        sha256,
        session_count,
        min_ended_at_ms,
        max_ended_at_ms,
        segment,
    })
}

pub(crate) fn validate_history_segments(snapshot: &EventLogSnapshot) -> Result<(), CoreError> {
    if !(0..=MAX_SAFE_INTEGER).contains(&snapshot.history_sealed_before_ms) {
        return Err(CoreError::InvalidInput(
            "invalid historySealedBeforeMs".into(),
        ));
    }
    if snapshot.version < SNAPSHOT_VERSION_SEGMENTS
        && (snapshot.history_sealed_before_ms > 0 || !snapshot.history_segments.is_empty())
    {
        return Err(CoreError::InvalidInput(
            "history segments require snapshot version 3".into(),
        ));
    }
    for (key, seg_ref) in &snapshot.history_segments {
        validate_segment_ref(seg_ref)?;
        if key != &seg_ref.segment_id {
            return Err(CoreError::InvalidInput(
                "mismatched history segment key".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_segment_ref(seg_ref: &HistorySegmentRef) -> Result<(), CoreError> {
    if !is_valid_month(&seg_ref.month) {
        return Err(CoreError::InvalidInput(
            "invalid history segment month".into(),
        ));
    }
    if !is_valid_sha256_hex(&seg_ref.sha256) {
        return Err(CoreError::InvalidInput(
            "invalid history segment sha256".into(),
        ));
    }
    if seg_ref.segment_id != format!("{}:{}", seg_ref.month, &seg_ref.sha256[..16]) {
        return Err(CoreError::InvalidInput("invalid history segmentId".into()));
    }
    if seg_ref.session_count == 0 {
        return Err(CoreError::InvalidInput(
            "history segment sessionCount must be positive".into(),
        ));
    }
    validate::validate_timestamp_ms(seg_ref.min_ended_at_ms, "history segment minEndedAtMs")?;
    validate::validate_timestamp_ms(seg_ref.max_ended_at_ms, "history segment maxEndedAtMs")?;
    if seg_ref.min_ended_at_ms > seg_ref.max_ended_at_ms {
        return Err(CoreError::InvalidInput(
            "invalid history segment timestamp range".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_segment_merge(
    left: &EventLogSnapshot,
    right: &EventLogSnapshot,
) -> Result<(), CoreError> {
    for (id, seg_ref) in &left.history_segments {
        if right
            .history_segments
            .get(id)
            .is_some_and(|other| other != seg_ref)
        {
            return Err(CoreError::InvalidInput(
                "conflicting history segment reference".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn project_segments_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: ProjectSegmentsInput = serde_json::from_str(raw)?;
    if let Some(snapshot) = &input.snapshot {
        validate::validate_snapshot(snapshot)?;
    }
    let verified = verify_segments(&input.segments, input.expected_refs.as_deref())?;
    let history = project_archived_history(&input.segments, &verified, input.snapshot.as_ref())?;
    Ok(serde_json::to_string(&ProjectSegmentsOutput {
        history,
        verified_refs: verified,
    })?)
}

fn verify_segments(
    segments: &[HistorySegment],
    expected_refs: Option<&[HistorySegmentRef]>,
) -> Result<Vec<HistorySegmentRef>, CoreError> {
    let mut verified = Vec::with_capacity(segments.len());
    for segment in segments {
        verified.push(verify_single_segment(segment)?);
    }
    if let Some(expected) = expected_refs {
        let mut expected_map = BTreeMap::new();
        for seg_ref in expected {
            validate_segment_ref(seg_ref)?;
            if expected_map
                .insert(seg_ref.segment_id.clone(), seg_ref.clone())
                .is_some()
            {
                return Err(CoreError::InvalidInput(
                    "duplicate expected history segment ref".into(),
                ));
            }
        }
        let mut actual_map = BTreeMap::new();
        for seg_ref in &verified {
            actual_map.insert(seg_ref.segment_id.clone(), seg_ref.clone());
        }
        if actual_map != expected_map {
            return Err(CoreError::InvalidInput(
                "history segments do not match expected refs".into(),
            ));
        }
    }
    Ok(verified)
}

fn verify_single_segment(segment: &HistorySegment) -> Result<HistorySegmentRef, CoreError> {
    if segment.version != HISTORY_SEGMENT_VERSION {
        return Err(CoreError::InvalidInput(
            "unsupported history segment version".into(),
        ));
    }
    if !is_valid_month(&segment.month)
        || segment.sessions.is_empty()
        || segment.sessions.len() > MAX_SEGMENT_SESSIONS
    {
        return Err(CoreError::InvalidInput("invalid history segment".into()));
    }
    for session in &segment.sessions {
        validate_archived_session(session, &segment.month)?;
    }
    let record = build_segment_record(&segment.month, segment.sessions.clone())?;
    Ok(HistorySegmentRef {
        segment_id: record.segment_id,
        month: record.month,
        sha256: record.sha256,
        session_count: record.session_count,
        min_ended_at_ms: record.min_ended_at_ms,
        max_ended_at_ms: record.max_ended_at_ms,
    })
}

fn validate_archived_session(session: &ArchivedSession, month: &str) -> Result<(), CoreError> {
    validate::validate_id(&session.timer_id, "archived timerId")?;
    validate::validate_optional_id(session.task_id.as_deref(), "archived taskId")?;
    validate::validate_optional_id(
        session.terminal_event_id.as_deref(),
        "archived terminalEventId",
    )?;
    if !DURATION_PHASES.contains(&session.phase.as_str()) {
        return Err(CoreError::InvalidInput("invalid archived phase".into()));
    }
    if !matches!(
        session.status.as_str(),
        "completed" | "cancelled" | "superseded"
    ) {
        return Err(CoreError::InvalidInput("invalid archived status".into()));
    }
    if !(MIN_PLAN_MS..=MAX_PLAN_MS).contains(&session.planned_duration_ms) {
        return Err(CoreError::InvalidInput(
            "invalid archived plannedDurationMs".into(),
        ));
    }
    if session.open_ended && session.phase != "focus" {
        return Err(CoreError::InvalidInput("invalid archived openEnded".into()));
    }
    let limit = if session.open_ended {
        MAX_OPEN_ENDED_MS
    } else {
        session.planned_duration_ms
    };
    if !(0..=limit).contains(&session.elapsed_ms) {
        return Err(CoreError::InvalidInput("invalid archived elapsedMs".into()));
    }
    validate::validate_timestamp_ms(session.started_at_ms, "archived startedAtMs")?;
    validate::validate_timestamp_ms(session.ended_at_ms, "archived endedAtMs")?;
    validate_archived_versions(session)?;
    if utc_month_from_ms(session.ended_at_ms)? != month {
        return Err(CoreError::InvalidInput(
            "archived session month mismatch".into(),
        ));
    }
    Ok(())
}

fn validate_archived_versions(session: &ArchivedSession) -> Result<(), CoreError> {
    for (label, key) in [
        ("archived startedVersion", &session.started_version),
        ("archived finishVersion", &session.finish_version),
        (
            "archived lastActivationVersion",
            &session.last_activation_version,
        ),
    ] {
        if let Some(version) = key {
            validate::validate_id(&version.id, label)?;
            validate::validate_id(&version.device_id, label)?;
            validate::validate_timestamp_ms(version.at_ms, label)?;
        }
    }
    for (key, elapsed, _) in &session.observations {
        validate::validate_id(&key.id, "archived observation id")?;
        validate::validate_id(&key.device_id, "archived observation deviceId")?;
        validate::validate_timestamp_ms(key.at_ms, "archived observation atMs")?;
        if !(0..=MAX_OPEN_ENDED_MS).contains(elapsed) {
            return Err(CoreError::InvalidInput(
                "invalid archived observation elapsedMs".into(),
            ));
        }
    }
    Ok(())
}

fn project_archived_history(
    segments: &[HistorySegment],
    refs: &[HistorySegmentRef],
    snapshot: Option<&EventLogSnapshot>,
) -> Result<Vec<HistoryItem>, CoreError> {
    let mut grouped: BTreeMap<&str, Vec<(&str, &ArchivedSession)>> = BTreeMap::new();
    for (segment, seg_ref) in segments.iter().zip(refs) {
        for session in &segment.sessions {
            if snapshot.is_some_and(|s| s.sessions.contains_key(&session.timer_id)) {
                continue;
            }
            grouped
                .entry(&session.timer_id)
                .or_default()
                .push((&seg_ref.sha256, session));
        }
    }
    let mut ordered: Vec<(&ArchivedSession, i64)> = grouped
        .into_values()
        .map(|rows| select_and_resolve_archived(&rows))
        .collect();
    ordered.sort_by(|(left, _), (right, _)| {
        left.ended_at_ms
            .cmp(&right.ended_at_ms)
            .then_with(|| left.timer_id.cmp(&right.timer_id))
    });
    ordered
        .into_iter()
        .map(|(session, elapsed_ms)| history_item_from_archived(session, elapsed_ms, snapshot))
        .collect()
}

fn select_and_resolve_archived<'a>(
    rows: &[(&'a str, &'a ArchivedSession)],
) -> (&'a ArchivedSession, i64) {
    let (mut win_sha, mut winner) = rows[0];
    for &(sha, candidate) in &rows[1..] {
        if archived_session_wins(candidate, sha, winner, win_sha) {
            win_sha = sha;
            winner = candidate;
        }
    }
    if rows.len() == 1 || !winner.explicit_finish {
        return (winner, winner.elapsed_ms);
    }
    let (Some(sv), Some(fv)) = (&winner.started_version, &winner.finish_version) else {
        return (winner, winner.elapsed_ms);
    };
    let mut combined = winner.observations.clone();
    for &(_, row) in rows {
        if row.started_version.as_ref() == Some(sv) {
            combined.extend(row.observations.iter().cloned());
        }
    }
    if combined.is_empty() {
        return (winner, winner.elapsed_ms);
    }
    let (anchor, elapsed, running) = combined
        .iter()
        .rev()
        .find(|(key, _, _)| key < fv && key > sv)
        .cloned()
        .unwrap_or((sv.clone(), 0, true));
    let delta = if running {
        winner.ended_at_ms.saturating_sub(anchor.at_ms)
    } else {
        0
    };
    let limit = if winner.open_ended {
        MAX_OPEN_ENDED_MS
    } else {
        winner.planned_duration_ms
    };
    (winner, elapsed.saturating_add(delta).clamp(0, limit))
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ArchivedTerminalRank<'a> {
    NonExplicit {
        rank_version: Option<&'a super::model::VersionKey>,
        terminal_rank: u8,
        last_activation_version: Option<&'a super::model::VersionKey>,
        elapsed_ms: i64,
        ended_at_ms: i64,
        sha: &'a str,
    },
    Explicit {
        finish_version: std::cmp::Reverse<Option<&'a super::model::VersionKey>>,
        ended_at_ms: std::cmp::Reverse<i64>,
        sha: std::cmp::Reverse<&'a str>,
    },
}

fn archived_session_rank<'a>(
    session: &'a ArchivedSession,
    sha: &'a str,
) -> (
    Option<&'a super::model::VersionKey>,
    ArchivedTerminalRank<'a>,
) {
    let terminal = if session.explicit_finish {
        ArchivedTerminalRank::Explicit {
            finish_version: std::cmp::Reverse(session.finish_version.as_ref()),
            ended_at_ms: std::cmp::Reverse(session.ended_at_ms),
            sha: std::cmp::Reverse(sha),
        }
    } else {
        let rank_version = if session.status == "superseded" {
            session
                .last_activation_version
                .as_ref()
                .max(session.started_version.as_ref())
        } else {
            session.finish_version.as_ref()
        };
        let terminal_rank = match session.status.as_str() {
            "completed" => 3,
            "cancelled" => 2,
            "superseded" => 1,
            _ => 0,
        };
        ArchivedTerminalRank::NonExplicit {
            rank_version,
            terminal_rank,
            last_activation_version: session.last_activation_version.as_ref(),
            elapsed_ms: session.elapsed_ms,
            ended_at_ms: session.ended_at_ms,
            sha,
        }
    };
    (session.started_version.as_ref(), terminal)
}

fn archived_session_wins(
    candidate: &ArchivedSession,
    candidate_sha: &str,
    existing: &ArchivedSession,
    existing_sha: &str,
) -> bool {
    archived_session_rank(candidate, candidate_sha) > archived_session_rank(existing, existing_sha)
}

fn history_item_from_archived(
    session: &ArchivedSession,
    elapsed_ms: i64,
    snapshot: Option<&EventLogSnapshot>,
) -> Result<HistoryItem, CoreError> {
    let ended_at = format_ms(session.ended_at_ms)?;
    let completed_at = (session.status == "completed").then(|| ended_at.clone());
    let task_id = session.task_id.as_deref().map(|id| match snapshot {
        Some(snap) => resolve_rename_target(&snap.renames, id).to_owned(),
        None => id.to_owned(),
    });
    Ok(HistoryItem {
        id: session.timer_id.clone(),
        timer_id: session.timer_id.clone(),
        task_id,
        command_id: session.terminal_event_id.clone(),
        phase: session.phase.clone(),
        status: session.status.clone(),
        planned_duration_ms: session.planned_duration_ms,
        completed_at,
        ended_at: Some(ended_at),
        elapsed_ms: Some(elapsed_ms),
        started_at: Some(format_ms(session.started_at_ms)?),
        open_ended: session.open_ended,
    })
}

fn utc_month_from_ms(ms: i64) -> Result<String, CoreError> {
    let dt = DateTime::<Utc>::from_timestamp_millis(ms)
        .ok_or_else(|| CoreError::InvalidTimestamp(ms.to_string()))?;
    if !(1970..=9999).contains(&dt.year()) {
        return Err(CoreError::InvalidTimestamp(ms.to_string()));
    }
    Ok(format!("{:04}-{:02}", dt.year(), dt.month()))
}

fn is_valid_month(month: &str) -> bool {
    let bytes = month.as_bytes();
    if bytes.len() != 7 || bytes[4] != b'-' {
        return false;
    }
    let Ok(year) = month[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(m) = month[5..7].parse::<u32>() else {
        return false;
    };
    (1970..=9999).contains(&year) && (1..=12).contains(&m)
}

fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

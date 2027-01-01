use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::sync_projection::DURATION_PHASES;
use crate::timer::HistoryItem;
use crate::{CoreError, check_input_len};

use super::model::{
    ArchivedSession, EmittedHistorySegment, Event, EventAction, EventLogSnapshot, HistorySegment,
    HistorySegmentRef, MAX_OPEN_ENDED_MS, MAX_PLAN_MS, MAX_SAFE_INTEGER, MAX_SEGMENT_SESSIONS,
    MIN_PLAN_MS, SNAPSHOT_VERSION_SEGMENTS, SegmentEvidence, VectorClock, VersionKey,
};
use super::project::format_ms;
use super::reducer::effective_task_version;
use super::task_renames::TaskRenames;
use super::{archive, replay, validate};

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
    /// Events the snapshot does not cover yet. A pending rename also renames sealed rows.
    #[serde(default)]
    events: Vec<Event>,
    /// The segments that the reduction left sealed. Without them, every segment counts as sealed.
    #[serde(default)]
    history_segments: Option<Vec<HistorySegmentRef>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectSegmentsOutput {
    history: Vec<HistoryItem>,
    verified_refs: Vec<HistorySegmentRef>,
}

pub(super) fn build_segment_record(
    month: &str,
    sessions: Vec<ArchivedSession>,
    evidence: SegmentEvidence,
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
        evidence,
    };
    let digest = Sha256::digest(serde_json::to_vec(&segment)?);
    let sha256 = format!("{digest:x}");
    let timer_keys_sha256 = archive::timer_keys_sha256(&archive::timer_keys(&segment.evidence));
    let segment_id = format!("{month}:{}", &sha256[..16]);
    Ok(EmittedHistorySegment {
        segment_id,
        month: month.to_owned(),
        sha256,
        timer_keys_sha256,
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
        && (snapshot.history_sealed_before_ms > 0
            || !snapshot.history_segments.is_empty()
            || !snapshot.archived_timer_keys.is_empty())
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
        // The cutoff decides which starts can reach sealed history, so it must cover every row.
        if seg_ref.max_ended_at_ms >= snapshot.history_sealed_before_ms {
            return Err(CoreError::InvalidInput(
                "history segment ends after historySealedBeforeMs".into(),
            ));
        }
    }
    archive::validate_timer_keys(snapshot)
}

pub(crate) fn validate_segment_ref(seg_ref: &HistorySegmentRef) -> Result<(), CoreError> {
    if !is_valid_month(&seg_ref.month) {
        return Err(CoreError::InvalidInput(
            "invalid history segment month".into(),
        ));
    }
    if !is_valid_sha256_hex(&seg_ref.sha256) || !is_valid_sha256_hex(&seg_ref.timer_keys_sha256) {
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
    let events = validate::validate_and_dedup_events(input.events)?;
    let current = state_with_events(
        input.snapshot.as_ref(),
        events,
        input.history_segments.as_deref(),
    )?;
    let history = project_archived_history(
        &input.segments,
        &verified,
        input.snapshot.as_ref(),
        &TaskRenames::of(&current),
    )?;
    Ok(serde_json::to_string(&ProjectSegmentsOutput {
        history,
        verified_refs: verified,
    })?)
}

/// Holds the same renames and tasks that a reduction of this snapshot and these events has.
fn state_with_events(
    snapshot: Option<&EventLogSnapshot>,
    events: Vec<Event>,
    still_sealed: Option<&[HistorySegmentRef]>,
) -> Result<EventLogSnapshot, CoreError> {
    let mut base = snapshot.cloned().unwrap_or_default();
    if let Some(still_sealed) = still_sealed {
        base = archive::without_restored_segments(base, still_sealed)?;
    }
    if events.is_empty() {
        return Ok(base);
    }
    let now_ms = base.compacted_at_ms;
    Ok(replay(base, events, now_ms).state)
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

pub(super) fn verify_single_segment(
    segment: &HistorySegment,
) -> Result<HistorySegmentRef, CoreError> {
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
    validate_evidence(segment)?;
    let record = build_segment_record(
        &segment.month,
        segment.sessions.clone(),
        segment.evidence.clone(),
    )?;
    Ok(HistorySegmentRef {
        segment_id: record.segment_id,
        month: record.month,
        sha256: record.sha256,
        timer_keys_sha256: record.timer_keys_sha256,
        session_count: record.session_count,
        min_ended_at_ms: record.min_ended_at_ms,
        max_ended_at_ms: record.max_ended_at_ms,
    })
}

/// Every row needs the facts behind it, and every fact needs a row that explains its presence.
fn validate_evidence(segment: &HistorySegment) -> Result<(), CoreError> {
    let evidence = &segment.evidence;
    let mut vector_clock = VectorClock::new();
    for event in evidence.dependent_events.values() {
        let seen = vector_clock.entry(event.device_id.clone()).or_insert(0);
        *seen = event.origin_seq.max(*seen);
    }
    validate::validate_snapshot(&EventLogSnapshot {
        vector_clock,
        sessions: evidence.sessions.clone(),
        dependent_events: evidence.dependent_events.clone(),
        recovered_children: evidence.recovered_children.clone(),
        ..EventLogSnapshot::default()
    })?;
    let rows: BTreeSet<&str> = segment
        .sessions
        .iter()
        .map(|session| session.timer_id.as_str())
        .collect();
    let suppressed: BTreeSet<&str> = evidence
        .dependent_events
        .values()
        .filter_map(|event| match &event.action {
            EventAction::TimerStart {
                timer_id,
                after_timer_id: Some(parent),
                ..
            } if rows.contains(parent.as_str()) => Some(timer_id.as_str()),
            _ => None,
        })
        .collect();
    let archived = archive::evidence_timer_ids(evidence);
    if rows.len() != segment.sessions.len()
        || !rows.iter().all(|id| archived.contains(*id))
        || !archived
            .iter()
            .all(|id| rows.contains(id.as_str()) || suppressed.contains(id.as_str()))
    {
        return Err(CoreError::InvalidInput(
            "history segment evidence does not match its sessions".into(),
        ));
    }
    Ok(())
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
    validate_archived_task_version(session)?;
    validate::validate_timestamp_ms(session.started_at_ms, "archived startedAtMs")?;
    validate::validate_timestamp_ms(session.ended_at_ms, "archived endedAtMs")?;
    if utc_month_from_ms(session.ended_at_ms)? != month {
        return Err(CoreError::InvalidInput(
            "archived session month mismatch".into(),
        ));
    }
    Ok(())
}

fn validate_archived_task_version(session: &ArchivedSession) -> Result<(), CoreError> {
    let Some(version) = &session.task_version else {
        return Ok(());
    };
    if session.task_id.is_none() {
        return Err(CoreError::InvalidInput(
            "archived taskVersion needs a taskId".into(),
        ));
    }
    validate::validate_id(&version.id, "archived taskVersion id")?;
    validate::validate_id(&version.device_id, "archived taskVersion deviceId")?;
    validate::validate_timestamp_ms(version.at_ms, "archived taskVersion atMs")
}

fn project_archived_history(
    segments: &[HistorySegment],
    refs: &[HistorySegmentRef],
    snapshot: Option<&EventLogSnapshot>,
    renames: &TaskRenames<'_>,
) -> Result<Vec<HistoryItem>, CoreError> {
    let mut present = snapshot.map_or_else(BTreeSet::new, archive::retained_timer_ids);
    let mut ordered = Vec::new();
    for (segment, seg_ref) in segments.iter().zip(refs) {
        if snapshot.is_some_and(|s| s.history_segments.get(&seg_ref.segment_id) != Some(seg_ref)) {
            return Err(CoreError::InvalidInput(
                "history segment is not referenced by the snapshot".into(),
            ));
        }
        // Two copies of a timer come from different checkpoints, and picking one of them would
        // guess at a history that neither checkpoint holds.
        archive::claim_archived_timers(&mut present, &segment.evidence)?;
        let rows = segment.sessions.iter();
        ordered.extend(rows.map(|session| (session, &segment.evidence)));
    }
    ordered.sort_by(|(left, _), (right, _)| {
        left.ended_at_ms
            .cmp(&right.ended_at_ms)
            .then_with(|| left.timer_id.cmp(&right.timer_id))
    });
    ordered
        .into_iter()
        .map(|(session, evidence)| history_item_from_archived(session, evidence, renames))
        .collect()
}

/// When the session got its task, so that only later renames move it.
fn assigned_version(session: &ArchivedSession, evidence: &SegmentEvidence) -> VersionKey {
    session
        .task_version
        .clone()
        .or_else(|| evidence_task_version(&session.timer_id, evidence))
        .unwrap_or_default()
}

/// The task version in the stored states of a timer. Dependent events are not enough to tell,
/// because the timer that decides about them can be in another segment.
pub(super) fn evidence_task_version(
    timer_id: &str,
    evidence: &SegmentEvidence,
) -> Option<VersionKey> {
    let recovered = || {
        let children = evidence.recovered_children.values();
        children
            .filter(|child| child.timer_id == timer_id)
            .max_by_key(|child| &child.started_version)
    };
    let stored = evidence.sessions.get(timer_id).or_else(recovered);
    stored.map(effective_task_version)
}

fn history_item_from_archived(
    session: &ArchivedSession,
    evidence: &SegmentEvidence,
    renames: &TaskRenames<'_>,
) -> Result<HistoryItem, CoreError> {
    let ended_at = format_ms(session.ended_at_ms)?;
    let completed_at = (session.status == "completed").then(|| ended_at.clone());
    let task_id = session.task_id.as_deref().map(|id| {
        renames
            .resolve(id, &assigned_version(session, evidence))
            .to_owned()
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
        elapsed_ms: Some(session.elapsed_ms),
        started_at: Some(format_ms(session.started_at_ms)?),
        open_ended: session.open_ended,
    })
}

pub(super) fn utc_month_from_ms(ms: i64) -> Result<String, CoreError> {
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

use std::collections::BTreeMap;

use chrono::NaiveDate;

use crate::CoreError;
use crate::sync_projection::{DURATION_PHASES, is_canonical_task_identity, is_valid_duration};

use super::model::{
    Event, EventAction, EventLogSnapshot, MAX_OPEN_ENDED_MS, MAX_PLAN_MS, MAX_SAFE_INTEGER,
    MIN_PLAN_MS, SNAPSHOT_VERSION, SNAPSHOT_VERSION_SEGMENTS, SnapshotSession,
};
use super::task_renames::in_order;

const MIN_ID_LEN: usize = 1;
const MAX_ID_LEN: usize = 128;

pub(crate) fn validate_timestamp_ms(ms: i64, field: &str) -> Result<(), CoreError> {
    if !(1..=MAX_SAFE_INTEGER).contains(&ms) {
        return Err(CoreError::InvalidInput(format!("invalid {field}")));
    }
    Ok(())
}

pub(crate) fn validate_snapshot(snapshot: &EventLogSnapshot) -> Result<(), CoreError> {
    if !matches!(
        snapshot.version,
        1 | SNAPSHOT_VERSION | SNAPSHOT_VERSION_SEGMENTS
    ) {
        return Err(CoreError::InvalidInput(
            "unsupported event log snapshot version".into(),
        ));
    }
    if !(0..=MAX_SAFE_INTEGER).contains(&snapshot.compacted_up_to_seq)
        || !(0..=MAX_SAFE_INTEGER).contains(&snapshot.compacted_at_ms)
    {
        return Err(CoreError::InvalidInput(
            "invalid event log snapshot cursor".into(),
        ));
    }
    validate_vector_clock(&snapshot.vector_clock)?;
    for (id, event) in &snapshot.dependent_events {
        validate_event(event)?;
        if id != &event.id
            || super::dependent_timer(&event.action).is_none()
            || event.origin_seq
                > snapshot
                    .vector_clock
                    .get(&event.device_id)
                    .copied()
                    .unwrap_or(0)
        {
            return Err(CoreError::InvalidInput("invalid dependent event".into()));
        }
    }
    for (id, session) in &snapshot.recovered_children {
        let valid = snapshot.dependent_events.get(id).is_some_and(|event| {
            matches!(&event.action, EventAction::TimerStart { timer_id, after_timer_id: Some(_), .. }
                if timer_id == &session.timer_id && super::model::VersionKey::from_event(event) == session.started_version)
        });
        let overlaps = snapshot
            .sessions
            .get(&session.timer_id)
            .is_some_and(|live| live.started_version == session.started_version);
        if !valid || overlaps {
            return Err(CoreError::InvalidInput("invalid recovered child".into()));
        }
        validate_snapshot_sessions([(&session.timer_id, session)])?;
    }
    validate_task_edits(snapshot)?;
    validate_snapshot_durations(snapshot)?;
    super::segments::validate_history_segments(snapshot)?;
    validate_snapshot_sessions(&snapshot.sessions)
}

fn validate_task_edits(snapshot: &EventLogSnapshot) -> Result<(), CoreError> {
    if in_order(&snapshot.renames) && in_order(&snapshot.completions) && in_order(&snapshot.plans) {
        return Ok(());
    }
    Err(CoreError::InvalidInput("invalid earlier task edits".into()))
}

fn validate_snapshot_sessions<'a>(
    sessions: impl IntoIterator<Item = (&'a String, &'a SnapshotSession)>,
) -> Result<(), CoreError> {
    for (timer_id, session) in sessions {
        validate_id(timer_id, "snapshot session key")?;
        validate_id(&session.timer_id, "snapshot session timerId")?;
        if session.timer_id != *timer_id {
            return Err(CoreError::InvalidInput(
                "mismatched snapshot session timerId".into(),
            ));
        }
        validate_snapshot_session_timing(session)?;
        validate_replaced_sessions(session)?;
        validate_session_edits(session)?;
        if let Some(key) = &session.cleared_at {
            validate_id(&key.id, "clear id")?;
            validate_id(&key.device_id, "clear deviceId")?;
            validate_timestamp_ms(key.at_ms, "clear atMs")?;
        }
        for key in session
            .background_ends
            .iter()
            .flat_map(|(end, at)| [end, at])
        {
            validate_id(&key.id, "background end id")?;
            validate_id(&key.device_id, "background end deviceId")?;
            validate_timestamp_ms(key.at_ms, "background end atMs")?;
        }
        for key in &session.later_finishes {
            validate_id(&key.id, "later finish id")?;
            validate_id(&key.device_id, "later finish deviceId")?;
            validate_timestamp_ms(key.at_ms, "later finish atMs")?;
            if !session.explicitly_finished() || key <= &session.last_version {
                return Err(CoreError::InvalidInput("invalid later finish".into()));
            }
        }
        for key in session.prior_starts.union(&session.prior_controls) {
            validate_id(&key.id, "prior start id")?;
            validate_id(&key.device_id, "prior start deviceId")?;
            validate_timestamp_ms(key.at_ms, "prior start atMs")?;
            if key >= &session.started_version {
                return Err(CoreError::InvalidInput("invalid prior start".into()));
            }
        }
        validate_observations(session)?;
    }
    Ok(())
}

fn validate_replaced_sessions(session: &SnapshotSession) -> Result<(), CoreError> {
    let mut last = None;
    for old in &session.replaced_sessions {
        if !old.replaced_sessions.is_empty()
            || !session.prior_starts.contains(&old.started_version)
            || last.is_some_and(|key| key >= &old.started_version)
        {
            return Err(CoreError::InvalidInput("invalid replaced session".into()));
        }
        validate_snapshot_sessions([(&session.timer_id, old)])?;
        last = Some(&old.started_version);
    }
    Ok(())
}

fn validate_session_edits(session: &SnapshotSession) -> Result<(), CoreError> {
    for (key, elapsed) in &session.legacy_pauses {
        validate_id(&key.id, "legacy pause id")?;
        validate_id(&key.device_id, "legacy pause deviceId")?;
        validate_timestamp_ms(key.at_ms, "legacy pause atMs")?;
        if key <= &session.started_version || !(0..=session.elapsed_limit_ms()).contains(elapsed) {
            return Err(CoreError::InvalidInput("invalid legacy pause".into()));
        }
    }
    if !session.prior_paused_starts.is_subset(&session.prior_starts) {
        return Err(CoreError::InvalidInput("unknown paused timer start".into()));
    }
    for (key, limit) in &session.prior_limits {
        if !session.prior_starts.contains(key) || !(MIN_PLAN_MS..=MAX_OPEN_ENDED_MS).contains(limit)
        {
            return Err(CoreError::InvalidInput("invalid prior timer limit".into()));
        }
    }
    for (key, elapsed) in session
        .prior_resumes
        .iter()
        .map(|(v, e)| (v, e))
        .chain(session.prior_stops.iter().map(|(v, e, _)| (v, e)))
    {
        if !session.prior_controls.contains(key) || !(0..=MAX_OPEN_ENDED_MS).contains(elapsed) {
            return Err(CoreError::InvalidInput("invalid prior observation".into()));
        }
    }
    if !session.prior_finishes.is_subset(&session.prior_controls) {
        return Err(CoreError::InvalidInput("invalid prior finish".into()));
    }
    for (key, task_id) in &session.task_edits {
        validate_id(&key.id, "task edit id")?;
        validate_id(&key.device_id, "task edit deviceId")?;
        validate_timestamp_ms(key.at_ms, "task edit atMs")?;
        validate_optional_id(task_id.as_deref(), "taskId")?;
        if key < &session.started_version {
            return Err(CoreError::InvalidInput("invalid task edit".into()));
        }
    }
    Ok(())
}

fn validate_observations(session: &SnapshotSession) -> Result<(), CoreError> {
    let mut cancellations = session.cancellations.clone();
    for (key, elapsed, running) in &session.observations {
        if !running {
            cancellations.remove(key);
        }
        validate_id(&key.id, "observation id")?;
        validate_id(&key.device_id, "observation deviceId")?;
        validate_timestamp_ms(key.at_ms, "observation atMs")?;
        if key <= &session.started_version || !(0..=MAX_OPEN_ENDED_MS).contains(elapsed) {
            return Err(CoreError::InvalidInput("invalid timer observation".into()));
        }
    }
    if !cancellations.is_empty()
        || !session
            .legacy_cancellations
            .is_subset(&session.cancellations)
    {
        return Err(CoreError::InvalidInput(
            "missing cancellation observation".into(),
        ));
    }
    Ok(())
}

fn validate_snapshot_session_timing(session: &SnapshotSession) -> Result<(), CoreError> {
    if !DURATION_PHASES.contains(&session.phase.as_str()) {
        return Err(CoreError::InvalidInput(
            "invalid snapshot session phase".into(),
        ));
    }
    if !matches!(
        session.status.as_str(),
        "running" | "paused" | "completed" | "cancelled" | "superseded"
    ) {
        return Err(CoreError::InvalidInput(
            "invalid snapshot session status".into(),
        ));
    }
    if !(MIN_PLAN_MS..=MAX_PLAN_MS).contains(&session.planned_duration_ms) {
        return Err(CoreError::InvalidInput(
            "invalid snapshot session plannedDurationMs".into(),
        ));
    }
    if session.open_ended && session.phase != "focus" {
        return Err(CoreError::InvalidInput(
            "invalid openEnded snapshot session".into(),
        ));
    }
    let limit = session.elapsed_limit_ms();
    if !(0..=limit).contains(&session.elapsed_at_anchor_ms)
        || session
            .inferred_elapsed_ms
            .is_some_and(|elapsed| !(0..=limit).contains(&elapsed))
    {
        return Err(CoreError::InvalidInput(
            "invalid snapshot session elapsedAtAnchorMs".into(),
        ));
    }
    validate_timestamp_ms(session.started_at_ms, "snapshot session startedAtMs")?;
    validate_timestamp_ms(session.anchor_at_ms, "snapshot session anchorAtMs")?;
    if let Some(ended) = session.ended_at_ms {
        validate_timestamp_ms(ended, "snapshot session endedAtMs")?;
    }
    if let Some(pre_anchor) = session.pre_auto_anchor_at_ms {
        validate_timestamp_ms(pre_anchor, "snapshot session preAutoAnchorAtMs")?;
    }
    if let Some(pre_elapsed) = session.pre_auto_elapsed_ms {
        if !(0..=limit).contains(&pre_elapsed) {
            return Err(CoreError::InvalidInput(
                "invalid snapshot session preAutoElapsedMs".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_vector_clock(clock: &BTreeMap<String, i64>) -> Result<(), CoreError> {
    for (device_id, &seq) in clock {
        validate_id(device_id, "vectorClock deviceId")?;
        if !(0..=MAX_SAFE_INTEGER).contains(&seq) {
            return Err(CoreError::InvalidInput(
                "invalid vectorClock sequence".into(),
            ));
        }
    }
    Ok(())
}

fn validate_snapshot_durations(snapshot: &EventLogSnapshot) -> Result<(), CoreError> {
    for phase in DURATION_PHASES {
        let Some(duration) = snapshot.durations.get(phase) else {
            return Err(CoreError::InvalidInput(
                "missing duration phase in snapshot".into(),
            ));
        };
        if !is_valid_duration(phase, duration.duration_ms) {
            return Err(CoreError::InvalidInput(
                "invalid duration in snapshot".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_and_dedup_events(events: Vec<Event>) -> Result<Vec<Event>, CoreError> {
    let mut by_id: BTreeMap<String, Event> = BTreeMap::new();
    for event in events {
        validate_event(&event)?;
        if let Some(existing) = by_id.get(&event.id) {
            if !same_canonical_event(existing, &event) {
                return Err(CoreError::InvalidInput(
                    "conflicting duplicate event id".into(),
                ));
            }
            continue;
        }
        by_id.insert(event.id.clone(), event);
    }
    Ok(by_id.into_values().collect())
}

pub(super) fn same_canonical_event(left: &Event, right: &Event) -> bool {
    left.id == right.id
        && left.device_id == right.device_id
        && left.origin_seq == right.origin_seq
        && left.at_ms == right.at_ms
        && left.action == right.action
}

pub(crate) fn validate_event(event: &Event) -> Result<(), CoreError> {
    validate_id(&event.id, "event.id")?;
    validate_id(&event.device_id, "event.deviceId")?;
    if !(1..=MAX_SAFE_INTEGER).contains(&event.origin_seq) {
        return Err(CoreError::InvalidInput("invalid event.originSeq".into()));
    }
    validate_timestamp_ms(event.at_ms, "event.atMs")?;
    if let Some(seq) = event.seq {
        if !(1..=MAX_SAFE_INTEGER).contains(&seq) {
            return Err(CoreError::InvalidInput("invalid event.seq".into()));
        }
    }
    validate_action(&event.action)
}

fn validate_action(action: &EventAction) -> Result<(), CoreError> {
    match action {
        EventAction::TaskStartFocus {
            timer_id,
            task_id,
            title,
            planned_duration_ms,
            open_ended,
        } => {
            validate_task_upsert(task_id, title)?;
            validate_timer_start(
                timer_id,
                "focus",
                *planned_duration_ms,
                Some(task_id),
                *open_ended,
                None,
            )
        }
        EventAction::TimerStart { .. }
        | EventAction::TimerPause { .. }
        | EventAction::TimerResume { .. }
        | EventAction::TimerFinish { .. }
        | EventAction::TimerCancel { .. }
        | EventAction::TimerClear { .. }
        | EventAction::TimerRetarget { .. } => validate_timer_action(action),
        EventAction::TaskUpsert { .. }
        | EventAction::TaskRename { .. }
        | EventAction::TaskDelete { .. }
        | EventAction::TaskComplete { .. }
        | EventAction::TaskPlan { .. } => validate_task_action(action),
        EventAction::PrefDuration { phase, duration_ms } => {
            validate_pref_duration(phase, *duration_ms)
        }
        EventAction::PrefAutoStart { .. } | EventAction::Unknown => Ok(()),
        EventAction::PrefSelectedTask { task_id } => {
            validate_optional_id(task_id.as_deref(), "taskId")
        }
    }
}

fn validate_timer_action(action: &EventAction) -> Result<(), CoreError> {
    match action {
        EventAction::TimerStart {
            timer_id,
            phase,
            planned_duration_ms,
            task_id,
            open_ended,
            after_timer_id,
        } => validate_timer_start(
            timer_id,
            phase,
            *planned_duration_ms,
            task_id.as_deref(),
            *open_ended,
            after_timer_id.as_deref(),
        ),
        EventAction::TimerPause {
            timer_id,
            observed_elapsed_ms,
        }
        | EventAction::TimerResume {
            timer_id,
            observed_elapsed_ms,
        }
        | EventAction::TimerCancel {
            timer_id,
            observed_elapsed_ms,
        } => {
            validate_id(timer_id, "timerId")?;
            validate_elapsed(*observed_elapsed_ms)
        }
        EventAction::TimerFinish { timer_id } | EventAction::TimerClear { timer_id } => {
            validate_id(timer_id, "timerId")
        }
        EventAction::TimerRetarget { timer_id, task_id } => {
            validate_id(timer_id, "timerId")?;
            validate_optional_id(task_id.as_deref(), "taskId")
        }
        _ => Ok(()),
    }
}

fn validate_task_action(action: &EventAction) -> Result<(), CoreError> {
    match action {
        EventAction::TaskUpsert { task_id, title } => validate_task_upsert(task_id, title),
        EventAction::TaskRename {
            task_id,
            new_task_id,
            title,
        } => validate_task_rename(task_id, new_task_id, title),
        EventAction::TaskDelete { task_id } | EventAction::TaskComplete { task_id, .. } => {
            validate_id(task_id, "taskId")
        }
        EventAction::TaskPlan {
            task_id,
            day,
            rank,
            estimate,
        } => validate_task_plan(task_id, day.as_deref(), *rank, *estimate),
        _ => Ok(()),
    }
}

fn validate_timer_start(
    timer_id: &str,
    phase: &str,
    planned_duration_ms: i64,
    task_id: Option<&str>,
    open_ended: bool,
    after_timer_id: Option<&str>,
) -> Result<(), CoreError> {
    validate_id(timer_id, "timerId")?;
    if !DURATION_PHASES.contains(&phase) {
        return Err(CoreError::InvalidInput("invalid timer phase".into()));
    }
    if !(MIN_PLAN_MS..=MAX_PLAN_MS).contains(&planned_duration_ms) {
        return Err(CoreError::InvalidInput("invalid plannedDurationMs".into()));
    }
    if open_ended && phase != "focus" {
        return Err(CoreError::InvalidInput(
            "only focus sessions may be open-ended".into(),
        ));
    }
    validate_optional_id(task_id, "taskId")?;
    validate_optional_id(after_timer_id, "afterTimerId")
}

fn validate_task_upsert(task_id: &str, title: &str) -> Result<(), CoreError> {
    validate_id(task_id, "taskId")?;
    if !is_canonical_task_identity(task_id, title)? {
        return Err(CoreError::InvalidInput(
            "invalid task identity or title".into(),
        ));
    }
    Ok(())
}

fn validate_task_rename(task_id: &str, new_task_id: &str, title: &str) -> Result<(), CoreError> {
    validate_id(task_id, "taskId")?;
    validate_id(new_task_id, "newTaskId")?;
    if task_id == new_task_id || !is_canonical_task_identity(new_task_id, title)? {
        return Err(CoreError::InvalidInput("invalid task rename".into()));
    }
    Ok(())
}

pub(super) fn validate_task_plan(
    task_id: &str,
    day: Option<&str>,
    rank: i64,
    estimate: Option<u8>,
) -> Result<(), CoreError> {
    validate_id(task_id, "taskId")?;
    if let Some(day) = day {
        let valid = day.len() == 10
            && NaiveDate::parse_from_str(day, "%Y-%m-%d")
                .is_ok_and(|parsed| parsed.format("%Y-%m-%d").to_string() == day);
        if !valid {
            return Err(CoreError::InvalidInput("invalid plan day".into()));
        }
    } else if rank != 0 {
        return Err(CoreError::InvalidInput("invalid plan rank".into()));
    }
    if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&rank) {
        return Err(CoreError::InvalidInput("invalid plan rank".into()));
    }
    if estimate.is_some_and(|value| !(1..=12).contains(&value)) {
        return Err(CoreError::InvalidInput("invalid plan estimate".into()));
    }
    Ok(())
}

fn validate_pref_duration(phase: &str, duration_ms: i64) -> Result<(), CoreError> {
    if !is_valid_duration(phase, duration_ms) {
        return Err(CoreError::InvalidInput(
            "invalid duration preference".into(),
        ));
    }
    Ok(())
}

fn validate_elapsed(elapsed_ms: i64) -> Result<(), CoreError> {
    if !(0..=MAX_OPEN_ENDED_MS).contains(&elapsed_ms) {
        return Err(CoreError::InvalidInput("invalid observedElapsedMs".into()));
    }
    Ok(())
}

pub(crate) fn validate_id(value: &str, field: &str) -> Result<(), CoreError> {
    if !(MIN_ID_LEN..=MAX_ID_LEN).contains(&value.len()) || value.trim() != value {
        return Err(CoreError::InvalidInput(format!("invalid {field}")));
    }
    Ok(())
}

pub(crate) fn validate_optional_id(value: Option<&str>, field: &str) -> Result<(), CoreError> {
    match value {
        Some(id) => validate_id(id, field),
        None => Ok(()),
    }
}

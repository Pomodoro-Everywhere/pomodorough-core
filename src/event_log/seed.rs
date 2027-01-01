//! Turns projected state into a snapshot, so a room can start its event log
//! from the state that its members already have.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::sync_projection::{Task, is_canonical_task_identity};
use crate::timer::{CanonicalTimer, HistoryItem, Intent, parse_time};
use crate::{CoreError, check_input_len};

use super::model::{
    EventLogSnapshot, MAX_SNAPSHOT_BYTES, ProjectedTaskCompletion, ProjectedTaskPlan,
    SnapshotAutoStart, SnapshotCompletion, SnapshotDuration, SnapshotPlan, SnapshotSelectedTask,
    SnapshotSession, SnapshotTask, VersionKey, elapsed_limit_ms,
};
use super::reducer::{StartArgs, claim_version, new_started_session};
use super::validate;

// "!" sorts before every device ID that clients create, so a real edit wins
// over the seed in the same millisecond. A seeded start sorts after a seeded
// end, so a timer that starts in the millisecond another one ends stays newer.
const SEED_DEVICE: &str = "!seed";
const SEED_START_DEVICE: &str = "!seed:start";
/// The end of a timer that ended in the millisecond it started.
const SEED_INSTANT_END_DEVICE: &str = "!seed:start-end";
const SEED_STATE_DEVICE: &str = "!seed:state";
/// Keeps a paused copy apart from a running one with the same anchor time.
const SEED_PAUSED_DEVICE: &str = "!seed:state-paused";
/// Settings and tasks have no edit time in the projection. Any real edit is later.
const UNDATED_MS: i64 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedInput {
    state: SeedState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeedState {
    #[serde(default)]
    canonical_timer: Option<CanonicalTimer>,
    #[serde(default)]
    history: Vec<HistoryItem>,
    #[serde(default)]
    history_segments: Vec<serde_json::Value>,
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    task_completions: Vec<ProjectedTaskCompletion>,
    #[serde(default)]
    task_plans: Vec<ProjectedTaskPlan>,
    #[serde(default)]
    durations_ms: BTreeMap<String, i64>,
    #[serde(default)]
    auto_start_breaks: bool,
    #[serde(default)]
    selected_task_id: Option<String>,
}

#[derive(Serialize)]
struct SeedOutput {
    snapshot: EventLogSnapshot,
}

pub(crate) fn seed_snapshot_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let SeedInput { state } = serde_json::from_str(raw)?;
    if !state.history_segments.is_empty() {
        return Err(CoreError::InvalidInput(
            "seed state must list its whole history".into(),
        ));
    }
    let mut snapshot = EventLogSnapshot::default();
    seed_sessions(&mut snapshot, &state)?;
    seed_tasks(&mut snapshot, &state)?;
    seed_settings(&mut snapshot, &state)?;
    snapshot.compacted_at_ms = latest_change_ms(&snapshot);
    let content = serde_json::to_vec(&snapshot)?;
    if content.len() > MAX_SNAPSHOT_BYTES {
        return Err(CoreError::InvalidInput(
            "seed snapshot exceeds the size limit".into(),
        ));
    }
    // Equal state gives equal clocks. Different state gives each peer an entry
    // the other one lacks, so they exchange and join their snapshots.
    let clock_entry = format!("room-seed-{}", digest(&content));
    snapshot.vector_clock.insert(clock_entry, 1);
    validate::validate_snapshot(&snapshot)?;
    Ok(serde_json::to_string(&SeedOutput { snapshot })?)
}

/// Clients date a later edit after this time, so that the edit wins.
fn latest_change_ms(snapshot: &EventLogSnapshot) -> i64 {
    let sessions = snapshot.sessions.values().map(|session| {
        let changed_ms = session.last_version.at_ms.max(session.anchor_at_ms);
        changed_ms.max(session.ended_at_ms.unwrap_or(0))
    });
    let completions = snapshot.completions.values().map(|item| item.version.at_ms);
    let plans = snapshot.plans.values().map(|item| item.version.at_ms);
    sessions.chain(completions).chain(plans).max().unwrap_or(0)
}

fn seed_sessions(snapshot: &mut EventLogSnapshot, state: &SeedState) -> Result<(), CoreError> {
    // A superseded timer lost to a newer one, so this state shows no timer.
    let shown = state
        .canonical_timer
        .as_ref()
        .filter(|timer| timer.status != "superseded");
    for item in &state.history {
        let session = terminal_session(&with_timer_times(item, state.canonical_timer.as_ref()))?;
        let newer = snapshot
            .sessions
            .get(&session.timer_id)
            .is_none_or(|other| other.last_version <= session.last_version);
        if newer {
            snapshot.sessions.insert(session.timer_id.clone(), session);
        }
    }
    if let Some(timer) = &state.canonical_timer
        && !matches!(timer.status.as_str(), "running" | "paused")
        && !snapshot.sessions.contains_key(&timer.id)
    {
        let session = terminal_session(&history_item_of(timer))?;
        snapshot.sessions.insert(timer.id.clone(), session);
    }
    activate_after_instant_ends(&mut snapshot.sessions);
    let Some(timer) = shown else {
        hide_latest_sessions(snapshot);
        return Ok(());
    };
    let mut session = match snapshot.sessions.remove(&timer.id) {
        Some(session) => session,
        None => active_session(timer, &snapshot.sessions)?,
    };
    // History rows do not name the starting device.
    session
        .started_by_device_id
        .clone_from(&timer.started_by_device_id);
    if let Some(intent) = &timer.last_intent {
        apply_last_intent(&mut session, intent)?;
    }
    end_in_background(&mut snapshot.sessions, &session);
    snapshot.current_timer_id = Some(session.timer_id.clone());
    snapshot.current_timer_version = claim_version(&session);
    snapshot.sessions.insert(session.timer_id.clone(), session);
    Ok(())
}

/// Old rows can lack times that the timer itself still has.
fn with_timer_times(item: &HistoryItem, timer: Option<&CanonicalTimer>) -> HistoryItem {
    let mut item = item.clone();
    if let Some(timer) = timer.filter(|timer| timer.id == item.timer_id) {
        item.elapsed_ms = item.elapsed_ms.or(Some(timer.elapsed_at_anchor_ms));
        item.started_at = item.started_at.or_else(|| timer.started_at.clone());
    }
    item
}

fn terminal_session(item: &HistoryItem) -> Result<SnapshotSession, CoreError> {
    let ended_ms = parse_ms(item.recorded_end()?)?;
    let limit = checked_limit_ms(item.planned_duration_ms, item.open_ended)?;
    let elapsed_ms = item.counted_elapsed_ms().clamp(0, limit);
    let started_ms = recorded_start_ms(item, ended_ms, elapsed_ms)?;
    let mut session = new_started_session(&StartArgs {
        version: seed_version(started_ms, SEED_START_DEVICE, &item.timer_id),
        timer_id: item.timer_id.clone(),
        phase: item.phase.clone(),
        planned_duration_ms: item.planned_duration_ms,
        task_id: item.task_id.clone(),
        open_ended: item.open_ended,
        after_timer_id: None,
    });
    session.status = item.status.clone();
    session.elapsed_at_anchor_ms = elapsed_ms;
    session.anchor_at_ms = ended_ms;
    session.ended_at_ms = Some(ended_ms);
    session.terminal_event_id = item.command_id.clone();
    let ended_by = match (item.status.as_str(), &item.command_id) {
        ("completed", None) => {
            // Nobody ended a timer that ran out, so its start stays the last
            // change. Pauses move the end, and peers must see different ends.
            if ended_ms - started_ms != limit {
                let id = ended_ms.to_string();
                session.last_version = seed_version(started_ms, SEED_STATE_DEVICE, &id);
            }
            return Ok(session);
        }
        ("completed", Some(command_id)) => {
            session.last_intent_type = Some("finish".to_owned());
            command_id
        }
        (status, command_id) => {
            if status == "cancelled" {
                session.last_intent_type = Some("cancel".to_owned());
            }
            command_id.as_ref().unwrap_or(&item.timer_id)
        }
    };
    session.last_activation_version = VersionKey::default();
    let end_device = if ended_ms == started_ms {
        SEED_INSTANT_END_DEVICE
    } else {
        SEED_DEVICE
    };
    session.last_version = seed_version(ended_ms, end_device, ended_by);
    Ok(session)
}

/// An end in the millisecond of its own start sorts after every seeded start in
/// it. A timer that then ran out followed that end, so it was not stopped by it.
fn activate_after_instant_ends(sessions: &mut BTreeMap<String, SnapshotSession>) {
    let instant_ends: BTreeSet<i64> = sessions
        .values()
        .filter(|session| session.ended_at_ms == Some(session.started_at_ms))
        .map(|session| session.started_at_ms)
        .collect();
    let ran_out = sessions.values_mut().filter(|session| {
        session.status == "completed"
            && session.terminal_event_id.is_none()
            && instant_ends.contains(&session.started_at_ms)
    });
    for session in ran_out {
        // The end identifies the change, as for a timer whose pauses moved it.
        let id = session.ended_at_ms.unwrap_or(0).to_string();
        let version = seed_version(session.started_at_ms, SEED_STATE_DEVICE, &id);
        session.observations.insert((version.clone(), 0, true));
        session.last_activation_version = version.clone();
        session.last_version = version;
    }
}

fn checked_limit_ms(planned_duration_ms: i64, open_ended: bool) -> Result<i64, CoreError> {
    if planned_duration_ms < 1 {
        return Err(CoreError::InvalidInput("invalid seed timer plan".into()));
    }
    Ok(elapsed_limit_ms(planned_duration_ms, open_ended))
}

fn recorded_start_ms(item: &HistoryItem, ended_ms: i64, elapsed_ms: i64) -> Result<i64, CoreError> {
    match &item.started_at {
        Some(started_at) => Ok(parse_ms(started_at)?.min(ended_ms)),
        None => Ok((ended_ms - elapsed_ms).max(1)),
    }
}

fn active_session(
    timer: &CanonicalTimer,
    ended: &BTreeMap<String, SnapshotSession>,
) -> Result<SnapshotSession, CoreError> {
    let anchor_ms = parse_ms(&timer.anchor_at)?;
    let limit = checked_limit_ms(timer.planned_duration_ms, timer.open_ended)?;
    let elapsed_ms = timer.elapsed_at_anchor_ms.clamp(0, limit);
    let started_ms = match &timer.started_at {
        Some(started_at) => parse_ms(started_at)?,
        None => (anchor_ms - elapsed_ms).max(1),
    };
    let mut session = new_started_session(&StartArgs {
        version: seed_version(started_ms, SEED_START_DEVICE, &timer.id),
        timer_id: timer.id.clone(),
        phase: timer.phase.clone(),
        planned_duration_ms: timer.planned_duration_ms,
        task_id: timer.task_id.clone(),
        open_ended: timer.open_ended,
        after_timer_id: None,
    });
    session.status = timer.status.clone();
    session.elapsed_at_anchor_ms = elapsed_ms;
    session.anchor_at_ms = anchor_ms;
    let running = timer.status == "running";
    let fresh = running && elapsed_ms == 0 && anchor_ms == started_ms;
    // Starts in one millisecond are ordered by timer ID, not by what happened.
    let shares_start = ended
        .values()
        .any(|other| other.started_at_ms == started_ms);
    if !fresh || shares_start {
        let kind = match (running, fresh) {
            (_, true) => "start",
            (true, _) => "resume",
            _ => "pause",
        };
        let device = if running {
            SEED_STATE_DEVICE
        } else {
            SEED_PAUSED_DEVICE
        };
        let version = seed_version(anchor_ms, device, &timer.id);
        observe(&mut session, version, kind);
    }
    Ok(session)
}

/// The row that history has for an ended timer. Old state can lack the row.
fn history_item_of(timer: &CanonicalTimer) -> HistoryItem {
    let ended_by = timer
        .last_intent
        .as_ref()
        .filter(|intent| matches!(intent.kind.as_str(), "finish" | "cancel"));
    HistoryItem {
        id: timer.id.clone(),
        timer_id: timer.id.clone(),
        task_id: timer.task_id.clone(),
        command_id: ended_by.map(|intent| intent.command_id.clone()),
        phase: timer.phase.clone(),
        status: timer.status.clone(),
        planned_duration_ms: timer.planned_duration_ms,
        completed_at: None,
        ended_at: Some(timer.anchor_at.clone()),
        elapsed_ms: Some(timer.elapsed_at_anchor_ms),
        started_at: timer.started_at.clone(),
        open_ended: timer.open_ended,
    }
}

/// Keeps the identity of the last change. A start keeps the seed's version:
/// every member must date the start alike, and history rows do not name it.
fn apply_last_intent(session: &mut SnapshotSession, intent: &Intent) -> Result<(), CoreError> {
    if intent.kind == "start" {
        return Ok(());
    }
    // `Intent` reads the device from the extensions, because v1 input forbids it.
    let device_id = intent
        .native_extensions
        .get("deviceId")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SEED_STATE_DEVICE);
    let version = seed_version(
        parse_ms(&intent.occurred_at)?,
        device_id,
        &intent.command_id,
    );
    if version <= session.started_version {
        return Ok(());
    }
    match intent.kind.as_str() {
        "pause" | "resume" if matches!(session.status.as_str(), "running" | "paused") => {
            observe(session, version, &intent.kind);
        }
        kind => {
            session.last_intent_type = Some(kind.to_owned());
            session.last_version = version;
        }
    }
    Ok(())
}

/// History rows do not say when a timer was resumed, so an ended timer can look
/// newer than the one that took over from it. Such a timer is marked as one from
/// the background. The mark keeps the current timer's own last change, because a
/// peer can have a later one.
fn end_in_background(ended: &mut BTreeMap<String, SnapshotSession>, current: &SnapshotSession) {
    let (claim, since) = (claim_version(current), &current.last_version);
    for other in ended.values_mut() {
        if other.status != "superseded" && claim_version(other) >= claim {
            other.background_ends = [(other.last_version.clone(), since.clone())].into();
        }
    }
}

fn observe(session: &mut SnapshotSession, version: VersionKey, kind: &str) {
    let running = session.status == "running";
    session.observations =
        BTreeSet::from([(version.clone(), session.elapsed_at_anchor_ms, running)]);
    session.last_intent_type = Some(kind.to_owned());
    session.last_activation_version = version.clone();
    session.last_version = version;
}

/// The state shows no timer, so its latest one was cleared. Timers that ended
/// after the latest one started can have been the cleared one too. Only these
/// are marked: a log-wide mark would also hide a peer's older running timer.
/// The mark is not before the end: a timer that ran out ended after its last
/// change, and a peer can still have a resume from between them.
fn hide_latest_sessions(snapshot: &mut EventLogSnapshot) {
    let sessions = snapshot.sessions.values_mut();
    let mut shown: Vec<_> = sessions
        .filter(|session| session.status != "superseded")
        .collect();
    let latest = shown.iter().map(|session| claim_version(session)).max();
    shown.retain(|session| latest.as_ref() <= Some(&session.last_version));
    for session in shown {
        let ended_ms = session.ended_at_ms.unwrap_or(0);
        let at_end = seed_version(ended_ms, SEED_DEVICE, &session.timer_id);
        session.cleared_at = Some(session.last_version.clone().max(at_end));
    }
}

fn seed_tasks(snapshot: &mut EventLogSnapshot, state: &SeedState) -> Result<(), CoreError> {
    for task in &state.tasks {
        if !is_canonical_task_identity(&task.id, &task.title)? {
            return Err(CoreError::InvalidInput("invalid seed task identity".into()));
        }
        let item = SnapshotTask {
            title: task.title.clone(),
            deleted: false,
            version: undated(&task.id),
        };
        snapshot.tasks.insert(task.id.clone(), item);
    }
    for completion in &state.task_completions {
        validate::validate_id(&completion.task_id, "completion taskId")?;
        // Only a mark from before the lists were shared has no edit time.
        let undated_allowed = completion.done;
        let item = SnapshotCompletion {
            done: completion.done,
            version: edit_version(
                completion.updated_at_ms,
                &completion.edit_id,
                undated_allowed,
            )?,
            earlier: Vec::new(),
        };
        snapshot
            .completions
            .insert(completion.task_id.clone(), item);
    }
    for plan in &state.task_plans {
        validate::validate_task_plan(&plan.task_id, plan.day.as_deref(), plan.rank, plan.estimate)?;
        let undated_allowed = plan.day.is_some() || plan.estimate.is_some();
        let item = SnapshotPlan {
            day: plan.day.clone(),
            rank: plan.rank,
            estimate: plan.estimate,
            version: edit_version(plan.updated_at_ms, &plan.edit_id, undated_allowed)?,
            earlier: Vec::new(),
        };
        snapshot.plans.insert(plan.task_id.clone(), item);
    }
    Ok(())
}

/// A default setting keeps its empty version, so another member's choice wins.
fn seed_settings(snapshot: &mut EventLogSnapshot, state: &SeedState) -> Result<(), CoreError> {
    for (phase, &duration_ms) in &state.durations_ms {
        let Some(default) = snapshot.durations.get_mut(phase) else {
            return Err(CoreError::InvalidInput(
                "unknown seed duration phase".into(),
            ));
        };
        if default.duration_ms != duration_ms {
            *default = SnapshotDuration {
                duration_ms,
                version: undated(&duration_ms.to_string()),
            };
        }
    }
    if state.auto_start_breaks {
        snapshot.auto_start = SnapshotAutoStart {
            enabled: true,
            version: undated("true"),
        };
    }
    if let Some(task_id) = &state.selected_task_id {
        validate::validate_id(task_id, "selectedTaskId")?;
        snapshot.selected_task = SnapshotSelectedTask {
            task_id: Some(task_id.clone()),
            version: undated(task_id),
        };
    }
    Ok(())
}

fn seed_version(at_ms: i64, device_id: &str, id: &str) -> VersionKey {
    VersionKey {
        at_ms,
        device_id: device_id.to_owned(),
        id: id.to_owned(),
    }
}

/// Equal versions keep the left value in a join, so the ID carries the value.
fn undated(value: &str) -> VersionKey {
    seed_version(UNDATED_MS, SEED_DEVICE, value)
}

fn edit_version(at_ms: i64, edit_id: &str, undated_allowed: bool) -> Result<VersionKey, CoreError> {
    validate::validate_id(edit_id, "editId")?;
    if at_ms != 0 || !undated_allowed {
        validate::validate_timestamp_ms(at_ms, "updatedAtMs")?;
    }
    Ok(seed_version(at_ms, SEED_DEVICE, edit_id))
}

/// Short enough for an ID that also has a prefix.
fn digest(content: &[u8]) -> String {
    format!("{:x}", Sha256::digest(content))[..32].to_owned()
}

fn parse_ms(value: &str) -> Result<i64, CoreError> {
    Ok(parse_time(value)?.timestamp_millis())
}

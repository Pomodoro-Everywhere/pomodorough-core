use std::collections::{BTreeMap, BTreeSet};

use super::model::{
    Event, EventAction, EventLogSnapshot, EventOutcome, SnapshotAutoStart, SnapshotCompletion,
    SnapshotDuration, SnapshotPlan, SnapshotRename, SnapshotSelectedTask, SnapshotSession,
    SnapshotTask, VectorClock, VersionKey,
};

pub(crate) struct ReducedLog {
    pub(crate) state: EventLogSnapshot,
    pub(crate) vector_clock: VectorClock,
    pub(crate) max_at_ms: i64,
    pub(crate) outcomes: BTreeMap<String, EventOutcome>,
}

pub(crate) fn apply_events(
    base: EventLogSnapshot,
    mut events: Vec<Event>,
    now_ms: i64,
) -> ReducedLog {
    events.sort_by(|left, right| {
        (left.at_ms, &left.device_id, &left.id).cmp(&(right.at_ms, &right.device_id, &right.id))
    });
    let compacted_clock = base.vector_clock.clone();
    let mut vector_clock = base.vector_clock.clone();
    let mut max_at_ms = base.compacted_at_ms;
    let mut state = base;
    let mut outcomes = BTreeMap::new();

    for event in events {
        let covered =
            compacted_clock.get(&event.device_id).copied().unwrap_or(0) >= event.origin_seq;
        if covered {
            outcomes.insert(
                event.id,
                EventOutcome::duplicate("already covered by compacted snapshot"),
            );
            continue;
        }
        advance_clock(&mut vector_clock, &event.device_id, event.origin_seq);
        max_at_ms = max_at_ms.max(event.at_ms);
        let outcome = apply_single(&mut state, event);
        outcomes.insert(outcome.0, outcome.1);
    }

    reconcile_late_overlapping_sessions(&mut state);
    auto_complete_all(&mut state, now_ms);
    state.vector_clock = vector_clock.clone();
    ReducedLog {
        state,
        vector_clock,
        max_at_ms,
        outcomes,
    }
}

fn advance_clock(clock: &mut VectorClock, device_id: &str, origin_seq: i64) {
    let entry = clock.entry(device_id.to_owned()).or_insert(0);
    if origin_seq > *entry {
        *entry = origin_seq;
    }
}

fn apply_single(state: &mut EventLogSnapshot, event: Event) -> (String, EventOutcome) {
    let event_id = event.id.clone();
    let version = VersionKey::from_event(&event);
    let outcome = match event.action {
        EventAction::TimerStart {
            timer_id,
            phase,
            planned_duration_ms,
            task_id,
            open_ended,
            after_timer_id,
        } => apply_timer_start(
            state,
            StartArgs {
                version,
                timer_id,
                phase,
                planned_duration_ms,
                task_id,
                open_ended,
                after_timer_id,
            },
        ),
        EventAction::TimerPause {
            timer_id,
            observed_elapsed_ms,
        } => apply_timer_activation(state, version, timer_id, observed_elapsed_ms, "paused"),
        EventAction::TimerResume {
            timer_id,
            observed_elapsed_ms,
        } => apply_timer_activation(state, version, timer_id, observed_elapsed_ms, "running"),
        EventAction::TimerFinish { timer_id } => apply_timer_finish(state, version, timer_id),
        EventAction::TimerCancel {
            timer_id,
            observed_elapsed_ms,
        } => apply_timer_cancel(state, version, timer_id, observed_elapsed_ms),
        EventAction::TimerClear { timer_id } => apply_timer_clear(state, version, timer_id),
        EventAction::TimerRetarget { timer_id, task_id } => {
            apply_timer_retarget(state, version, timer_id, task_id)
        }
        other => apply_non_timer(state, version, other),
    };
    (event_id, outcome)
}

fn apply_non_timer(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    action: EventAction,
) -> EventOutcome {
    match action {
        EventAction::TaskUpsert { task_id, title } => {
            apply_task_upsert(state, version, task_id, title)
        }
        EventAction::TaskRename {
            task_id,
            new_task_id,
            title,
        } => apply_task_rename(state, version, task_id, new_task_id, title),
        EventAction::TaskDelete { task_id } => apply_task_delete(state, version, task_id),
        EventAction::TaskComplete { task_id, done } => {
            apply_task_complete(state, version, task_id, done)
        }
        EventAction::TaskPlan {
            task_id,
            day,
            rank,
            estimate,
        } => apply_task_plan(state, version, task_id, day, rank, estimate),
        EventAction::PrefDuration { phase, duration_ms } => {
            apply_pref_duration(state, version, phase, duration_ms)
        }
        EventAction::PrefAutoStart { enabled } => apply_pref_auto_start(state, version, enabled),
        EventAction::PrefSelectedTask { task_id } => {
            apply_pref_selected_task(state, version, task_id)
        }
        EventAction::Unknown => EventOutcome::ignored("unsupported action type"),
        _ => EventOutcome::ignored("unexpected action"),
    }
}

struct StartArgs {
    version: VersionKey,
    timer_id: String,
    phase: String,
    planned_duration_ms: i64,
    task_id: Option<String>,
    open_ended: bool,
    after_timer_id: Option<String>,
}

fn apply_timer_start(state: &mut EventLogSnapshot, args: StartArgs) -> EventOutcome {
    auto_complete_all(state, args.version.at_ms);
    if let Some(parent_id) = &args.after_timer_id {
        let parent_done = state
            .sessions
            .get(parent_id)
            .is_some_and(|session| session.status == "completed");
        if !parent_done {
            return EventOutcome::ignored("source timer did not complete");
        }
    }
    if state
        .sessions
        .get(&args.timer_id)
        .is_some_and(|existing| existing.last_version >= args.version)
    {
        return EventOutcome::ignored("stale timer start");
    }
    supersede_active_before(state, &args.timer_id, &args.version);
    let session = SnapshotSession {
        timer_id: args.timer_id.clone(),
        task_id: args.task_id,
        phase: args.phase,
        status: "running".to_owned(),
        planned_duration_ms: args.planned_duration_ms,
        elapsed_at_anchor_ms: 0,
        anchor_at_ms: args.version.at_ms,
        started_at_ms: args.version.at_ms,
        open_ended: args.open_ended,
        started_by_device_id: args.version.device_id.clone(),
        ended_at_ms: None,
        terminal_event_id: None,
        superseded_by_timer_id: None,
        last_intent_type: Some("start".to_owned()),
        started_version: args.version.clone(),
        last_version: args.version.clone(),
    };
    state.sessions.insert(args.timer_id.clone(), session);
    maybe_promote_current(state, &args.timer_id, &args.version);
    EventOutcome::applied()
}

fn apply_timer_activation(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
    observed_elapsed_ms: i64,
    status: &str,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    if !state.sessions.contains_key(&timer_id) {
        return EventOutcome::ignored("timer does not exist");
    }
    if state.sessions[&timer_id].last_version >= version {
        return EventOutcome::ignored("stale timer transition");
    }
    supersede_active_before(state, &timer_id, &version);
    let target = state.sessions.get_mut(&timer_id).expect("checked");
    let limit = target.elapsed_limit_ms();
    target.status = status.to_owned();
    target.elapsed_at_anchor_ms = observed_elapsed_ms.clamp(0, limit);
    target.anchor_at_ms = version.at_ms;
    target.ended_at_ms = None;
    target.terminal_event_id = None;
    target.superseded_by_timer_id = None;
    target.last_intent_type = Some(if status == "paused" {
        "pause".to_owned()
    } else {
        "resume".to_owned()
    });
    target.last_version = version.clone();
    maybe_promote_current(state, &timer_id, &version);
    EventOutcome::applied()
}

fn apply_timer_finish(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    if !state.sessions.contains_key(&timer_id) {
        return EventOutcome::ignored("timer is not active");
    }
    if state.sessions[&timer_id].last_version >= version {
        return EventOutcome::ignored("stale timer finish");
    }
    supersede_active_before(state, &timer_id, &version);
    let target = state.sessions.get_mut(&timer_id).expect("checked");
    if target.status == "running" {
        target.elapsed_at_anchor_ms = elapsed_at_ms(target, version.at_ms);
    }
    target.status = "completed".to_owned();
    target.anchor_at_ms = version.at_ms;
    target.ended_at_ms = Some(version.at_ms);
    target.terminal_event_id = Some(version.id.clone());
    target.last_intent_type = Some("finish".to_owned());
    target.last_version = version.clone();
    maybe_promote_current(state, &timer_id, &version);
    EventOutcome::applied()
}

fn apply_timer_cancel(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
    observed_elapsed_ms: i64,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    if !state.sessions.contains_key(&timer_id) {
        return EventOutcome::ignored("timer is not active");
    }
    if state.sessions[&timer_id].last_version >= version {
        return EventOutcome::ignored("stale timer cancel");
    }
    supersede_active_before(state, &timer_id, &version);
    let target = state.sessions.get_mut(&timer_id).expect("checked");
    let limit = target.elapsed_limit_ms();
    target.status = "cancelled".to_owned();
    target.elapsed_at_anchor_ms = observed_elapsed_ms.clamp(0, limit);
    target.anchor_at_ms = version.at_ms;
    target.ended_at_ms = Some(version.at_ms);
    target.terminal_event_id = Some(version.id.clone());
    target.last_intent_type = Some("cancel".to_owned());
    target.last_version = version.clone();
    maybe_promote_current(state, &timer_id, &version);
    EventOutcome::applied()
}

fn apply_timer_clear(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    let Some(target) = state.sessions.get_mut(&timer_id) else {
        return EventOutcome::ignored("timer cannot be cleared");
    };
    if target.last_version < version {
        target.last_intent_type = Some("clear".to_owned());
        target.last_version = version.clone();
    }
    if state.current_timer_id.as_deref() == Some(timer_id.as_str())
        && version > state.current_cleared_version
    {
        state.current_timer_id = None;
        state.current_cleared_version = version;
    }
    EventOutcome::applied()
}

fn apply_timer_retarget(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
    task_id: Option<String>,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    let is_current = state.current_timer_id.as_deref() == Some(timer_id.as_str());
    let Some(target) = state.sessions.get_mut(&timer_id) else {
        return EventOutcome::ignored("timer is not the active focus timer");
    };
    if !is_current
        || !target.is_active()
        || target.phase != "focus"
        || target.last_version >= version
    {
        return EventOutcome::ignored("timer is not the active focus timer");
    }
    target.task_id = task_id;
    target.last_version = version;
    EventOutcome::applied()
}

fn apply_task_upsert(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    task_id: String,
    title: String,
) -> EventOutcome {
    if state
        .tasks
        .get(&task_id)
        .is_some_and(|existing| existing.version >= version)
    {
        return EventOutcome::ignored("stale task upsert");
    }
    state.tasks.insert(
        task_id,
        SnapshotTask {
            title,
            deleted: false,
            version,
        },
    );
    EventOutcome::applied()
}

fn apply_task_delete(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    task_id: String,
) -> EventOutcome {
    if state
        .tasks
        .get(&task_id)
        .is_some_and(|existing| existing.version >= version)
    {
        return EventOutcome::ignored("stale task delete");
    }
    state.tasks.insert(
        task_id,
        SnapshotTask {
            title: String::new(),
            deleted: true,
            version,
        },
    );
    EventOutcome::applied()
}

fn apply_task_rename(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    old_id: String,
    new_id: String,
    title: String,
) -> EventOutcome {
    if state
        .tasks
        .get(&old_id)
        .is_some_and(|existing| existing.version >= version)
    {
        return EventOutcome::ignored("stale task rename");
    }
    state.tasks.insert(
        old_id.clone(),
        SnapshotTask {
            title: String::new(),
            deleted: true,
            version: version.clone(),
        },
    );
    upsert_if_newer(&mut state.tasks, &new_id, title, &version);
    record_rename_mapping(&mut state.renames, &old_id, &new_id, &version);
    carry_renamed_task_state(state, &old_id, &new_id, &version);
    EventOutcome::applied()
}

fn upsert_if_newer(
    tasks: &mut BTreeMap<String, SnapshotTask>,
    task_id: &str,
    title: String,
    version: &VersionKey,
) {
    if tasks
        .get(task_id)
        .is_none_or(|existing| existing.version < *version)
    {
        tasks.insert(
            task_id.to_owned(),
            SnapshotTask {
                title,
                deleted: false,
                version: version.clone(),
            },
        );
    }
}

fn record_rename_mapping(
    renames: &mut BTreeMap<String, SnapshotRename>,
    old_id: &str,
    new_id: &str,
    version: &VersionKey,
) {
    if renames
        .get(old_id)
        .is_none_or(|existing| existing.version < *version)
    {
        renames.insert(
            old_id.to_owned(),
            SnapshotRename {
                target_task_id: new_id.to_owned(),
                version: version.clone(),
            },
        );
    }
}

fn carry_renamed_task_state(
    state: &mut EventLogSnapshot,
    old_id: &str,
    new_id: &str,
    version: &VersionKey,
) {
    if let Some(old_completion) = state.completions.get(old_id).cloned() {
        let replace = state
            .completions
            .get(new_id)
            .is_none_or(|existing| existing.version < old_completion.version);
        if replace {
            state.completions.insert(new_id.to_owned(), old_completion);
        }
    }
    if let Some(old_plan) = state.plans.get(old_id).cloned() {
        let replace = state
            .plans
            .get(new_id)
            .is_none_or(|existing| existing.version < old_plan.version);
        if replace {
            state.plans.insert(new_id.to_owned(), old_plan);
        }
    }
    if state.selected_task.task_id.as_deref() == Some(old_id)
        && state.selected_task.version < *version
    {
        state.selected_task.task_id = Some(new_id.to_owned());
    }
    for session in state.sessions.values_mut() {
        if session.task_id.as_deref() == Some(old_id) {
            session.task_id = Some(new_id.to_owned());
        }
    }
}

fn apply_task_complete(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    task_id: String,
    done: bool,
) -> EventOutcome {
    if state
        .completions
        .get(&task_id)
        .is_some_and(|existing| existing.version >= version)
    {
        return EventOutcome::ignored("stale task completion");
    }
    state
        .completions
        .insert(task_id, SnapshotCompletion { done, version });
    EventOutcome::applied()
}

fn apply_task_plan(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    task_id: String,
    day: Option<String>,
    rank: i64,
    estimate: Option<u8>,
) -> EventOutcome {
    if state
        .plans
        .get(&task_id)
        .is_some_and(|existing| existing.version >= version)
    {
        return EventOutcome::ignored("stale task plan");
    }
    state.plans.insert(
        task_id,
        SnapshotPlan {
            day,
            rank,
            estimate,
            version,
        },
    );
    EventOutcome::applied()
}

fn apply_pref_duration(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    phase: String,
    duration_ms: i64,
) -> EventOutcome {
    if state
        .durations
        .get(&phase)
        .is_some_and(|existing| existing.version >= version)
    {
        return EventOutcome::ignored("stale duration preference");
    }
    state.durations.insert(
        phase,
        SnapshotDuration {
            duration_ms,
            version,
        },
    );
    EventOutcome::applied()
}

fn apply_pref_auto_start(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    enabled: bool,
) -> EventOutcome {
    if state.auto_start.version >= version {
        return EventOutcome::ignored("stale auto-start preference");
    }
    state.auto_start = SnapshotAutoStart { enabled, version };
    EventOutcome::applied()
}

fn apply_pref_selected_task(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    task_id: Option<String>,
) -> EventOutcome {
    if state.selected_task.version >= version {
        return EventOutcome::ignored("stale selected task");
    }
    state.selected_task = SnapshotSelectedTask { task_id, version };
    EventOutcome::applied()
}

fn supersede_active_before(state: &mut EventLogSnapshot, incoming_id: &str, version: &VersionKey) {
    let Some(current_id) = state.current_timer_id.clone() else {
        return;
    };
    if current_id == incoming_id {
        return;
    }
    let Some(current) = state.sessions.get_mut(&current_id) else {
        return;
    };
    if !current.is_active() || *version <= current.started_version {
        return;
    }
    supersede_session(current, version, incoming_id);
}

fn supersede_session(session: &mut SnapshotSession, version: &VersionKey, replacement_id: &str) {
    if session.status == "running" {
        session.elapsed_at_anchor_ms = elapsed_at_ms(session, version.at_ms);
    }
    session.status = "superseded".to_owned();
    session.anchor_at_ms = version.at_ms;
    session.ended_at_ms = Some(version.at_ms);
    session.terminal_event_id = Some(version.id.clone());
    session.superseded_by_timer_id = Some(replacement_id.to_owned());
    session.last_version = version.clone();
}

fn maybe_promote_current(state: &mut EventLogSnapshot, timer_id: &str, version: &VersionKey) {
    if *version <= state.current_cleared_version {
        return;
    }
    let current_version = state
        .current_timer_id
        .as_ref()
        .and_then(|id| state.sessions.get(id))
        .map(|session| &session.last_version);
    if current_version.is_none_or(|current| version >= current) {
        state.current_timer_id = Some(timer_id.to_owned());
    }
}

fn reconcile_late_overlapping_sessions(state: &mut EventLogSnapshot) {
    let starts: Vec<(VersionKey, String)> = state
        .sessions
        .values()
        .map(|session| (session.started_version.clone(), session.timer_id.clone()))
        .collect();
    for session in state.sessions.values_mut() {
        if !session.is_active() {
            continue;
        }
        let next = starts
            .iter()
            .filter(|(ver, id)| *id != session.timer_id && *ver > session.started_version)
            .min_by(|a, b| a.0.cmp(&b.0));
        let Some((next_ver, next_id)) = next else {
            continue;
        };
        auto_complete_session(session, next_ver.at_ms);
        if session.is_active() {
            supersede_session(session, next_ver, next_id);
        }
    }
}

pub(crate) fn auto_complete_all(state: &mut EventLogSnapshot, at_ms: i64) {
    for session in state.sessions.values_mut() {
        auto_complete_session(session, at_ms);
    }
}

fn auto_complete_session(session: &mut SnapshotSession, at_ms: i64) {
    let limit = session.elapsed_limit_ms();
    if session.status != "running" || elapsed_at_ms(session, at_ms) < limit {
        return;
    }
    let remaining = (limit - session.elapsed_at_anchor_ms).max(0);
    let completed_at = session.anchor_at_ms.saturating_add(remaining);
    session.status = "completed".to_owned();
    session.elapsed_at_anchor_ms = limit;
    session.anchor_at_ms = completed_at;
    session.ended_at_ms = Some(completed_at);
}

fn elapsed_at_ms(session: &SnapshotSession, at_ms: i64) -> i64 {
    let delta = at_ms.saturating_sub(session.anchor_at_ms).max(0);
    session
        .elapsed_at_anchor_ms
        .saturating_add(delta)
        .clamp(0, session.elapsed_limit_ms())
}

pub(crate) fn resolve_rename_target<'a>(
    renames: &'a BTreeMap<String, SnapshotRename>,
    task_id: &'a str,
) -> &'a str {
    let mut current = task_id;
    let mut visited = BTreeSet::new();
    while let Some(rename) = renames.get(current) {
        if !visited.insert(current) {
            break;
        }
        current = rename.target_task_id.as_str();
    }
    current
}

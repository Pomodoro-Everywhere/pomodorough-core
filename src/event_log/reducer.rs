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

pub(crate) fn apply_events(base: EventLogSnapshot, events: Vec<Event>, now_ms: i64) -> ReducedLog {
    apply_with_dependencies(base, events, now_ms, BTreeMap::new())
}

pub(super) fn apply_with_dependencies(
    mut state: EventLogSnapshot,
    events: Vec<Event>,
    now_ms: i64,
    pending: BTreeMap<String, Event>,
) -> ReducedLog {
    let mut paused = BTreeMap::new();
    let mut materialized = take_legacy_children(&mut state, &pending, &mut paused);
    let mut controls = recovered_controls(&materialized, &pending);
    let events = ordered_events(events, pending);
    let mut vector_clock = state.vector_clock.clone();
    let mut max_at_ms = state.compacted_at_ms;
    let mut outcomes = BTreeMap::new();

    for (event, internal) in events {
        let version = VersionKey::from_event(&event);
        while let Some((key, control)) = controls.next_if(|(v, _)| v < &version) {
            control.apply(&mut state, key);
        }
        if !internal && already_compacted(&state, &event) {
            let outcome = EventOutcome::duplicate("already covered by compacted snapshot");
            outcomes.insert(event.id, outcome);
            continue;
        }
        advance_clock(&mut vector_clock, &event.device_id, event.origin_seq);
        max_at_ms = max_at_ms.max(event.at_ms);
        let legacy = materialized.remove(&event.id);
        let outcome = apply_single(&mut state, event);
        restore_child_evidence(&mut state, legacy, paused.remove(&version), version);
        if !internal {
            outcomes.insert(outcome.0, outcome.1);
        }
    }

    for (key, control) in controls {
        control.apply(&mut state, key);
    }
    reconcile_late_overlapping_sessions(&mut state);
    auto_complete_all(&mut state, now_ms);
    resolve_all_task_edits(&mut state);
    state.vector_clock = vector_clock.clone();
    ReducedLog {
        state,
        vector_clock,
        max_at_ms,
        outcomes,
    }
}

fn restore_child_evidence(
    state: &mut EventLogSnapshot,
    child: Option<SnapshotSession>,
    paused: Option<String>,
    version: VersionKey,
) {
    if let Some(child) = child {
        restore_accepted_child(state, child);
    }
    if let Some(s) = paused
        .and_then(|id| state.sessions.get_mut(&id))
        .filter(|s| s.prior_starts.contains(&version))
    {
        s.prior_paused_starts.insert(version);
    }
}

fn already_compacted(state: &EventLogSnapshot, event: &Event) -> bool {
    state
        .vector_clock
        .get(&event.device_id)
        .copied()
        .unwrap_or(0)
        >= event.origin_seq
}

fn ordered_events(events: Vec<Event>, pending: BTreeMap<String, Event>) -> Vec<(Event, bool)> {
    let mut events: Vec<_> = events
        .into_iter()
        .map(|e| (e, false))
        .chain(pending.into_values().map(|e| (e, true)))
        .collect();
    events.sort_by(|(left, _), (right, _)| {
        (left.at_ms, &left.device_id, &left.id).cmp(&(right.at_ms, &right.device_id, &right.id))
    });
    events
}

// Replay the dependency before admitting controls known only to a v1 peer.
fn take_legacy_children(
    state: &mut EventLogSnapshot,
    pending: &BTreeMap<String, Event>,
    paused: &mut BTreeMap<VersionKey, String>,
) -> BTreeMap<String, SnapshotSession> {
    if pending.is_empty() {
        return Default::default();
    }
    let mut children = std::mem::take(&mut state.recovered_children);
    let mut starts: Vec<_> = pending.values().collect();
    starts.sort_by_cached_key(|e| VersionKey::from_event(e));
    // Split newest first: one peer may know a control but lack its start.
    for event in starts.into_iter().rev() {
        if let EventAction::TimerStart {
            timer_id,
            after_timer_id: Some(_),
            ..
        } = &event.action
        {
            let key = VersionKey::from_event(event);
            for child in children.values_mut().filter(|s| s.timer_id == *timer_id) {
                if child.started_version > key {
                    detach_start(child, &key, paused);
                }
            }
            let Some(session) = state.sessions.get_mut(timer_id) else {
                continue;
            };
            if session.started_version == key {
                if let Some(child) = state.sessions.remove(timer_id) {
                    children.insert(event.id.clone(), child);
                }
            } else if session.started_version > key {
                detach_start(session, &key, paused);
            }
        }
    }
    for child in children.values_mut() {
        child.retain_legacy_anchor();
    }
    children
}

fn detach_start(
    session: &mut SnapshotSession,
    key: &VersionKey,
    paused: &mut BTreeMap<VersionKey, String>,
) {
    session.prior_starts.remove(key);
    if session.prior_paused_starts.remove(key) {
        paused.insert(key.clone(), session.timer_id.clone());
    }
    session.prior_limits.retain(|(v, _)| v != key);
}

struct ChildInterval {
    timer_id: String,
    start: VersionKey,
    controls: BTreeSet<VersionKey>,
    resumes: BTreeSet<(VersionKey, i64)>,
    stops: BTreeSet<(VersionKey, i64, bool)>,
    finishes: BTreeSet<VersionKey>,
}

impl ChildInterval {
    fn restore_if_accepted(self, state: &mut EventLogSnapshot) {
        if state
            .sessions
            .get(&self.timer_id)
            .is_some_and(|s| s.started_version == self.start)
        {
            for key in self.controls {
                if self.finishes.contains(&key) {
                    apply_timer_finish(state, key, self.timer_id.clone());
                } else if let Some((_, elapsed)) = self.resumes.iter().find(|(v, _)| *v == key) {
                    apply_timer_activation(state, key, self.timer_id.clone(), *elapsed, "running");
                } else if let Some((_, elapsed, cancel)) =
                    self.stops.iter().find(|(v, _, _)| *v == key)
                {
                    if *cancel {
                        apply_timer_cancel(state, key, self.timer_id.clone(), *elapsed);
                    } else {
                        apply_timer_activation(
                            state,
                            key,
                            self.timer_id.clone(),
                            *elapsed,
                            "paused",
                        );
                    }
                }
            }
            return;
        }
        // A valid historical start is recorded even when a newer start owns the timer.
        if let Some(session) = state
            .sessions
            .get_mut(&self.timer_id)
            .filter(|s| s.prior_starts.contains(&self.start))
        {
            session.prior_controls.extend(self.controls);
            session.prior_resumes.extend(self.resumes);
            session.prior_stops.extend(self.stops);
            session.prior_finishes.extend(self.finishes);
        }
    }
}

enum RecoveredControl {
    Retarget(String, Option<String>),
    Finish(String),
    Clear(String),
    Cancel(String, i64),
    Activation(String, i64, bool),
}

impl RecoveredControl {
    fn apply(self, state: &mut EventLogSnapshot, key: VersionKey) {
        match self {
            Self::Retarget(id, task) => apply_timer_retarget(state, key, id, task),
            Self::Finish(id) => apply_timer_finish(state, key, id),
            Self::Clear(id) => apply_timer_clear(state, key, id),
            Self::Cancel(id, elapsed) => apply_timer_cancel(state, key, id, elapsed),
            Self::Activation(id, elapsed, running) => apply_timer_activation(
                state,
                key,
                id,
                elapsed,
                if running { "running" } else { "paused" },
            ),
        };
    }
}

// Controls target the timer ID, even when a conditional restart is rejected.
fn recovered_controls(
    children: &BTreeMap<String, SnapshotSession>,
    pending: &BTreeMap<String, Event>,
) -> std::iter::Peekable<std::collections::btree_map::IntoIter<VersionKey, RecoveredControl>> {
    use RecoveredControl::*;
    let mut controls = BTreeMap::new();
    for child in children.values() {
        let id = &child.timer_id;
        let current = (&child.task_version, &child.task_id);
        let edits = child.task_edits.iter().map(|(key, task)| (key, task));
        for (key, task) in std::iter::once(current).chain(edits) {
            if key > &child.started_version {
                controls.insert(key.clone(), Retarget(id.clone(), task.clone()));
            }
        }
        for key in child.prior_finishes.iter().chain(&child.later_finishes) {
            controls.insert(key.clone(), Finish(id.clone()));
        }
        if child.explicitly_finished() {
            controls.insert(child.last_version.clone(), Finish(id.clone()));
        }
        if let Some(key) = &child.cleared_at {
            controls.insert(key.clone(), Clear(id.clone()));
        }
        for (key, elapsed) in &child.prior_resumes {
            controls.insert(key.clone(), Activation(id.clone(), *elapsed, true));
        }
        for (key, elapsed, cancel) in &child.prior_stops {
            controls.insert(
                key.clone(),
                if *cancel {
                    Cancel(id.clone(), *elapsed)
                } else {
                    Activation(id.clone(), *elapsed, false)
                },
            );
        }
        for (key, elapsed, running) in &child.observations {
            let action = if child.cancellations.contains(key) {
                Cancel(id.clone(), *elapsed)
            } else {
                Activation(id.clone(), *elapsed, *running)
            };
            controls.insert(key.clone(), action);
        }
    }
    controls.retain(|key, _| !pending.contains_key(&key.id));
    controls.into_iter().peekable()
}

pub(super) fn recover_previous(
    child: &mut SnapshotSession,
    mut previous: SnapshotSession,
) -> SnapshotSession {
    previous.cleared_at = previous.cleared_at.take().max(child.cleared_at.clone());
    let key = &previous.started_version;
    child.prior_starts.remove(key);
    previous
        .prior_paused_starts
        .extend(child.prior_paused_starts.range(..key).cloned());
    child.prior_paused_starts.retain(|v| v > key);
    let interval = remove_child_interval(child, key);
    previous
        .prior_starts
        .extend(child.prior_starts.range(..key).cloned());
    previous
        .prior_controls
        .extend(child.prior_controls.range(..key).cloned());
    previous
        .prior_finishes
        .extend(child.prior_finishes.range(..key).cloned());
    previous
        .prior_limits
        .extend(child.prior_limits.iter().filter(|(v, _)| v < key).cloned());
    previous
        .prior_resumes
        .extend(child.prior_resumes.iter().filter(|(v, _)| v < key).cloned());
    previous.prior_stops.extend(
        child
            .prior_stops
            .iter()
            .filter(|(v, _, _)| v < key)
            .cloned(),
    );
    child.prior_starts.retain(|v| v > key);
    child.prior_controls.retain(|v| v > key);
    child.prior_finishes.retain(|v| v > key);
    child.prior_limits.retain(|(v, _)| v > key);
    child.prior_resumes.retain(|(v, _)| v > key);
    child.prior_stops.retain(|(v, _, _)| v > key);
    let mut state = EventLogSnapshot::default();
    state.sessions.insert(previous.timer_id.clone(), previous);
    interval.restore_if_accepted(&mut state);
    state
        .sessions
        .remove(&child.timer_id)
        .expect("restored session")
}

// An independently restarted timer can retain a v1 break as an interruption.
// Only dependency replay may admit that interval.
fn remove_child_interval(session: &mut SnapshotSession, key: &VersionKey) -> ChildInterval {
    let end = session
        .prior_starts
        .range(key..)
        .next()
        .unwrap_or(&session.started_version);
    let outside = |v: &VersionKey| v < key || v >= end;
    let interval = ChildInterval {
        timer_id: session.timer_id.clone(),
        start: key.clone(),
        controls: session.prior_controls.range(key..end).cloned().collect(),
        stops: session
            .prior_stops
            .iter()
            .filter(|(v, _, _)| !outside(v))
            .cloned()
            .collect(),
        resumes: session
            .prior_resumes
            .iter()
            .filter(|(v, _)| !outside(v))
            .cloned()
            .collect(),
        finishes: session.prior_finishes.range(key..end).cloned().collect(),
    };
    session.prior_limits.retain(|(v, _)| v != key);
    session.prior_controls.retain(outside);
    session.prior_resumes.retain(|(v, _)| outside(v));
    session.prior_stops.retain(|(v, _, _)| outside(v));
    session.prior_finishes.retain(outside);
    interval
}

fn restore_accepted_child(state: &mut EventLogSnapshot, child: SnapshotSession) {
    if !state.sessions.get(&child.timer_id).is_some_and(|s| {
        s.started_version == child.started_version
            || s.prior_starts.contains(&child.started_version)
    }) {
        return;
    }
    if let Some(started) = state.sessions.remove(&child.timer_id) {
        let session = super::merge::join_session_pair(started, child);
        state.sessions.insert(session.timer_id.clone(), session);
    }
}

fn resolve_all_task_edits(state: &mut EventLogSnapshot) {
    if state.sessions.values().any(|s| !s.task_edits.is_empty()) {
        let boundaries = interruption_boundaries(state);
        for session in state.sessions.values_mut() {
            resolve_task_edits(session, &boundaries);
        }
    }
}

pub(crate) fn is_unresolved_dependency(outcome: Option<&EventOutcome>) -> bool {
    let Some(outcome) = outcome else {
        return false;
    };
    if outcome.status != "ignored" {
        return false;
    }
    matches!(
        outcome.reason,
        Some(
            "timer does not exist"
                | "timer is not active"
                | "timer cannot be cleared"
                | "timer is not the active focus timer"
                | "source timer did not complete"
        )
    )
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
        EventAction::TaskStartFocus {
            timer_id,
            task_id,
            title,
            planned_duration_ms,
            open_ended,
        } => start_task_focus(
            state,
            version,
            timer_id,
            task_id,
            title,
            planned_duration_ms,
            open_ended,
        ),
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

fn start_task_focus(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
    task_id: String,
    title: String,
    planned_duration_ms: i64,
    open_ended: bool,
) -> EventOutcome {
    let outcome = apply_timer_start(
        state,
        StartArgs {
            version: version.clone(),
            timer_id,
            phase: "focus".into(),
            planned_duration_ms,
            task_id: Some(task_id.clone()),
            open_ended,
            after_timer_id: None,
        },
    );
    let task = apply_task_upsert(state, version.clone(), task_id.clone(), title);
    let selection = apply_pref_selected_task(state, version, Some(task_id));
    let applied = [&outcome, &task, &selection].map(|part| part.status == "applied");
    if applied.contains(&true) && applied.contains(&false) {
        return EventOutcome {
            status: "partial",
            reason: Some("newer timer, task or selection retained"),
        };
    }
    outcome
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

fn completed_before_late_control(
    state: &EventLogSnapshot,
    session: &SnapshotSession,
    child: &VersionKey,
) -> bool {
    let mut parent = session.clone();
    if parent.observations.is_empty()
        && (parent.last_activation_version != parent.started_version
            || parent.last_intent_type.as_deref() == Some("pause"))
    {
        return false;
    }
    parent.observations.retain(|(v, _, _)| v < child);
    if parent.observations.is_empty()
        && (!parent.legacy_pauses.is_empty()
            || session.incomplete_legacy_terminal()
            || session.inferred_elapsed_ms.is_some())
    {
        return false;
    }
    let activation = parent
        .observations
        .last()
        .map_or(&parent.started_version, |o| &o.0);
    if parent.cancellations.contains(activation) {
        return false;
    }
    let until = interruption_boundaries(state)
        .into_iter()
        .filter(|(v, id)| id != &parent.timer_id && v > activation && v < child)
        .map(|(v, _)| v.at_ms)
        .min()
        .unwrap_or(child.at_ms);
    parent.last_activation_version = activation.clone();
    parent.last_version = activation.clone();
    parent.last_intent_type = None;
    restore_displaced(&mut parent);
    auto_complete_session(&mut parent, until);
    parent.status == "completed"
}

fn prior_parent_completed(
    state: &EventLogSnapshot,
    session: &SnapshotSession,
    child: &VersionKey,
) -> bool {
    let Some(start) = session.prior_starts.range(..child).next_back() else {
        return false;
    };
    if session.prior_finishes.range(..child).next_back() > Some(start) {
        return true;
    }
    let Some((_, limit)) = session.prior_limits.iter().find(|(key, _)| key == start) else {
        return false;
    };
    let activation = session
        .prior_controls
        .range(start..child)
        .next_back()
        .unwrap_or(start);
    let elapsed = if activation == start {
        if session.prior_paused_starts.contains(start) {
            return false;
        }
        0
    } else if let Some((_, elapsed)) = session
        .prior_resumes
        .iter()
        .find(|(key, _)| key == activation)
    {
        *elapsed
    } else {
        return false;
    };
    let end = activation.at_ms.saturating_add((limit - elapsed).max(0));
    end <= child.at_ms
        && !interruption_boundaries(state)
            .iter()
            .any(|(key, id)| id != &session.timer_id && key > activation && key.at_ms < end)
}

fn remember_earlier_start(existing: &mut SnapshotSession, args: StartArgs) {
    let late = new_started_session(&args);
    existing
        .prior_limits
        .insert((args.version.clone(), late.elapsed_limit_ms()));
    existing.prior_starts.insert(args.version);
    let earlier = &mut existing.replaced_sessions;
    if let Err(index) = earlier.binary_search_by(|s| s.started_version.cmp(&late.started_version)) {
        earlier.insert(index, late);
    }
}

fn apply_timer_start(state: &mut EventLogSnapshot, args: StartArgs) -> EventOutcome {
    if args.after_timer_id.is_some() {
        reconcile_late_overlapping_sessions(state);
    }
    auto_complete_all(state, args.version.at_ms);
    if let Some(parent_id) = &args.after_timer_id {
        let parent_done = state.sessions.get(parent_id).is_some_and(|session| {
            if args.version < session.started_version {
                return prior_parent_completed(state, session, &args.version);
            }
            if session.last_version > args.version {
                return completed_before_late_control(state, session, &args.version);
            }
            session.status == "completed"
                && session
                    .ended_at_ms
                    .is_some_and(|end| end <= args.version.at_ms)
                && (!session.explicitly_finished() || session.last_version < args.version)
        });
        if !parent_done {
            return EventOutcome::ignored("source timer did not complete");
        }
    }
    if let Some(existing) = state.sessions.get_mut(&args.timer_id) {
        if existing.started_version > args.version {
            remember_earlier_start(existing, args);
            return EventOutcome::ignored("stale timer start");
        }
        if existing.started_version == args.version {
            return EventOutcome::ignored("stale timer start");
        }
    }
    supersede_active_before(state, &args.timer_id, &args.version);
    let mut session = new_started_session(&args);
    if let Some(prior) = state.sessions.remove(&args.timer_id) {
        session = super::merge::join_session_pair(session, prior);
    }
    state.sessions.insert(args.timer_id.clone(), session);
    maybe_promote_current(state, &args.timer_id, &args.version);
    EventOutcome::applied()
}

fn new_started_session(args: &StartArgs) -> SnapshotSession {
    SnapshotSession {
        timer_id: args.timer_id.clone(),
        task_id: args.task_id.clone(),
        phase: args.phase.clone(),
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
        pre_auto_anchor_at_ms: None,
        pre_auto_elapsed_ms: None,
        observations: BTreeSet::new(),
        cancellations: BTreeSet::new(),
        legacy_cancellations: BTreeSet::new(),
        cleared_at: None,
        legacy_pauses: Default::default(),
        prior_starts: BTreeSet::new(),
        prior_limits: BTreeSet::new(),
        prior_paused_starts: BTreeSet::new(),
        prior_resumes: BTreeSet::new(),
        prior_stops: BTreeSet::new(),
        prior_controls: BTreeSet::new(),
        prior_finishes: BTreeSet::new(),
        replaced_sessions: Vec::new(),
        task_edits: BTreeSet::new(),
        later_finishes: BTreeSet::new(),
        inferred_elapsed_ms: None,
        started_version: args.version.clone(),
        last_activation_version: args.version.clone(),
        task_version: args.version.clone(),
        last_version: args.version.clone(),
    }
}

fn prior_control_outcome(
    session: &SnapshotSession,
    key: &VersionKey,
    stale: &'static str,
) -> EventOutcome {
    let start = session.prior_starts.range(..key).next_back();
    if key >= &session.started_version || start.is_none() {
        return EventOutcome::ignored(stale);
    }
    if session.prior_finishes.range(..key).next_back() > start {
        return EventOutcome::ignored(if stale == "stale timer finish" {
            stale
        } else {
            "timer already finished"
        });
    }
    EventOutcome::applied()
}

fn later_control_outcome(
    session: &mut SnapshotSession,
    key: &VersionKey,
    stale: &'static str,
) -> Option<EventOutcome> {
    if session.status == "superseded" && key > &effective_activation_version(session) {
        restore_displaced(session);
    }
    // An earlier observation applied in event order even if a later control now owns the timer.
    match session.last_version.cmp(key) {
        std::cmp::Ordering::Greater => Some(EventOutcome::applied()),
        std::cmp::Ordering::Equal => Some(EventOutcome::ignored(stale)),
        std::cmp::Ordering::Less => None,
    }
}

fn apply_timer_activation(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
    observed_elapsed_ms: i64,
    status: &str,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    let Some(existing) = state.sessions.get_mut(&timer_id) else {
        return EventOutcome::ignored("timer does not exist");
    };
    if version <= existing.started_version {
        let outcome = prior_control_outcome(existing, &version, "stale timer transition");
        remember_prior_activation(existing, version, status, observed_elapsed_ms);
        return outcome;
    }
    existing.retain_legacy_anchor();
    existing
        .observations
        .insert((version.clone(), observed_elapsed_ms, status == "running"));
    if existing.explicitly_finished() {
        if version >= existing.last_version {
            return EventOutcome::ignored("timer already finished");
        }
        existing.resolve_finish();
        reconcile_late_overlapping_sessions(state);
        return EventOutcome::applied();
    }
    if let Some(outcome) = later_control_outcome(existing, &version, "stale timer transition") {
        return outcome;
    }
    restore_natural_completion_if_earlier(existing, version.at_ms);
    supersede_active_before(state, &timer_id, &version);
    let target = state.sessions.get_mut(&timer_id).expect("checked");
    target.status = status.to_owned();
    target.elapsed_at_anchor_ms = observed_elapsed_ms.clamp(0, target.elapsed_limit_ms());
    target.anchor_at_ms = version.at_ms;
    target.ended_at_ms = None;
    target.terminal_event_id = None;
    target.superseded_by_timer_id = None;
    target.pre_auto_anchor_at_ms = None;
    target.pre_auto_elapsed_ms = None;
    target.last_intent_type = Some(activation_intent(status).to_owned());
    target.last_activation_version = version.clone();
    target.last_version = version.clone();
    maybe_promote_current(state, &timer_id, &version);
    EventOutcome::applied()
}

fn activation_intent(status: &str) -> &'static str {
    if status == "paused" {
        "pause"
    } else {
        "resume"
    }
}

fn apply_timer_finish(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    let Some(existing) = state.sessions.get_mut(&timer_id) else {
        return EventOutcome::ignored("timer is not active");
    };
    if version <= existing.started_version || version == existing.last_version {
        let outcome = prior_control_outcome(existing, &version, "stale timer finish");
        remember_prior_control(existing, version, true);
        return outcome;
    }
    if existing.explicitly_finished() {
        if version > existing.last_version {
            existing.later_finishes.insert(version);
            return EventOutcome::ignored("stale timer finish");
        }
        existing.replace_later_finish();
    }
    existing.retain_legacy_anchor();
    if existing.displaced_legacy_pause() && version < existing.last_version {
        existing
            .last_activation_version
            .clone_from(&existing.started_version);
    }
    let invalidates_activation =
        version < existing.last_version || version < effective_activation_version(existing);
    restore_natural_completion_if_earlier(existing, version.at_ms);
    supersede_active_before(state, &timer_id, &version);
    finish_session(
        state.sessions.get_mut(&timer_id).expect("checked"),
        &version,
    );
    if state.current_timer_id.as_deref() == Some(&timer_id) {
        state.current_timer_version = version.clone();
    }
    maybe_promote_current(state, &timer_id, &version);
    if invalidates_activation {
        reconcile_late_overlapping_sessions(state);
    }
    EventOutcome::applied()
}

fn finish_session(target: &mut SnapshotSession, version: &VersionKey) {
    target.superseded_by_timer_id = None;
    target.status = "completed".to_owned();
    target.anchor_at_ms = version.at_ms;
    target.ended_at_ms = Some(version.at_ms);
    target.terminal_event_id = Some(version.id.clone());
    target.pre_auto_anchor_at_ms = None;
    target.pre_auto_elapsed_ms = None;
    target.last_intent_type = Some("finish".to_owned());
    target.last_version = version.clone();
    target.resolve_finish();
}

fn apply_timer_cancel(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
    observed_elapsed_ms: i64,
) -> EventOutcome {
    auto_complete_all(state, version.at_ms);
    let Some(existing) = state.sessions.get_mut(&timer_id) else {
        return EventOutcome::ignored("timer is not active");
    };
    if version <= existing.started_version {
        let outcome = prior_control_outcome(existing, &version, "stale timer cancel");
        remember_prior_activation(existing, version, "cancelled", observed_elapsed_ms);
        return outcome;
    }
    existing.retain_legacy_anchor();
    existing.cancellations.insert(version.clone());
    existing
        .observations
        .insert((version.clone(), observed_elapsed_ms, false));
    if existing.explicitly_finished() {
        if version < existing.last_version {
            existing.resolve_finish();
            reconcile_late_overlapping_sessions(state);
            return EventOutcome::applied();
        }
        return EventOutcome::ignored("timer already finished");
    }
    if let Some(outcome) = later_control_outcome(existing, &version, "stale timer cancel") {
        return outcome;
    }
    restore_natural_completion_if_earlier(existing, version.at_ms);
    supersede_active_before(state, &timer_id, &version);
    let target = state.sessions.get_mut(&timer_id).expect("checked");
    let limit = target.elapsed_limit_ms();
    target.status = "cancelled".to_owned();
    target.superseded_by_timer_id = None;
    target.elapsed_at_anchor_ms = observed_elapsed_ms.clamp(0, limit);
    target.anchor_at_ms = version.at_ms;
    target.ended_at_ms = Some(version.at_ms);
    target.terminal_event_id = Some(version.id.clone());
    target.pre_auto_anchor_at_ms = None;
    target.pre_auto_elapsed_ms = None;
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
    if state.current_timer_id.as_ref() == Some(&timer_id) && target.last_version < version {
        state.current_timer_id = None;
    }
    target.cleared_at = target.cleared_at.take().max(Some(version));
    EventOutcome::applied()
}

fn apply_timer_retarget(
    state: &mut EventLogSnapshot,
    version: VersionKey,
    timer_id: String,
    task_id: Option<String>,
) -> EventOutcome {
    reconcile_late_overlapping_sessions(state);
    auto_complete_all(state, version.at_ms);
    let boundaries = interruption_boundaries(state);
    let Some(target) = state.sessions.get_mut(&timer_id) else {
        return EventOutcome::ignored("timer is not the active focus timer");
    };
    if target.phase != "focus" || version < target.started_version {
        return EventOutcome::ignored("timer is not the active focus timer");
    }
    target.retain_legacy_anchor();
    target
        .task_edits
        .insert((effective_task_version(target), target.task_id.clone()));
    target.task_edits.insert((version.clone(), task_id.clone()));
    if !active_at_edit(target, &version, &boundaries) {
        return EventOutcome::ignored("timer is not the active focus timer");
    }
    let current_attr_ver = effective_task_version(target);
    if current_attr_ver >= version {
        return EventOutcome::ignored("stale timer retarget");
    }
    target.task_id = task_id;
    target.task_version = version;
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
        .is_none_or(|existing| existing.version < version)
    {
        state.tasks.insert(
            old_id.clone(),
            SnapshotTask {
                title: String::new(),
                deleted: true,
                version: version.clone(),
            },
        );
    }
    upsert_if_newer(&mut state.tasks, &new_id, title, &version);
    record_rename_mapping(&mut state.renames, &old_id, &new_id, &version);
    carry_renamed_task_state(state, &old_id, &new_id);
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

fn carry_renamed_task_state(state: &mut EventLogSnapshot, old_id: &str, new_id: &str) {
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
    restore_natural_completion_if_earlier(current, version.at_ms);
    if !current.is_active() || *version <= effective_activation_version(current) {
        return;
    }
    supersede_session(current, version, incoming_id);
}

fn supersede_session(session: &mut SnapshotSession, version: &VersionKey, replacement_id: &str) {
    session.retain_legacy_anchor();
    if session.status == "running" {
        session.elapsed_at_anchor_ms = elapsed_at_ms(session, version.at_ms);
    }
    mark_superseded(session, version, replacement_id);
}

fn mark_superseded(session: &mut SnapshotSession, version: &VersionKey, replacement_id: &str) {
    session.status = "superseded".to_owned();
    session.anchor_at_ms = version.at_ms;
    session.ended_at_ms = Some(version.at_ms);
    session.terminal_event_id = Some(version.id.clone());
    session.superseded_by_timer_id = Some(replacement_id.to_owned());
    session.pre_auto_anchor_at_ms = None;
    session.pre_auto_elapsed_ms = None;
    session.last_version = version.clone();
}

fn maybe_promote_current(state: &mut EventLogSnapshot, timer_id: &str, version: &VersionKey) {
    if *version <= state.current_cleared_version {
        return;
    }
    if *version >= state.current_timer_version {
        state.current_timer_id = Some(timer_id.to_owned());
        state.current_timer_version = version.clone();
    }
}

pub(super) fn restore_displaced(session: &mut SnapshotSession) {
    session.retain_legacy_anchor();
    let activation = effective_activation_version(session);
    let (_, elapsed, running) = session
        .observations
        .iter()
        .find(|(key, _, _)| key == &activation)
        .cloned()
        .unwrap_or((activation.clone(), 0, true));
    session.status = if running { "running" } else { "paused" }.to_owned();
    session.last_intent_type = Some(
        if activation == session.started_version {
            "start"
        } else if running {
            "resume"
        } else {
            "pause"
        }
        .to_owned(),
    );
    session.elapsed_at_anchor_ms = elapsed.min(session.elapsed_limit_ms());
    session.anchor_at_ms = activation.at_ms;
    session.last_version = activation;
    session.ended_at_ms = None;
    session.terminal_event_id = None;
    session.superseded_by_timer_id = None;
}

fn remember_prior_activation(
    session: &mut SnapshotSession,
    key: VersionKey,
    status: &str,
    elapsed: i64,
) {
    if key < session.started_version && status == "running" {
        session.prior_resumes.insert((key.clone(), elapsed));
    } else if key < session.started_version {
        session
            .prior_stops
            .insert((key.clone(), elapsed, status == "cancelled"));
    }
    remember_prior_control(session, key, false);
}

fn remember_prior_control(session: &mut SnapshotSession, key: VersionKey, finish: bool) {
    if key < session.started_version {
        if finish {
            session.prior_finishes.insert(key.clone());
        }
        session.prior_controls.insert(key);
    }
}

fn interruption_boundaries(state: &EventLogSnapshot) -> Vec<(VersionKey, String)> {
    let mut boundaries: Vec<(VersionKey, String)> = Vec::new();
    for session in state.sessions.values() {
        for start in session.prior_starts.union(&session.prior_controls) {
            if !session.prior_starts.contains(start) {
                let parent = session.prior_starts.range(..start).next_back();
                if parent.is_none() || session.prior_finishes.range(..start).next_back() > parent {
                    continue;
                }
            }
            boundaries.push((start.clone(), session.timer_id.clone()));
        }
        boundaries.push((session.started_version.clone(), session.timer_id.clone()));
        for (version, _, _) in &session.observations {
            if session.explicitly_finished() && version >= &session.last_version {
                break;
            }
            boundaries.push((version.clone(), session.timer_id.clone()));
        }
        let act = effective_activation_version(session);
        if act > session.started_version {
            boundaries.push((act, session.timer_id.clone()));
        }
        if session.terminal_event_id.is_some() && session.superseded_by_timer_id.is_none() {
            boundaries.push((session.last_version.clone(), session.timer_id.clone()));
        }
    }
    boundaries
}

fn before_terminal(session: &SnapshotSession, key: &VersionKey) -> bool {
    if session.terminal_event_id.is_some() {
        key < &session.last_version
    } else {
        session.ended_at_ms.is_some_and(|end| key.at_ms < end)
    }
}

fn completed_before_edit(session: &SnapshotSession, key: &VersionKey) -> bool {
    // An incomplete legacy terminal still records whether the timer ran to its limit.
    let (anchor, elapsed) = match session
        .observations
        .range(..(key.clone(), i64::MIN, false))
        .next_back()
    {
        Some((_, _, false)) => return false,
        Some((v, elapsed, true)) => (v, *elapsed),
        // A later activation can replace the cancelled status but not its elapsed evidence.
        None if session.incomplete_legacy_terminal()
            || session.inferred_elapsed_ms.is_some()
            || session.legacy_pauses.iter().any(|(boundary, elapsed)| {
                key < boundary && *elapsed < session.elapsed_limit_ms()
            })
            || (session.elapsed_at_anchor_ms < session.elapsed_limit_ms()
                && session.displaced_legacy_pause()) =>
        {
            return false;
        }
        None => (&session.started_version, 0),
    };
    key.at_ms.saturating_sub(anchor.at_ms) >= session.elapsed_limit_ms().saturating_sub(elapsed)
}

fn resolve_task_edits(session: &mut SnapshotSession, boundaries: &[(VersionKey, String)]) {
    if session.task_edits.is_empty() {
        return;
    }
    session.retain_legacy_anchor();
    let chosen = session.task_edits.iter().rev().find(|(key, _)| {
        key == &session.started_version || active_at_edit(session, key, boundaries)
    });
    if let Some((version, id)) = chosen {
        session.task_version.clone_from(version);
        session.task_id.clone_from(id);
    }
}

fn active_at_edit(
    session: &SnapshotSession,
    key: &VersionKey,
    boundaries: &[(VersionKey, String)],
) -> bool {
    if session.phase != "focus"
        || key < &session.started_version
        || (session.ended_at_ms.is_some() && !before_terminal(session, key))
        || completed_before_edit(session, key)
    {
        return false;
    }
    boundaries
        .iter()
        .filter(|(v, _)| v < key)
        .max_by_key(|(v, _)| v)
        .is_some_and(|(v, id)| id == &session.timer_id && !session.cancellations.contains(v))
}

pub(super) fn reconcile_late_overlapping_sessions(state: &mut EventLogSnapshot) {
    let boundaries = interruption_boundaries(state);
    for session in state.sessions.values_mut() {
        let act_ver = effective_activation_version(session);
        let next = boundaries
            .iter()
            .filter(|(ver, id)| *id != session.timer_id && *ver > act_ver)
            .min_by(|a, b| a.0.cmp(&b.0));
        if session.status == "superseded" {
            if let Some((version, id)) = next.filter(|_| session.displaced_legacy_pause()) {
                supersede_session(session, version, id);
                continue;
            }
            // Legacy snapshots have no activation evidence to reconstruct this interval.
            if session.last_activation_version.is_empty() && session.observations.is_empty() {
                continue;
            }
            restore_displaced(session);
        }
        if session.explicitly_finished() {
            let end = next.map_or(session.last_version.at_ms, |(v, _)| {
                v.at_ms.min(session.last_version.at_ms)
            });
            if !session.last_activation_version.is_empty() || !session.observations.is_empty() {
                session.resolve_finish_at(end);
            }
            continue;
        }
        let Some((next_ver, next_id)) = next else {
            continue;
        };
        restore_natural_completion_if_earlier(session, next_ver.at_ms);
        if !session.is_active() {
            continue;
        }
        auto_complete_session(session, next_ver.at_ms);
        if session.is_active() {
            supersede_session(session, next_ver, next_id);
        }
    }
    for session in state.sessions.values_mut() {
        reconcile_archived_sessions(session, &boundaries);
        resolve_task_edits(session, &boundaries);
    }
    (state.current_timer_id, state.current_timer_version) =
        super::merge::select_current_timer(&state.sessions, &state.current_cleared_version);
}

fn reconcile_archived_sessions(session: &mut SnapshotSession, boundaries: &[(VersionKey, String)]) {
    let mut end = &session.started_version;
    for prior in session.replaced_sessions.iter_mut().rev() {
        restore_archived_pause(prior, boundaries);
        let activation = effective_activation_version(prior);
        if let Some((key, id)) = boundaries
            .iter()
            .filter(|(key, id)| id != &prior.timer_id && key > &activation && key < end)
            .min_by_key(|(key, _)| key)
        {
            restore_natural_completion_if_earlier(prior, key.at_ms);
            if prior.is_active() {
                auto_complete_session(prior, key.at_ms);
                if prior.is_active() {
                    supersede_session(prior, key, id);
                }
            }
        }
        end = &prior.started_version;
    }
}

// A later finish may have hidden the only surviving v1 pause before it was
// reassigned to a restart. Recover the displacement from its original event.
fn restore_archived_pause(prior: &mut SnapshotSession, boundaries: &[(VersionKey, String)]) {
    if prior.status != "running" || !prior.observations.is_empty() {
        return;
    }
    let Some((version, elapsed)) = prior.legacy_pauses.last().cloned() else {
        return;
    };
    if let Some((_, id)) = boundaries.iter().find(|(key, _)| key == &version) {
        prior.last_intent_type = Some("pause".into());
        prior.last_activation_version = VersionKey::default();
        prior.elapsed_at_anchor_ms = elapsed;
        mark_superseded(prior, &version, id);
    }
}

pub(super) fn restore_natural_completion_if_earlier(session: &mut SnapshotSession, at_ms: i64) {
    let is_natural_auto = session.status == "completed"
        && session.terminal_event_id.is_none()
        && session.ended_at_ms.is_some_and(|ended| at_ms < ended);
    if !is_natural_auto {
        return;
    }
    if let (Some(pre_anchor), Some(pre_elapsed)) =
        (session.pre_auto_anchor_at_ms, session.pre_auto_elapsed_ms)
    {
        session.status = "running".to_owned();
        session.anchor_at_ms = pre_anchor;
        session.elapsed_at_anchor_ms = pre_elapsed;
        session.ended_at_ms = None;
        session.pre_auto_anchor_at_ms = None;
        session.pre_auto_elapsed_ms = None;
    }
}

pub(crate) fn effective_activation_version(session: &SnapshotSession) -> VersionKey {
    if !session.last_activation_version.is_empty() {
        session.last_activation_version.clone()
    } else if session.status != "superseded"
        && matches!(
            session.last_intent_type.as_deref(),
            Some("pause" | "resume")
        )
    {
        session.last_version.clone()
    } else {
        session.started_version.clone()
    }
}

pub(crate) fn effective_task_version(session: &SnapshotSession) -> VersionKey {
    if session.task_version.is_empty() {
        session.started_version.clone()
    } else {
        session.task_version.clone()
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
    session.pre_auto_anchor_at_ms = Some(session.anchor_at_ms);
    session.pre_auto_elapsed_ms = Some(session.elapsed_at_anchor_ms);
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

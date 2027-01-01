//! Replay state plus the indexes that keep replay close to linear.
//!
//! Reconciling one session reads only that session and its neighbouring
//! interruption boundaries. The index finds which sessions a change can reach,
//! so replay does not revisit the whole history after every event.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{
    Bound::{Excluded, Unbounded},
    Deref,
};

use super::model::{EventLogSnapshot, SnapshotSession, VersionKey};
use super::reducer::{
    auto_complete_session, claim_version, effective_activation_version, reconcile_session,
    session_boundaries,
};

/// Event versions and the timers they belong to, in total event order.
#[derive(Default)]
pub(super) struct Boundaries(BTreeMap<VersionKey, Vec<String>>);

impl Boundaries {
    /// The first boundary after `key` that another timer owns.
    pub(super) fn next_from_other(
        &self,
        key: &VersionKey,
        timer_id: &str,
    ) -> Option<(&VersionKey, &String)> {
        self.after(key).find_map(|(version, owners)| {
            let other = owners.iter().find(|owner| *owner != timer_id)?;
            Some((version, other))
        })
    }

    pub(super) fn latest_before(&self, key: &VersionKey) -> Option<(&VersionKey, &String)> {
        let (version, owners) = self.0.range(..key).next_back()?;
        Some((version, owners.last()?))
    }

    pub(super) fn first_owner(&self, key: &VersionKey) -> Option<&String> {
        self.0.get(key)?.first()
    }

    fn after(&self, key: &VersionKey) -> impl Iterator<Item = (&VersionKey, &Vec<String>)> {
        self.0.range::<VersionKey, _>((Excluded(key), Unbounded))
    }

    fn insert(&mut self, key: VersionKey, timer_id: &str) {
        let owners = self.0.entry(key).or_default();
        if let Err(at) = owners.binary_search_by(|owner| owner.as_str().cmp(timer_id)) {
            owners.insert(at, timer_id.to_owned());
        }
    }

    fn remove(&mut self, key: &VersionKey, timer_id: &str) {
        if let Some(owners) = self.0.get_mut(key) {
            owners.retain(|owner| owner != timer_id);
            if owners.is_empty() {
                self.0.remove(key);
            }
        }
    }
}

/// What the index last recorded for one session.
#[derive(Default)]
struct SessionFacts {
    boundaries: BTreeSet<VersionKey>,
    /// Present when the session can own the current timer.
    rank: Option<VersionKey>,
    /// Its result can depend on boundaries that are not next to its own.
    wide: bool,
}

impl SessionFacts {
    fn of(session: &SnapshotSession) -> Self {
        Self {
            boundaries: session_boundaries(session),
            rank: (session.status != "superseded" && session.background_since().is_none())
                .then(|| claim_version(session)),
            wide: !session.replaced_sessions.is_empty()
                || effective_activation_version(session) < session.started_version,
        }
    }
}

/// The fields that reconciling can write. Comparing them tells whether a session
/// changed without cloning its history. Reconciling only ever adds to the sets.
#[derive(PartialEq)]
struct Outline {
    status: String,
    task_id: Option<String>,
    texts: [Option<String>; 3],
    times: [Option<i64>; 6],
    versions: [VersionKey; 3],
    set_sizes: [usize; 4],
    replaced: Vec<Outline>,
}

impl Outline {
    fn of(session: &SnapshotSession) -> Self {
        Self {
            status: session.status.clone(),
            task_id: session.task_id.clone(),
            texts: [
                session.terminal_event_id.clone(),
                session.superseded_by_timer_id.clone(),
                session.last_intent_type.clone(),
            ],
            times: [
                Some(session.elapsed_at_anchor_ms),
                Some(session.anchor_at_ms),
                session.ended_at_ms,
                session.pre_auto_anchor_at_ms,
                session.pre_auto_elapsed_ms,
                session.inferred_elapsed_ms,
            ],
            versions: [
                session.last_activation_version.clone(),
                session.task_version.clone(),
                session.last_version.clone(),
            ],
            set_sizes: [
                session.observations.len(),
                session.cancellations.len(),
                session.legacy_cancellations.len(),
                session.legacy_pauses.len(),
            ],
            replaced: session.replaced_sessions.iter().map(Self::of).collect(),
        }
    }
}

#[derive(Default)]
struct Timeline {
    boundaries: Boundaries,
    ranks: BTreeSet<(VersionKey, String)>,
    wide: BTreeSet<String>,
    facts: BTreeMap<String, SessionFacts>,
    running: BTreeSet<String>,
    /// Sessions that changed after `running` was last read. Kept apart from
    /// `dirty` because reading status is cheap and reading facts is not.
    touched: BTreeSet<String>,
    /// Sessions that changed after the index last read their facts.
    dirty: BTreeSet<String>,
    /// Sessions whose reconciled result may have changed.
    stale: BTreeSet<String>,
}

impl Timeline {
    fn mark(&mut self, id: &str) {
        self.touched.insert(id.to_owned());
        self.dirty.insert(id.to_owned());
    }

    /// Reads one session again and adds the boundaries that came or went to `moved`.
    fn record(
        &mut self,
        id: String,
        session: Option<&SnapshotSession>,
        moved: &mut BTreeSet<VersionKey>,
    ) {
        let old = self.facts.remove(&id).unwrap_or_default();
        let new = session.map(SessionFacts::of).unwrap_or_default();
        for key in old.boundaries.difference(&new.boundaries) {
            self.boundaries.remove(key, &id);
            moved.insert(key.clone());
        }
        for key in new.boundaries.difference(&old.boundaries) {
            self.boundaries.insert(key.clone(), &id);
            moved.insert(key.clone());
        }
        if old.rank != new.rank {
            if let Some(rank) = old.rank {
                self.ranks.remove(&(rank, id.clone()));
            }
            if let Some(rank) = new.rank.clone() {
                self.ranks.insert((rank, id.clone()));
            }
        }
        set_member(&mut self.wide, &id, new.wide);
        if session.is_some() {
            self.stale.insert(id.clone());
            self.facts.insert(id, new);
        }
    }

    /// A session's activation is one of its own boundaries. So a boundary can be
    /// the first interruption only for owners of the boundary right before it.
    /// A task edit counts only for the last owner of the boundary right before
    /// it. So a moved boundary can decide edits only for its own owners and for
    /// owners of the boundary right before it.
    fn mark_neighbours(&mut self, moved: &BTreeSet<VersionKey>) {
        let boundaries = &self.boundaries.0;
        let before = moved.iter().filter_map(|key| {
            let (version, _) = boundaries.range(..key).next_back()?;
            Some(version)
        });
        let affected: BTreeSet<_> = moved.iter().chain(before).collect();
        for owners in affected.into_iter().filter_map(|key| boundaries.get(key)) {
            #[cfg(test)]
            REPLAY_STEPS.set(REPLAY_STEPS.get() + owners.len());
            self.stale.extend(owners.iter().cloned());
        }
    }
}

fn reconcile_changes(session: &mut SnapshotSession, boundaries: &Boundaries) -> bool {
    #[cfg(test)]
    let full = session.clone();
    let before = Outline::of(session);
    reconcile_session(session, boundaries);
    let changed = Outline::of(session) != before;
    #[cfg(test)]
    assert_eq!(changed, *session != full, "outline misses a written field");
    changed
}

fn set_member(set: &mut BTreeSet<String>, id: &str, member: bool) {
    if member {
        set.insert(id.to_owned());
    } else {
        set.remove(id);
    }
}

/// A snapshot under replay. Reads go through `Deref`; every session write goes
/// through a method that tells the index about it.
pub(super) struct Replay {
    log: EventLogSnapshot,
    timeline: Timeline,
    #[cfg(test)]
    reconciles: u32,
}

#[cfg(test)]
thread_local! {
    /// Sessions marked stale or reconciled on this thread, so tests can bound
    /// replay work.
    pub(super) static REPLAY_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Deref for Replay {
    type Target = EventLogSnapshot;

    fn deref(&self) -> &EventLogSnapshot {
        &self.log
    }
}

impl Replay {
    pub(super) fn new(log: EventLogSnapshot) -> Self {
        let ids: BTreeSet<_> = log.sessions.keys().cloned().collect();
        let timeline = Timeline {
            touched: ids.clone(),
            dirty: ids,
            ..Timeline::default()
        };
        Self {
            log,
            timeline,
            #[cfg(test)]
            reconciles: 0,
        }
    }

    pub(super) fn into_log(self) -> EventLogSnapshot {
        self.log
    }

    /// Tasks, preferences and the current timer. Sessions need `session_mut`.
    pub(super) fn log_mut(&mut self) -> &mut EventLogSnapshot {
        &mut self.log
    }

    pub(super) fn session_mut(&mut self, id: &str) -> Option<&mut SnapshotSession> {
        let session = self.log.sessions.get_mut(id)?;
        self.timeline.mark(id);
        Some(session)
    }

    pub(super) fn insert_session(&mut self, session: SnapshotSession) {
        self.timeline.mark(&session.timer_id);
        self.log.sessions.insert(session.timer_id.clone(), session);
    }

    pub(super) fn remove_session(&mut self, id: &str) -> Option<SnapshotSession> {
        let session = self.log.sessions.remove(id)?;
        self.timeline.mark(id);
        Some(session)
    }

    /// A session with the boundaries of every session as they are now.
    pub(super) fn session_and_boundaries(
        &mut self,
        id: &str,
    ) -> Option<(&mut SnapshotSession, &Boundaries)> {
        self.sync();
        let session = self.log.sessions.get_mut(id)?;
        self.timeline.mark(id);
        Some((session, &self.timeline.boundaries))
    }

    fn sync(&mut self) {
        let mut moved = BTreeSet::new();
        for id in std::mem::take(&mut self.timeline.dirty) {
            let session = self.log.sessions.get(&id);
            self.timeline.record(id, session, &mut moved);
        }
        self.timeline.mark_neighbours(&moved);
    }

    pub(super) fn auto_complete(&mut self, at_ms: i64) {
        for id in std::mem::take(&mut self.timeline.touched) {
            let session = self.log.sessions.get(&id);
            let running = session.is_some_and(|session| session.status == "running");
            set_member(&mut self.timeline.running, &id, running);
        }
        let ids: Vec<_> = self.timeline.running.iter().cloned().collect();
        for id in ids {
            let session = self.log.sessions.get_mut(&id).expect("indexed session");
            if auto_complete_session(session, at_ms) {
                self.timeline.mark(&id);
            }
        }
    }

    pub(super) fn reconcile(&mut self) {
        #[cfg(test)]
        let expected = self.full_reconcile();
        self.reconcile_stale();
        #[cfg(test)]
        if let Some(expected) = expected {
            assert_eq!(self.log, expected, "incremental reconcile missed a session");
        }
    }

    /// What reconciling every session gives. Sampled in long replays, where
    /// checking each event would make the size-limit tests quadratic.
    #[cfg(test)]
    fn full_reconcile(&mut self) -> Option<EventLogSnapshot> {
        self.reconciles += 1;
        if self.reconciles > 256 && !self.reconciles.is_power_of_two() {
            return None;
        }
        let reconciled = REPLAY_STEPS.get();
        let mut fresh = Self::new(self.log.clone());
        fresh.reconcile_stale();
        REPLAY_STEPS.set(reconciled);
        Some(fresh.log)
    }

    fn reconcile_stale(&mut self) {
        self.sync();
        let mut ids = std::mem::take(&mut self.timeline.stale);
        ids.extend(self.timeline.wide.iter().cloned());
        #[cfg(test)]
        REPLAY_STEPS.set(REPLAY_STEPS.get() + ids.len());
        for id in ids {
            let Some(session) = self.log.sessions.get_mut(&id) else {
                continue;
            };
            if reconcile_changes(session, &self.timeline.boundaries) {
                self.timeline.mark(&id);
            }
        }
        self.sync();
        (self.log.current_timer_id, self.log.current_timer_version) = self.current_timer();
    }

    fn current_timer(&self) -> (Option<String>, VersionKey) {
        // An earlier finish can demote the previous winner after a partition heals.
        let winner = self
            .timeline
            .ranks
            .last()
            .filter(|(version, _)| *version > self.log.current_cleared_version)
            .filter(|(version, id)| {
                let cleared = self.log.sessions[id].cleared_at.as_ref();
                cleared.is_none_or(|clear| version > clear)
            });
        match winner {
            Some((version, id)) => (Some(id.clone()), version.clone()),
            None => (None, VersionKey::default()),
        }
    }
}

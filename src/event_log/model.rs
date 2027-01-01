use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::timer::{CanonicalTimer, HistoryItem};

pub(crate) const SNAPSHOT_VERSION: u32 = 2;
pub(crate) const SNAPSHOT_VERSION_SEGMENTS: u32 = 3;
pub(crate) const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
// A peer merge carries two checkpoints plus the enclosing request.
pub(crate) const MAX_SNAPSHOT_BYTES: usize = crate::MAX_INPUT_BYTES / 2 - 1024;
pub(crate) const MAX_SEGMENT_SESSIONS: usize = 2_000;
pub(crate) const MIN_PLAN_MS: i64 = 60_000;
pub(crate) const MAX_PLAN_MS: i64 = 14_400_000;
pub(crate) const MAX_OPEN_ENDED_MS: i64 = 86_400_000;

/// The most elapsed time a session in the log can record. An open-ended focus
/// may run longer here than the limit that Sync v1 has in `timer`.
pub(crate) fn elapsed_limit_ms(planned_duration_ms: i64, open_ended: bool) -> i64 {
    if open_ended {
        MAX_OPEN_ENDED_MS
    } else {
        planned_duration_ms
    }
}

pub(crate) type VectorClock = BTreeMap<String, i64>;

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VersionKey {
    pub(crate) at_ms: i64,
    pub(crate) device_id: String,
    pub(crate) id: String,
}

impl VersionKey {
    pub(crate) fn from_event(event: &Event) -> Self {
        Self {
            at_ms: event.at_ms,
            device_id: event.device_id.clone(),
            id: event.id.clone(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.at_ms == 0 && self.device_id.is_empty() && self.id.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Event {
    pub(crate) id: String,
    pub(crate) device_id: String,
    pub(crate) origin_seq: i64,
    pub(crate) at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) seq: Option<i64>,
    pub(crate) action: EventAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type")]
pub(crate) enum EventAction {
    #[serde(rename = "task.startFocus", rename_all = "camelCase")]
    TaskStartFocus {
        timer_id: String,
        task_id: String,
        title: String,
        planned_duration_ms: i64,
        #[serde(default, skip_serializing_if = "is_false")]
        open_ended: bool,
    },
    #[serde(rename = "timer.start", rename_all = "camelCase")]
    TimerStart {
        timer_id: String,
        phase: String,
        planned_duration_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        open_ended: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_timer_id: Option<String>,
    },
    #[serde(rename = "timer.pause", rename_all = "camelCase")]
    TimerPause {
        timer_id: String,
        observed_elapsed_ms: i64,
    },
    #[serde(rename = "timer.resume", rename_all = "camelCase")]
    TimerResume {
        timer_id: String,
        observed_elapsed_ms: i64,
    },
    #[serde(rename = "timer.finish", rename_all = "camelCase")]
    TimerFinish { timer_id: String },
    #[serde(rename = "timer.cancel", rename_all = "camelCase")]
    TimerCancel {
        timer_id: String,
        observed_elapsed_ms: i64,
    },
    #[serde(rename = "timer.clear", rename_all = "camelCase")]
    TimerClear { timer_id: String },
    #[serde(rename = "timer.retarget", rename_all = "camelCase")]
    TimerRetarget {
        timer_id: String,
        task_id: Option<String>,
    },
    #[serde(rename = "task.upsert", rename_all = "camelCase")]
    TaskUpsert { task_id: String, title: String },
    #[serde(rename = "task.rename", rename_all = "camelCase")]
    TaskRename {
        task_id: String,
        new_task_id: String,
        title: String,
    },
    #[serde(rename = "task.delete", rename_all = "camelCase")]
    TaskDelete { task_id: String },
    #[serde(rename = "task.complete", rename_all = "camelCase")]
    TaskComplete { task_id: String, done: bool },
    #[serde(rename = "task.plan", rename_all = "camelCase")]
    TaskPlan {
        task_id: String,
        day: Option<String>,
        rank: i64,
        estimate: Option<u8>,
    },
    #[serde(rename = "pref.duration", rename_all = "camelCase")]
    PrefDuration { phase: String, duration_ms: i64 },
    #[serde(rename = "pref.autoStart", rename_all = "camelCase")]
    PrefAutoStart { enabled: bool },
    #[serde(rename = "pref.selectedTask", rename_all = "camelCase")]
    PrefSelectedTask { task_id: Option<String> },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventLogSnapshot {
    pub(crate) version: u32,
    pub(crate) compacted_up_to_seq: i64,
    pub(crate) compacted_at_ms: i64,
    #[serde(default)]
    pub(crate) vector_clock: VectorClock,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) current_timer_id: Option<String>,
    #[serde(default)]
    pub(crate) current_timer_version: VersionKey,
    #[serde(default)]
    pub(crate) current_cleared_version: VersionKey,
    #[serde(default)]
    pub(crate) sessions: BTreeMap<String, SnapshotSession>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) dependent_events: BTreeMap<String, Event>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) recovered_children: BTreeMap<String, SnapshotSession>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub(crate) history_sealed_before_ms: i64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) history_segments: BTreeMap<String, HistorySegmentRef>,
    /// Shortened hashes of the timers in each segment. They tell which late events need it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) archived_timer_keys: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) tasks: BTreeMap<String, SnapshotTask>,
    #[serde(default)]
    pub(crate) renames: BTreeMap<String, SnapshotRename>,
    #[serde(default)]
    pub(crate) completions: BTreeMap<String, SnapshotCompletion>,
    #[serde(default)]
    pub(crate) plans: BTreeMap<String, SnapshotPlan>,
    #[serde(default = "default_durations")]
    pub(crate) durations: BTreeMap<String, SnapshotDuration>,
    #[serde(default)]
    pub(crate) auto_start: SnapshotAutoStart,
    #[serde(default)]
    pub(crate) selected_task: SnapshotSelectedTask,
}

impl Default for EventLogSnapshot {
    fn default() -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            compacted_up_to_seq: 0,
            compacted_at_ms: 0,
            vector_clock: BTreeMap::new(),
            current_timer_id: None,
            current_timer_version: VersionKey::default(),
            current_cleared_version: VersionKey::default(),
            sessions: BTreeMap::new(),
            dependent_events: BTreeMap::new(),
            recovered_children: BTreeMap::new(),
            history_sealed_before_ms: 0,
            history_segments: BTreeMap::new(),
            archived_timer_keys: BTreeMap::new(),
            tasks: BTreeMap::new(),
            renames: BTreeMap::new(),
            completions: BTreeMap::new(),
            plans: BTreeMap::new(),
            durations: default_durations(),
            auto_start: SnapshotAutoStart::default(),
            selected_task: SnapshotSelectedTask::default(),
        }
    }
}

pub(crate) fn default_durations() -> BTreeMap<String, SnapshotDuration> {
    BTreeMap::from([
        (
            "focus".to_owned(),
            SnapshotDuration {
                duration_ms: 1_500_000,
                version: VersionKey::default(),
            },
        ),
        (
            "short_break".to_owned(),
            SnapshotDuration {
                duration_ms: 300_000,
                version: VersionKey::default(),
            },
        ),
        (
            "long_break".to_owned(),
            SnapshotDuration {
                duration_ms: 900_000,
                version: VersionKey::default(),
            },
        ),
    ])
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotSession {
    pub(crate) timer_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task_id: Option<String>,
    pub(crate) phase: String,
    pub(crate) status: String,
    pub(crate) planned_duration_ms: i64,
    pub(crate) elapsed_at_anchor_ms: i64,
    pub(crate) anchor_at_ms: i64,
    pub(crate) started_at_ms: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) open_ended: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) started_by_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ended_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) superseded_by_timer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_intent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pre_auto_anchor_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pre_auto_elapsed_ms: Option<i64>,
    // Late offline finishes need the last observation before their timestamp.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) observations: std::collections::BTreeSet<(VersionKey, i64, bool)>,
    // A pause and a cancellation both stop elapsed time, but only one ends the session.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) cancellations: std::collections::BTreeSet<VersionKey>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) legacy_cancellations: std::collections::BTreeSet<VersionKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cleared_at: Option<VersionKey>,
    // A seeded session that ended while another timer was current: its last
    // change, and the last change of that timer. Later parts displace nothing.
    // Peers can have ended it differently, and a join can keep either end.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) background_ends: std::collections::BTreeSet<(VersionKey, VersionKey)>,
    // A v1 pause without an activation key is known only by its displacement boundary.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) legacy_pauses: std::collections::BTreeSet<(VersionKey, i64)>,
    // Reusing this ID must not move the moment it interrupted another timer.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) prior_starts: std::collections::BTreeSet<VersionKey>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) prior_limits: std::collections::BTreeSet<(VersionKey, i64)>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) prior_paused_starts: std::collections::BTreeSet<VersionKey>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) prior_resumes: std::collections::BTreeSet<(VersionKey, i64)>,
    // Elapsed time and whether the stop was a cancellation rather than a pause.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) prior_stops: std::collections::BTreeSet<(VersionKey, i64, bool)>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) prior_controls: std::collections::BTreeSet<VersionKey>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) prior_finishes: std::collections::BTreeSet<VersionKey>,
    // A legacy break may later prove conditional. Retain the session it replaced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) replaced_sessions: Vec<SnapshotSession>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) task_edits: std::collections::BTreeSet<(VersionKey, Option<String>)>,
    // A late restart can put a competing finish into a different session.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) later_finishes: std::collections::BTreeSet<VersionKey>,
    // A later v1 finish can disprove natural completion, but cannot date a pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inferred_elapsed_ms: Option<i64>,
    pub(crate) started_version: VersionKey,
    #[serde(default)]
    pub(crate) last_activation_version: VersionKey,
    #[serde(default)]
    pub(crate) task_version: VersionKey,
    pub(crate) last_version: VersionKey,
}

impl SnapshotSession {
    pub(crate) fn explicitly_finished(&self) -> bool {
        self.last_intent_type.as_deref() == Some("finish")
    }

    pub(crate) fn displaced_legacy_pause(&self) -> bool {
        self.status == "superseded"
            && self.last_intent_type.as_deref() == Some("pause")
            && self.last_activation_version.is_empty()
            && self.observations.is_empty()
    }

    pub(crate) fn incomplete_legacy_terminal(&self) -> bool {
        self.observations.iter().any(|(version, elapsed, _)| {
            self.legacy_cancellations.contains(version) && *elapsed < self.elapsed_limit_ms()
        }) || (self.explicitly_finished()
            && (self.last_activation_version.is_empty() || self.uses_inferred_elapsed())
            && self.elapsed_at_anchor_ms < self.elapsed_limit_ms())
    }

    fn uses_inferred_elapsed(&self) -> bool {
        self.inferred_elapsed_ms.is_some()
            && self.last_activation_version == self.started_version
            && self.last_version.at_ms - self.started_at_ms >= self.elapsed_limit_ms()
    }

    pub(super) fn legacy_elapsed_bound(&self) -> Option<i64> {
        let anchor = (self.explicitly_finished()
            && self.last_activation_version.is_empty()
            && self.legacy_pauses.is_empty()
            && self.elapsed_at_anchor_ms < self.elapsed_limit_ms())
        .then_some(self.elapsed_at_anchor_ms);
        self.inferred_elapsed_ms.into_iter().chain(anchor).min()
    }

    pub(crate) fn retain_inferred_elapsed(&mut self, other: &Self) {
        self.inferred_elapsed_ms = self
            .inferred_elapsed_ms
            .into_iter()
            .chain(other.legacy_elapsed_bound())
            .min();
    }

    pub(crate) fn retain_legacy_anchor(&mut self) {
        if self.explicitly_finished() && self.observations.is_empty() {
            self.retain_finish_anchor();
        }
        if self.displaced_legacy_pause() && self.legacy_pauses.is_empty() {
            self.legacy_pauses
                .insert((self.last_version.clone(), self.elapsed_at_anchor_ms));
        }
        if self.last_activation_version.is_empty()
            && self.last_intent_type.as_deref() == Some("start")
            && (matches!(self.status.as_str(), "running" | "superseded")
                || self.pre_auto_anchor_at_ms.is_some())
        {
            self.last_activation_version
                .clone_from(&self.started_version);
        }
        if self.observations.is_empty()
            && matches!(
                self.last_intent_type.as_deref(),
                Some("pause" | "resume" | "cancel")
            )
        {
            let running = self.last_intent_type.as_deref() == Some("resume");
            let mut elapsed = self
                .pre_auto_elapsed_ms
                .unwrap_or(self.elapsed_at_anchor_ms);
            let mut key = self.last_version.clone();
            if self.status == "superseded" {
                key = self.last_activation_version.clone();
                if key <= self.started_version {
                    return;
                }
                if running {
                    elapsed = (elapsed - (self.anchor_at_ms - key.at_ms)).max(0);
                }
            }
            if self.status == "cancelled" {
                self.cancellations.insert(key.clone());
                self.legacy_cancellations.insert(key.clone());
                if self.last_activation_version.is_empty() {
                    self.last_activation_version
                        .clone_from(&self.started_version);
                }
            } else if self.last_activation_version.is_empty() {
                self.last_activation_version = key.clone();
            }
            self.observations.insert((key, elapsed, running));
        }
    }

    pub(crate) fn replace_later_finish(&mut self) {
        self.later_finishes.insert(self.last_version.clone());
        if self.last_activation_version.is_empty() {
            self.inferred_elapsed_ms = self.legacy_elapsed_bound();
            self.last_activation_version
                .clone_from(&self.started_version);
        }
    }

    fn retain_finish_anchor(&mut self) {
        let key = &self.last_activation_version;
        if key <= &self.started_version || key >= &self.last_version {
            return;
        }
        // V1 omitted the control kind. Only infer a resume when a pause cannot explain elapsed.
        let delta = self.last_version.at_ms - key.at_ms;
        let running = self.elapsed_at_anchor_ms > key.at_ms - self.started_at_ms
            && self.elapsed_at_anchor_ms >= delta;
        let elapsed = if running {
            self.elapsed_at_anchor_ms - delta
        } else {
            self.elapsed_at_anchor_ms
        };
        self.observations.insert((key.clone(), elapsed, running));
    }

    pub(crate) fn resolve_finish(&mut self) {
        self.resolve_finish_at(self.last_version.at_ms);
    }

    fn restore_legacy_pause(&mut self) -> bool {
        if !self.legacy_pauses.is_empty() && self.last_activation_version <= self.started_version {
            if let Some((_, elapsed)) = self
                .legacy_pauses
                .range(..(self.last_version.clone(), i64::MIN))
                .next_back()
                .filter(|_| {
                    self.observations
                        .first()
                        .is_none_or(|(key, _, _)| key >= &self.last_version)
                })
            {
                self.elapsed_at_anchor_ms = (*elapsed).min(self.elapsed_limit_ms());
                self.last_activation_version = VersionKey::default();
                return true;
            }
            if self
                .legacy_pauses
                .first()
                .is_some_and(|(key, _)| key < &self.last_version)
            {
                self.last_activation_version
                    .clone_from(&self.started_version);
            }
        }
        false
    }

    pub(crate) fn resolve_finish_at(&mut self, stopped_at_ms: i64) {
        if self.restore_legacy_pause() {
            return;
        }
        let (anchor, elapsed, running) = self
            .observations
            .iter()
            .rev()
            .find(|(key, _, _)| *key < self.last_version && *key > self.started_version)
            .cloned()
            .unwrap_or((self.started_version.clone(), 0, true));
        // Legacy snapshots retained the activation version but omitted its observation.
        if self.last_activation_version.is_empty()
            || (anchor < self.last_activation_version
                && self.last_activation_version < self.last_version)
        {
            self.elapsed_at_anchor_ms = self.elapsed_at_anchor_ms.min(self.elapsed_limit_ms());
            if let Some(bound) = self.inferred_elapsed_ms.filter(|_| {
                self.last_activation_version.is_empty()
                    && self.elapsed_at_anchor_ms == self.elapsed_limit_ms()
            }) {
                self.last_activation_version
                    .clone_from(&self.started_version);
                self.elapsed_at_anchor_ms = bound;
            }
            return;
        }
        let limit = self.elapsed_limit_ms();
        let mut ended_at_ms = self.last_version.at_ms;
        let mut delta = 0;
        if running {
            // A finish often arrives long after the plan ran out. The session
            // ended when its time stopped, not when the finish was recorded.
            let remaining = limit.saturating_sub(elapsed).max(0);
            ended_at_ms = stopped_at_ms.min(anchor.at_ms.saturating_add(remaining));
            delta = stopped_at_ms.saturating_sub(anchor.at_ms);
        }
        self.elapsed_at_anchor_ms = elapsed.saturating_add(delta).clamp(0, limit);
        self.last_activation_version = anchor;
        if self.uses_inferred_elapsed() {
            // A pause of unknown time moved the end, so only the finish dates it.
            ended_at_ms = self.last_version.at_ms;
            self.elapsed_at_anchor_ms = self.inferred_elapsed_ms.unwrap().min(limit);
        }
        self.anchor_at_ms = ended_at_ms;
        self.ended_at_ms = Some(ended_at_ms);
    }

    pub(crate) fn elapsed_limit_ms(&self) -> i64 {
        elapsed_limit_ms(self.planned_duration_ms, self.open_ended)
    }

    pub(crate) fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "running" | "paused")
    }

    /// The version after which this session ran in the background. A change
    /// after the seed brings the session back.
    pub(crate) fn background_since(&self) -> Option<&VersionKey> {
        self.background_ends
            .iter()
            .rev()
            .find_map(|(end, since)| (*end == self.last_version).then_some(since))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotTask {
    pub(crate) title: String,
    pub(crate) deleted: bool,
    pub(crate) version: VersionKey,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotRename {
    pub(crate) target_task_id: String,
    pub(crate) version: VersionKey,
    /// Older renames of the same task ID, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) earlier: Vec<Self>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotCompletion {
    pub(crate) done: bool,
    pub(crate) version: VersionKey,
    /// Older ones, newest first. A rename can still move them to another task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) earlier: Vec<Self>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotPlan {
    pub(crate) day: Option<String>,
    pub(crate) rank: i64,
    pub(crate) estimate: Option<u8>,
    pub(crate) version: VersionKey,
    /// Older ones, newest first. A rename can still move them to another task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) earlier: Vec<Self>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotDuration {
    pub(crate) duration_ms: i64,
    pub(crate) version: VersionKey,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotAutoStart {
    pub(crate) enabled: bool,
    pub(crate) version: VersionKey,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotSelectedTask {
    pub(crate) task_id: Option<String>,
    pub(crate) version: VersionKey,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventOutcome {
    pub(crate) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<&'static str>,
}

impl EventOutcome {
    pub(crate) fn applied() -> Self {
        Self {
            status: "applied",
            reason: None,
        }
    }

    pub(crate) fn duplicate(reason: &'static str) -> Self {
        Self {
            status: "duplicate",
            reason: Some(reason),
        }
    }

    pub(crate) fn ignored(reason: &'static str) -> Self {
        Self {
            status: "ignored",
            reason: Some(reason),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectedTaskCompletion {
    pub(crate) task_id: String,
    pub(crate) done: bool,
    pub(crate) edit_id: String,
    pub(crate) updated_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectedTaskPlan {
    pub(crate) task_id: String,
    pub(crate) day: Option<String>,
    pub(crate) rank: i64,
    pub(crate) estimate: Option<u8>,
    pub(crate) edit_id: String,
    pub(crate) updated_at_ms: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReduceOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fingerprint: Option<String>,
    pub(crate) canonical_timer: Option<CanonicalTimer>,
    pub(crate) history: Vec<HistoryItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) history_segments: Vec<HistorySegmentRef>,
    pub(crate) tasks: Vec<crate::sync_projection::Task>,
    pub(crate) task_completions: Vec<ProjectedTaskCompletion>,
    pub(crate) task_plans: Vec<ProjectedTaskPlan>,
    pub(crate) durations_ms: BTreeMap<String, i64>,
    pub(crate) auto_start_breaks: bool,
    pub(crate) selected_task_id: Option<String>,
    pub(crate) vector_clock: VectorClock,
    pub(crate) max_at_ms: i64,
    pub(crate) outcomes: BTreeMap<String, EventOutcome>,
    /// Events held back until the caller reduces again with the sealed segments.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) history_required_event_ids: Vec<String>,
    /// Exactly the segments to supply, including the ones supplied this time.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) history_required_segment_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReduceInput {
    #[serde(default)]
    pub(crate) include_fingerprint: bool,
    #[serde(default)]
    pub(crate) snapshot: Option<EventLogSnapshot>,
    #[serde(default)]
    pub(crate) events: Vec<Event>,
    pub(crate) now_ms: i64,
    /// The segments that `historyRequiredSegmentIds` of the last call named, or all of them.
    #[serde(default)]
    pub(crate) segments: Option<Vec<HistorySegment>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CompactInput {
    #[serde(default)]
    pub(crate) snapshot: Option<EventLogSnapshot>,
    #[serde(default)]
    pub(crate) events: Vec<Event>,
    pub(crate) compacted_up_to_seq: i64,
    pub(crate) now_ms: i64,
    #[serde(default)]
    pub(crate) seal_history_before_ms: Option<i64>,
    /// The segments that `historyRequiredSegmentIds` of the last call named, or all of them.
    #[serde(default)]
    pub(crate) segments: Option<Vec<HistorySegment>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CompactOutput {
    pub(crate) snapshot: EventLogSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) uncompacted_event_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) emitted_segments: Vec<EmittedHistorySegment>,
    /// Exactly the segments to supply, including the ones supplied this time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) history_required_segment_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistorySegmentRef {
    pub(crate) segment_id: String,
    pub(crate) month: String,
    pub(crate) sha256: String,
    /// Binds `archivedTimerKeys`, which decides what may compact without the segment.
    pub(crate) timer_keys_sha256: String,
    pub(crate) session_count: u32,
    pub(crate) min_ended_at_ms: i64,
    pub(crate) max_ended_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArchivedSession {
    pub(crate) timer_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal_event_id: Option<String>,
    pub(crate) phase: String,
    pub(crate) status: String,
    pub(crate) planned_duration_ms: i64,
    pub(crate) started_at_ms: i64,
    pub(crate) ended_at_ms: i64,
    pub(crate) elapsed_ms: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) open_ended: bool,
    /// When the session got its task, if the evidence alone does not show it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task_version: Option<VersionKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistorySegment {
    pub(crate) version: u32,
    pub(crate) month: String,
    pub(crate) sessions: Vec<ArchivedSession>,
    pub(crate) evidence: SegmentEvidence,
}

/// The snapshot entries that sealing moved into a segment, unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SegmentEvidence {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) sessions: BTreeMap<String, SnapshotSession>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) dependent_events: BTreeMap<String, Event>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) recovered_children: BTreeMap<String, SnapshotSession>,
}

impl SegmentEvidence {
    pub(crate) fn extend(&mut self, other: Self) {
        self.sessions.extend(other.sessions);
        self.dependent_events.extend(other.dependent_events);
        self.recovered_children.extend(other.recovered_children);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EmittedHistorySegment {
    pub(crate) segment_id: String,
    pub(crate) month: String,
    pub(crate) sha256: String,
    /// Binds `archivedTimerKeys`, which decides what may compact without the segment.
    pub(crate) timer_keys_sha256: String,
    pub(crate) session_count: u32,
    pub(crate) min_ended_at_ms: i64,
    pub(crate) max_ended_at_ms: i64,
    pub(crate) segment: HistorySegment,
}

pub(crate) fn snapshot_version_for(state: &EventLogSnapshot) -> u32 {
    if state.history_sealed_before_ms > 0 || !state.history_segments.is_empty() {
        SNAPSHOT_VERSION_SEGMENTS
    } else {
        SNAPSHOT_VERSION
    }
}

pub(crate) fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MergeSnapshotsInput {
    pub(crate) left: EventLogSnapshot,
    pub(crate) right: EventLogSnapshot,
    /// Every segment either side references. Needed to join concurrent sealed snapshots.
    #[serde(default)]
    pub(crate) segments: Option<Vec<HistorySegment>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PlanPeerDeltaInput {
    #[serde(default)]
    pub(crate) local_clock: VectorClock,
    #[serde(default)]
    pub(crate) local_compacted_clock: VectorClock,
    #[serde(default)]
    pub(crate) remote_clock: VectorClock,
    #[serde(default)]
    pub(crate) remote_compacted_clock: VectorClock,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanPeerDeltaOutput {
    pub(crate) send_snapshot: bool,
    pub(crate) send_after: VectorClock,
    pub(crate) request_snapshot: bool,
}

#[allow(dead_code)]
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

#[allow(dead_code)]
pub(crate) fn validate_raw_action_object(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|map| map.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| !kind.is_empty())
}

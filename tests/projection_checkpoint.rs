//! R55-AV18: `projection.checkpoint.v1` folds the oldest part of a local
//! queue into a new projection base.
//!
//! Every test pins the same contract: projecting the checkpoint plus the kept
//! items plus any later items equals projecting the original base plus every
//! item, for the state, for the outcome of every command the caller still
//! passes, and for the winning operation of every key those items touch.
use pomodorough_core::dispatch_json;
use serde_json::{Value, json};

#[path = "projection_checkpoint/scenarios.rs"]
mod scenarios;
#[path = "projection_checkpoint/selection.rs"]
mod selection;
#[path = "projection_checkpoint/sweep.rs"]
mod sweep;

/// 2026-03-08T06:00:00Z.
pub(crate) const WALL: i64 = 1_772_949_600_000;
pub(crate) const MINUTE: i64 = 60_000;
pub(crate) const QUEUES: [&str; 5] = [
    "commands",
    "taskOperations",
    "durationOperations",
    "autoStartOperations",
    "selectedTaskOperations",
];

pub(crate) fn call(operation: &str, input: &Value) -> Result<Value, String> {
    dispatch_json(operation, &input.to_string())
        .map(|output| serde_json::from_str(&output).unwrap())
        .map_err(|error| error.to_string())
}

pub(crate) fn task_id(title: &str) -> String {
    call("task.identity.v1", &json!({"title": title})).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

pub(crate) fn time(wall: i64) -> String {
    chrono::DateTime::from_timestamp_millis(wall)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn empty_base() -> Value {
    json!({
        "canonicalTimer": null, "history": [], "tasks": [],
        "durationsMs": {"focus": 1_500_000, "short_break": 300_000, "long_break": 900_000},
        "autoStartBreaks": false, "selectedTaskId": null
    })
}

/// Five pending queues in `projection.apply.v2` shape.
#[derive(Clone, Debug, Default)]
pub(crate) struct Queues(pub(crate) [Vec<Value>; 5]);

impl Queues {
    pub(crate) fn push(&mut self, queue: usize, item: Value) {
        self.0[queue].push(item);
    }

    pub(crate) fn len(&self) -> usize {
        self.0.iter().map(Vec::len).sum()
    }

    pub(crate) fn json(&self) -> Value {
        QUEUES
            .iter()
            .zip(&self.0)
            .map(|(name, items)| ((*name).to_owned(), json!(items)))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    pub(crate) fn then(&self, later: &Queues) -> Queues {
        let mut joined = self.clone();
        for (queue, items) in later.0.iter().enumerate() {
            joined.0[queue].extend(items.iter().cloned());
        }
        joined
    }

    /// The items a checkpoint did not fold.
    pub(crate) fn without(&self, folded: &Value) -> Queues {
        let mut kept = self.clone();
        for (queue, name) in QUEUES.iter().enumerate() {
            let ids = folded[*name].as_array().unwrap();
            kept.0[queue].retain(|item| !ids.contains(&item["id"]));
        }
        kept
    }

    pub(crate) fn command_ids(&self) -> Vec<String> {
        self.0[0]
            .iter()
            .map(|command| command["id"].as_str().unwrap().to_owned())
            .collect()
    }
}

/// One device writing queue items with a strictly increasing hybrid clock.
pub(crate) struct Device {
    pub(crate) id: &'static str,
    pub(crate) wall: i64,
    counter: i64,
    sequence: i64,
    serial: u64,
}

impl Device {
    pub(crate) fn new(id: &'static str) -> Self {
        Self {
            id,
            wall: WALL,
            counter: 0,
            sequence: 0,
            serial: 0,
        }
    }

    /// Advance the clock; zero keeps the wall time and bumps the counter.
    pub(crate) fn wait(&mut self, milliseconds: i64) -> &mut Self {
        if milliseconds == 0 {
            self.counter += 1;
        } else {
            self.wall += milliseconds;
            self.counter = 0;
        }
        self
    }

    fn clock(&mut self, prefix: &str) -> Value {
        self.serial += 1;
        json!({
            "id": format!("{prefix}-{}-{}", self.id, self.serial), "deviceId": self.id,
            "occurredAt": time(self.wall), "hlcWallMs": self.wall, "hlcCounter": self.counter
        })
    }

    pub(crate) fn command(&mut self, timer: &str, kind: &str, spec: &TimerSpec) -> Value {
        self.sequence += 1;
        let mut command = self.clock("command");
        let fields = json!({
            "deviceSequence": self.sequence, "timerId": timer, "type": kind,
            "phase": spec.phase, "plannedDurationMs": spec.planned_ms,
            "observedElapsedMs": spec.elapsed_ms
        });
        merge(&mut command, fields);
        if let Some(task) = &spec.task {
            command["taskId"] = json!(task_id(task));
        }
        command
    }

    pub(crate) fn task(&mut self, kind: &str, title: &str, new_title: &str) -> Value {
        let mut operation = self.clock("task");
        merge(
            &mut operation,
            json!({"taskId": task_id(title), "type": kind}),
        );
        let title = if kind == "upsert" { title } else { new_title };
        if !title.is_empty() && kind != "delete" {
            operation["title"] = json!(title);
        }
        operation
    }

    pub(crate) fn duration(&mut self, phase: &str, duration_ms: i64) -> Value {
        let mut operation = self.clock("duration");
        merge(
            &mut operation,
            json!({"phase": phase, "durationMs": duration_ms}),
        );
        operation
    }

    pub(crate) fn auto_start(&mut self, enabled: bool) -> Value {
        let mut operation = self.clock("auto");
        operation["enabled"] = json!(enabled);
        operation
    }

    pub(crate) fn select(&mut self, title: Option<&str>) -> Value {
        let mut operation = self.clock("select");
        operation["taskId"] = title.map_or(Value::Null, |title| json!(task_id(title)));
        operation
    }
}

fn merge(target: &mut Value, fields: Value) {
    for (key, value) in fields.as_object().unwrap() {
        target[key] = value.clone();
    }
}

/// Phase, length, task and observed elapsed time of one timer command.
#[derive(Clone)]
pub(crate) struct TimerSpec {
    pub(crate) phase: &'static str,
    pub(crate) planned_ms: i64,
    pub(crate) elapsed_ms: i64,
    pub(crate) task: Option<String>,
}

impl TimerSpec {
    pub(crate) fn focus(minutes: i64) -> Self {
        Self {
            phase: "focus",
            planned_ms: minutes * MINUTE,
            elapsed_ms: 0,
            task: None,
        }
    }

    pub(crate) fn on(mut self, title: &str) -> Self {
        self.task = Some(title.to_owned());
        self
    }
}

pub(crate) fn apply(base: &Value, pending: &Queues, now: i64) -> Value {
    let input = json!({"base": base, "pending": pending.json(), "now": time(now)});
    call("projection.apply.v2", &input).unwrap()
}

pub(crate) fn checkpoint(base: &Value, pending: &Queues, now: i64) -> Result<Value, String> {
    let input = json!({"base": base, "pending": pending.json(), "now": time(now)});
    call("projection.checkpoint.v1", &input)
}

const STATE: [&str; 6] = [
    "canonicalTimer",
    "history",
    "tasks",
    "durationsMs",
    "autoStartBreaks",
    "selectedTaskId",
];

/// Assert that `part`, projected from a checkpoint with the kept items, equals
/// `full`, projected from the original base with every item.
pub(crate) fn assert_same_projection(full: &Value, part: &Value, kept: &Queues, context: &str) {
    for field in STATE {
        assert_eq!(full[field], part[field], "{context}: {field}");
    }
    let outcomes = part["timerOutcomes"].as_object().unwrap();
    let mut expected = kept.command_ids();
    expected.sort();
    assert_eq!(
        outcomes.keys().cloned().collect::<Vec<_>>(),
        expected,
        "{context}: outcome keys"
    );
    for (command, outcome) in outcomes {
        assert_eq!(
            &full["timerOutcomes"][command], outcome,
            "{context}: {command}"
        );
    }
    let winners = &part["winningOperationIds"];
    for domain in ["tasks", "durations"] {
        for (key, winner) in winners[domain].as_object().unwrap() {
            let full_winner = &full["winningOperationIds"][domain][key];
            assert_eq!(full_winner, winner, "{context}: {domain} {key}");
        }
    }
    for domain in ["autoStart", "selectedTask"] {
        if !winners[domain].is_null() {
            let full_winner = &full["winningOperationIds"][domain];
            assert_eq!(&full_winner, &&winners[domain], "{context}: {domain}");
        }
    }
}

/// Checkpoint `pending`, then check the contract with `later` appended on
/// both sides. Returns the checkpoint output.
pub(crate) fn assert_contract(base: &Value, pending: &Queues, later: &Queues, now: i64) -> Value {
    let output = checkpoint(base, pending, now).unwrap();
    let kept = pending.without(&output["folded"]).then(later);
    let full = apply(base, &pending.then(later), now);
    let part = apply(&output["checkpoint"], &kept, now);
    assert_same_projection(&full, &part, &kept, "contract");
    output
}

pub(crate) fn folded_count(output: &Value) -> usize {
    QUEUES
        .iter()
        .map(|name| output["folded"][*name].as_array().unwrap().len())
        .sum()
}

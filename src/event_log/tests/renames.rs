//! Renames, and the edits and sessions that belong to the renamed tasks.

use serde_json::{Value, json};

use crate::dispatch_json;

use super::{BASE_MS, compact, ev, merge_snaps, reduce, task_id_for};

const MINUTE: i64 = 60_000;
const DEVICES: [&str; 3] = ["dev-a", "dev-b", "dev-c"];

/// Events in time order, `minute` after the base time, with each device's own sequence.
struct Log(Vec<Value>);

impl Log {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn at(mut self, device: &str, at_ms: i64, action: Value) -> Self {
        let own = self.0.iter().filter(|event| event["deviceId"] == device);
        let seq = own.count() as i64 + 1;
        let id = format!("e{}", self.0.len());
        self.0.push(ev(&id, device, seq, BASE_MS + at_ms, action));
        self
    }

    fn add(self, device: &str, minute: i64, action: Value) -> Self {
        self.at(device, minute * MINUTE, action)
    }

    /// The projected state, which has to be the same for every way to learn the events.
    fn view(&self) -> Value {
        let now = BASE_MS + 600 * MINUTE;
        let whole = shown(&reduce(None, &self.0, now));
        for events in arrivals(&self.0) {
            assert_eq!(shown(&reduce(None, &events, now)), whole);
            for cut in 1..=events.len() {
                let (old, late) = events.split_at(cut);
                let snapshot = compact(None, old, cut as i64, now);
                let held = self.held(&snapshot, old);
                let rest: Vec<Value> = held.chain(late.iter().cloned()).collect();
                let state = reduce(Some(&snapshot), &rest, now);
                assert_eq!(shown(&state), whole, "compacted {cut} of {events:#?}");
            }
        }
        self.assert_joins(&whole, now);
        whole
    }

    /// The events that the snapshot does not cover yet, because an earlier one is missing.
    fn held<'a>(&self, snapshot: &Value, old: &'a [Value]) -> impl Iterator<Item = Value> + 'a {
        let clock = snapshot["vectorClock"].clone();
        old.iter().filter_map(move |event| {
            let device = event["deviceId"].as_str().unwrap();
            let covered = clock[device].as_i64().unwrap_or(0);
            (event["originSeq"].as_i64().unwrap() > covered).then(|| event.clone())
        })
    }

    fn assert_joins(&self, whole: &Value, now: i64) {
        let [a, b, c] = DEVICES.map(|device| {
            let own = self.0.iter().filter(|event| event["deviceId"] == device);
            let own: Vec<Value> = own.cloned().collect();
            compact(None, &own, own.len() as i64, now)
        });
        let joins = [
            merge_snaps(&merge_snaps(&a, &b), &c),
            merge_snaps(&a, &merge_snaps(&b, &c)),
            merge_snaps(&merge_snaps(&c, &a), &b),
            merge_snaps(&merge_snaps(&c, &b), &a),
        ];
        for joined in &joins {
            assert_eq!(*joined, joins[0]);
            assert_eq!(shown(&reduce(Some(joined), &[], now)), *whole);
        }
    }
}

fn arrivals(events: &[Value]) -> Vec<Vec<Value>> {
    let Some((first, rest)) = events.split_first() else {
        return vec![Vec::new()];
    };
    let mut orders = Vec::new();
    for order in arrivals(rest) {
        for at in 0..=order.len() {
            let mut next = order.clone();
            next.insert(at, first.clone());
            orders.push(next);
        }
    }
    orders
}

/// What people see. `outcomes` tells how each event did in this one reduction.
fn shown(state: &Value) -> Value {
    json!({
        "tasks": state["tasks"],
        "completions": state["taskCompletions"],
        "plans": state["taskPlans"],
        "selected": state["selectedTaskId"],
        "history": state["history"],
        "timer": state["canonicalTimer"],
    })
}

fn upsert(title: &str) -> Value {
    json!({"type": "task.upsert", "taskId": task_id_for(title), "title": title})
}

fn rename(old: &str, new: &str) -> Value {
    json!({
        "type": "task.rename",
        "taskId": task_id_for(old),
        "newTaskId": task_id_for(new),
        "title": new,
    })
}

fn complete(title: &str, done: bool) -> Value {
    json!({"type": "task.complete", "taskId": task_id_for(title), "done": done})
}

fn plan(title: &str, rank: i64) -> Value {
    json!({
        "type": "task.plan",
        "taskId": task_id_for(title),
        "day": "2025-12-26",
        "rank": rank,
        "estimate": 2,
    })
}

fn select(title: &str) -> Value {
    json!({"type": "pref.selectedTask", "taskId": task_id_for(title)})
}

fn start(timer: &str, phase: &str, planned_ms: i64, task: Option<&str>) -> Value {
    let mut action = json!({
        "type": "timer.start",
        "timerId": timer,
        "phase": phase,
        "plannedDurationMs": planned_ms,
    });
    if let Some(title) = task {
        action["taskId"] = json!(task_id_for(title));
    }
    action
}

fn task_ids(rows: &Value) -> Vec<&str> {
    let rows = rows.as_array().unwrap().iter();
    rows.filter_map(|row| row["taskId"].as_str()).collect()
}

#[test]
fn a_completion_follows_a_rename_away_and_back() {
    let view = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-a", 1, complete("Alpha", true))
        .add("dev-b", 2, rename("Gamma", "Alpha"))
        .add("dev-b", 3, rename("Alpha", "Gamma"))
        .view();
    assert_eq!(task_ids(&view["completions"]), [task_id_for("Gamma")]);
}

#[test]
fn an_edit_follows_the_first_of_two_concurrent_renames() {
    let view = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-a", 1, plan("Alpha", 1))
        .add("dev-c", 2, rename("Alpha", "Beta"))
        .add("dev-b", 3, rename("Alpha", "Gamma"))
        .view();
    assert_eq!(task_ids(&view["plans"]), [task_id_for("Beta")]);
}

#[test]
fn an_edit_between_two_renames_follows_only_the_second() {
    let view = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-b", 1, rename("Alpha", "Beta"))
        .add("dev-a", 2, complete("Beta", true))
        .add("dev-b", 3, rename("Beta", "Alpha"))
        .view();
    assert_eq!(task_ids(&view["completions"]), [task_id_for("Alpha")]);
}

#[test]
fn the_selected_task_follows_the_renames_made_after_the_selection() {
    let view = Log::new()
        .add("dev-a", 0, upsert("Gamma"))
        .add("dev-c", 1, rename("Beta", "Gamma"))
        .add("dev-b", 2, select("Gamma"))
        .add("dev-a", 3, rename("Gamma", "Beta"))
        .view();
    assert_eq!(view["selected"], task_id_for("Beta"));
}

#[test]
fn an_offline_edit_of_a_renamed_task_reaches_the_new_name() {
    let view = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-b", 1, rename("Alpha", "Beta"))
        .add("dev-a", 2, complete("Alpha", true))
        .add("dev-c", 3, plan("Alpha", 1))
        .add("dev-c", 4, select("Alpha"))
        .view();
    let beta = task_id_for("Beta");
    assert_eq!(task_ids(&view["completions"]), [beta.as_str()]);
    assert_eq!(task_ids(&view["plans"]), [beta.as_str()]);
    assert_eq!(view["selected"], beta);
}

#[test]
fn a_task_created_again_under_the_old_name_keeps_its_own_edits() {
    let view = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-a", 1, complete("Alpha", true))
        .add("dev-b", 2, rename("Alpha", "Beta"))
        .add("dev-c", 3, upsert("Alpha"))
        .add("dev-c", 4, plan("Alpha", 7))
        .view();
    assert_eq!(task_ids(&view["completions"]), [task_id_for("Beta")]);
    assert_eq!(task_ids(&view["plans"]), [task_id_for("Alpha")]);
}

#[test]
fn sessions_stay_with_the_task_they_were_recorded_for() {
    let view = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-a", 1, start("old", "focus", 2 * MINUTE, Some("Alpha")))
        .add("dev-b", 10, rename("Alpha", "Beta"))
        .add("dev-c", 20, upsert("Alpha"))
        .add(
            "dev-c",
            21,
            start("new", "focus", 2 * MINUTE, Some("Alpha")),
        )
        .view();
    let rows = view["history"].as_array().unwrap();
    let task = |timer: &str| {
        let row = rows.iter().find(|row| row["timerId"] == timer);
        row.unwrap()["taskId"].clone()
    };
    assert_eq!(task("old"), task_id_for("Beta"));
    assert_eq!(task("new"), task_id_for("Alpha"));
}

#[test]
fn compaction_keeps_the_newest_edits_and_the_ones_a_rename_moves() {
    let now = BASE_MS + 600 * MINUTE;
    let mut log = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-a", 1, plan("Alpha", 1))
        .add("dev-b", 2, rename("Alpha", "Beta"))
        .add("dev-a", 3, upsert("Alpha"));
    for rank in 4..30 {
        log = log.add("dev-a", rank, plan("Alpha", rank));
    }
    log = log.add("dev-a", 30, upsert("Alpha"));
    let snapshot = compact(None, &log.0, log.0.len() as i64, now);
    let stored = &snapshot["plans"][task_id_for("Alpha")];
    let earlier = stored["earlier"].as_array().unwrap().iter();
    let ranks: Vec<i64> = earlier.map(|edit| edit["rank"].as_i64().unwrap()).collect();
    assert_eq!(stored["rank"], 29);
    assert_eq!(ranks, [28, 27, 1]);
    assert_eq!(snapshot["plans"].as_object().unwrap().len(), 1);

    // A rename that was made offline before the newest edit still moves the one before it.
    log = log.at("dev-c", 29 * MINUTE - 1, rename("Alpha", "Gamma"));
    let state = reduce(Some(&snapshot), &log.0[log.0.len() - 1..], now);
    assert_eq!(shown(&state), shown(&reduce(None, &log.0, now)));
    let plans = state["taskPlans"].as_array().unwrap();
    let gamma = plans
        .iter()
        .find(|row| row["taskId"] == task_id_for("Gamma"));
    assert_eq!(gamma.unwrap()["rank"], 28);
}

#[test]
fn an_edit_of_a_deleted_task_survives_a_rename_back_and_forth() {
    let delete = json!({"type": "task.delete", "taskId": task_id_for("Alpha")});
    Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-b", 1, rename("Alpha", "Beta"))
        .add("dev-b", 2, rename("Beta", "Alpha"))
        .add("dev-c", 3, delete)
        .add("dev-a", 4, plan("Alpha", 4))
        .view();
}

#[test]
fn a_join_keeps_as_few_edits_as_a_compaction() {
    let now = BASE_MS + 600 * MINUTE;
    let mut log = Log::new().add("dev-a", 0, upsert("Alpha"));
    for (minute, device) in (1..).zip(["dev-a", "dev-b", "dev-a", "dev-b", "dev-b"]) {
        log = log.add(device, minute, plan("Alpha", minute));
    }
    let own = |device: &str| -> Vec<Value> {
        let own = log.0.iter().filter(|event| event["deviceId"] == device);
        own.cloned().collect()
    };
    let [a, b] = ["dev-a", "dev-b"].map(|device| compact(None, &own(device), 3, now));
    let whole = compact(None, &log.0, 6, now);
    assert_eq!(merge_snaps(&a, &b)["plans"], whole["plans"]);
}

#[test]
fn a_snapshot_with_unordered_or_nested_earlier_edits_is_refused() {
    let log = Log::new()
        .add("dev-a", 0, upsert("Alpha"))
        .add("dev-a", 1, plan("Alpha", 1))
        .add("dev-a", 2, plan("Alpha", 2))
        .add("dev-a", 3, plan("Alpha", 3));
    let snapshot = compact(None, &log.0, 4, BASE_MS + 4 * MINUTE);
    let refused = |change: &dyn Fn(&mut Value)| {
        let mut changed = snapshot.clone();
        change(&mut changed["plans"][task_id_for("Alpha")]["earlier"]);
        let input = json!({"snapshot": changed, "events": [], "nowMs": BASE_MS});
        dispatch_json("eventLog.reduce.v1", &input.to_string()).map_err(|error| error.to_string())
    };
    assert!(refused(&|_| ()).is_ok());
    let error = refused(&|earlier| earlier.as_array_mut().unwrap().reverse()).unwrap_err();
    assert!(error.contains("invalid earlier task edits"), "{error}");
    let nested = refused(&|earlier| earlier[0]["earlier"] = json!([earlier[1].clone()]));
    assert!(nested.unwrap_err().contains("invalid earlier task edits"));
}

#[test]
fn a_reused_timer_id_ends_its_earlier_session_the_same_way_everywhere() {
    let log = Log::new()
        .at("dev-c", 122_000, start("t0", "focus", 120_000, None))
        .at(
            "dev-a",
            3_700_756,
            start("t0", "short_break", 120_000, None),
        )
        .at("dev-b", 8_132_004, start("t2", "focus", 120_000, None));
    log.view();
    let snapshot = compact(None, &log.0, 3, BASE_MS + 600 * MINUTE);
    let prior = &snapshot["sessions"]["t0"]["replacedSessions"][0];
    assert_eq!(prior["status"], "completed");
}

#[test]
fn a_reused_timer_id_names_the_first_timer_that_replaced_its_earlier_session() {
    let pause = json!({"type": "timer.pause", "timerId": "t0", "observedElapsedMs": 250_002});
    Log::new()
        .at("dev-a", 421_000, start("t0", "focus", 1_500_000, None))
        .at("dev-a", 671_002, pause)
        .at("dev-b", 819_002, start("t1", "focus", 1_500_000, None))
        .at("dev-a", 4_650_990, start("t3", "focus", 1_500_000, None))
        .at("dev-c", 9_093_004, start("t0", "focus", 1_500_000, None))
        .view();
}

#[test]
fn a_clear_of_a_reused_timer_id_is_stored_once() {
    let clear = json!({"type": "timer.clear", "timerId": "t0"});
    Log::new()
        .at("dev-a", 180_000, start("t0", "short_break", MINUTE, None))
        .at("dev-b", 466_000, start("t0", "short_break", MINUTE, None))
        .at(
            "dev-c",
            4_252_001,
            start("t0", "short_break", 2 * MINUTE, None),
        )
        .at("dev-a", 12_179_003, clear)
        .view();
}

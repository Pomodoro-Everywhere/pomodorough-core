use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Input, Profile, clock::TimerView, invalid};
use crate::{CoreError, timer::HistoryItem};

pub(super) struct Cadence {
    today: usize,
    total: usize,
    elapsed_today_ms: i64,
    day: (DateTime<Utc>, DateTime<Utc>),
}

pub(super) fn cadence(
    history: &[HistoryItem],
    day: (DateTime<Utc>, DateTime<Utc>),
) -> Result<Cadence, CoreError> {
    let mut today = 0;
    let mut total = 0;
    let mut elapsed_today_ms = 0_i64;
    for item in history
        .iter()
        .filter(|item| item.status == "completed" && item.phase == "focus")
    {
        total += 1;
        let at = item
            .completed_at
            .as_deref()
            .or(item.ended_at.as_deref())
            .ok_or_else(|| invalid("missing focus completion time"))?;
        let at = crate::timer::parse_time(at)?;
        if at >= day.0 && at < day.1 {
            today += 1;
            elapsed_today_ms = elapsed_today_ms
                .checked_add(item.counted_elapsed_ms())
                .ok_or_else(|| invalid("read model daily focus duration overflow"))?;
        }
    }
    Ok(Cadence {
        today,
        total,
        elapsed_today_ms,
        day,
    })
}

pub(super) fn render(
    input: &Input,
    workspace: &Value,
    history: &[HistoryItem],
    canonical: &TimerView,
    cadence: Cadence,
) -> Result<Value, CoreError> {
    let status = canonical.status.as_str();
    let source = natural_source(input, workspace, history)?;
    let selected_phase = natural_phase(input, source, history)?;
    let display = display(input, workspace, history, canonical, &selected_phase)?;
    let mut available = intents(input.profile, status);
    if source.is_some_and(|row| !input.lifecycle.finished(&row.timer_id, &row.phase))
        && !retained_finish(input, source.unwrap())
    {
        available.push("finish");
    }
    let selected = selected_phase.as_str();
    let skip = if selected == "focus" {
        if cadence.today % 4 == 3 {
            "long_break"
        } else {
            "short_break"
        }
    } else {
        "focus"
    };
    let next_break = if cadence.today > 0 && cadence.today % 4 == 0 {
        "long_break"
    } else {
        "short_break"
    };
    let task_counts = task_counts(workspace, history, cadence.day)?;
    Ok(
        json!({"schemaVersion": 2, "canonical": canonical, "display": display,
        "availableIntents": available,
        "cadence": {"completedFocusToday": cadence.today,
            "completedFocusTodayElapsedMs": cadence.elapsed_today_ms,
            "completedFocusTotal": cadence.total,
            "longBreakProgress": if cadence.today == 0 { 0 } else { (cadence.today - 1) % 4 + 1 },
            "nextCompletedFocusBreakPhase": next_break, "skipDestination": skip},
        "tasks": {"total": workspace["tasks"].as_array().unwrap().len(),
            "selectedTaskId": workspace["selectedTaskId"], "completedFocusTodayByTask": task_counts}}),
    )
}

fn display(
    input: &Input,
    workspace: &Value,
    history: &[HistoryItem],
    canonical: &TimerView,
    selected: &str,
) -> Result<Value, CoreError> {
    let status = canonical.status.as_str();
    let reset = matches!(status, "idle" | "completed")
        || input.profile == Profile::AppleWorkspace && matches!(status, "cancelled" | "superseded");
    let display_status = if reset && input.profile == Profile::AppleWorkspace {
        "idle"
    } else {
        status
    };
    if reset {
        let duration = next_length(workspace, history, selected)?;
        return Ok(
            json!({"phase": selected, "status": display_status, "plannedDurationMs": duration,
            "elapsedMs": 0.0, "remainingMs": duration as f64, "progress": 0.0,
            "remainingSecondsCeil": (duration + 999) / 1000}),
        );
    }
    Ok(session_display(input, canonical))
}

/// The session that is on the dial. An open-ended focus stays at zero
/// remaining and full progress after its plan while `elapsedMs` goes on.
fn session_display(input: &Input, canonical: &TimerView) -> Value {
    let status = canonical.status.as_str();
    let elapsed = if status == "cancelled"
        && matches!(
            input.profile,
            Profile::DesktopStorage | Profile::DesktopTerminal
        ) {
        0.0
    } else {
        canonical.elapsed_ms
    };
    let planned = canonical.planned_duration_ms as f64;
    let remaining = (planned - elapsed).max(0.0);
    let mut view = json!({"phase": canonical.phase, "status": status,
        "plannedDurationMs": canonical.planned_duration_ms, "elapsedMs": elapsed,
        "remainingMs": remaining, "progress": (elapsed / planned).min(1.0),
        "remainingSecondsCeil": (remaining / 1000.0).ceil() as i64});
    if canonical.open_ended {
        view["openEnded"] = json!(true);
    }
    view
}

/// What the dial offers next: a break grows with the open-ended focus before it.
fn next_length(workspace: &Value, history: &[HistoryItem], phase: &str) -> Result<i64, CoreError> {
    let durations = BTreeMap::<String, i64>::deserialize(&workspace["durationsMs"])?;
    if phase == "focus" {
        return Ok(durations[phase]);
    }
    crate::timer::break_length::next(phase, &durations, history)
}

fn natural_source<'a>(
    input: &Input,
    workspace: &Value,
    history: &'a [HistoryItem],
) -> Result<Option<&'a HistoryItem>, CoreError> {
    if input.profile != Profile::PwaStorage {
        return Ok(None);
    }
    let super::Source::Workspace(raw) = &input.source;
    if crate::timer::workspace::missing_natural_history(raw, &workspace["canonicalTimer"]) {
        return Ok(None);
    }
    let timer: Option<crate::timer::CanonicalTimer> =
        serde_json::from_value(workspace["canonicalTimer"].clone())?;
    crate::timer::workspace::natural_completion(timer.as_ref(), history)
}

fn retained_finish(input: &Input, row: &HistoryItem) -> bool {
    let super::Source::Workspace(workspace) = &input.source;
    workspace["local"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|command| command["type"] == "finish" && command["timerId"] == row.timer_id)
}

fn natural_phase(
    input: &Input,
    source: Option<&HistoryItem>,
    history: &[HistoryItem],
) -> Result<String, CoreError> {
    let Some(source) = source.filter(|row| {
        row.phase == input.selected_phase
            && !input
                .selection
                .as_ref()
                .is_some_and(|selection| selection.explicit)
            && !input.lifecycle.consumed(&row.timer_id, &row.phase)
    }) else {
        return Ok(input.selected_phase.clone());
    };
    let at = source
        .completed_at
        .as_deref()
        .or(source.ended_at.as_deref())
        .ok_or_else(|| invalid("missing focus completion time"))?;
    let at = crate::timer::parse_time(at)?;
    let mut day = None;
    for interval in &input.calendar_intervals {
        let start = crate::timer::parse_time(&interval.start)?;
        let end = crate::timer::parse_time(&interval.end)?;
        if at >= start && at < end {
            day = Some((start, end));
            break;
        }
    }
    // Compatible fallback: the platform owns civil calendar/DST and may send
    // only the observed day on overnight reopen. Core keeps UTC arithmetic
    // and must not synthesize the source day, so keep the selected phase and
    // still render the overdue timer instead of throwing.
    let Some(day) = day else {
        return Ok(input.selected_phase.clone());
    };
    crate::completion_plan::phase_after(&source.phase, history, day)
}

fn task_counts(
    workspace: &Value,
    history: &[HistoryItem],
    day: (DateTime<Utc>, DateTime<Utc>),
) -> Result<Value, CoreError> {
    let mut counts = serde_json::Map::new();
    for task in workspace["tasks"]
        .as_array()
        .ok_or_else(|| invalid("missing read model tasks"))?
    {
        let id = task["id"]
            .as_str()
            .ok_or_else(|| invalid("invalid read model task"))?;
        counts.insert(id.into(), json!({"count": 0, "elapsedMs": 0}));
    }
    for item in history
        .iter()
        .filter(|item| item.status == "completed" && item.phase == "focus")
    {
        let at = item
            .completed_at
            .as_deref()
            .ok_or_else(|| invalid("missing task completion time"))?;
        let at = crate::timer::parse_time(at)?;
        if at < day.0 || at >= day.1 {
            continue;
        }
        if let Some(count) = item.task_id.as_ref().and_then(|id| counts.get_mut(id)) {
            count["count"] = json!(count["count"].as_u64().unwrap() + 1);
            count["elapsedMs"] =
                json!(count["elapsedMs"].as_i64().unwrap() + item.counted_elapsed_ms());
        }
    }
    Ok(Value::Object(counts))
}

fn intents(profile: Profile, status: &str) -> Vec<&'static str> {
    let mut available = Vec::new();
    match status {
        "running" => available.extend(["pause", "finish", "cancel", "cancelAndClear"]),
        "paused" => available.extend(["resume", "finish", "cancel", "cancelAndClear"]),
        "superseded" if profile == Profile::AndroidCoordinator => {
            available.extend(["start", "resume"])
        }
        "idle" | "completed" | "cancelled" | "superseded" => {
            if matches!(profile, Profile::DesktopStorage | Profile::DesktopTerminal)
                && status != "idle"
            {
                available.push("restart");
            } else {
                available.push("start");
            }
            if status != "idle"
                && profile != Profile::PwaStorage
                && !(profile == Profile::AndroidCoordinator && status == "superseded")
            {
                available.push("clear");
            }
        }
        _ => {}
    }
    if !matches!(status, "running" | "paused") || profile == Profile::AppleWorkspace {
        available.push("selectPhase");
    }
    if profile == Profile::AppleWorkspace && !matches!(status, "running" | "paused") {
        available.push("skip");
    }
    available
}

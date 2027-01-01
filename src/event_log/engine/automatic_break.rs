use crate::CoreError;

use super::super::model::{Event, EventAction};
use super::super::{replay, validate};
use super::model::EngineState;

/// When a start takes effect, given the time at which it is recorded.
///
/// An automatic break follows its focus without a gap, also when the app
/// reopened long after the plan ran out. The reducer cannot derive this from
/// the finish: every device has to order the start against other timers.
pub(super) fn effective_start_ms(
    state: &EngineState,
    action: &EventAction,
    recorded_at_ms: i64,
) -> Result<i64, CoreError> {
    let EventAction::TimerStart {
        phase,
        after_timer_id: Some(focus_id),
        ..
    } = action
    else {
        return Ok(recorded_at_ms);
    };
    if phase == "focus" {
        return Ok(recorded_at_ms);
    }
    Ok(after_late_finished_plan(state, focus_id, recorded_at_ms)?
        .map_or(recorded_at_ms, |start| start.clamp(1, recorded_at_ms)))
}

/// The first moment after a focus that ran its whole plan before somebody
/// finished it.
///
/// A break never takes the time of the end itself: the event that ended the
/// focus can have that time, and random IDs would order the two.
fn after_late_finished_plan(
    state: &EngineState,
    focus_id: &str,
    now_ms: i64,
) -> Result<Option<i64>, CoreError> {
    let base = state.snapshot.clone().unwrap_or_default();
    validate::validate_snapshot(&base)?;
    let events: Vec<Event> = state
        .synced_events
        .values()
        .chain(state.pending_events.values())
        .cloned()
        .collect();
    let reduced = replay(base, events, now_ms);
    Ok(reduced.state.sessions.get(focus_id).and_then(|focus| {
        let ran_out = focus.elapsed_at_anchor_ms >= focus.elapsed_limit_ms();
        let start = focus.ended_at_ms?.saturating_add(1);
        let late = focus.explicitly_finished() && start < focus.last_version.at_ms;
        (focus.phase == "focus" && ran_out && late).then_some(start)
    }))
}

//! Clearing a finished session when the user moves on, here or on a peer.
use serde::Deserialize;

use super::{
    CanonicalTimer, CoreError, HistoryItem, Output, Selection, validate_completion_history,
    validate_optional_timer, validate_selection,
};
use crate::completion_schema::{HISTORY, INTERVAL, SELECTION, TIMER};
use crate::strict_json::shape::{Field, Shape};

/// Shape of a skip that names a timer. It can authorize a clear for every device.
pub(super) const SKIP_SHAPE: Shape = Shape::Fields(&[
    Field::optional("canonicalTimer", Shape::Nullable(&TIMER)),
    Field::optional("selection", SELECTION),
    Field::optional("history", Shape::Array(&HISTORY)),
    Field::optional("calendarIntervals", Shape::Array(&INTERVAL)),
]);
pub(super) const PEER_SHAPE: Shape = Shape::Fields(&[
    Field::optional("selection", SELECTION),
    Field::optional("beforeTimer", Shape::Nullable(&TIMER)),
    Field::optional("afterTimer", Shape::Nullable(&TIMER)),
    Field::optional("history", Shape::Array(&HISTORY)),
]);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PeerClear {
    selection: Selection,
    // An omitted timer must not read as a cleared one.
    #[serde(deserialize_with = "Option::deserialize")]
    before_timer: Option<CanonicalTimer>,
    #[serde(deserialize_with = "Option::deserialize")]
    after_timer: Option<CanonicalTimer>,
    history: Vec<HistoryItem>,
}

/// A phase change replaces a finished session, so the session must be cleared for every device.
pub(crate) fn phase_change_clears(status: &str) -> bool {
    matches!(status, "completed" | "cancelled" | "superseded")
}

// A skip from focus enters the break that a finished focus earned. A clear would end that break on
// every other device.
pub(super) fn target(timer: Option<CanonicalTimer>, source_phase: &str) -> Option<String> {
    timer
        .filter(|timer| phase_change_clears(&timer.status))
        .filter(|timer| source_phase != "focus" || !is_finished_focus(timer))
        .map(|timer| timer.id)
}

fn is_finished_focus(timer: &CanonicalTimer) -> bool {
    timer.status == "completed" && timer.phase == "focus"
}

pub(super) fn peer(input: PeerClear) -> Result<Output, CoreError> {
    validate_selection(&input.selection)?;
    validate_optional_timer(&input.before_timer)?;
    validate_optional_timer(&input.after_timer)?;
    validate_completion_history(&input.history)?;
    let cleared = cleared_focus(&input);
    let mut selection = input.selection;
    let reason = match (cleared, selection.explicit) {
        (false, _) => "noClearedCompletion",
        (true, true) => "explicitSelection",
        (true, false) => {
            selection.phase = "focus".into();
            "completionCleared"
        }
    };
    Ok(Output::selected(selection, reason))
}

// The completed row proves that the room still holds the session, so a room change is not a clear.
fn cleared_focus(input: &PeerClear) -> bool {
    let Some(before) = &input.before_timer else {
        return false;
    };
    input.after_timer.is_none()
        && is_finished_focus(before)
        && input.history.iter().any(|item| {
            item.timer_id == before.id && item.status == "completed" && item.phase == before.phase
        })
}

use super::super::compact_whole_prefix;
use super::super::model::Event;
use super::http::prune_covered;
use super::model::{EngineState, SyncResponse};

/// Each pass replays the prefix once. Two passes cover a control that sorts before its timer start.
/// Rows left after the last pass wait for the next response.
const MAX_FOLD_PASSES: usize = 8;

/// Folds confirmed events into the local snapshot up to the server's own cut.
///
/// The server already deleted these rows, so a client that keeps them only pays to replay them.
/// Following the server's cut keeps both sides on the same prefix for the fingerprint check.
pub(super) fn compact_confirmed_prefix(state: &mut EngineState, response: &SyncResponse) {
    let Some(cut) = response.compacted_seq else {
        return;
    };
    // Below the cut, `last_seq` proves that every event has arrived.
    if cut > state.last_seq {
        return;
    }
    // The server resends rows that it could not fold. The local snapshot may already cover them.
    prune_covered(state, false);
    // One pass keeps a control that sorts before its timer start. The next pass can fold it, because
    // that start is then part of the snapshot.
    for _ in 0..MAX_FOLD_PASSES {
        if !fold_prefix(state, cut) {
            return;
        }
    }
}

fn fold_prefix(state: &mut EngineState, cut: i64) -> bool {
    let prefix: Vec<Event> = state
        .synced_events
        .values()
        .filter(|event| event.seq.is_some_and(|seq| seq <= cut))
        .cloned()
        .collect();
    if prefix.is_empty() {
        return false;
    }
    let base = state.snapshot.clone().unwrap_or_default();
    // Compaction only saves space. A checkpoint over the size budget must not fail the sync page:
    // the complete log stays usable.
    let Ok(output) = compact_whole_prefix(&base, prefix, cut) else {
        return false;
    };
    if output.snapshot.vector_clock == base.vector_clock {
        return false;
    }
    state.snapshot = Some(output.snapshot);
    prune_covered(state, false);
    true
}

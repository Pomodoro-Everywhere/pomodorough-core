use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::{CoreError, check_input_len};

use super::super::model::{Event, EventLogSnapshot, MAX_SAFE_INTEGER};
use super::super::{merge_snapshots_checked, projection_fingerprint, validate};
use super::automatic_break::effective_start_ms;
use super::confirmed_compaction::compact_confirmed_prefix;
use super::model::{
    ApplySyncOutcome, ApplySyncResponseInput, ApplySyncResponseOutput, BuildSyncRequestInput,
    BuildSyncRequestOutput, DEFAULT_PULL_LIMIT, DismissRejectedInput, DismissRejectedOutput,
    EngineState, FingerprintMismatch, MAX_CLOCK_SKEW_RETRIES, MAX_PUSH_BATCH, MAX_REJECTED_ARCHIVE,
    RecordActionInput, RecordActionOutput, RejectedEdit, RestoreRejectedInput,
    RestoreRejectedOutput, RotateDeviceIdInput, RotateDeviceIdOutput, SyncAck, SyncRequest,
    SyncResponse,
};

pub(crate) fn record_action_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: RecordActionInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    let recorded_at_ms = input.now_ms.max(input.state.max_at_ms + 1).max(1);
    let at_ms = effective_start_ms(&input.state, &input.action, recorded_at_ms)?;
    let event = Event {
        id: input.event_id,
        device_id: input.state.device_id.clone(),
        origin_seq: input.state.next_origin_seq,
        at_ms,
        seq: None,
        action: input.action,
    };
    validate::validate_event(&event)?;
    input.state.next_origin_seq += 1;
    input.state.max_at_ms = input.state.max_at_ms.max(at_ms);
    input
        .state
        .pending_events
        .insert(event.id.clone(), event.clone());
    Ok(serde_json::to_string(&RecordActionOutput {
        state: input.state,
        event,
    })?)
}

pub(crate) fn build_sync_request_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: BuildSyncRequestInput = serde_json::from_str(raw)?;
    let mut push: Vec<Event> = input.state.pending_events.values().cloned().collect();
    push.sort_by_key(|ev| ev.origin_seq);
    push.truncate(MAX_PUSH_BATCH);
    let request = SyncRequest {
        device_id: input.state.device_id,
        after_seq: input.state.last_seq,
        expected_log_epoch: input.state.log_epoch,
        limit: input.limit.unwrap_or(DEFAULT_PULL_LIMIT).clamp(1, 2000),
        push,
        cutover_revision: input.cutover_revision,
        include_fingerprint: input.include_fingerprint,
    };
    Ok(serde_json::to_string(&BuildSyncRequestOutput { request })?)
}

pub(crate) fn apply_sync_response_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: ApplySyncResponseInput = serde_json::from_str(raw)?;
    validate_response_inputs(&input.state, &input.response)?;
    let (state, outcome) = apply_sync_response(input.state, input.response)?;
    Ok(serde_json::to_string(&ApplySyncResponseOutput {
        state,
        outcome,
    })?)
}

fn validate_response_inputs(state: &EngineState, response: &SyncResponse) -> Result<(), CoreError> {
    validate::validate_timestamp_ms(response.server_time_ms, "serverTimeMs")?;
    if response
        .compacted_seq
        .is_some_and(|cut| !(0..=MAX_SAFE_INTEGER).contains(&cut))
    {
        return Err(CoreError::InvalidInput("invalid compactedSeq".into()));
    }
    if let Some(snap) = &state.snapshot {
        validate::validate_snapshot(snap)?;
    }
    if let Some(snap) = &response.snapshot {
        validate::validate_snapshot(snap)?;
    }
    for ev in &response.events {
        validate::validate_event(ev)?;
    }
    Ok(())
}

fn apply_sync_response(
    mut state: EngineState,
    response: SyncResponse,
) -> Result<(EngineState, ApplySyncOutcome), CoreError> {
    let prev_epoch = state.log_epoch;
    let replaced = response.reset && response.log_epoch != state.log_epoch;
    let displaced = if replaced {
        replace_epoch(&mut state, &response.acks, response.server_time_ms)
    } else {
        Vec::new()
    };
    apply_snapshot_and_cursor(&mut state, &response, replaced)?;
    apply_incoming_events(&mut state, &response.events);
    let (mut rejected, skewed_ids) = apply_acks(&mut state, &response, prev_epoch)?;
    merge_displaced_rejections(
        &mut rejected,
        &displaced,
        response.server_time_ms,
        prev_epoch,
    );
    let restamped_count = restamp_skewed_events(&mut state, &skewed_ids, response.server_time_ms);
    if response.snapshot.is_some() {
        let covered_unacked = archive_covered_unacked_pending(
            &mut state,
            &skewed_ids,
            response.server_time_ms,
            prev_epoch,
        );
        rejected.extend(covered_unacked);
    }
    advance_origin_seq(&mut state, response.origin_head);
    append_rejected_archive(&mut state, &rejected);
    compact_confirmed_prefix(&mut state, &response);
    let fingerprint_mismatch = check_fingerprint(&state, &response)?;
    let outcome = ApplySyncOutcome {
        rejected,
        displaced,
        restamped_count,
        retry_suggested: restamped_count > 0,
        has_more: response.has_more,
        head_seq: response.head_seq.max(state.last_seq),
        fingerprint_mismatch,
    };
    Ok((state, outcome))
}

fn replace_epoch(state: &mut EngineState, acks: &[SyncAck], now_ms: i64) -> Vec<Event> {
    let accepted: BTreeSet<&str> = acks
        .iter()
        .filter(|ack| ack.status == "accepted")
        .map(|ack| ack.id.as_str())
        .collect();
    let mut displaced: Vec<Event> = state
        .pending_events
        .values()
        .filter(|ev| !accepted.contains(ev.id.as_str()))
        .cloned()
        .collect();
    displaced.sort_by_key(|ev| ev.origin_seq);
    for ev in &displaced {
        state.pending_events.remove(&ev.id);
        state.restamp_attempts.remove(&ev.id);
    }
    state.peer_cursors.clear();
    let _ = now_ms;
    displaced
}

fn apply_snapshot_and_cursor(
    state: &mut EngineState,
    response: &SyncResponse,
    replaced: bool,
) -> Result<(), CoreError> {
    if response.reset {
        if replaced || !response.has_more {
            state.next_origin_seq = response.origin_head.unwrap_or(0) + 1;
        }
        state.snapshot = response.snapshot.clone();
        state.synced_events.clear();
        state.log_epoch = response.log_epoch;
        state.last_seq = response.base_seq;
        prune_covered(state, false);
    } else if let Some(incoming) = &response.snapshot {
        state.snapshot = Some(match state.snapshot.take() {
            Some(existing) => merge_snapshots_checked(existing, incoming.clone())?,
            None => incoming.clone(),
        });
        state.log_epoch = response.log_epoch;
        state.last_seq = state.last_seq.max(response.base_seq);
        prune_covered(state, false);
    } else if response.log_epoch >= 1 {
        state.log_epoch = response.log_epoch;
    }
    if let Some(snap) = &state.snapshot {
        state.max_at_ms = state.max_at_ms.max(snap.compacted_at_ms);
    }
    Ok(())
}

fn apply_incoming_events(state: &mut EngineState, events: &[Event]) {
    for ev in events {
        state.synced_events.insert(ev.id.clone(), ev.clone());
        if state
            .pending_events
            .get(&ev.id)
            .is_some_and(|p| p.device_id == ev.device_id && p.origin_seq == ev.origin_seq)
        {
            state.pending_events.remove(&ev.id);
            state.restamp_attempts.remove(&ev.id);
        }
        if let Some(seq) = ev.seq {
            state.last_seq = state.last_seq.max(seq);
        }
        state.max_at_ms = state.max_at_ms.max(ev.at_ms);
    }
}

fn apply_acks(
    state: &mut EngineState,
    response: &SyncResponse,
    prev_epoch: i64,
) -> Result<(Vec<RejectedEdit>, Vec<String>), CoreError> {
    let empty_reset = response.reset && !response.has_more && response.head_seq == 0;
    let compacted = snapshot_clock(&state.snapshot);
    let mut rejected = Vec::new();
    let mut skewed_ids = Vec::new();
    for ack in &response.acks {
        match ack.status.as_str() {
            "accepted" | "duplicate" => {
                retain_acknowledged_pending(state, ack, &compacted, empty_reset);
            }
            "unverified_compacted" => {
                let ev = state.pending_events.remove(&ack.id);
                state.restamp_attempts.remove(&ack.id);
                remove_unconfirmed_synced_copy(state, &ack.id);
                rejected.push(make_rejected(
                    ack,
                    ev,
                    response.server_time_ms,
                    prev_epoch,
                    Some("compacted_unverified"),
                ));
            }
            "rejected" => {
                handle_rejected_ack(
                    state,
                    ack,
                    response.server_time_ms,
                    prev_epoch,
                    &mut rejected,
                    &mut skewed_ids,
                );
            }
            other => {
                return Err(CoreError::InvalidInput(format!(
                    "unknown sync ack status: {other}"
                )));
            }
        }
    }
    Ok((rejected, skewed_ids))
}

fn retain_acknowledged_pending(
    state: &mut EngineState,
    ack: &SyncAck,
    compacted: &BTreeMap<String, i64>,
    empty_reset: bool,
) {
    if empty_reset && ack.status == "accepted" {
        state.pending_events.remove(&ack.id);
        state.restamp_attempts.remove(&ack.id);
        return;
    }
    let mut covered = false;
    if let Some(pending) = state.pending_events.get(&ack.id) {
        let floor = compacted.get(&pending.device_id).copied().unwrap_or(0);
        covered = pending.origin_seq <= floor;
        if !covered && !state.synced_events.contains_key(&ack.id) {
            state.synced_events.insert(ack.id.clone(), pending.clone());
        }
    }
    if covered {
        state.pending_events.remove(&ack.id);
        state.restamp_attempts.remove(&ack.id);
    }
}

fn archive_covered_unacked_pending(
    state: &mut EngineState,
    keep_ids: &[String],
    server_time_ms: i64,
    log_epoch: i64,
) -> Vec<RejectedEdit> {
    let keep_set: BTreeSet<&str> = keep_ids.iter().map(String::as_str).collect();
    let compacted = snapshot_clock(&state.snapshot);
    let mut covered_ids: Vec<(i64, String)> = state
        .pending_events
        .iter()
        .filter(|(id, ev)| {
            !keep_set.contains(id.as_str())
                && ev.origin_seq <= compacted.get(&ev.device_id).copied().unwrap_or(0)
        })
        .map(|(id, ev)| (ev.origin_seq, id.clone()))
        .collect();
    covered_ids.sort();
    let mut archived = Vec::with_capacity(covered_ids.len());
    for (_, id) in covered_ids {
        state.restamp_attempts.remove(&id);
        if let Some(ev) = state.pending_events.remove(&id) {
            archived.push(RejectedEdit {
                id,
                status: "unverified_compacted".into(),
                code: Some("compacted_unverified".into()),
                reason: Some("covered by server snapshot without acknowledgement".into()),
                event: Some(ev),
                rejected_at_ms: server_time_ms,
                log_epoch,
            });
        }
    }
    archived
}

fn handle_rejected_ack(
    state: &mut EngineState,
    ack: &SyncAck,
    server_time_ms: i64,
    log_epoch: i64,
    rejected: &mut Vec<RejectedEdit>,
    skewed_ids: &mut Vec<String>,
) {
    let attempts = state.restamp_attempts.get(&ack.id).copied().unwrap_or(0);
    if is_clock_skew_ack(ack)
        && attempts < MAX_CLOCK_SKEW_RETRIES
        && state.pending_events.contains_key(&ack.id)
    {
        skewed_ids.push(ack.id.clone());
        return;
    }
    let ev = state.pending_events.remove(&ack.id);
    state.restamp_attempts.remove(&ack.id);
    remove_unconfirmed_synced_copy(state, &ack.id);
    rejected.push(make_rejected(ack, ev, server_time_ms, log_epoch, None));
}

fn remove_unconfirmed_synced_copy(state: &mut EngineState, event_id: &str) {
    if state
        .synced_events
        .get(event_id)
        .is_some_and(|ev| ev.seq.is_none())
    {
        state.synced_events.remove(event_id);
    }
}

fn is_clock_skew_ack(ack: &SyncAck) -> bool {
    ack.code.as_deref() == Some("clock_skew")
        || ack.reason.as_deref() == Some("event timestamp outside allowed bounds")
}

fn restamp_skewed_events(
    state: &mut EngineState,
    skewed_ids: &[String],
    server_time_ms: i64,
) -> usize {
    if skewed_ids.is_empty() {
        return 0;
    }
    let skewed_set: BTreeSet<&str> = skewed_ids.iter().map(String::as_str).collect();
    let confirmed_max = max_confirmed_at_ms(state, server_time_ms);
    let mut cursor = server_time_ms.max(confirmed_max + 1).max(1);
    let mut to_restamp: BTreeSet<(i64, String)> = BTreeSet::new();
    for (id, ev) in &state.pending_events {
        if skewed_set.contains(id.as_str()) || ev.at_ms > server_time_ms + 60_000 {
            to_restamp.insert((ev.origin_seq, id.clone()));
        }
    }
    let mut non_restamped_max = confirmed_max;
    for (id, ev) in &state.pending_events {
        if !to_restamp.iter().any(|(_, rid)| rid == id) {
            non_restamped_max = non_restamped_max.max(ev.at_ms);
        }
    }
    for (_, id) in to_restamp {
        if let Some(ev) = state.pending_events.get_mut(&id) {
            ev.at_ms = cursor;
            cursor += 1;
            if skewed_set.contains(id.as_str()) {
                *state.restamp_attempts.entry(id).or_insert(0) += 1;
            }
        }
    }
    state.max_at_ms = (cursor - 1).max(non_restamped_max);
    skewed_set.len()
}

fn max_confirmed_at_ms(state: &EngineState, server_time_ms: i64) -> i64 {
    // Allow confirmed events inside the server's 5-minute skew window (capped at +4m for headroom)
    // so restamped edits preserve causal ordering without crossing the admission ceiling.
    let admission_floor_cap = server_time_ms.saturating_add(240_000);
    let mut max_ms = state
        .snapshot
        .as_ref()
        .map_or(0, |snap| snap.compacted_at_ms.min(admission_floor_cap));
    for ev in state.synced_events.values() {
        if ev.seq.is_some() {
            max_ms = max_ms.max(ev.at_ms.min(admission_floor_cap));
        }
    }
    max_ms
}

fn merge_displaced_rejections(
    rejected: &mut Vec<RejectedEdit>,
    displaced: &[Event],
    server_time_ms: i64,
    prev_epoch: i64,
) {
    let mut by_id: BTreeMap<String, usize> = rejected
        .iter()
        .enumerate()
        .map(|(idx, item)| (item.id.clone(), idx))
        .collect();
    for ev in displaced {
        if let Some(&idx) = by_id.get(&ev.id) {
            if rejected[idx].event.is_none() {
                rejected[idx].event = Some(ev.clone());
            }
            continue;
        }
        by_id.insert(ev.id.clone(), rejected.len());
        rejected.push(RejectedEdit {
            id: ev.id.clone(),
            status: "rejected".into(),
            code: Some("epoch_mismatch".into()),
            reason: Some("log epoch mismatch".into()),
            event: Some(ev.clone()),
            rejected_at_ms: server_time_ms,
            log_epoch: prev_epoch,
        });
    }
}

fn append_rejected_archive(state: &mut EngineState, newly_rejected: &[RejectedEdit]) {
    if newly_rejected.is_empty() {
        return;
    }
    let existing: BTreeSet<String> = state
        .rejected_events
        .iter()
        .map(|item| item.id.clone())
        .collect();
    for item in newly_rejected {
        if !existing.contains(&item.id) {
            state.rejected_events.push(item.clone());
        }
    }
    if state.rejected_events.len() > MAX_REJECTED_ARCHIVE {
        let drop_count = state.rejected_events.len() - MAX_REJECTED_ARCHIVE;
        state.rejected_events.drain(..drop_count);
    }
}

fn check_fingerprint(
    state: &EngineState,
    response: &SyncResponse,
) -> Result<Option<FingerprintMismatch>, CoreError> {
    let Some(expected) = response.fingerprint.as_deref() else {
        return Ok(None);
    };
    if response.has_more || state.synced_events.values().any(|ev| ev.seq.is_none()) {
        return Ok(None);
    }
    if !state.peer_cursors.is_empty() && !response.reset {
        return Ok(None);
    }
    let base = state.snapshot.clone().unwrap_or_default();
    let confirmed: Vec<Event> = state.synced_events.values().cloned().collect();
    // The server only fingerprints a log without gaps, so a gap here means a lost event.
    let actual = projection_fingerprint(&base, &confirmed)?;
    let same_version =
        expected.split_once(':').map(|(v, _)| v) == actual.split_once(':').map(|(v, _)| v);
    if same_version && actual != expected {
        return Ok(Some(FingerprintMismatch {
            expected: expected.to_owned(),
            actual,
            log_epoch: state.log_epoch,
            head_seq: response.head_seq.max(state.last_seq),
        }));
    }
    Ok(None)
}

pub(crate) fn restore_rejected_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: RestoreRejectedInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    let idx = input
        .state
        .rejected_events
        .iter()
        .position(|item| item.id == input.event_id)
        .ok_or_else(|| CoreError::InvalidInput("rejected event not found".into()))?;
    let archived = input.state.rejected_events.remove(idx);
    let original = archived
        .event
        .ok_or_else(|| CoreError::InvalidInput("rejected edit has no stored payload".into()))?;
    let at_ms = input.now_ms.max(input.state.max_at_ms + 1).max(1);
    let restored = Event {
        id: input.new_event_id,
        device_id: input.state.device_id.clone(),
        origin_seq: input.state.next_origin_seq,
        at_ms,
        seq: None,
        action: original.action,
    };
    validate::validate_event(&restored)?;
    input.state.next_origin_seq += 1;
    input.state.max_at_ms = input.state.max_at_ms.max(at_ms);
    input
        .state
        .pending_events
        .insert(restored.id.clone(), restored.clone());
    Ok(serde_json::to_string(&RestoreRejectedOutput {
        state: input.state,
        restored_event: restored,
    })?)
}

pub(crate) fn dismiss_rejected_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: DismissRejectedInput = serde_json::from_str(raw)?;
    let before = input.state.rejected_events.len();
    input
        .state
        .rejected_events
        .retain(|item| item.id != input.event_id);
    Ok(serde_json::to_string(&DismissRejectedOutput {
        dismissed: input.state.rejected_events.len() < before,
        state: input.state,
    })?)
}

pub(crate) fn rotate_device_id_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: RotateDeviceIdInput = serde_json::from_str(raw)?;
    if input.new_device_id.is_empty()
        || input.new_device_id.len() > 128
        || input.new_device_id.trim() != input.new_device_id
    {
        return Err(CoreError::InvalidInput("invalid newDeviceId".into()));
    }
    if input.new_device_id == input.state.device_id {
        return Ok(serde_json::to_string(&RotateDeviceIdOutput {
            state: input.state,
            rebased_count: 0,
        })?);
    }
    input.state.device_id = input.new_device_id.clone();
    let mut pending: Vec<Event> = input.state.pending_events.values().cloned().collect();
    pending.sort_by_key(|ev| ev.origin_seq);
    input.state.pending_events.clear();
    input.state.restamp_attempts.clear();
    let mut next_seq = max_own_synced_seq(&input.state) + 1;
    for mut ev in pending {
        if input
            .state
            .synced_events
            .get(&ev.id)
            .is_some_and(|existing| existing.seq.is_none())
        {
            input.state.synced_events.remove(&ev.id);
        }
        ev.id = rebased_event_id(&ev.id, &input.new_device_id);
        ev.device_id = input.new_device_id.clone();
        ev.origin_seq = next_seq;
        next_seq += 1;
        input.state.pending_events.insert(ev.id.clone(), ev);
    }
    let rebased_count = input.state.pending_events.len();
    input.state.next_origin_seq = next_seq;
    Ok(serde_json::to_string(&RotateDeviceIdOutput {
        state: input.state,
        rebased_count,
    })?)
}

fn rebased_event_id(old_id: &str, new_device_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"pomodorough-rebase-v1\0");
    hasher.update(old_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(new_device_id.as_bytes());
    let digest = hasher.finalize();
    format!(
        "rot-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0],
        digest[1],
        digest[2],
        digest[3],
        digest[4],
        digest[5],
        digest[6],
        digest[7],
        digest[8],
        digest[9],
        digest[10],
        digest[11],
        digest[12],
        digest[13],
        digest[14],
        digest[15],
    )
}

pub(super) fn advance_origin_seq(state: &mut EngineState, origin_head: Option<i64>) {
    let mut max_own = max_own_synced_seq(state);
    for ev in state.pending_events.values() {
        if ev.device_id == state.device_id {
            max_own = max_own.max(ev.origin_seq);
        }
    }
    let head_floor = origin_head.map_or(0, |h| h + 1);
    state.next_origin_seq = state.next_origin_seq.max(head_floor).max(max_own + 1);
}

fn max_own_synced_seq(state: &EngineState) -> i64 {
    let mut max_own = snapshot_clock(&state.snapshot)
        .get(&state.device_id)
        .copied()
        .unwrap_or(0);
    for ev in state.synced_events.values() {
        if ev.device_id == state.device_id {
            max_own = max_own.max(ev.origin_seq);
        }
    }
    max_own
}

pub(super) fn prune_covered(state: &mut EngineState, server_confirmed: bool) {
    let compacted = snapshot_clock(&state.snapshot);
    state
        .synced_events
        .retain(|_, ev| ev.origin_seq > compacted.get(&ev.device_id).copied().unwrap_or(0));
    if server_confirmed {
        state.pending_events.retain(|_, ev| {
            let keep = ev.origin_seq > compacted.get(&ev.device_id).copied().unwrap_or(0);
            if !keep {
                state.restamp_attempts.remove(&ev.id);
            }
            keep
        });
    }
}

pub(super) fn snapshot_clock(snapshot: &Option<EventLogSnapshot>) -> BTreeMap<String, i64> {
    snapshot
        .as_ref()
        .map(|snap| snap.vector_clock.clone())
        .unwrap_or_default()
}

fn make_rejected(
    ack: &SyncAck,
    event: Option<Event>,
    server_time_ms: i64,
    log_epoch: i64,
    fallback_code: Option<&str>,
) -> RejectedEdit {
    RejectedEdit {
        id: ack.id.clone(),
        status: ack.status.clone(),
        code: ack
            .code
            .clone()
            .or_else(|| fallback_code.map(str::to_owned)),
        reason: ack.reason.clone(),
        event,
        rejected_at_ms: server_time_ms,
        log_epoch,
    }
}

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::model::{Event, EventAction, EventLogSnapshot, VectorClock};

pub(crate) const DEFAULT_PULL_LIMIT: usize = 500;
pub(crate) const MAX_PUSH_BATCH: usize = 500;
pub(crate) const MAX_CLOCK_SKEW_RETRIES: u32 = 3;
pub(crate) const MAX_REJECTED_ARCHIVE: usize = 500;
pub(crate) const DEFAULT_COMPACT_TRIGGER: usize = 1000;
pub(crate) const DEFAULT_MIN_TAIL: usize = 200;
pub(crate) const DEFAULT_MAX_UNCOMPACTED: usize = 5000;
pub(crate) const DEFAULT_ACTIVE_WINDOW_MS: i64 = 30 * 24 * 60 * 60 * 1000;

fn default_log_epoch() -> i64 {
    1
}

fn default_next_origin_seq() -> i64 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PeerCursor {
    #[serde(default)]
    pub(crate) vector_clock: VectorClock,
    pub(crate) last_seen_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RejectedEdit {
    pub(crate) id: String,
    pub(crate) status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) event: Option<Event>,
    #[serde(default)]
    pub(crate) rejected_at_ms: i64,
    #[serde(default = "default_log_epoch")]
    pub(crate) log_epoch: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngineState {
    pub(crate) device_id: String,
    #[serde(default = "default_log_epoch")]
    pub(crate) log_epoch: i64,
    #[serde(default)]
    pub(crate) last_seq: i64,
    #[serde(default = "default_next_origin_seq")]
    pub(crate) next_origin_seq: i64,
    #[serde(default)]
    pub(crate) max_at_ms: i64,
    #[serde(default)]
    pub(crate) snapshot: Option<EventLogSnapshot>,
    #[serde(default)]
    pub(crate) synced_events: BTreeMap<String, Event>,
    #[serde(default)]
    pub(crate) pending_events: BTreeMap<String, Event>,
    #[serde(default)]
    pub(crate) rejected_events: Vec<RejectedEdit>,
    #[serde(default)]
    pub(crate) peer_cursors: BTreeMap<String, PeerCursor>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) restamp_attempts: BTreeMap<String, u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncAck {
    pub(crate) id: String,
    pub(crate) status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) code: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncRequest {
    pub(crate) device_id: String,
    pub(crate) after_seq: i64,
    pub(crate) expected_log_epoch: i64,
    pub(crate) limit: usize,
    pub(crate) push: Vec<Event>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cutover_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "super::super::model::is_false")]
    pub(crate) include_fingerprint: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncResponse {
    pub(crate) server_time_ms: i64,
    #[serde(default = "default_log_epoch")]
    pub(crate) log_epoch: i64,
    #[serde(default)]
    pub(crate) reset: bool,
    #[serde(default)]
    pub(crate) head_seq: i64,
    #[serde(default)]
    pub(crate) base_seq: i64,
    // Servers before this field omit it, and the client then keeps its full log.
    #[serde(default)]
    pub(crate) compacted_seq: Option<i64>,
    #[serde(default)]
    pub(crate) has_more: bool,
    #[serde(default)]
    pub(crate) origin_head: Option<i64>,
    #[serde(default)]
    pub(crate) snapshot: Option<EventLogSnapshot>,
    #[serde(default)]
    pub(crate) acks: Vec<SyncAck>,
    #[serde(default)]
    pub(crate) events: Vec<Event>,
    #[serde(default)]
    pub(crate) fingerprint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FingerprintMismatch {
    pub(crate) expected: String,
    pub(crate) actual: String,
    pub(crate) log_epoch: i64,
    pub(crate) head_seq: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplySyncOutcome {
    pub(crate) rejected: Vec<RejectedEdit>,
    pub(crate) displaced: Vec<Event>,
    pub(crate) restamped_count: usize,
    pub(crate) retry_suggested: bool,
    pub(crate) has_more: bool,
    pub(crate) head_seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fingerprint_mismatch: Option<FingerprintMismatch>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IrohHello {
    #[serde(rename = "type")]
    pub(crate) msg_type: String,
    pub(crate) room_id: String,
    pub(crate) device_id: String,
    #[serde(default)]
    pub(crate) vector_clock: VectorClock,
    #[serde(default)]
    pub(crate) compacted_clock: VectorClock,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) key_epoch: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IrohDelta {
    #[serde(rename = "type")]
    pub(crate) msg_type: String,
    pub(crate) room_id: String,
    pub(crate) device_id: String,
    #[serde(default)]
    pub(crate) snapshot: Option<EventLogSnapshot>,
    #[serde(default)]
    pub(crate) events: Vec<Event>,
    #[serde(default)]
    pub(crate) vector_clock: VectorClock,
    #[serde(default)]
    pub(crate) compacted_clock: VectorClock,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) key_epoch: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngineCompactionPolicy {
    pub(crate) trigger_row_count: Option<usize>,
    pub(crate) min_tail_events: Option<usize>,
    pub(crate) max_uncompacted_rows: Option<usize>,
    pub(crate) active_window_ms: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecordActionInput {
    pub(crate) state: EngineState,
    pub(crate) action: EventAction,
    pub(crate) now_ms: i64,
    pub(crate) event_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordActionOutput {
    pub(crate) state: EngineState,
    pub(crate) event: Event,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BuildSyncRequestInput {
    pub(crate) state: EngineState,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) cutover_revision: Option<i64>,
    #[serde(default)]
    pub(crate) include_fingerprint: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BuildSyncRequestOutput {
    pub(crate) request: SyncRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ApplySyncResponseInput {
    pub(crate) state: EngineState,
    pub(crate) response: SyncResponse,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplySyncResponseOutput {
    pub(crate) state: EngineState,
    pub(crate) outcome: ApplySyncOutcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RestoreRejectedInput {
    pub(crate) state: EngineState,
    pub(crate) event_id: String,
    pub(crate) new_event_id: String,
    pub(crate) now_ms: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoreRejectedOutput {
    pub(crate) state: EngineState,
    pub(crate) restored_event: Event,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DismissRejectedInput {
    pub(crate) state: EngineState,
    pub(crate) event_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DismissRejectedOutput {
    pub(crate) state: EngineState,
    pub(crate) dismissed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RotateDeviceIdInput {
    pub(crate) state: EngineState,
    pub(crate) new_device_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RotateDeviceIdOutput {
    pub(crate) state: EngineState,
    pub(crate) rebased_count: usize,
}

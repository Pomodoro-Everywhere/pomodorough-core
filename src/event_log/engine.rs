use crate::CoreError;

mod automatic_break;
mod confirmed_compaction;
mod http;
mod model;
mod peer;

pub(crate) fn dispatch_engine_operation(
    operation: &str,
    input: &str,
) -> Option<Result<String, CoreError>> {
    match operation {
        "eventLog.engine.recordAction.v1" => Some(http::record_action_v1_json(input)),
        "eventLog.engine.buildSyncRequest.v1" => Some(http::build_sync_request_v1_json(input)),
        "eventLog.engine.applySyncResponse.v1" => Some(http::apply_sync_response_v1_json(input)),
        "eventLog.engine.restoreRejected.v1" => Some(http::restore_rejected_v1_json(input)),
        "eventLog.engine.dismissRejected.v1" => Some(http::dismiss_rejected_v1_json(input)),
        "eventLog.engine.rotateDeviceId.v1" => Some(http::rotate_device_id_v1_json(input)),
        "eventLog.engine.vectorClock.v1" => Some(peer::vector_clock_v1_json(input)),
        "eventLog.engine.buildIrohHello.v1" => Some(peer::build_iroh_hello_v1_json(input)),
        "eventLog.engine.buildIrohDelta.v1" => Some(peer::build_iroh_delta_v1_json(input)),
        "eventLog.engine.applyIrohDelta.v1" => Some(peer::apply_iroh_delta_v1_json(input)),
        "eventLog.engine.maybeCompact.v1" => Some(peer::maybe_compact_v1_json(input)),
        _ => None,
    }
}

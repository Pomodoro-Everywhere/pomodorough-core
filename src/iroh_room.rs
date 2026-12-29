use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{CoreError, check_input_len};

const MAX_ROOM_PEERS: usize = 64;
const MAX_ID_LEN: usize = 128;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RoomMembershipState {
    pub(crate) room_id: String,
    pub(crate) key_epoch: u64,
    #[serde(default)]
    pub(crate) active_peer_ids: BTreeSet<String>,
    #[serde(default)]
    pub(crate) revoked_peer_ids: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RoomKeyRotation {
    #[serde(rename = "type")]
    pub(crate) msg_type: String,
    pub(crate) room_id: String,
    pub(crate) from_key_epoch: u64,
    pub(crate) to_key_epoch: u64,
    pub(crate) new_room_secret: String,
    pub(crate) revoked_peer_ids: Vec<String>,
    pub(crate) rotated_by_device_id: String,
    pub(crate) rotated_at_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlanRotationInput {
    state: RoomMembershipState,
    remove_peer_id: String,
    new_room_secret: String,
    rotated_by_device_id: String,
    rotated_at_ms: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanRotationOutput {
    state: RoomMembershipState,
    retained_peer_ids: Vec<String>,
    rotation: RoomKeyRotation,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApplyRotationInput {
    state: RoomMembershipState,
    local_peer_id: String,
    rotation: RoomKeyRotation,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApplyRotationOutput {
    state: RoomMembershipState,
    new_room_secret: String,
    local_revoked: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AuthorizePeerInput {
    state: RoomMembershipState,
    peer_id: String,
    peer_key_epoch: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizePeerOutput {
    authorized: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

pub(crate) fn dispatch_iroh_operation(
    operation: &str,
    input: &str,
) -> Option<Result<String, CoreError>> {
    match operation {
        "iroh.planRotation.v1" => Some(plan_rotation_v1_json(input)),
        "iroh.applyRotation.v1" => Some(apply_rotation_v1_json(input)),
        "iroh.authorizePeer.v1" => Some(authorize_peer_v1_json(input)),
        _ => None,
    }
}

fn plan_rotation_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: PlanRotationInput = serde_json::from_str(raw)?;
    validate_room_state(&input.state)?;
    validate_id(&input.remove_peer_id, "removePeerId")?;
    validate_id(&input.rotated_by_device_id, "rotatedByDeviceId")?;
    if input
        .state
        .revoked_peer_ids
        .contains(&input.rotated_by_device_id)
    {
        return Err(CoreError::InvalidInput(
            "revoked member cannot rotate room key".into(),
        ));
    }
    validate_secret(&input.new_room_secret)?;
    if !(1..=MAX_SAFE_INTEGER).contains(&input.rotated_at_ms) {
        return Err(CoreError::InvalidInput("invalid rotatedAtMs".into()));
    }
    let next_epoch = input
        .state
        .key_epoch
        .checked_add(1)
        .filter(|&e| e <= MAX_SAFE_INTEGER as u64)
        .ok_or_else(|| CoreError::InvalidInput("keyEpoch overflow".into()))?;
    input.state.active_peer_ids.remove(&input.remove_peer_id);
    input.state.revoked_peer_ids.insert(input.remove_peer_id);
    let from_epoch = input.state.key_epoch;
    input.state.key_epoch = next_epoch;
    let retained_peer_ids: Vec<String> = input.state.active_peer_ids.iter().cloned().collect();
    let rotation = RoomKeyRotation {
        msg_type: "room_key_rotate".into(),
        room_id: input.state.room_id.clone(),
        from_key_epoch: from_epoch,
        to_key_epoch: next_epoch,
        new_room_secret: input.new_room_secret,
        revoked_peer_ids: input.state.revoked_peer_ids.iter().cloned().collect(),
        rotated_by_device_id: input.rotated_by_device_id,
        rotated_at_ms: input.rotated_at_ms,
    };
    Ok(serde_json::to_string(&PlanRotationOutput {
        state: input.state,
        retained_peer_ids,
        rotation,
    })?)
}

fn apply_rotation_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let mut input: ApplyRotationInput = serde_json::from_str(raw)?;
    validate_room_state(&input.state)?;
    validate_id(&input.local_peer_id, "localPeerId")?;
    validate_rotation(&input.state, &input.rotation)?;
    for revoked in &input.rotation.revoked_peer_ids {
        validate_id(revoked, "revokedPeerId")?;
        input.state.active_peer_ids.remove(revoked);
        input.state.revoked_peer_ids.insert(revoked.clone());
    }
    input.state.key_epoch = input.rotation.to_key_epoch;
    let local_revoked = input.state.revoked_peer_ids.contains(&input.local_peer_id);
    Ok(serde_json::to_string(&ApplyRotationOutput {
        state: input.state,
        new_room_secret: input.rotation.new_room_secret,
        local_revoked,
    })?)
}

fn authorize_peer_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: AuthorizePeerInput = serde_json::from_str(raw)?;
    validate_room_state(&input.state)?;
    validate_id(&input.peer_id, "peerId")?;
    let out = if input.state.revoked_peer_ids.contains(&input.peer_id) {
        AuthorizePeerOutput {
            authorized: false,
            reason: Some("peer_revoked"),
        }
    } else if input.peer_key_epoch != input.state.key_epoch {
        AuthorizePeerOutput {
            authorized: false,
            reason: Some("key_epoch_mismatch"),
        }
    } else {
        AuthorizePeerOutput {
            authorized: true,
            reason: None,
        }
    };
    Ok(serde_json::to_string(&out)?)
}

fn validate_room_state(state: &RoomMembershipState) -> Result<(), CoreError> {
    validate_id(&state.room_id, "roomId")?;
    if state.key_epoch < 1 || state.key_epoch > MAX_SAFE_INTEGER as u64 {
        return Err(CoreError::InvalidInput("invalid keyEpoch".into()));
    }
    if state.active_peer_ids.len() > MAX_ROOM_PEERS {
        return Err(CoreError::InvalidInput("too many active peers".into()));
    }
    Ok(())
}

fn validate_rotation(
    state: &RoomMembershipState,
    rotation: &RoomKeyRotation,
) -> Result<(), CoreError> {
    if rotation.msg_type != "room_key_rotate" {
        return Err(CoreError::InvalidInput("invalid rotation type".into()));
    }
    if rotation.room_id != state.room_id {
        return Err(CoreError::InvalidInput("mismatched rotation roomId".into()));
    }
    validate_id(&rotation.rotated_by_device_id, "rotatedByDeviceId")?;
    if !(1..=MAX_SAFE_INTEGER).contains(&rotation.rotated_at_ms) {
        return Err(CoreError::InvalidInput("invalid rotatedAtMs".into()));
    }
    let expected_next = state
        .key_epoch
        .checked_add(1)
        .filter(|&e| e <= MAX_SAFE_INTEGER as u64)
        .ok_or_else(|| CoreError::InvalidInput("keyEpoch overflow".into()))?;
    if rotation.from_key_epoch != state.key_epoch || rotation.to_key_epoch != expected_next {
        return Err(CoreError::InvalidInput("invalid rotation keyEpoch".into()));
    }
    if state
        .revoked_peer_ids
        .contains(&rotation.rotated_by_device_id)
    {
        return Err(CoreError::InvalidInput(
            "revoked member cannot rotate room key".into(),
        ));
    }
    validate_secret(&rotation.new_room_secret)
}

fn validate_secret(secret: &str) -> Result<(), CoreError> {
    if secret.len() < 32 || secret.len() > 128 || secret.trim() != secret {
        return Err(CoreError::InvalidInput("invalid newRoomSecret".into()));
    }
    Ok(())
}

fn validate_id(value: &str, field: &str) -> Result<(), CoreError> {
    if value.is_empty() || value.len() > MAX_ID_LEN || value.trim() != value {
        return Err(CoreError::InvalidInput(format!("invalid {field}")));
    }
    Ok(())
}

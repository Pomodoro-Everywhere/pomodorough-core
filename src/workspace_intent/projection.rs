use serde_json::{Value, json};

use super::model::{Compatibility, Input, Observation, ReplicationMode};
use super::{CoreError, admission};

mod observation;
pub(super) use observation::{ReplayDomains, observed};

fn local_queued(workspace: &Value) -> usize {
    workspace
        .get("local")
        .and_then(Value::as_object)
        .map(|queues| {
            queues
                .values()
                .map(|queue| queue.as_array().map(Vec::len).unwrap_or(0))
                .sum()
        })
        .unwrap_or(0)
}

fn base_history(workspace: &Value) -> usize {
    workspace["base"]["history"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0)
}

pub(super) fn project(workspace: &Value, now: &str) -> Result<Value, CoreError> {
    let mut request = workspace.clone();
    request["now"] = json!(now);
    crate::reconciliation::workspace::project_observed_value(request, None, "workspace")
}

pub(super) fn before(
    input: &Input,
    replay_at: Option<&str>,
    observation: &Observation,
) -> Result<Value, CoreError> {
    let wire = project(&input.workspace, &input.clock.occurred_at)?;
    // Manual Apple mutations use the centralized non-expiring presentation path.
    // Other adapters refresh their workspace at the supplied observation time.
    let replay = if input.compatibility == Compatibility::AppleWorkspace
        && input.replication_mode == ReplicationMode::Centralized
    {
        observation::apple_replay_time(
            &input.workspace,
            &wire["projectionPending"],
            &input.observation,
        )?
    } else {
        replay_at.unwrap_or(&input.clock.physical_now).to_owned()
    };
    let mut wire = observed(
        &input.workspace,
        observation,
        input.compatibility,
        ReplayDomains::Safe,
        &replay,
    )?;
    crate::take_projection_workspace(
        &mut wire,
        "workspace.intent.v1",
        base_history(&input.workspace),
        local_queued(&input.workspace),
    )
}

pub(super) fn entrypoint(
    input: &Input,
    safe: &Value,
    observation: &Observation,
    now: &str,
) -> Result<Value, CoreError> {
    if !retained_entrypoint(input) {
        return Ok(safe.clone());
    }
    let replay_at = entrypoint_replay_time(input, observation, now)?;
    let mut wire = observed(
        &input.workspace,
        observation,
        input.compatibility,
        ReplayDomains::Retained,
        &replay_at,
    )?;
    crate::take_projection_workspace(
        &mut wire,
        "workspace.intent.v1",
        base_history(&input.workspace),
        local_queued(&input.workspace),
    )
}

fn retained_entrypoint(input: &Input) -> bool {
    match input.compatibility {
        // Android's coordinator receives all Room queues. Desktop and PWA
        // legacy readers replay local queues when no canonical head is installed.
        Compatibility::AndroidCoordinator => true,
        Compatibility::DesktopStorage | Compatibility::DesktopTerminal => {
            input.workspace["canonicalHead"].is_null()
        }
        Compatibility::PwaStorage => {
            input.workspace["canonicalHead"].is_null()
                && input.workspace.get("displayContext").is_none()
        }
        Compatibility::AppleWorkspace => false,
    }
}

fn entrypoint_replay_time(
    input: &Input,
    observation: &Observation,
    now: &str,
) -> Result<String, CoreError> {
    if input.compatibility == Compatibility::PwaStorage
        && input.clock.monotonic_now_ms.is_some()
        && now == input.clock.physical_now
    {
        let unexpired = observed(
            &input.workspace,
            observation,
            input.compatibility,
            ReplayDomains::Retained,
            "1970-01-01T00:00:00Z",
        )?;
        super::monotonic::entrypoint_time(
            input,
            &unexpired["workspace"]["canonicalTimer"],
            observation,
        )
    } else {
        Ok(now.to_owned())
    }
}

pub(super) fn after_time(input: &Input, commands: &[Value]) -> String {
    if input.compatibility == Compatibility::PwaStorage {
        return commands.last().unwrap()["occurredAt"]
            .as_str()
            .unwrap()
            .into();
    }
    input.clock.physical_now.clone()
}

pub(super) fn after(
    input: &Input,
    before: Value,
    workspace: &Value,
    observation: &Observation,
    commands: &[Value],
) -> Result<Value, CoreError> {
    if commands.is_empty() {
        let mut idle = serde_json::Map::with_capacity(1);
        idle.insert("workspace".into(), before);
        return Ok(Value::Object(idle));
    }
    let mut result = observed(
        workspace,
        observation,
        input.compatibility,
        ReplayDomains::Safe,
        &after_time(input, commands),
    )?;
    result["admission"] = admission::commands(
        input,
        workspace,
        commands,
        observation,
        &after_time(input, commands),
    )?;
    Ok(result)
}

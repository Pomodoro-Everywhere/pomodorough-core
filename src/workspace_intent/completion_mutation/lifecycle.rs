use serde_json::{Value, json};

use super::{CoreError, Request as FinishRequest, invalid};
use crate::workspace_intent::{
    model::{Input, Interval, ReplicationMode},
    projection,
};

mod deferred;
pub(crate) mod evidence;
mod expiry;
mod model;
mod output;
mod validation;

pub(crate) use model::State;
use model::{Request, Stage, Trigger};
pub(crate) use validation::parse_state;
pub(crate) use validation::state as validate_state;

pub(super) fn plan_json(value: Value) -> Result<String, CoreError> {
    if value.get("ownership").is_none() {
        return Err(invalid("missing completion ownership"));
    }
    crate::strict_json::shape::validate(&value, &model::REQUEST_OBJECTS, "")?;
    crate::strict_json::shape::validate(&value, &model::REQUEST_ARRAYS, "")?;
    let request: Request = serde_json::from_value(value)?;
    let input = request.context();
    validation::request(&request, &input)?;
    let result = match request.stage {
        Stage::ExpiryObservation => expiry::plan(&request, &input)?,
        Stage::DeferredBreakOpportunity => deferred::plan(&request, &input)?,
    };
    Ok(result.to_string())
}

pub(super) fn project(input: &Input, workspace: &Value, now: &str) -> Result<Value, CoreError> {
    crate::reconciliation::workspace::display::validate_profile(
        workspace,
        input.compatibility == crate::workspace_intent::model::Compatibility::PwaStorage,
    )?;
    let safe = projection::project(workspace, now)?;
    // Iroh owns a local domain aggregate, not a canonical server-head barrier.
    // Validate proofs and dependencies above, then replay every retained domain.
    let result = if input.replication_mode == ReplicationMode::Centralized {
        safe
    } else {
        let mut request = serde_json::Map::with_capacity(3);
        request.insert("base".into(), workspace["base"].clone());
        request.insert("pending".into(), workspace["local"].clone());
        request.insert("now".into(), json!(now));
        let applied = crate::projection::apply_workspace_value(serde_json::Value::Object(request))?;
        let mut output = serde_json::Map::with_capacity(2);
        output.insert("workspace".into(), applied);
        output.insert("projectionPending".into(), workspace["local"].clone());
        serde_json::Value::Object(output)
    };
    Ok(result)
}

pub(super) fn observe(
    input: &Input,
    workspace: &Value,
    observation: &crate::workspace_intent::model::Observation,
    now: &str,
) -> Result<Value, CoreError> {
    let domains = if input.replication_mode == ReplicationMode::Centralized {
        projection::ReplayDomains::Safe
    } else {
        projection::ReplayDomains::Retained
    };
    projection::observed(workspace, observation, input.compatibility, domains, now)
}

pub(super) fn finish_opportunity(
    request: &FinishRequest,
    queue_break: bool,
    result: &mut Value,
) -> Result<(), CoreError> {
    let mut state = request.lifecycle.clone();
    if queue_break && !request.supports_generated_break() {
        let finish = &result["commands"][0];
        let trigger = Trigger {
            finish_command_id: finish["id"].as_str().unwrap().into(),
            timer_id: finish["timerId"].as_str().unwrap().into(),
            finish_device_sequence: finish["deviceSequence"].as_i64().unwrap(),
            reserved_timer_uuid: if request.replication_mode == ReplicationMode::Iroh {
                Some(
                    request
                        .identities
                        .timer_uuid
                        .clone()
                        .ok_or_else(|| invalid("Iroh continuation requires timer entropy"))?,
                )
            } else {
                None
            },
        };
        state.pending_breaks.push(trigger.clone());
        validate_state(&state)?;
        result["completionRecords"]["pendingAutoBreak"] = serde_json::to_value(trigger)?;
        if request.replication_mode == ReplicationMode::Iroh {
            result["effectsAfterCommit"] = json!([{"kind": "launchSync"}]);
        }
    }
    result["lifecycle"] = serde_json::to_value(state)?;
    Ok(())
}

/// The day of the Finish, or the day of the completion if the client sent only
/// that day. A session that ran out on an earlier day ends at the Finish if
/// another device paused it before the deadline. Only the day of the Finish
/// fits both ends.
pub(super) fn source_day<'a>(
    days: &'a [Interval],
    completed_at: &str,
    finished_at: &str,
) -> Result<&'a Interval, CoreError> {
    let completed_at = crate::timer::parse_time(completed_at)?;
    let finished_at = crate::timer::parse_time(finished_at)?;
    let day_of = |at| {
        days.iter().find(|day| {
            let start = crate::timer::parse_time(&day.start).expect("calendar validated");
            let end = crate::timer::parse_time(&day.end).expect("calendar validated");
            start <= at && at < end
        })
    };
    day_of(finished_at)
        .filter(|_| completed_at <= finished_at)
        .or_else(|| day_of(completed_at))
        .ok_or_else(|| invalid("missing completion calendar interval"))
}

/// The day of a completion that an earlier request recorded.
fn recorded_day<'a>(request: &'a Request, source: &Value) -> Result<&'a Interval, CoreError> {
    let workspace = &request.workspace;
    let commands = workspace["local"]["commands"].as_array().unwrap();
    let accepted = &workspace["base"]["canonicalTimer"]["lastIntent"];
    let finished_at = commands
        .iter()
        .find(|command| command["id"] == source["commandId"])
        .or_else(|| {
            let ended_it = !accepted.is_null() && accepted["commandId"] == source["commandId"];
            ended_it.then_some(accepted)
        })
        .map_or(&source["completedAt"], |finish| &finish["occurredAt"]);
    source_day(
        &request.calendar_intervals,
        source["completedAt"].as_str().unwrap(),
        finished_at.as_str().unwrap(),
    )
}

fn phase(request: &Request, workspace: &Value, source: &Value) -> Result<String, CoreError> {
    let bounds = recorded_day(request, source)?;
    let context = json!({"kind": "finishApplied", "source": {
        "commandId": source["commandId"].as_str().unwrap_or(source["timerId"].as_str().unwrap()),
        "timerId": source["timerId"], "phase": source["phase"], "occurredAt": source["completedAt"]},
        "history": workspace["history"], "autoStartBreaks": workspace["autoStartBreaks"],
        "localDeviceId": request.allocation.device_id, "ownership": null,
        "dayStart": bounds.start, "dayEnd": bounds.end});
    let plan: Value =
        serde_json::from_str(&crate::completion_plan::plan_v1_json(&context.to_string())?)?;
    Ok(plan["selectedPhase"].as_str().unwrap().into())
}

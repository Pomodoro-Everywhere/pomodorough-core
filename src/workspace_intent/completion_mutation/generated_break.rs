use serde_json::{Value, json};

use super::{FinishBatch, Request, allocation, invalid};
use crate::CoreError;
use crate::workspace_intent::model::{
    CommandKind, Compatibility, Input, Intent, Interval, StartOptions,
};

pub(super) fn append(
    request: &Request,
    input: &Input,
    day: &Interval,
    batch: &mut FinishBatch,
) -> Result<(), CoreError> {
    validate_candidates(request)?;
    let duration = break_length(batch)?;
    allocation::advance(input, &mut batch.allocation)?;
    let mut start_input = request.context();
    start_input.selection.phase = serde_json::from_value(json!(batch.next_phase))?;
    start_input.intent = Intent::Start(StartOptions::with_length(duration));
    let mut start = allocation::command(
        &start_input,
        &batch.allocation,
        &batch.after["workspace"],
        &batch.observation,
        CommandKind::Start,
        1,
    )?;
    if request.compatibility == Compatibility::PwaStorage {
        start["dependsOnCommandId"] = batch.commands[0]["id"].clone();
        start["generatedBreak"] = json!(true);
    }
    record_start(request, input, day, start, batch)
}

fn break_length(batch: &FinishBatch) -> Result<i64, CoreError> {
    let workspace = &batch.after["workspace"];
    let focus = workspace["history"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["timerId"] == batch.commands[0]["timerId"])
        })
        .ok_or_else(|| invalid("missing generated break source"))?;
    crate::timer::break_length::after_row(&batch.next_phase, &workspace["durationsMs"], focus)
}

fn record_start(
    request: &Request,
    input: &Input,
    day: &Interval,
    start: Value,
    batch: &mut FinishBatch,
) -> Result<(), CoreError> {
    let id = start["id"].as_str().unwrap().to_owned();
    let timer_id = start["timerId"].clone();
    super::super::append(&mut batch.workspace, &start)?;
    batch.workspace["timerDependencies"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "operationId": id, "dependsOnOperationId": batch.commands[0]["id"], "generatedBreak": true,
            "sourceDayStart": day.start, "sourceDayEnd": day.end
        }));
    batch.allocation.last_uuid = Some(request.identities.command_uuids[1].clone());
    batch
        .observation
        .command_times
        .insert(id.clone(), input.clock.physical_now.clone());
    if request.compatibility == Compatibility::AppleWorkspace {
        batch.records["provisionalBreak"] = json!({"focusTimerId": batch.commands[0]["timerId"],
            "finishCommandId": batch.commands[0]["id"], "breakTimerId": timer_id, "startCommandId": id});
    }
    batch.commands.push(start);
    Ok(())
}

fn validate_candidates(request: &Request) -> Result<(), CoreError> {
    if request.identities.command_uuids.len() != 2 || request.identities.timer_uuid.is_none() {
        return Err(invalid(
            "generated break requires two command identities and a timer identity",
        ));
    }
    if request.compatibility == Compatibility::PwaStorage
        && (request.local_tab_id.is_none()
            || request.lease_now_ms.is_none()
            || request.lease_duration_ms.is_none())
    {
        return Err(invalid("generated break requires PWA lease context"));
    }
    Ok(())
}

pub(super) fn owner_write(request: &Request, start: &Value) -> Result<Value, CoreError> {
    let now = request
        .lease_now_ms
        .ok_or_else(|| invalid("missing lease clock"))?;
    let duration = request
        .lease_duration_ms
        .ok_or_else(|| invalid("missing lease duration"))?;
    crate::timer_ownership::record_write(
        &start["timerId"],
        &request.allocation.device_id,
        request.local_tab_id.as_deref(),
        now,
        duration,
    )
}

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{CoreError, check_input_len};

use super::model::{Event, MAX_SAFE_INTEGER};
use super::validate;

const MAX_BATCH_EVENTS: usize = 500;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ValidateBatchInput {
    events: Vec<Value>,
    now_ms: i64,
    #[serde(default)]
    max_future_skew_ms: Option<i64>,
    #[serde(default)]
    request_device_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchValidationResult {
    id: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ValidateBatchOutput {
    results: Vec<BatchValidationResult>,
}

pub(crate) fn validate_batch_v1_json(raw: &str) -> Result<String, CoreError> {
    check_input_len(raw)?;
    let input: ValidateBatchInput = serde_json::from_str(raw)?;
    validate::validate_timestamp_ms(input.now_ms, "nowMs")?;
    if input.events.len() > MAX_BATCH_EVENTS {
        return Err(CoreError::InvalidInput(
            "validation batch exceeds limit".into(),
        ));
    }
    if let Some(skew) = input.max_future_skew_ms {
        if !(0..=MAX_SAFE_INTEGER).contains(&skew) {
            return Err(CoreError::InvalidInput("invalid maxFutureSkewMs".into()));
        }
    }
    let results = input
        .events
        .into_iter()
        .map(|raw_ev| {
            validate_one_event(
                raw_ev,
                input.now_ms,
                input.max_future_skew_ms,
                input.request_device_id.as_deref(),
            )
        })
        .collect();
    Ok(serde_json::to_string(&ValidateBatchOutput { results })?)
}

fn validate_one_event(
    raw_ev: Value,
    now_ms: i64,
    max_future_skew_ms: Option<i64>,
    request_device_id: Option<&str>,
) -> BatchValidationResult {
    let fallback_id = raw_ev
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let event: Event = match serde_json::from_value(raw_ev) {
        Ok(ev) => ev,
        Err(err) => {
            return failed(fallback_id, "validation_failed", err.to_string());
        }
    };
    if let Some(req_dev) = request_device_id {
        if event.device_id != req_dev {
            return failed(
                event.id,
                "device_mismatch",
                "event deviceId does not match request deviceId".into(),
            );
        }
    }
    if let Err(err) = validate::validate_event(&event) {
        return failed(event.id, "validation_failed", err.to_string());
    }
    if let Some(skew) = max_future_skew_ms {
        if event.at_ms > now_ms.saturating_add(skew) {
            return failed(
                event.id,
                "clock_skew",
                "event timestamp outside allowed bounds".into(),
            );
        }
    }
    BatchValidationResult {
        id: event.id,
        ok: true,
        code: None,
        reason: None,
    }
}

fn failed(id: String, code: &'static str, reason: String) -> BatchValidationResult {
    BatchValidationResult {
        id,
        ok: false,
        code: Some(code),
        reason: Some(reason),
    }
}

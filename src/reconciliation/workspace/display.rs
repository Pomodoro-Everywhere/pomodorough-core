//! Raw persisted PWA display records are not delivery evidence.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::super::delivery::QUEUES;
use crate::strict_json::shape::{Field, Shape};
use crate::{CoreError, strict_json};

/// The stored display record, checked over the raw value so that a missing
/// profile, another profile or an extra field names its path instead of
/// returning Serde's text. `projectionPending` keeps its presence message in
/// `stored` and its object checks in `validate_stored`.
const CONTEXT: Shape = Shape::Record(&[
    Field::required("profile", Shape::StringEnum(&["pwaStorage"])),
    Field::optional("projectionPending", Shape::Any),
]);

fn invalid(reason: &str) -> CoreError {
    CoreError::InvalidInput(reason.into())
}

pub(crate) fn validate_profile(workspace: &Value, pwa: bool) -> Result<(), CoreError> {
    if !pwa && workspace.get("displayContext").is_some() {
        return Err(invalid("display context requires PWA profile"));
    }
    Ok(())
}

/// `workspace_path` is the workspace's path in the operation input, so the
/// record's messages name fields from the operation input root (R55-C13 VL1).
/// The older presence message keeps its own text.
pub(crate) fn stored(workspace: &Value, workspace_path: &str) -> Result<Option<Value>, CoreError> {
    let Some(raw) = workspace.get("displayContext") else {
        return Ok(None);
    };
    let path = strict_json::shape::child(workspace_path, "displayContext");
    let object = strict_json::object(raw, &path)?;
    if !object.contains_key("projectionPending") {
        return Err(invalid("missing displayContext.projectionPending"));
    }
    strict_json::shape::validate(raw, &CONTEXT, &path)?;
    Ok(Some(object["projectionPending"].clone()))
}

pub(crate) fn context(queues: Value) -> Value {
    json!({"profile": "pwaStorage", "projectionPending": queues})
}

pub(crate) fn queues(workspace: &Value, stored: Option<&Value>) -> Result<Value, CoreError> {
    let retained = &workspace["local"];
    let Some(stored) = stored.filter(|stored| !stored.is_null()) else {
        return Ok(retained.clone());
    };
    validate_stored(retained, stored)?;
    let mut display = stored.clone();
    // Bootstrap's legacy raw context shares membership and command selection,
    // but only the workspace opt-in extends preference display admission.
    for name in QUEUES
        .into_iter()
        .filter(|name| *name == "commands" || workspace.get("displayContext").is_some())
    {
        let additions = fresh_records(workspace, stored, name)?;
        display[name].as_array_mut().unwrap().extend(additions);
    }
    Ok(display)
}

fn fresh_records(workspace: &Value, stored: &Value, name: &str) -> Result<Vec<Value>, CoreError> {
    let identities: BTreeSet<_> = stored[name]
        .as_array()
        .unwrap()
        .iter()
        .map(|operation| operation["id"].as_str().unwrap())
        .collect();
    let mut additions = Vec::new();
    for operation in workspace["local"][name].as_array().unwrap() {
        if name == "commands" {
            // Bootstrap consults this selector before its complete timer replay.
            serde_json::from_value::<crate::timer::WireCommand>(operation.clone())?;
        }
        // Legacy preference planning selects from raw rows before its own
        // retained identity check, so this is the first read of a row identity.
        let id = operation["id"]
            .as_str()
            .ok_or_else(|| invalid("invalid retained legacy identity"))?;
        if identities.contains(id) {
            continue;
        }
        let proven = workspace["neverSent"][name]
            .as_array()
            .is_some_and(|proof| proof.contains(&operation["id"]));
        if proven && newer_than_head(operation, &workspace["canonicalHead"]) {
            additions.push(operation.clone());
        } else if name != "commands" {
            // Stored rows already have display membership, not delivery proof.
            // Every other row must pass: hiding a domain barrier invents a winner.
            return Ok(Vec::new());
        }
    }
    Ok(additions)
}

fn validate_stored(retained: &Value, stored: &Value) -> Result<(), CoreError> {
    let object = strict_json::object(stored, "projectionPending")?;
    if object.len() != QUEUES.len() {
        return Err(invalid("incomplete persisted projection queues"));
    }
    // Keep bootstrap's established sorted-domain error precedence.
    for name in retained.as_object().unwrap().keys() {
        strict_json::object_array_field(object, name, name, true)?;
        let retained_by_id: BTreeMap<_, _> = retained[name]
            .as_array()
            .unwrap()
            .iter()
            .map(|operation| (operation["id"].as_str(), operation))
            .collect();
        let mut identities = BTreeSet::new();
        for operation in stored[name].as_array().unwrap() {
            let id = operation["id"]
                .as_str()
                .ok_or_else(|| invalid("invalid persisted projection identity"))?;
            if !identities.insert(id) || retained_by_id.get(&Some(id)).copied() != Some(operation) {
                return Err(invalid(
                    "persisted projection does not match retained payloads",
                ));
            }
        }
    }
    Ok(())
}

fn newer_than_head(operation: &Value, head: &Value) -> bool {
    if head.is_null() {
        return true;
    }
    let clock = operation["hlcWallMs"]
        .as_i64()
        .zip(operation["hlcCounter"].as_i64());
    head["wallMs"]
        .as_i64()
        .zip(head["counter"].as_i64())
        .zip(clock)
        .is_some_and(|(head, clock)| clock > head)
}

// Only Core may call this after validating the original complete ledger.
// ACKs, drops and proven rewrites resolve records from the remaining raw rows.
pub(crate) fn trim(stored: &Value, retained: &Value) -> Value {
    if stored.is_null() {
        return Value::Null;
    }
    let mut trimmed = stored.clone();
    for name in QUEUES {
        let current: BTreeMap<_, _> = retained[name]
            .as_array()
            .unwrap()
            .iter()
            .map(|operation| (operation["id"].as_str().unwrap(), operation))
            .collect();
        trimmed[name] = json!(
            stored[name]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|operation| current.get(operation["id"].as_str().unwrap()).copied())
                .collect::<Vec<_>>()
        );
    }
    trimmed
}

pub(crate) fn trim_workspace(workspace: &mut Value) -> Result<(), CoreError> {
    // Intent mutations trim the request's own workspace.
    if let Some(stored) = stored(workspace, "workspace")? {
        workspace["displayContext"] = context(trim(&stored, &workspace["local"]));
    }
    Ok(())
}

pub(crate) fn persist_result(raw: String) -> Result<String, CoreError> {
    let mut result: Value = serde_json::from_str(&raw)?;
    if result["workspace"].get("displayContext").is_none() {
        return Ok(raw);
    }
    let stored = stored(&result["workspace"], "workspace")?;
    let selected = queues(&result["workspace"], stored.as_ref())?;
    result["workspace"]["displayContext"] = context(selected);
    Ok(result.to_string())
}

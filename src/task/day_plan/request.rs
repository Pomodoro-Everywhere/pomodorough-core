//! The representation of a `task.planDay.v1` request.
use serde::Deserialize;

use super::super::plans::{PLAN, Plan};
use crate::CoreError;
use crate::strict_json::shape::{Field, Shape, Variant};

const REQUEST: Shape = Shape::Record(&[
    Field::required("today", Shape::String),
    Field::required("tasks", Shape::Array(&TASK)),
    Field::required("plans", Shape::Array(&PLAN)),
    Field::required("change", Shape::Nullable(&CHANGE)),
]);
const TASK: Shape = Shape::Record(&[
    Field::required("id", Shape::String),
    Field::required("done", Shape::Boolean),
]);
const CHANGE: Shape = Shape::Record(&[
    Field::required("changeId", Shape::String),
    Field::required("nowMs", Shape::Integer),
    Field::required("action", ACTION),
]);
const TASK_ID: Field = Field::required("taskId", Shape::String);
const ACTION: Shape = Shape::TaggedObject {
    tag: "type",
    variants: &[
        Variant {
            name: "plan",
            fields: &[
                TASK_ID,
                Field::required(
                    "position",
                    Shape::StringEnum(&["first", "last", "before", "after"]),
                ),
                Field::required("anchorTaskId", Shape::Nullable(&Shape::String)),
            ],
        },
        Variant {
            name: "unplan",
            fields: &[TASK_ID],
        },
        Variant {
            name: "estimate",
            fields: &[
                TASK_ID,
                Field::required("estimate", Shape::Nullable(&Shape::Integer)),
            ],
        },
        Variant {
            name: "rename",
            fields: &[TASK_ID, Field::required("newTaskId", Shape::String)],
        },
        Variant {
            name: "adopt",
            fields: &[
                Field::required("planned", Shape::Array(&Shape::String)),
                Field::required("estimates", Shape::Array(&ESTIMATE)),
            ],
        },
    ],
};
const ESTIMATE: Shape = Shape::Record(&[TASK_ID, Field::required("estimate", Shape::Integer)]);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    pub(super) today: String,
    pub(super) tasks: Vec<ListedTask>,
    pub(super) plans: Vec<Plan>,
    pub(super) change: Option<Change>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListedTask {
    pub(super) id: String,
    pub(super) done: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Change {
    pub(super) change_id: String,
    pub(super) now_ms: i64,
    pub(super) action: Action,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum Action {
    Plan {
        task_id: String,
        position: Position,
        anchor_task_id: Option<String>,
    },
    Unplan {
        task_id: String,
    },
    Estimate {
        task_id: String,
        estimate: Option<u8>,
    },
    Rename {
        task_id: String,
        new_task_id: String,
    },
    Adopt {
        planned: Vec<String>,
        estimates: Vec<AdoptedEstimate>,
    },
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) enum Position {
    First,
    Last,
    Before,
    After,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct AdoptedEstimate {
    pub(super) task_id: String,
    pub(super) estimate: u8,
}

pub(super) fn decode(raw: &str) -> Result<Request, CoreError> {
    crate::strict_json::decode_record(raw, &REQUEST)
}

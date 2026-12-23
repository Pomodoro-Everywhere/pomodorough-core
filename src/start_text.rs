//! What one typed line asks for: `50 taxes`, `flow taxes`, `break 10`, `+ milk`.
//!
//! Every client has the same field and shows the answer before the user presses
//! Enter, so a line that means nothing useful is an answer with a reason, not an
//! error. Errors are left for malformed requests.
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::CoreError;
use crate::strict_json::shape::{Field, Shape};

mod grammar;
mod known_tasks;

use grammar::{Control, Line};
use known_tasks::{KnownTask, Wanted};

const TIMER_STATUSES: &[&str] = &[
    "idle",
    "running",
    "paused",
    "completed",
    "cancelled",
    "superseded",
];
const REQUEST: Shape = Shape::Record(&[
    Field::required("text", Shape::String),
    Field::required("tasks", Shape::Array(&TASK)),
    Field::required("selectedTaskId", Shape::Nullable(&Shape::String)),
    Field::required(
        "nextBreakPhase",
        Shape::StringEnum(&["short_break", "long_break"]),
    ),
    Field::required("timerStatus", Shape::StringEnum(TIMER_STATUSES)),
]);
const TASK: Shape = Shape::Record(&[
    Field::required("id", Shape::String),
    Field::required("title", Shape::String),
    Field::required("done", Shape::Boolean),
]);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    text: String,
    tasks: Vec<KnownTask>,
    selected_task_id: Option<String>,
    next_break_phase: String,
    timer_status: String,
}

impl Request {
    fn timer_is_active(&self) -> bool {
        matches!(self.timer_status.as_str(), "running" | "paused")
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    schema_version: u8,
    action: &'static str,
    reason: Option<&'static str>,
    phase: Option<String>,
    planned_duration_ms: Option<i64>,
    open_ended: bool,
    task: Option<TargetTask>,
    position: Option<&'static str>,
    matches: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetTask {
    task_id: String,
    title: String,
    is_new: bool,
}

impl Answer {
    fn act(action: &'static str) -> Self {
        Self {
            schema_version: 1,
            action,
            ..Self::default()
        }
    }

    fn nothing(reason: &'static str) -> Self {
        Self {
            reason: Some(reason),
            ..Self::act("none")
        }
    }
}

pub(crate) fn parse_json(raw: &str) -> Result<String, CoreError> {
    let input: Request = crate::strict_json::decode_record(raw, &REQUEST)?;
    known_tasks::validate(&input.tasks, input.selected_task_id.as_deref())?;
    // Titles are stored in NFC, so the text has to be compared in NFC.
    let text = known_tasks::single_spaced(&input.text.nfc().collect::<String>());
    Ok(serde_json::to_string(&answer(&input, &text))?)
}

fn answer(input: &Request, text: &str) -> Answer {
    let is_title = |text: &str| known_tasks::exact(&input.tasks, text).is_some();
    match grammar::read(text, is_title) {
        Line::Empty => Answer::nothing("empty"),
        Line::Control(control) => controlled(input, control),
        Line::Break { phase, length_ms } => break_start(input, phase, length_ms),
        Line::Plan(wanted) if wanted.text.is_empty() => Answer::nothing("missingTitle"),
        Line::Plan(wanted) => planned(input, &wanted, "last"),
        Line::Focus {
            wanted,
            length_ms,
            open_ended,
        } => focused(input, &wanted, length_ms, open_ended),
    }
}

fn controlled(input: &Request, control: Control) -> Answer {
    let (action, fits) = match control {
        Control::Pause => ("pause", input.timer_status == "running"),
        Control::Resume => ("resume", input.timer_status == "paused"),
        Control::Finish => ("finish", input.timer_is_active()),
        Control::Cancel => ("cancel", input.timer_is_active()),
        // Skipping moves on to the next phase, with or without a timer.
        Control::Skip => ("skip", true),
    };
    if fits {
        Answer::act(action)
    } else {
        Answer::nothing("noActiveTimer")
    }
}

fn break_start(
    input: &Request,
    phase: Option<&'static str>,
    planned_duration_ms: Option<i64>,
) -> Answer {
    if input.timer_is_active() {
        return Answer::nothing("timerActive");
    }
    Answer {
        phase: Some(phase.unwrap_or(&input.next_break_phase).to_owned()),
        planned_duration_ms,
        ..Answer::act("startBreak")
    }
}

/// A focus never interrupts a session that is under way: its task goes to the
/// top of today instead.
fn focused(
    input: &Request,
    wanted: &Wanted,
    planned_duration_ms: Option<i64>,
    open_ended: bool,
) -> Answer {
    if input.timer_is_active() {
        return if wanted.text.is_empty() {
            Answer::nothing("timerActive")
        } else {
            planned(input, wanted, "first")
        };
    }
    let started = Answer {
        phase: Some("focus".to_owned()),
        planned_duration_ms,
        open_ended,
        ..Answer::act("startFocus")
    };
    if wanted.text.is_empty() {
        let selected = known_tasks::with_id(&input.tasks, input.selected_task_id.as_deref());
        return Answer {
            task: selected.map(TargetTask::known),
            ..started
        };
    }
    for_task(input, wanted, started)
}

fn planned(input: &Request, wanted: &Wanted, position: &'static str) -> Answer {
    let plan = Answer {
        position: Some(position),
        ..Answer::act("plan")
    };
    for_task(input, wanted, plan)
}

fn for_task(input: &Request, wanted: &Wanted, answer: Answer) -> Answer {
    let task = match known_tasks::find(&input.tasks, wanted) {
        Some(known) => TargetTask::known(known),
        None => match crate::task::identity(&wanted.text) {
            Ok((task_id, title)) => TargetTask {
                task_id,
                title,
                is_new: true,
            },
            Err(_) => return Answer::nothing("invalidTitle"),
        },
    };
    Answer {
        task: Some(task),
        matches: known_tasks::suggestions(&input.tasks, &wanted.text),
        ..answer
    }
}

impl TargetTask {
    fn known(task: &KnownTask) -> Self {
        Self {
            task_id: task.id.clone(),
            title: task.title.clone(),
            is_new: false,
        }
    }
}

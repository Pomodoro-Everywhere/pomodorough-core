//! Which of the user's tasks a typed title names.
use std::collections::BTreeSet;

use serde::Deserialize;

use crate::CoreError;
use crate::task::{fold_title, normalize_title};
use crate::workspace_intent::validate_uuid;

const MAX_SUGGESTIONS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KnownTask {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) done: bool,
}

/// A title as typed. Only a loose one may stand for a longer existing title.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Wanted {
    pub(super) text: String,
    pub(super) loose: bool,
}

pub(super) fn validate(tasks: &[KnownTask], selected: Option<&str>) -> Result<(), CoreError> {
    tasks
        .iter()
        .map(|task| task.id.as_str())
        .chain(selected)
        .try_for_each(|id| validate_uuid(id, Some(b'8')))?;
    let mut listed = BTreeSet::new();
    if tasks.iter().all(|task| listed.insert(task.id.as_str())) {
        Ok(())
    } else {
        Err(CoreError::InvalidInput("duplicate start task".into()))
    }
}

pub(super) fn with_id<'a>(tasks: &'a [KnownTask], id: Option<&str>) -> Option<&'a KnownTask> {
    tasks.iter().find(|task| Some(task.id.as_str()) == id)
}

pub(super) fn find<'a>(tasks: &'a [KnownTask], wanted: &Wanted) -> Option<&'a KnownTask> {
    if let Some(task) = exact(tasks, &wanted.text) {
        return Some(task);
    }
    if !wanted.loose {
        return None;
    }
    let prefix = comparable(&wanted.text);
    let mut open = open_tasks(tasks).filter(|(_, title)| title.starts_with(&prefix));
    match (open.next(), open.next()) {
        (Some((task, _)), None) => Some(task),
        _ => None,
    }
}

/// The task with this title in any letter case. An open task comes before a
/// finished one, then the title in the typed case before another.
pub(super) fn exact<'a>(tasks: &'a [KnownTask], text: &str) -> Option<&'a KnownTask> {
    let wanted = comparable(text);
    tasks
        .iter()
        .filter(|task| comparable(&task.title) == wanted)
        .min_by_key(|task| (task.done, task.title != text))
}

/// Open tasks to offer while the user types: titles that start with the text,
/// then titles with a later word that does.
pub(super) fn suggestions(tasks: &[KnownTask], text: &str) -> Vec<String> {
    let start = comparable(text);
    let later_word = format!(" {start}");
    let starting = open_tasks(tasks).filter(|(_, title)| title.starts_with(&start));
    let containing = open_tasks(tasks)
        .filter(|(_, title)| !title.starts_with(&start) && title.contains(&later_word));
    starting
        .chain(containing)
        .take(MAX_SUGGESTIONS)
        .map(|(task, _)| task.id.clone())
        .collect()
}

fn open_tasks(tasks: &[KnownTask]) -> impl Iterator<Item = (&KnownTask, String)> {
    tasks
        .iter()
        .filter(|task| !task.done)
        .map(|task| (task, comparable(&task.title)))
}

fn comparable(title: &str) -> String {
    fold_title(&cleaned(title))
}

/// Words with one space between them, each without the invisible characters that
/// pasted text has around it. Titles are stored in NFC, so this is NFC too.
pub(super) fn cleaned(text: &str) -> String {
    text.split_whitespace()
        .map(normalize_title)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

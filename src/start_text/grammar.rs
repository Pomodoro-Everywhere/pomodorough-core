//! The words of a typed line. English words only: no client ships another
//! language, and a localized client can add its words here.
use super::known_tasks::{Wanted, cleaned};

const MINUTE_MS: i64 = 60_000;
const MINUTES_PER_HOUR: i64 = 60;
const MAX_MINUTES: i64 = crate::timer::MAX_PLAN_MS / MINUTE_MS;
/// Enough for every length and far from overflow.
const MAX_DIGITS: usize = 4;
const HOUR_UNITS: &[&str] = &["h", "hr", "hrs", "hour", "hours"];
const MINUTE_UNITS: &[&str] = &["m", "min", "mins", "minute", "minutes"];
const QUOTES: &[(char, char)] = &[
    ('"', '"'),
    ('\u{201C}', '\u{201D}'),
    ('\u{201E}', '\u{201C}'),
    ('\u{201E}', '\u{201D}'),
    ('\u{AB}', '\u{BB}'),
];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Line {
    Empty,
    Control(Control),
    Break {
        phase: Option<&'static str>,
        length_ms: Option<i64>,
    },
    Plan(Wanted),
    Focus {
        wanted: Wanted,
        length_ms: Option<i64>,
        open_ended: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Control {
    Pause,
    Resume,
    Finish,
    Cancel,
    Skip,
}

/// Reads a cleaned line. Commands come first and quotes keep
/// a title from being one. A line that is already the title of a task is that
/// task, so `50 cent` can be started without quotes once it exists.
pub(super) fn read(text: &str, is_title: impl Fn(&str) -> bool) -> Line {
    if text.is_empty() {
        return Line::Empty;
    }
    if let Some(title) = text.strip_prefix('+') {
        return Line::Plan(Wanted {
            loose: false,
            ..wanted(&cleaned(title), is_title)
        });
    }
    if let Some(command) = control(text).or_else(|| break_line(text)) {
        return command;
    }
    let (length_ms, open_ended, title) = if is_title(text) {
        (None, false, text)
    } else {
        focus_options(text)
    };
    Line::Focus {
        wanted: wanted(title, is_title),
        length_ms,
        open_ended,
    }
}

/// Quotes around a title mean the title in full. A title that itself is in
/// quotes keeps them.
fn wanted(title: &str, is_title: impl Fn(&str) -> bool) -> Wanted {
    let in_full = if is_title(title) {
        Some(title.to_owned())
    } else {
        quoted(title)
    };
    Wanted {
        loose: in_full.is_none(),
        text: in_full.unwrap_or_else(|| title.to_owned()),
    }
}

fn quoted(text: &str) -> Option<String> {
    QUOTES.iter().find_map(|(open, close)| {
        let inner = cleaned(text.strip_prefix(*open)?.strip_suffix(*close)?);
        (!inner.is_empty() && !inner.contains([*open, *close])).then_some(inner)
    })
}

fn control(text: &str) -> Option<Line> {
    let control = match text.to_lowercase().as_str() {
        "pause" => Control::Pause,
        "resume" => Control::Resume,
        "finish" => Control::Finish,
        "stop" | "cancel" => Control::Cancel,
        "skip" => Control::Skip,
        _ => return None,
    };
    Some(Line::Control(control))
}

/// `break`, `long break`, `break 10`, `10 min break`: the whole line or nothing,
/// because `break the ice` is a task.
fn break_line(text: &str) -> Option<Line> {
    let (before, left) = split_length(text);
    let (phase, left) = match first_word(left) {
        (word, left) if word == "short" => (Some("short_break"), left),
        (word, left) if word == "long" => (Some("long_break"), left),
        _ => (None, left),
    };
    let (word, left) = first_word(left);
    let (after, left) = split_length(left);
    if word != "break" || !left.is_empty() || (before.is_some() && after.is_some()) {
        return None;
    }
    Some(Line::Break {
        phase,
        length_ms: before.or(after),
    })
}

/// A length and `flow`, in either order, before the title.
fn focus_options(text: &str) -> (Option<i64>, bool, &str) {
    let (length, left) = split_length(text);
    let (word, after_flow) = first_word(left);
    if word != "flow" {
        return (length, false, left);
    }
    if length.is_some() {
        return (length, true, after_flow);
    }
    let (length, left) = split_length(after_flow);
    (length, true, left)
}

fn first_word(text: &str) -> (String, &str) {
    let (word, left) = text.split_once(' ').unwrap_or((text, ""));
    (word.to_lowercase(), left)
}

/// Takes a length off the front: `50`, `50m`, `50 min`, `2h`, `1h30`, `1 h 30 m`.
/// A number no timer can run for, as in `1984 novel`, stays in the title.
fn split_length(text: &str) -> (Option<i64>, &str) {
    let Some((minutes, left)) = minutes(text) else {
        return (None, text);
    };
    if (1..=MAX_MINUTES).contains(&minutes) && ends_word(left) {
        (Some(minutes * MINUTE_MS), left.trim_start())
    } else {
        (None, text)
    }
}

fn minutes(text: &str) -> Option<(i64, &str)> {
    let (value, unit, left) = amount(text)?;
    if unit != Unit::Hours {
        return Some((value, left));
    }
    let hours = value * MINUTES_PER_HOUR;
    match amount(left.trim_start()) {
        Some((more, unit, left))
            if unit != Unit::Hours && more < MINUTES_PER_HOUR && ends_word(left) =>
        {
            Some((hours + more, left))
        }
        _ => Some((hours, left)),
    }
}

#[derive(PartialEq, Eq)]
enum Unit {
    Hours,
    Minutes,
    Unwritten,
}

/// A whole number, the unit after it if there is one, and the text after both.
fn amount(text: &str) -> Option<(i64, Unit, &str)> {
    let after = text.trim_start_matches(|character: char| character.is_ascii_digit());
    let digits = &text[..text.len() - after.len()];
    if digits.len() > MAX_DIGITS {
        return None;
    }
    let value = digits.parse().ok()?;
    let word = after.trim_start();
    let left = word.trim_start_matches(char::is_alphabetic);
    let name = word[..word.len() - left.len()].to_lowercase();
    // `1h30` is a length. `50 m2` is 50 minutes of a task named `m2`.
    let continues =
        word.len() == after.len() && left.starts_with(|next: char| next.is_ascii_digit());
    if HOUR_UNITS.contains(&name.as_str()) && (ends_word(left) || continues) {
        Some((value, Unit::Hours, left))
    } else if MINUTE_UNITS.contains(&name.as_str()) && ends_word(left) {
        Some((value, Unit::Minutes, left))
    } else {
        Some((value, Unit::Unwritten, after))
    }
}

fn ends_word(left: &str) -> bool {
    left.is_empty() || left.starts_with(' ')
}

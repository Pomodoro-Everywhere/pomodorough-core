//! Finished focus drawn as mountains, see `LANDSCAPE.md`.
//!
//! One day shows its sessions, several spans show one mountain for each span.
//! The platform supplies the local spans because Core knows no time zone.
mod terrain;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::CoreError;
use crate::strict_json::shape::{Field, Shape};
use crate::timer::{HistoryItem, format_time, parse_time, validate_history};
use terrain::{Mountain, Point, SPAN, Terrain};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// A civil day with a clock change. The read model accepts the same lengths.
const DAY_MS: std::ops::RangeInclusive<i64> = 22 * HOUR_MS..=26 * HOUR_MS;
/// A month with a clock change.
const MAX_SPAN_MS: i64 = 31 * 24 * HOUR_MS + 2 * HOUR_MS;
/// More mountains than two months of days no longer read as mountains.
const MAX_SPANS: usize = 62;
/// A day with little work still shows a working day around it.
const MIN_WINDOW_HOURS: i64 = 8;
/// Land in front of the first mountain, so that its near side shows.
const LEAD_MS: i64 = 30 * MINUTE_MS;
/// Focus time that makes a mountain half as high as the picture.
const HALF_HEIGHT_SESSION_MS: i64 = 40 * MINUTE_MS;
const HALF_HEIGHT_DAY_MS: i64 = 3 * HOUR_MS;

const REQUEST: Shape = Shape::Record(&[
    Field::required("spans", Shape::Array(&SPAN_SHAPE)),
    Field::required("history", Shape::Array(&Shape::Object)),
]);
const SPAN_SHAPE: Shape = Shape::Record(&[
    Field::required("start", Shape::String),
    Field::required("end", Shape::String),
]);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    spans: Vec<SpanInput>,
    history: Vec<HistoryItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpanInput {
    start: String,
    end: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Landscape<'a> {
    schema_version: u8,
    window: Window,
    near: Vec<Point>,
    far: Vec<Point>,
    peaks: Vec<Peak<'a>>,
}

#[derive(Serialize)]
struct Window {
    start: String,
    end: String,
}

#[derive(Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum Peak<'a> {
    Session {
        x: i64,
        y: i64,
        history_id: &'a str,
        started_at: Option<&'a str>,
        ended_at: &'a str,
        elapsed_ms: i64,
    },
    Span {
        x: i64,
        y: i64,
        span: usize,
        sessions: usize,
        elapsed_ms: i64,
        longest_history_id: &'a str,
    },
}

/// A span of time in Unix milliseconds. The end is not part of it.
#[derive(Clone, Copy)]
struct Span {
    start: i64,
    end: i64,
}

impl Span {
    fn length(self) -> i64 {
        self.end - self.start
    }
}

/// A finished row that ended in the span with index `group`.
struct Run<'a> {
    row: &'a HistoryItem,
    group: usize,
    /// Finer than `span`: two sessions can end in one millisecond.
    ended: DateTime<Utc>,
    span: Span,
    recorded_start: Option<&'a str>,
    ended_at: &'a str,
    elapsed_ms: i64,
}

pub(crate) fn plan_v1_json(raw: &str) -> Result<String, CoreError> {
    let input: Request = crate::strict_json::decode_record(raw, &REQUEST)?;
    let spans = local_spans(&input.spans)?;
    validate_history(&input.history)?;
    let mut runs = Vec::new();
    for row in &input.history {
        runs.extend(run(row, &spans)?);
    }
    runs.sort_by(|a, b| (a.ended, &a.row.id).cmp(&(b.ended, &b.row.id)));
    let landscape = match spans.as_slice() {
        [day] if DAY_MS.contains(&day.length()) => sessions(*day, &runs),
        _ => ridge(&spans, &runs),
    };
    Ok(serde_json::to_string(&landscape)?)
}

fn local_spans(input: &[SpanInput]) -> Result<Vec<Span>, CoreError> {
    let invalid = || CoreError::InvalidInput("invalid landscape spans".into());
    if input.is_empty() || input.len() > MAX_SPANS {
        return Err(invalid());
    }
    let mut spans: Vec<Span> = Vec::with_capacity(input.len());
    for item in input {
        let span = Span {
            start: parse_time(&item.start)?.timestamp_millis(),
            end: parse_time(&item.end)?.timestamp_millis(),
        };
        let ordered = spans.last().is_none_or(|last| last.end <= span.start);
        if !ordered || !(*DAY_MS.start()..=MAX_SPAN_MS).contains(&span.length()) {
            return Err(invalid());
        }
        spans.push(span);
    }
    Ok(spans)
}

/// Completed focus makes a mountain, as it makes the totals. A break makes a
/// valley when it ran at all. A row belongs to the span in which it ended.
fn run<'a>(row: &'a HistoryItem, spans: &[Span]) -> Result<Option<Run<'a>>, CoreError> {
    let elapsed_ms = row.counted_elapsed_ms();
    let counts = if row.phase == "focus" {
        row.status == "completed"
    } else {
        elapsed_ms > 0
    };
    if !counts {
        return Ok(None);
    }
    let ended_at = row.recorded_end()?;
    let ended = parse_time(ended_at)?;
    let end = ended.timestamp_millis();
    let group = spans.partition_point(|span| span.end <= end);
    let Some(bounds) = spans.get(group).filter(|bounds| bounds.start <= end) else {
        return Ok(None);
    };
    let recorded_start = match row.started_at.as_deref() {
        Some(value) if parse_time(value)?.timestamp_millis() <= end => Some(value),
        _ => None,
    };
    let start = match recorded_start {
        Some(value) => parse_time(value)?.timestamp_millis(),
        None => end - elapsed_ms,
    };
    let span = Span {
        start: start.max(bounds.start),
        end,
    };
    Ok(Some(Run {
        row,
        group,
        ended,
        span,
        recorded_start,
        ended_at,
        elapsed_ms,
    }))
}

fn sessions<'a>(day: Span, runs: &[Run<'a>]) -> Landscape<'a> {
    let window = working_hours(day, runs);
    let place = |at: i64| (at - window.start) * SPAN / window.length();
    let middle = |run: &Run| place(run.span.start + run.span.length() / 2);
    let (focus, breaks): (Vec<_>, Vec<_>) = runs.iter().partition(|run| run.row.phase == "focus");
    let valleys: Vec<_> = breaks.iter().map(|run| middle(run)).collect();
    let mountains = focus.iter().map(|run| {
        let reach = (place(run.span.end) - place(run.span.start)) * 3 / 4 + 600;
        Mountain {
            summit: middle(run),
            height: height(run.elapsed_ms, HALF_HEIGHT_SESSION_MS),
            left: reach,
            right: reach,
            mirrored: run.row.id.bytes().fold(0, |sum, byte| sum ^ byte) & 1 == 1,
        }
        .between(&valleys)
    });
    let terrain = Terrain::new(mountains.collect());
    let peaks = focus.iter().zip(terrain.summits());
    let peaks = peaks.map(|(run, [x, y])| Peak::Session {
        x,
        y,
        history_id: &run.row.id,
        started_at: run.recorded_start,
        ended_at: run.ended_at,
        elapsed_ms: run.elapsed_ms,
    });
    landscape(window, &terrain, peaks.collect())
}

/// Whole hours from the first run to the last, and at least a working day. A
/// day without focus or breaks keeps all its hours.
fn working_hours(day: Span, runs: &[Run]) -> Span {
    let first = runs.iter().map(|run| run.span.start).min();
    let (Some(first), Some(last)) = (first, runs.last()) else {
        return day;
    };
    let start = day.start + (first - LEAD_MS - day.start).max(0) / HOUR_MS * HOUR_MS;
    let hours = (last.span.end - start + HOUR_MS - 1) / HOUR_MS;
    let end = (start + hours.max(MIN_WINDOW_HOURS) * HOUR_MS).min(day.end);
    Span {
        start: start.min(end - MIN_WINDOW_HOURS * HOUR_MS),
        end,
    }
}

fn ridge<'a>(spans: &[Span], runs: &[Run<'a>]) -> Landscape<'a> {
    let count = spans.len() as i64;
    let mut mountains = Vec::new();
    let mut facts = Vec::new();
    for group in runs.chunk_by(|a, b| a.group == b.group) {
        let focus = || group.iter().filter(|run| run.row.phase == "focus");
        let longest = focus().rev().max_by_key(|run| run.elapsed_ms);
        let Some(longest) = longest else { continue };
        let (span, elapsed_ms) = (longest.group, focus().map(|run| run.elapsed_ms).sum());
        let days = (spans[span].length() + 12 * HOUR_MS) / (24 * HOUR_MS);
        mountains.push(Mountain {
            summit: (2 * span as i64 + 1) * SPAN / (2 * count),
            height: height(elapsed_ms, days * HALF_HEIGHT_DAY_MS),
            left: SPAN * 5 / (4 * count),
            right: SPAN * 5 / (4 * count),
            mirrored: (spans[span].start / (24 * HOUR_MS)) % 2 == 1,
        });
        facts.push((span, focus().count(), elapsed_ms, longest.row.id.as_str()));
    }
    let terrain = Terrain::new(mountains);
    let peaks = facts.into_iter().zip(terrain.summits());
    let peaks = peaks.map(|(fact, [x, y])| {
        let (span, sessions, elapsed_ms, longest_history_id) = fact;
        Peak::Span {
            x,
            y,
            span,
            sessions,
            elapsed_ms,
            longest_history_id,
        }
    });
    let window = Span {
        start: spans[0].start,
        end: spans[spans.len() - 1].end,
    };
    landscape(window, &terrain, peaks.collect())
}

fn landscape<'a>(window: Span, terrain: &Terrain, peaks: Vec<Peak<'a>>) -> Landscape<'a> {
    let instant =
        |ms: i64| format_time(&DateTime::<Utc>::from_timestamp_millis(ms).unwrap_or_default());
    Landscape {
        schema_version: 1,
        window: Window {
            start: instant(window.start),
            end: instant(window.end),
        },
        near: terrain.near(),
        far: terrain.far(),
        peaks,
    }
}

/// More focus is always higher, and no amount of it reaches the top.
fn height(elapsed_ms: i64, half_height_ms: i64) -> i64 {
    elapsed_ms * SPAN / (elapsed_ms + half_height_ms)
}

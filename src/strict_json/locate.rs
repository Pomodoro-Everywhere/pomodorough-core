//! Names the JSON path of a missing or unknown field after an operation
//! failed with Serde's text.
//!
//! Serde reports `missing field` and `unknown field` without the object that
//! holds the field, and operations decode nested objects at many depths and
//! sites. `operation_error` finds that object from the outside: it changes one
//! candidate path of the operation input at a time and runs the operation
//! again (`Retry`). A candidate path is every object at one rendered path
//! (array elements share `[]`), changed together. A missing field is added as
//! null and, separately, as an empty string; an unknown field is removed. A
//! candidate that answers the original fault after either change, or that
//! answers the matching opposite fault for the field itself, does not own it.
//! The owner is the one candidate whose change answers success or a
//! null-value error at the field's own path, or else the one candidate whose
//! change answers anything new. Every other error, a fault that no single
//! candidate explains, and a fault at the input root keep Serde's text, so the
//! root field errors that R55-C07 pinned stay byte-identical. Valid inputs
//! never reach this module.
//!
//! What is bounded: the input length (`memory::LOCATED_INPUT_LIMIT`), the
//! number of candidate paths (`CANDIDATE_LIMIT`), the operation runs and the
//! bytes they read and change (`LOCATE_BUDGET`), and the wasm32 memory of the
//! located answer as a whole (`memory::LOCATED_PEAK_BUDGET`): the input, the
//! parsed `Value` (estimated by `scan::value_bytes` before the parse) and one
//! rerun charged by the shape of the parsed value, since the failed run
//! stopped at its fault and the rerun does not. What is not: native memory,
//! about 1.5 times the wasm32 size, which no cap limits. A fault that Serde
//! reports at a key of the input root, named nowhere else in the input,
//! keeps Serde's text without a parse.
//!
//! A located path names Serde's first fault, which need not be the field a
//! caller changed. A `clock.observe.v1` desktop state without `mode`
//! decodes as the default mode, so its answer names
//! `state.sample.uncertaintyMs` (pinned by
//! `a_desktop_clock_without_state_mode_names_the_sample_field_serde_reports`).
use serde_json::{Map, Value};

use crate::CoreError;

mod candidates;
mod change;
mod memory;
mod scan;

use candidates::{Bounds, Candidate, Candidates};
use change::fixed_answer;

/// Runs the operation on a changed copy of its input and returns its error
/// text (`answer_text`), or `None` when it succeeds.
pub(crate) type Retry<'a> = &'a dyn Fn(&Value) -> Option<String>;

/// More candidate paths than this keep Serde's text. The walk stops at the
/// first path past the limit, so such an input costs one parse and at most
/// one walk, and no rerun. Inside the limit one error costs at most
/// `planned_runs` operation runs: one rerun that reproduces the fault, then
/// per candidate path one run for an unknown field, or up to three for a
/// missing one (`null` fill, `""` fill, map probe), so at most
/// `1 + 3 * CANDIDATE_LIMIT` = 193 runs.
///
/// Every located answer pays these reruns, so a small input with a deep
/// missing field answers 16 to 18 times slower than Serde's text: 22.0
/// against 1.3 ms natively for a 30-level chain (R55-C13 r2 verification).
/// That is the price of a one-off error path; do not add runs per path.
const CANDIDATE_LIMIT: usize = 64;

/// The most bytes that locating one fault may cost, or Serde's text is kept
/// before any rerun. The cost is the rerun text (the parsed input serialized
/// again, as `Retry` sees it) times `planned_runs`, plus what every change
/// allocates in the parsed input (`FILLED_OBJECT_BYTES` and the field's
/// name per filled object, `REMOVED_OBJECT_BYTES` per emptied one, for each
/// run that changes it), plus the bytes of every rendered path.
///
/// This bounds time and the text that reruns read, not peak memory. Below
/// `memory::LOCATED_INPUT_LIMIT` it can bind only for a missing field with
/// 28 or more candidate paths, or for many changed objects or long rendered
/// paths. Memory is bounded by `memory::LOCATED_PEAK_BUDGET`, which charges
/// each rerun as a valid run of the operation, not as the failed run.
const LOCATE_BUDGET: usize = 8 * 1024 * 1024;

/// Bytes one filled object may allocate during a rerun: an empty object
/// allocates a B-tree leaf for its first key (632 bytes on 64-bit targets,
/// about 400 on wasm32), and the undo record keeps what the fill replaced. A
/// fixed number keeps native and WASM answers the same.
const FILLED_OBJECT_BYTES: usize = 640;

/// Bytes one object whose unknown field is removed keeps during a rerun:
/// the undo record that holds the removed value.
const REMOVED_OBJECT_BYTES: usize = 40;

/// The walk stops past `CANDIDATE_LIMIT` paths, or once its rendered paths
/// alone cost more than `LOCATE_BUDGET`.
const WALK_BOUNDS: Bounds = Bounds {
    paths: CANDIDATE_LIMIT,
    rendered: LOCATE_BUDGET,
};

/// A key no request schema names, added to tell a map from a struct.
const PROBE_KEY: &str = "\u{1}locate";

const SERDE_PREFIX: &str = "invalid shared-core JSON: ";

/// Operations that report a Serde error inside an `InvalidInput` message keep
/// their own text before it; only these recovery wrappers are shaped.
const WRAPPER_SUFFIX: &str = "requires recovery: ";

enum Fault<'a> {
    Missing(&'a str),
    /// Serde names an unexpected key as an unknown field, an unknown variant
    /// of an enum-keyed map, or an invalid field identifier string.
    Unknown(Unknown),
}

#[derive(Clone, Copy, PartialEq)]
enum Unknown {
    Field,
    Variant,
    /// `invalid value: string "key", expected ...` also reports bad string
    /// values, so only a change that answers success or a null-value error
    /// names the key.
    Identifier,
}

/// The candidates of one reproduced fault and how to run the operation.
struct Search<'a> {
    found: Candidates,
    fault: &'a Fault<'a>,
    serde: &'a str,
    original: &'a str,
    retry: Retry<'a>,
}

/// How fixing the fault at one candidate changed the operation's answer.
#[derive(PartialEq)]
enum Change {
    /// The same answer, or the same fault reported for the changed field
    /// itself (Serde's or the shape validator's unknown or missing field).
    None,
    /// Success, or a null-value error at the field's own path.
    Named,
    Other,
}

/// Returns `error` with a missing or unknown field below the input root
/// named by its path, or `error` unchanged.
pub(crate) fn operation_error(input: &str, error: CoreError, retry: Retry<'_>) -> CoreError {
    let original = answer_text(&error);
    let Some((wrapper, serde)) = split_fault(&original) else {
        return error;
    };
    let Some(fault) = Fault::parse(serde) else {
        return error;
    };
    if !worth_parsing(input, &error, wrapper, &fault, serde) {
        return error;
    }
    let Ok(mut value) = super::parse(input) else {
        return error;
    };
    let Some(message) = shaped(&mut value, input, &original, serde, &fault, retry) else {
        return error;
    };
    match wrapper {
        None => CoreError::InvalidInput(message),
        Some(wrapper) => {
            CoreError::InvalidInput(format!("{wrapper}{}", CoreError::InvalidInput(message)))
        }
    }
}

/// Whether parsing the input could locate the fault: the input fits the
/// length limit and the memory budget, and Serde did not report the fault
/// at a root key, whose answer is Serde's text anyway.
fn worth_parsing(
    input: &str,
    error: &CoreError,
    wrapper: Option<&str>,
    fault: &Fault<'_>,
    serde: &str,
) -> bool {
    if !memory::parse_fits(input) {
        return false;
    }
    !(wrapper.is_none() && reported_at_root(input, error, fault, serde))
}

/// Whether Serde's position puts an unknown key fault at a key of the input
/// root that the fault names, and no other string of the input decodes to
/// that key. A missing field is not checked: Serde reports it past the
/// closing brace of whatever it buffered, which for flattened or tagged
/// structs is the root's end too.
///
/// A decode of the whole input reports such a position for the root's own
/// fault. A decode of a substring reports positions inside that substring,
/// which can land on a root key by chance: `clock.observe.v1` decodes
/// `state` as its own text, so `state`'s first key sits at the column of the
/// root's first key (R55-C13 r3 verification, L2). A substring decode can
/// only name a key that the substring holds, so a key that one string of
/// the whole input decodes to is the root's own. Strings are decoded, so a
/// copy written with escapes counts too (R55-C13 r4 verification, L1).
/// `shaped` keeps Serde's text without a run for any fault that only the
/// root can hold; this check saves the parse when the position already
/// shows it.
fn reported_at_root(input: &str, error: &CoreError, fault: &Fault<'_>, serde: &str) -> bool {
    let Fault::Unknown(kind) = fault else {
        return false;
    };
    let text = error.to_string();
    let Some((_, line, column)) = split_position(&text) else {
        return false;
    };
    let (Ok(line), Ok(column)) = (line.parse(), column.parse()) else {
        return false;
    };
    scan::root_key_before(input, line, column)
        .is_some_and(|key| kind.names(serde, &key) && scan::decoded_copies(input, &key) == 1)
}

/// An error's text without the text position that `from_str` appends.
pub(crate) fn answer_text(error: &CoreError) -> String {
    let text = error.to_string();
    match split_position(&text) {
        Some((head, _, _)) => head.to_owned(),
        None => text,
    }
}

/// Splits ` at line L column C` off the end of an error text.
fn split_position(text: &str) -> Option<(&str, &str, &str)> {
    let (head, position) = text.rsplit_once(" at line ")?;
    let (line, column) = position.split_once(" column ")?;
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    (digits(line) && digits(column)).then_some((head, line, column))
}

/// Splits an answer into the recovery wrapper text (inside `InvalidInput`)
/// and Serde's message, when the answer is a Serde error.
fn split_fault(answer: &str) -> Option<(Option<&str>, &str)> {
    if let Some(serde) = answer.strip_prefix(SERDE_PREFIX) {
        return Some((None, serde));
    }
    let message = answer.strip_prefix("invalid shared-core input: ")?;
    let (wrapper, serde) = message.split_once(SERDE_PREFIX)?;
    wrapper
        .ends_with(WRAPPER_SUFFIX)
        .then_some((Some(wrapper), serde))
}

/// Operation runs per candidate path that `owner` may try.
fn runs_per_path(fault: &Fault<'_>) -> usize {
    match fault {
        Fault::Missing(_) => 3,
        Fault::Unknown(_) => 1,
    }
}

/// The most operation runs that one error costs with `paths` candidate
/// paths: the reproducing rerun and every change `owner` may try.
fn planned_runs(fault: &Fault<'_>, paths: usize) -> usize {
    1 + runs_per_path(fault) * paths
}

/// What locating one fault reads and allocates, in bytes.
struct Cost {
    /// What every change allocates in the parsed input, plus the rendered
    /// paths.
    fixed: usize,
    /// The rerun text, the parsed input serialized again.
    text: usize,
}

/// The cost of locating the fault in `found`, when it is at most
/// `LOCATE_BUDGET`. The rerun text, `text_len` of the parsed input, is
/// measured only once the changes and rendered paths fit; tests count when
/// it is measured.
fn within_budget(
    fault: &Fault<'_>,
    found: &Candidates,
    text_len: impl FnOnce() -> Option<usize>,
) -> Option<Cost> {
    let changed = found.list.iter().fold(0_usize, |bytes, candidate| {
        let object = match fault {
            Fault::Missing(_) => FILLED_OBJECT_BYTES + candidate.field.len(),
            Fault::Unknown(_) => REMOVED_OBJECT_BYTES,
        };
        bytes.saturating_add(candidate.objects.saturating_mul(object))
    });
    let fixed = changed
        .saturating_mul(runs_per_path(fault))
        .saturating_add(found.rendered);
    if fixed > LOCATE_BUDGET {
        return None;
    }
    let text = text_len()?;
    let runs = planned_runs(fault, found.list.len());
    (text.saturating_mul(runs).saturating_add(fixed) <= LOCATE_BUDGET)
        .then_some(Cost { fixed, text })
}

/// The length of `value`'s JSON text, counted without building it. Writing
/// a `Value` to a writer that never fails cannot fail; if it did, the input
/// is treated as over the budget.
fn text_len(value: &Value) -> Option<usize> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).ok()?;
    Some(count.0)
}

fn shaped(
    value: &mut Value,
    input: &str,
    original: &str,
    serde: &str,
    fault: &Fault<'_>,
    retry: Retry<'_>,
) -> Option<String> {
    let found = candidates::find(value, fault, serde, &WALK_BOUNDS).ok()?;
    // A fault that only the root can hold keeps Serde's text whichever
    // candidate owns it, so it is not worth a run. This covers root faults
    // whose text has no position for `reported_at_root` to read.
    if found.list.iter().all(|candidate| candidate.at_root) {
        return None;
    }
    let cost = within_budget(fault, &found, || text_len(value))?;
    if !memory::rerun_fits(input, cost.fixed, cost.text) {
        return None;
    }
    // The rerun must reproduce the fault before changes can move it.
    if retry(value).as_deref() != Some(original) {
        return None;
    }
    let search = Search {
        found,
        fault,
        serde,
        original,
        retry,
    };
    let owner = &search.found.list[owner(value, &search)?];
    if owner.at_root {
        return None;
    }
    let label = match fault {
        Fault::Missing(_) => "missing required JSON field",
        Fault::Unknown(_) => "unknown JSON field",
    };
    Some(format!("{label} {}", owner.path))
}

impl<'a> Fault<'a> {
    fn parse(serde: &'a str) -> Option<Self> {
        if let Some(field) = serde
            .strip_prefix("missing field `")
            .and_then(|rest| rest.strip_suffix('`'))
        {
            return Some(Self::Missing(field));
        }
        let unknown = [
            ("unknown field `", Unknown::Field),
            ("unknown variant `", Unknown::Variant),
            ("invalid value: string \"", Unknown::Identifier),
        ];
        unknown
            .into_iter()
            .find(|(prefix, _)| serde.starts_with(prefix))
            .map(|(_, kind)| Self::Unknown(kind))
    }

    /// The field this object could hold the fault for, if any.
    fn field<'v>(&self, object: &'v Map<String, Value>, serde: &str) -> Option<&'v str>
    where
        'a: 'v,
    {
        let kind = match self {
            Self::Missing(field) => return (!object.contains_key(*field)).then_some(*field),
            Self::Unknown(kind) => *kind,
        };
        object
            .keys()
            .map(String::as_str)
            .find(|key| kind.names(serde, key))
    }
}

impl Unknown {
    /// Whether Serde's text reports `key` as this kind of unknown key. A key
    /// holding a backtick or quote could also match a shorter key's prefix;
    /// the single-owner rule then keeps Serde's text.
    fn names(self, serde: &str, key: &str) -> bool {
        match self {
            Self::Field => quotes(serde, "unknown field `", key),
            Self::Variant => quotes(serde, "unknown variant `", key),
            Self::Identifier => {
                serde.starts_with(&format!("invalid value: string {key:?}, expected "))
            }
        }
    }
}

/// Whether `serde` starts with `prefix`, `key` and "`, ".
fn quotes(serde: &str, prefix: &str, key: &str) -> bool {
    serde
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(key))
        .is_some_and(|rest| rest.starts_with("`, "))
}

/// The one candidate that owns the fault: the only `Change::Named` one, or
/// else the only one that changed the answer at all, in rendered-path order.
/// A second `Named` candidate ends the search.
fn owner(value: &mut Value, search: &Search<'_>) -> Option<usize> {
    let mut owners = Owners::new(search.fault);
    for index in search.found.in_path_order() {
        let candidate = &search.found.list[index];
        let field = candidate.field.as_str();
        let answer = fixed_answer(value, search, index, field, &Value::Null);
        if moved(&answer, candidate, search) == Change::None {
            continue;
        }
        let change = classify(&answer, candidate);
        if !owners.decides(&change) || !confirmed(value, search, index, &answer) {
            continue;
        }
        if !owners.add(change, index) {
            return None;
        }
    }
    owners.chosen()
}

/// The confirmed candidates whose change moved the answer.
struct Owners {
    /// An invalid identifier is named only by a `Named` change.
    identifier: bool,
    named: Vec<usize>,
    other: Vec<usize>,
}

impl Owners {
    fn new(fault: &Fault<'_>) -> Self {
        Self {
            identifier: matches!(fault, Fault::Unknown(Unknown::Identifier)),
            named: Vec::new(),
            other: Vec::new(),
        }
    }

    /// Whether confirming this change could still decide the owner. A change
    /// that can only be `Other` cannot once a candidate is `Named`, two are
    /// `Other`, or the fault is an invalid identifier, so it costs no runs.
    fn decides(&self, change: &Change) -> bool {
        *change == Change::Named
            || !(self.identifier || !self.named.is_empty() || self.other.len() > 1)
    }

    /// Adds a confirmed candidate; false once two are `Named`.
    fn add(&mut self, change: Change, candidate: usize) -> bool {
        match change {
            Change::Named => self.named.push(candidate),
            _ => self.other.push(candidate),
        }
        self.named.len() < 2
    }

    fn chosen(self) -> Option<usize> {
        let chosen = if self.named.is_empty() {
            self.other
        } else {
            self.named
        };
        (chosen.len() == 1).then(|| chosen[0])
    }
}

/// `Change::Named` for success or a null-value or shape error at the field's
/// own path, else `Change::Other`.
fn classify(answer: &Option<String>, candidate: &Candidate) -> Change {
    let Some(text) = answer else {
        return Change::Named;
    };
    let null_value = format!("{SERDE_PREFIX}invalid type: null, ");
    if text.contains(&null_value) || text.contains(&format!("{} must be a JSON ", candidate.path)) {
        return Change::Named;
    }
    Change::Other
}

/// A missing field's `null` fill counts only when an empty-string fill also
/// moves the answer and a probe key answers differently: an object that
/// answers the same for any added key is a map whose values were checked,
/// not the struct that owns the missing field. An unknown field's removal
/// needs no second run.
fn confirmed(
    value: &mut Value,
    search: &Search<'_>,
    index: usize,
    answer: &Option<String>,
) -> bool {
    if !matches!(search.fault, Fault::Missing(_)) {
        return true;
    }
    let candidate = &search.found.list[index];
    let field = candidate.field.as_str();
    let text = Value::String(String::new());
    let typed = fixed_answer(value, search, index, field, &text);
    if moved(&typed, candidate, search) == Change::None {
        return false;
    }
    fixed_answer(value, search, index, PROBE_KEY, &Value::Null) != *answer
}

/// `Change::None` when the answer still reports the fault, else `Other`.
fn moved(answer: &Option<String>, candidate: &Candidate, search: &Search<'_>) -> Change {
    match answer {
        Some(text) if text == search.original || is_rival(text, candidate, search.fault) => {
            Change::None
        }
        _ => Change::Other,
    }
}

/// The opposite fault for the changed field itself: Serde's text, or a shaped
/// message whose path ends with the candidate's path (a validator may name
/// the input root with a label, as `legacy dependency plan.` does).
fn is_rival(answer: &str, candidate: &Candidate, fault: &Fault<'_>) -> bool {
    let field = &candidate.field;
    let (serde, shaped) = match fault {
        Fault::Missing(_) => (
            format!("{SERDE_PREFIX}unknown field `{field}`, "),
            "unknown JSON field ",
        ),
        Fault::Unknown(_) => (
            format!("{SERDE_PREFIX}missing field `{field}`"),
            "missing required JSON field ",
        ),
    };
    if answer.contains(&serde) {
        return true;
    }
    let Some((_, path)) = answer.rsplit_once(shaped) else {
        return false;
    };
    path == candidate.path
        || path
            .strip_suffix(candidate.path.as_str())
            .is_some_and(|label| label.ends_with('.'))
}

#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod candidate_tests;
#[cfg(test)]
mod prescan_tests;
#[cfg(test)]
mod tests;

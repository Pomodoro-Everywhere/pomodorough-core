//! The wasm32 memory that locating one fault may take, charged from the
//! input text alone so that native and WASM answers stay equal.
//!
//! While `operation_error` locates a fault, three things are alive at once:
//! the input itself (`INPUT_COPIES`), the parsed `Value` with its undo
//! records, and one rerun of the whole operation on the changed `Value`'s
//! text. The failed run that came before stopped at its first fault, so it
//! says nothing about the rerun: with the fault removed, the rerun decodes
//! and runs everything a valid input would. A valid run's memory follows the
//! shape of its input more than its length: an operation that clones a
//! nested `Value` pays for each B-tree leaf of it again. Each rerun is
//! therefore charged by shape, `RERUN_CLONE_FACTOR` times the parsed-value
//! estimate plus the text, and by length, `RERUN_FLOOR_PER_TEXT_BYTE` per
//! text byte, whichever is larger. The sum must fit `LOCATED_PEAK_BUDGET`,
//! and the input must be at most `LOCATED_INPUT_LIMIT` bytes, or Serde's
//! text is kept.
//!
//! Measured as wasm32 memory growth of valid runs on fresh instances of the
//! rework 4 build, whose valid runs never reach the locator (R55-C13 rework
//! 5 self-search, `scratch/r55/fix/R55-C13-r5/tools/selfsearch.mjs`): 1074
//! valid bases of 32 operations; at every array and object site, at any
//! depth, the site was filled, replaced, given new keys or a new `extension`
//! with 39 fillers (numbers, literals, short strings, empty and nested
//! arrays to 100 levels, objects nested to 100 levels under `"a"` and `""`,
//! wide objects of 11 to 16 keys), and arrays were grown by copies of their
//! own elements made unique, at 64, 128 and 256 KiB. 22321 combinations of
//! 29 operations stayed valid; the other 3 take no array or object. The
//! heaviest per input byte was `workspace.legacyDependencyPlan.v1` with
//! objects nested 100 deep under `""` in a timer dependency's `extension`,
//! at 839 bytes per input byte, then `workspace.ownershipPlan.v1` and
//! `workspace.completionMutation.v1` (730 to 747), `bootstrap.workspacePlan.v1`
//! and `workspace.intent.v1` (569 to 572), `workspace.legacyPreferences.v1`
//! and `reconcile.rebase.v3` (494 to 497). Against the parsed-value estimate
//! the heaviest was 13.3 (valid runs minus their text, per estimated byte):
//! `reconcile.rebase.v3` with its history grown by unique copies, then wide
//! objects of empty objects in `workspace.legacyDependencyPlan.v1` and
//! `timer.reduce.v1` commands grown by unique copies (11.8 to 11.9); objects
//! nested 100 deep stayed at 10.3. The ratio held from 64 to 256 KiB.

use super::scan;

/// The most wasm32 bytes that a located answer may charge: the input copies,
/// the parsed `Value`, the bytes every change and rendered path allocates,
/// and one rerun. 64 MiB below the 256 MiB WASM memory cap, which leaves room
/// for the instance's own memory and for an operation heavier per byte than
/// any measured one. Bytes count the same natively, so native and WASM
/// answers stay equal; native memory is about 1.5 times as large.
pub(super) const LOCATED_PEAK_BUDGET: usize = 192 * 1024 * 1024;

/// The longest input that may be located, in bytes. A backstop for shapes
/// heavier than any the charge was measured on: the heaviest measured shape
/// (839 bytes per input byte for its valid run, 940 with the input copies,
/// the parsed `Value` and the rerun text) takes 92 MB at this length, so
/// twice it still fits `LOCATED_PEAK_BUDGET`. Real requests are kilobytes;
/// a longer input keeps Serde's text without a parse.
pub(super) const LOCATED_INPUT_LIMIT: usize = 96 * 1024;

/// The input copies alive while a fault is located: the WASM ABI's buffer
/// and the copy that `pomodorough_dispatch` decodes.
const INPUT_COPIES: usize = 2;

/// What one rerun may allocate per byte of the parsed-value estimate,
/// beside its text: 1.5 times the measured 13.3.
const RERUN_CLONE_FACTOR: usize = 20;

/// What one rerun may allocate per byte of its text, at least: the rework 4
/// charge, measured on valid runs whose arrays were grown by their own
/// elements and whose strings were padded, at up to 69.1 per byte.
const RERUN_FLOOR_PER_TEXT_BYTE: usize = 72;

/// What one located answer keeps alive, in bytes.
pub(super) struct Located {
    /// The input text.
    pub(super) input: usize,
    /// The parsed-value estimate of the input (`scan::value_bytes`).
    pub(super) value: usize,
    /// What every change allocates in the parsed input, plus the rendered
    /// paths.
    pub(super) fixed: usize,
    /// The rerun text, the parsed input serialized again.
    pub(super) text: usize,
}

impl Located {
    /// The charged peak, or `None` past `usize::MAX`.
    ///
    /// The rerun text's own parsed value is at most the input's estimate
    /// plus the changes: serde_json writes no whitespace and no escape longer
    /// than the input's, numbers live inside their `Value`, and a change adds
    /// at most what `fixed` charges for it.
    pub(super) fn peak(&self) -> Option<usize> {
        let floor = self.text.checked_mul(RERUN_FLOOR_PER_TEXT_BYTE)?;
        let shape = self
            .value
            .checked_add(self.fixed)?
            .checked_mul(RERUN_CLONE_FACTOR)?
            .checked_add(self.text)?;
        self.input
            .checked_mul(INPUT_COPIES)?
            .checked_add(self.value)?
            .checked_add(self.fixed)?
            .checked_add(floor.max(shape))
    }

    fn fits(&self) -> bool {
        self.peak().is_some_and(|peak| peak <= LOCATED_PEAK_BUDGET)
    }
}

/// Whether the input may be parsed: it is at most `LOCATED_INPUT_LIMIT`
/// bytes, and its charge fits with a rerun text as long as the input and no
/// changes. A rerun text shorter than the input (whitespace) can only have
/// fitted too; a longer one, and the changes, are checked by `rerun_fits`
/// after the parse.
pub(super) fn parse_fits(input: &str) -> bool {
    input.len() <= LOCATED_INPUT_LIMIT && rerun_fits(input, 0, input.len())
}

/// Whether the located peak fits `LOCATED_PEAK_BUDGET` once the rerun text
/// is `text` bytes long and the changes and rendered paths allocate
/// `fixed` bytes. The peak only grows with the value, so the cheaper bound
/// decides first; the answer is the count's either way.
pub(super) fn rerun_fits(input: &str, fixed: usize, text: usize) -> bool {
    let located = |value| Located {
        input: input.len(),
        value,
        fixed,
        text,
    };
    located(scan::value_bytes_bound(input)).fits()
        || located(scan::value_bytes(input, LOCATED_PEAK_BUDGET)).fits()
}

#[cfg(test)]
mod tests;

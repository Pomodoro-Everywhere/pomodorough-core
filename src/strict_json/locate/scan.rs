//! One cheap pass over the input text, made before the locator builds a
//! `Value`: what that `Value` would allocate on wasm32, and which root key a
//! Serde error position follows.
//!
//! The pass reads tokens only. It does not validate the text: an input that
//! is not JSON fails the strict parse that follows, so any estimate for it
//! keeps Serde's text either way.

/// `size_of::<serde_json::Value>()` on wasm32: one array element.
const VALUE_BYTES: usize = 24;

/// A B-tree leaf of `serde_json::Map` on wasm32: 11 values of 24 bytes, 11
/// keys of 12, the parent pointer and two counters (404 bytes), padded to
/// the 8-byte alignment of `Value`. A wasm32 allocation trace of the parse
/// requests 408 bytes per leaf (R55-C13 r3 verification, L3).
const LEAF_BYTES: usize = 408;

/// A B-tree internal node on wasm32: a leaf and 12 edge pointers.
const INTERNAL_BYTES: usize = 456;

/// The most keys one B-tree leaf holds.
const LEAF_KEYS: usize = 11;

/// The fewest keys a split leaf keeps, so an object with more than
/// `LEAF_KEYS` members has at most `members / SPLIT_KEYS` leaves and
/// internal nodes past its first node.
const SPLIT_KEYS: usize = 5;

/// The first capacity of a `Vec` of `Value`s; each later growth doubles it.
const FIRST_CAPACITY: usize = 4;

/// The most nested arrays and objects that serde_json accepts; one more
/// fails the parse with `recursion limit exceeded`.
pub(super) const NESTING_LIMIT: usize = 127;

/// The wasm32 bytes that parsing `input` into a `Value` would allocate,
/// counted until they pass `limit`, so an input far over the limit costs a
/// scan of only its first part. Text nested past `NESTING_LIMIT` counts as
/// `usize::MAX`, as the parse would fail.
///
/// Every string and key of `n > 0` raw bytes is one allocation of `n`
/// bytes. An array of `k > 0` elements counts every capacity it grew
/// through: freed buffers are rarely reused while the parse grows the next
/// one, so the memory a parse takes from the host follows the sum. An
/// object counts one node, or one node per `SPLIT_KEYS` members once it
/// splits. Numbers, literals and empty containers live inside their
/// `Value`. Each allocation is charged as the wasm32 allocator lays it out
/// (`allocation`).
pub(super) fn value_bytes(input: &str, limit: usize) -> usize {
    let text = input.as_bytes();
    let mut open: Vec<Open> = Vec::new();
    let mut bytes = 0_usize;
    // A plain loop: on wasm32 it scans about 1.5 times as fast as `Tokens`.
    let mut at = 0;
    while let Some(start) = first_non_space(text, at) {
        let (token, end) = token_at(text, start);
        at = end;
        let Some(cost) = token_bytes(&mut open, token) else {
            return usize::MAX;
        };
        bytes = bytes.saturating_add(cost);
        if bytes > limit {
            return bytes;
        }
    }
    bytes
}

/// An upper bound of `value_bytes` for JSON text that serde_json accepts,
/// from one table load per byte, several times as fast as `value_bytes`.
/// When the bound fits a budget the count fits it too, so the count can be
/// skipped without changing any answer.
///
/// Every byte is charged 1, which pays for the raw bytes of strings, and
/// these bytes are charged more (`BOUND_WEIGHTS`): a quote half of the 16
/// bytes a string allocates past its raw bytes; a colon 500, at least one
/// member's share of its object (416 bytes for the leaf, 464 per 5 members
/// past 11); an opening bracket 208 and a comma 104, at least an array's
/// capacities (104 bytes for 4 elements, below 104 per element past that).
/// Brackets, colons and commas inside strings only raise the bound. Nesting
/// is not checked; text nested past `NESTING_LIMIT` fails the parse.
pub(super) fn value_bytes_bound(input: &str) -> usize {
    let bound: u64 = input
        .bytes()
        .map(|byte| u64::from(BOUND_WEIGHTS[usize::from(byte)]))
        .sum();
    usize::try_from(bound).unwrap_or(usize::MAX)
}

/// What `value_bytes_bound` charges per input byte.
const BOUND_WEIGHTS: [u16; 256] = bound_weights();

const fn bound_weights() -> [u16; 256] {
    let mut weights = [1; 256];
    weights[b'"' as usize] = 1 + 8;
    weights[b':' as usize] = 1 + 500;
    weights[b'[' as usize] = 1 + 208;
    weights[b',' as usize] = 1 + 104;
    weights
}

/// The bytes one token adds to the parsed `Value`, keeping `open` (the
/// containers around it) current; `None` once it opens a container past
/// `NESTING_LIMIT`.
fn token_bytes(open: &mut Vec<Open>, token: Token) -> Option<usize> {
    if let Some(parent) = open.last_mut() {
        parent.holds(token);
    }
    let cost = match token {
        Token::Text(raw) if raw > 0 => allocation(raw),
        Token::Open(_) if open.len() == NESTING_LIMIT => return None,
        Token::Open(shape) => {
            open.push(Open::new(shape));
            0
        }
        Token::Close => open.pop().map_or(0, |closed| closed.bytes()),
        _ => 0,
    };
    Some(cost)
}

/// The bytes that dlmalloc, the wasm32 allocator, takes for one allocation
/// of `bytes`: a 4-byte header, rounded up to 8 bytes, at least 16.
fn allocation(bytes: usize) -> usize {
    (bytes.saturating_add(4 + 7) & !7).max(16)
}

/// The root key that a Serde error position follows, decoded: the position
/// is the `:` after a key of the root object (Serde stops there, past any
/// whitespace, when the key's name fails). The scan reads only the text
/// before the position. `None` when the position is elsewhere or the key
/// does not decode.
pub(super) fn root_key_before(input: &str, line: usize, column: usize) -> Option<String> {
    let colon = offset(input, line, column)?;
    let root_object = input
        .trim_start_matches([' ', '\t', '\n', '\r'])
        .starts_with('{');
    if !root_object || input.as_bytes().get(colon) != Some(&b':') {
        return None;
    }
    let mut depth = 0_usize;
    let mut key = None;
    for (start, token) in Tokens::new(&input[..colon]) {
        key = None;
        match token {
            Token::Open(_) => depth += 1,
            Token::Close => depth = depth.saturating_sub(1),
            Token::Text(raw) if depth == 1 => key = Some(start..start + raw + 2),
            _ => {}
        }
    }
    let quoted = input.get(key?)?;
    // A quoted key that does not decode is not a root key the fault names.
    serde_json::from_str(quoted).ok()
}

/// How many strings of `input`, keys and values alike, decode to `text`,
/// counted up to 2. A string written with escapes is decoded first, so an
/// escaped copy counts as well; one that does not decode does not count.
pub(super) fn decoded_copies(input: &str, text: &str) -> usize {
    let mut copies = 0;
    for (start, token) in Tokens::new(input) {
        let Token::Text(raw) = token else {
            continue;
        };
        let Some(quoted) = input.get(start..start + raw + 2) else {
            continue;
        };
        if decodes_to(quoted, text) {
            copies += 1;
            if copies == 2 {
                break;
            }
        }
    }
    copies
}

/// Whether the JSON string literal `quoted` decodes to `text`; one without
/// a backslash is compared as it is.
fn decodes_to(quoted: &str, text: &str) -> bool {
    let raw = &quoted[1..quoted.len() - 1];
    if !raw.contains('\\') {
        return raw == text;
    }
    serde_json::from_str::<String>(quoted).is_ok_and(|decoded| decoded == text)
}

/// The byte offset of Serde's 1-based `line` and its `column`, the bytes
/// read on that line.
fn offset(input: &str, line: usize, column: usize) -> Option<usize> {
    let start = match line {
        0 => return None,
        1 => 0,
        _ => input.match_indices('\n').nth(line - 2)?.0 + 1,
    };
    start.checked_add(column)
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Object,
    Array,
}

/// One token of JSON text; `Text` carries its raw bytes between the quotes.
#[derive(Clone, Copy, PartialEq)]
enum Token {
    Open(Shape),
    Close,
    Comma,
    Colon,
    Text(usize),
    Scalar,
}

/// An open array or object: its commas, and whether it holds a member.
struct Open {
    shape: Shape,
    commas: usize,
    filled: bool,
}

impl Open {
    fn new(shape: Shape) -> Self {
        Self {
            shape,
            commas: 0,
            filled: false,
        }
    }

    /// Counts a token read directly inside this container.
    fn holds(&mut self, token: Token) {
        match token {
            Token::Comma => self.commas += 1,
            Token::Close => {}
            _ => self.filled = true,
        }
    }

    /// The bytes this container allocates once its members are parsed.
    fn bytes(&self) -> usize {
        let members = if self.filled { self.commas + 1 } else { 0 };
        match self.shape {
            Shape::Object => object_bytes(members),
            Shape::Array => array_bytes(members),
        }
    }
}

fn object_bytes(members: usize) -> usize {
    if members == 0 {
        return 0;
    }
    let nodes = if members <= LEAF_KEYS {
        0
    } else {
        members / SPLIT_KEYS
    };
    allocation(LEAF_BYTES).saturating_add(nodes.saturating_mul(allocation(INTERNAL_BYTES)))
}

fn array_bytes(elements: usize) -> usize {
    if elements == 0 {
        return 0;
    }
    let mut capacity = FIRST_CAPACITY;
    let mut bytes = allocation(capacity * VALUE_BYTES);
    while capacity < elements {
        capacity = capacity.saturating_mul(2);
        bytes = bytes.saturating_add(allocation(capacity.saturating_mul(VALUE_BYTES)));
    }
    bytes
}

/// The tokens of JSON text with their start offsets, whitespace skipped.
struct Tokens<'a> {
    text: &'a [u8],
    at: usize,
}

impl<'a> Tokens<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text: text.as_bytes(),
            at: 0,
        }
    }
}

impl Iterator for Tokens<'_> {
    type Item = (usize, Token);

    fn next(&mut self) -> Option<Self::Item> {
        let start = first_non_space(self.text, self.at)?;
        let (token, end) = token_at(self.text, start);
        self.at = end;
        Some((start, token))
    }
}

/// JSON whitespace.
const WHITESPACE: [bool; 256] = byte_set(b" \t\n\r");

/// The bytes that end a number or literal: whitespace, structure and quotes.
const SCALAR_END: [bool; 256] = byte_set(b" \t\n\r,:[]{}\"");

/// A lookup table of `bytes`: one load per byte read, where a search of the
/// list would compare each byte with every entry.
const fn byte_set(bytes: &[u8]) -> [bool; 256] {
    let mut set = [false; 256];
    let mut index = 0;
    while index < bytes.len() {
        set[bytes[index] as usize] = true;
        index += 1;
    }
    set
}

/// The offset of the first byte from `at` on that is not whitespace.
fn first_non_space(text: &[u8], mut at: usize) -> Option<usize> {
    while WHITESPACE[usize::from(*text.get(at)?)] {
        at += 1;
    }
    Some(at)
}

/// The token that starts at `start` and the offset just past it.
fn token_at(text: &[u8], start: usize) -> (Token, usize) {
    let at = start + 1;
    match text[start] {
        b'{' => (Token::Open(Shape::Object), at),
        b'[' => (Token::Open(Shape::Array), at),
        b'}' | b']' => (Token::Close, at),
        b',' => (Token::Comma, at),
        b':' => (Token::Colon, at),
        b'"' => {
            let end = string_end(text, at);
            (Token::Text(end - at), end + 1)
        }
        _ => (Token::Scalar, scalar_end(text, at)),
    }
}

/// The offset of the closing quote of a string whose raw bytes start at
/// `at`; the text's end for an unterminated string.
fn string_end(text: &[u8], mut at: usize) -> usize {
    while let Some(&byte) = text.get(at) {
        match byte {
            b'"' => return at,
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
    text.len()
}

/// The offset of the delimiter that ends a number or literal, or the
/// text's end.
fn scalar_end(text: &[u8], mut at: usize) -> usize {
    while text
        .get(at)
        .is_some_and(|&byte| !SCALAR_END[usize::from(byte)])
    {
        at += 1;
    }
    at
}

#[cfg(test)]
mod tests;

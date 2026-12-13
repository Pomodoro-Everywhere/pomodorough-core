"""Locate client sources by what they declare, not by fixed file names.

Source probes compile or execute production declarations. Clients move a type
to its own file from time to time; finding the declaration keeps a probe
pointed at the production source instead of failing before it compares
anything. Every lookup fails loudly when the declaration is missing or appears
in more than one file.
"""
import os
import re
from pathlib import Path

SIBLING_REPOS = ("android", "apple", "desktop", "server")


def suite_root(core_root):
    """Locate the directory containing sibling client repositories.

    Uses `POMODOROUGH_SUITE_ROOT` when set; otherwise walks `core_root`
    ancestors until a directory containing all sibling client repos is found
    (supporting both standard checkouts and nested git worktrees), falling back
    to `core_root.parent`.
    """
    override = os.environ.get("POMODOROUGH_SUITE_ROOT") or os.environ.get("POMODOROUGH_ROOT")
    if override:
        return Path(override).resolve()
    root = Path(core_root).resolve()
    for candidate in root.parents:
        if all((candidate / name).is_dir() for name in SIBLING_REPOS):
            return candidate
    return root.parent


# Comments and string or character literals are blanked, so a declaration or
# brace inside one is not read as code. Block comments nest, a Swift raw string
# (`#"..."#`, `##"""...`) closes only at its quote plus the same number of
# hashes, and code interpolated into a string (Swift `\(...)`, Kotlin `${...}`)
# stays part of that string, nested strings included. These restate the rules
# of the Helpers shared declaration core (pomodorough-helpers/scripts/
# source_analysis.py: `consume_comment`, `string_start` after R55-H10, and the
# Kotlin templates of R54-H28); Core scripts must not import Helpers code.
# An unclosed block comment raises LookupError instead of hiding the rest of
# the file. Only Swift has raw strings; a Kotlin `#` never opens a literal.
_OPENING = {".swift": re.compile(r'//|/\*|#+"|"|\''), ".kt": re.compile(r'//|/\*|"|\'')}
_COMMENT_MARK = re.compile(r"/\*|\*/")
_CHARACTER = re.compile(r"'(?:\\.|[^'\\\n])*'")
# Group 1 is the raw-string hashes (always empty for Kotlin), group 2 the quote.
# A Swift `"""` opens a multiline string only when the line ends after it, so
# `#""""#` is a one-line raw string holding two quotes.
_STRING_OPENING = {
    ".swift": re.compile(r'(#*)("""(?=[ \t]*\n)|")'),
    ".kt": re.compile(r'()("""|")'),
}


def _code(text, suffix):
    """Blank comments and literals of a `suffix` source, keeping every offset and line break of `text`."""
    code, index = list(text), 0
    while opening := _OPENING[suffix].search(text, index):
        start = opening.start()
        end = _non_code_end(text, opening.group(), start, suffix)
        code[start:end] = [char if char == "\n" else " " for char in text[start:end]]
        index = max(end, start + 1)
    return "".join(code)


def _non_code_end(text, token, start, suffix):
    """Return where the comment or literal that `token` opens at `start` ends, or `start` when it is code."""
    if token == "//":
        newline = text.find("\n", start)
        return len(text) if newline < 0 else newline
    if token == "/*":
        return _comment_end(text, start)
    if token == "'":
        character = _CHARACTER.match(text, start)
        return character.end() if character else start
    return _string_end(text, start, suffix)


def _comment_end(text, start):
    """Return the end of the block comment at `start`; Swift and Kotlin block comments nest."""
    depth = 0
    for mark in _COMMENT_MARK.finditer(text, start):
        depth += 1 if mark.group() == "/*" else -1
        if depth == 0:
            return mark.end()
    raise LookupError(f"block comment at offset {start} is not closed")


def _string_end(text, start, suffix):
    """Return the end of the string at `start`, interpolated code included, or `start` when it is not closed."""
    hashes, quote = _STRING_OPENING[suffix].match(text, start).groups()
    closing = quote + hashes
    # Kotlin raw strings have no escapes; Swift escapes carry the raw string's hashes.
    escape = "\\" + hashes if suffix == ".swift" or quote == '"' else None
    interpolation = escape + "(" if suffix == ".swift" else "${"
    tokens = [interpolation, escape, closing] + (["\n"] if quote == '"' else [])
    special = re.compile("|".join(re.escape(token) for token in tokens if token))
    index = start + len(closing)
    while token := special.search(text, index):
        index = token.end()
        if token.group() == closing:
            # A Kotlin raw string ends at the last quote of a closing run, as in `"""a""""`.
            while suffix == ".kt" and quote == '"""' and text.startswith('"', index):
                index += 1
            return index
        if token.group() == "\n":
            return start
        index = _interpolation_end(text, index, suffix) if token.group() == interpolation else index + 1
    return start


def _interpolation_end(text, index, suffix):
    """Return the index after the bracket that closes interpolated code starting at `index`."""
    opener, closer = ("(", ")") if suffix == ".swift" else ("{", "}")
    depth = 1
    while index < len(text):
        opening = _OPENING[suffix].match(text, index)
        end = _non_code_end(text, opening.group(), index, suffix) if opening else index
        if end > index:
            index = end
            continue
        depth += (text[index] == opener) - (text[index] == closer)
        if depth == 0:
            return index + 1
        index += 1
    return index


def _suffix(pattern):
    suffix = Path(pattern).suffix
    if suffix not in _OPENING:
        raise ValueError(f"no lexing rules for {pattern!r}")
    return suffix


def _header(declaration):
    # Searched in `_code` text, where comments and literals are blank, so only
    # a code line can match. Leading modifiers (internal, private, open, ...) are allowed.
    return re.compile(r"^[ \t]*(?:\w+[ \t]+)*" + re.escape(declaration) + r"\b", re.M)


def declaring_file(root, declaration, pattern):
    """Return the only file under `root` matching `pattern` that declares `declaration`."""
    header, suffix = _header(declaration), _suffix(pattern)
    matches = [path for path in sorted(Path(root).rglob(pattern)) if header.search(_code(path.read_text(), suffix))]
    if len(matches) != 1:
        raise LookupError(f"{declaration!r} is declared in {len(matches)} files under {root}: {matches}")
    return matches[0]


def declaration_block(root, declaration, pattern):
    """Return `declaration` from its header line through its matching closing brace."""
    path = declaring_file(root, declaration, pattern)
    text = path.read_text()
    code = _code(text, _suffix(pattern))
    start = _header(declaration).search(code).start()
    depth = 0
    for index in range(code.index("{", start), len(code)):
        depth += {"{": 1, "}": -1}.get(code[index], 0)
        if depth == 0:
            return text[start:index + 1] + "\n"
    raise LookupError(f"{declaration!r} in {path} has no closing brace")


# A top-level Kotlin declaration starts in column 0. Group 1 is the declared
# name; same-line annotations, extension receivers and type parameters before
# the name are skipped. String literals inside annotation arguments are blank in `_code` text.
_KOTLIN_TOP_LEVEL = re.compile(
    r"^(?:@[\w.:]+(?:\([^)\n]*\))?[ \t]+)*"
    r"((?:(?:internal|private|public|data|sealed|enum|abstract|open|inline|value|annotation|const)[ \t]+)*)"
    r"(?:fun[ \t]+interface|class|object|interface|typealias|fun|val|var)[ \t]+"
    r"(?:<[^>\n]*>[ \t]*)?(?:[\w.<>?]+\.)?(\w+)", re.M)


def kotlin_top_level_names(text):
    """Return the names `text` declares at top level."""
    return {match.group(2) for match in _KOTLIN_TOP_LEVEL.finditer(_code(text, ".kt"))}


def kotlin_visible_top_level_names(text):
    """Return non-private top-level names `text` exports to other Kotlin files."""
    return {
        match.group(2)
        for match in _KOTLIN_TOP_LEVEL.finditer(_code(text, ".kt"))
        if "private" not in match.group(1).split()
    }


def kotlin_package_closure(directory, seed):
    """Return the Kotlin files in `directory` that `seed` uses, directly or through each other.

    `seed` is Kotlin source in the same package. A file joins when its
    top-level declaration is named in code (not comments or literals) of the
    seed or of a file that already joined. Names the seed declares itself are
    its own and never pull a file in. Files come back in path order.
    """
    return kotlin_source_closure([directory], seed)


def kotlin_source_closure(directories, seed):
    """Return the Kotlin files in `directories` that `seed` uses, as `kotlin_package_closure` does.

    The directories are read as one namespace, so a seed in one package also
    reaches the packages it imports. Imports are not resolved: a name declared
    in two of the directories pulls in both files, and the compiler then
    reports any real clash.
    """
    owners = {}
    for directory in directories:
        for path in sorted(Path(directory).glob("*.kt")):
            for name in kotlin_visible_top_level_names(path.read_text()):
                owners.setdefault(name, []).append(path)
    own = kotlin_top_level_names(seed)
    joined, pending = set(), [seed]
    while pending:
        for word in set(re.findall(r"\b[A-Za-z_]\w*\b", _code(pending.pop(), ".kt"))) - own:
            for path in owners.get(word, []):
                if path not in joined:
                    joined.add(path)
                    pending.append(path.read_text())
    return sorted(joined)


def package_files(root, package):
    """Return every Kotlin file under `root` that declares `package`, in path order."""
    header = re.compile(r"^package " + re.escape(package) + r"$", re.M)
    matches = [path for path in sorted(Path(root).rglob("*.kt")) if header.search(path.read_text())]
    if not matches:
        raise LookupError(f"no Kotlin file under {root} declares package {package}")
    return matches


def fill_marker(program, marker, text):
    """Replace the one line that is exactly `marker`, keeping its indentation.

    A probe program inserts production code at marker lines. A marker that is
    missing, repeated, or moved into a comment or string would otherwise drop
    the production code silently, so the marker must be one whole code line.
    """
    line = re.compile(r"^([ \t]*)" + re.escape(marker) + r"[ \t]*$", re.M)
    found = list(line.finditer(program))
    if len(found) != 1:
        raise LookupError(f"marker {marker!r} found on {len(found)} lines, expected 1")
    return program[:found[0].start()] + text.rstrip("\n") + program[found[0].end():]

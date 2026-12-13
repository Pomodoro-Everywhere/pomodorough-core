"""Regression for locating client declarations around comments and literals."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from client_declarations import (declaration_block, declaring_file, fill_marker, kotlin_package_closure,
                                 kotlin_source_closure, kotlin_top_level_names,
                                 kotlin_visible_top_level_names, suite_root)


class ClientDeclarationTests(unittest.TestCase):
    def sources(self, files):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        for name, text in files.items():
            (root / name).write_text(text)
        return root

    def test_block_ignores_braces_in_strings_characters_and_comments(self):
        source = ('enum Status {\n    case running = "run}"\n    // a } in a comment\n'
                  '    /* and { here */\n    static let mark: Character = "}"\n'
                  "    val c = '}'\n}\nenum Other {}\n")
        root = self.sources({"Status.swift": source})
        self.assertEqual(declaration_block(root, "enum Status", "*.swift"), source.split("enum Other")[0])

    def test_declaration_in_block_comment_or_multiline_string_is_not_a_header(self):
        root = self.sources({
            "Real.kt": "internal object TimerPhase {\n    const val Focus = \"focus\"\n}\n",
            "Comment.kt": "/*\nobject TimerPhase {\n*/\nval x = 1\n",
            "Text.kt": 'val doc = """\nobject TimerPhase {\n"""\n',
        })
        self.assertEqual(declaring_file(root, "object TimerPhase", "*.kt").name, "Real.kt")

    def test_duplicate_code_declarations_still_fail(self):
        root = self.sources({"A.kt": "object TimerPhase {}\n", "B.kt": "object TimerPhase {}\n"})
        with self.assertRaises(LookupError):
            declaring_file(root, "object TimerPhase", "*.kt")


class NestedCommentRawStringAndInterpolationTests(unittest.TestCase):
    """R55-C16 L4: literals and comments that used to cut a block short, with code lookalikes."""
    sources = ClientDeclarationTests.sources
    # Each body sits inside `func target() {` / `fun target() {` and ends at a real `}`;
    # `after` follows, so a block cut short or run long changes the result.
    SWIFT_BODIES = {
        "nested comment with brace": "    /* a /* b */ } */\n",
        "nested doc comment with brace": "    /** a /* b */ } */\n",
        "raw string with quote and brace": '    _ = #"a"}"#\n',
        "raw string opening on a brace": '    _ = #"}"#\n',
        "two-hash raw string": '    _ = ##"a"#}"##\n',
        "two-hash raw string holding a one-hash closing": '    _ = ##"}"#"##\n',
        "raw string escape is not a quote escape": '    _ = #"\\"}"#\n',
        "raw string ending in a backslash": '    _ = #"\\"# + "}"\n',
        "raw multiline string": '    _ = #"""\n    }"""\n    """#\n',
        "one-line raw string of two quotes": '    _ = #""""#\n',
        "interpolation with nested string": '    _ = "\\(f("}"))"\n',
        "raw interpolation with nested string": '    _ = #"\\#(f("}"))"#\n',
        "multiline interpolation with nested string": '    _ = """\n    \\(f("}"))\n    """\n',
        "code braces after directives and selectors": "#if DEBUG\n    if a { b(#selector(c)) }\n#endif\n",
        "line comment holding a comment opening": "    // see /* {\n    if a { b() }\n",
        "string holding comment marks": '    let s = "/* */ }"\n    if a { b() }\n',
        "quote in a regex literal ends at its line": '    let r = /"/\n    if a { b() }\n    _ = "}"\n',
    }
    KOTLIN_BODIES = {
        "nested comment with brace": "    /* a /* b */ } */\n",
        "template with nested string": '    val a = "${ "}" }"\n',
        "raw-string template with nested string": '    val a = """${"}"}"""\n',
        "escaped dollar is not a template": '    val a = "\\${"\n    if (b) { c() }\n',
        "simple template": '    val a = "$b}"\n',
        "raw string ending in a quote run": '    val a = """a}""""\n',
        "quote run before a string": '    val a = """a"""" + "}"\n',
        "raw string backslash is no escape": '    val a = """\\""" + """}"""\n',
    }

    def assert_block(self, suffix, keyword, body):
        block = f"{keyword} target() {{\n{body}}}\n"
        root = self.sources({"Source" + suffix: block + f"{keyword} after() {{}}\n"})
        self.assertEqual(declaration_block(root, f"{keyword} target", "*" + suffix), block)

    def test_swift_block_ends_at_its_own_brace(self):
        for name, body in self.SWIFT_BODIES.items():
            with self.subTest(name):
                self.assert_block(".swift", "func", body)

    def test_kotlin_block_ends_at_its_own_brace(self):
        for name, body in self.KOTLIN_BODIES.items():
            with self.subTest(name):
                self.assert_block(".kt", "fun", body)

    def test_declaration_after_inner_comment_close_is_still_commented_out(self):
        for suffix, keyword in ((".swift", "func"), (".kt", "fun")):
            with self.subTest(suffix):
                root = self.sources({"Hidden" + suffix: f"/* old /* inner */\n{keyword} target() {{}}\n*/\n",
                                     "Real" + suffix: f"{keyword} target() {{\n    real()\n}}\n"})
                self.assertEqual(declaring_file(root, f"{keyword} target", "*" + suffix).name, "Real" + suffix)

    def test_one_line_raw_string_of_quotes_does_not_open_a_multiline_string(self):
        root = self.sources({"Source.swift": 'let a = #""""#\nfunc target() {}\nlet b = #"""\n  x\n  """#\n'})
        self.assertEqual(declaring_file(root, "func target", "*.swift").name, "Source.swift")

    def test_unclosed_nested_comment_fails_loudly(self):
        root = self.sources({"Open.swift": "/* a /* b */\nfunc target() {}\n"})
        with self.assertRaisesRegex(LookupError, "not closed"):
            declaring_file(root, "func target", "*.swift")

    def test_kotlin_names_and_closure_skip_nested_comments_and_template_strings(self):
        self.assertEqual(kotlin_top_level_names("/* /* */ object Hidden */\nobject Real\n"), {"Real"})
        root = self.sources({"Repository.kt": "class Repository\n"})
        seed = 'fun main() { println("${ "Repository" }") }\n'
        self.assertEqual(kotlin_package_closure(root, seed), [])
        self.assertEqual(kotlin_package_closure(root, 'fun main() { println("${Repository()}") ; Repository() }\n'),
                         [root / "Repository.kt"])

    def test_unknown_source_kind_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "no lexing rules"):
            declaring_file(self.sources({}), "func target", "*.m")


class KotlinPackageClosureTests(unittest.TestCase):
    sources = ClientDeclarationTests.sources

    def test_top_level_names_skip_members_receivers_and_non_code(self):
        text = ("internal data class Wire(val inner: Int) {\n    fun member() = 1\n}\n"
                "private fun <T> List<T>.firstWire(): T = first()\nconst val Limit = 3\n"
                "fun interface Check { fun run() }\n// object Commented\nval doc = \"class Quoted\"\n")
        self.assertEqual(kotlin_top_level_names(text), {"Wire", "firstWire", "Limit", "Check", "doc"})

    def test_closure_follows_uses_transitively_and_ignores_unused_files(self):
        root = self.sources({
            "Models.kt": "@Serializable(with = HlcSerializer::class) data class Model(val hlc: Long)\n",
            "HlcSerializer.kt": "object HlcSerializer { val bound = WireBounds.max }\n",
            "WireBounds.kt": "object WireBounds { const val max = 1 }\n",
            "Unused.kt": "class Unused\n",
        })
        closure = kotlin_package_closure(root, "fun main() { Model(1) }\n")
        self.assertEqual([path.name for path in closure], ["HlcSerializer.kt", "Models.kt", "WireBounds.kt"])

    def test_closure_ignores_names_in_comments_strings_and_seed_declarations(self):
        root = self.sources({"Models.kt": "class Model\n", "Repository.kt": "class Repository\n"})
        seed = ('class Model\n// Repository is mentioned only here\n'
                'fun main() { println("Repository"); Model() }\n')
        self.assertEqual(kotlin_package_closure(root, seed), [])


    def test_source_closure_reaches_imported_packages_and_skips_unused_ones(self):
        data = self.sources({"Coordinator.kt": "class Coordinator(val state: LocalState)\n", "Unused.kt": "class Unused\n"})
        local = self.sources({"Entities.kt": "data class LocalState(val presentation: Presentation)\n",
                              "Dao.kt": "interface Dao\n"})
        domain = self.sources({"Presentation.kt": "object Presentation\n", "Reducer.kt": "object Reducer\n"})
        closure = kotlin_source_closure([data, local, domain], "fun main() { Coordinator(LocalState(Presentation)) }\n")
        self.assertEqual(closure, sorted([data / "Coordinator.kt", local / "Entities.kt", domain / "Presentation.kt"]))
        self.assertEqual(kotlin_package_closure(data, "fun main() { Coordinator(LocalState(Presentation)) }\n"),
                         [data / "Coordinator.kt"])

    def test_closure_skips_private_top_level_declarations_in_other_files(self):
        root = self.sources({
            "Folder.kt": "internal class Folder\nprivate fun List<String>.ids(): Set<String> = toSet()\n",
            "Dispatcher.kt": "internal class Dispatcher { fun run(ids: List<String>) = ids.size }\n",
        })
        self.assertEqual(kotlin_top_level_names((root / "Folder.kt").read_text()), {"Folder", "ids"})
        self.assertEqual(kotlin_visible_top_level_names((root / "Folder.kt").read_text()), {"Folder"})
        self.assertEqual(kotlin_package_closure(root, "fun main() { Dispatcher().run(emptyList()) }\n"),
                         [root / "Dispatcher.kt"])
        self.assertEqual(kotlin_package_closure(root, "fun main() { Folder() }\n"), [root / "Folder.kt"])


class SuiteRootTests(unittest.TestCase):
    def test_resolves_standard_checkout_worktree_and_env_overrides(self):
        with tempfile.TemporaryDirectory() as directory:
            suite = Path(directory)
            for name in ("android", "apple", "desktop", "server"):
                (suite / name).mkdir()
            standard = suite / "pomodorough-core"
            worktree = suite / "worktrees/core-R56-C04"
            standard.mkdir()
            worktree.mkdir(parents=True)
            with patch.dict(os.environ, {}, clear=True):
                self.assertEqual(suite_root(standard), suite.resolve())
                self.assertEqual(suite_root(worktree), suite.resolve())
            override = suite / "custom-suite"
            override.mkdir()
            with patch.dict(os.environ, {"POMODOROUGH_SUITE_ROOT": str(override)}, clear=True):
                self.assertEqual(suite_root(worktree), override.resolve())
            with patch.dict(os.environ, {"POMODOROUGH_ROOT": str(override)}, clear=True):
                self.assertEqual(suite_root(worktree), override.resolve())

    def test_falls_back_to_parent_when_no_sibling_suite_exists(self):
        with tempfile.TemporaryDirectory() as directory:
            core = Path(directory) / "isolated-core"
            core.mkdir()
            with patch.dict(os.environ, {}, clear=True):
                self.assertEqual(suite_root(core), Path(directory).resolve())


class FillMarkerTests(unittest.TestCase):
    def test_marker_line_is_replaced_once(self):
        program = "class Store {\n    // INSERT_RETIRE_METHOD\n}\n"
        self.assertEqual(fill_marker(program, "// INSERT_RETIRE_METHOD", "    fun retire() {}\n"),
                         "class Store {\n    fun retire() {}\n}\n")

    def test_missing_repeated_or_embedded_marker_fails(self):
        for program in ("class Store {}\n", "// INSERT_RETIRE_METHOD\n// INSERT_RETIRE_METHOD\n",
                        'val text = "// INSERT_RETIRE_METHOD"\n', "// INSERT_RETIRE_METHOD_OLD\n"):
            with self.subTest(program=program), self.assertRaises(LookupError):
                fill_marker(program, "// INSERT_RETIRE_METHOD", "fun retire() {}\n")


if __name__ == "__main__":
    unittest.main()

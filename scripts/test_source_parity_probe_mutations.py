"""Targeted mutation negative tests for the repaired R56-C04 source-parity probes.

Each test mutates a single production client file inside an isolated temporary
symlink overlay of the sibling client suite, runs the real probe against that
mutated tree via POMODOROUGH_SUITE_ROOT, and verifies the probe catches the
regression. Real client trees are never modified.
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from client_declarations import SIBLING_REPOS, suite_root

ROOT = Path(__file__).resolve().parents[1]
SUITE = suite_root(ROOT)
HAS_SUITE = all((SUITE / repo).is_dir() for repo in SIBLING_REPOS)


def link_tree(source_dir, target_dir):
    """Mirror directory structure with file symlinks so Path.rglob traverses subdirectories."""
    target_dir.mkdir(exist_ok=True)
    for entry in source_dir.iterdir():
        destination = target_dir / entry.name
        if entry.is_dir():
            link_tree(entry, destination)
        else:
            destination.symlink_to(entry)


def build_mutated_suite(destination, relative_path, target, replacement):
    """Overlay `SUITE` into `destination`, replacing one unique snippet in `relative_path`."""
    parts = Path(relative_path).parts
    for repo in SIBLING_REPOS:
        if repo != parts[0]:
            (destination / repo).symlink_to(SUITE / repo)
    source_dir, target_dir = SUITE, destination
    for depth, part in enumerate(parts[:-1]):
        target_dir = target_dir / part
        target_dir.mkdir(exist_ok=True)
        next_source = source_dir / part
        for entry in next_source.iterdir():
            if entry.name == parts[depth + 1]:
                continue
            if entry.is_dir() and depth >= len(parts) - 3:
                link_tree(entry, target_dir / entry.name)
            else:
                (target_dir / entry.name).symlink_to(entry)
        source_dir = next_source
    source_file = SUITE / relative_path
    original = source_file.read_text()
    assert original.count(target) == 1, f"expected 1 match of {target!r} in {relative_path}"
    (destination / relative_path).write_text(original.replace(target, replacement, 1))
    return destination


def run_in_mutated_suite(relative_path, target, replacement, code):
    """Run Python `code` against a mutated suite overlay and return CompletedProcess."""
    with tempfile.TemporaryDirectory(prefix="probe-mutant-") as directory:
        mutated = build_mutated_suite(Path(directory), relative_path, target, replacement)
        env = dict(os.environ, POMODOROUGH_SUITE_ROOT=str(mutated), PYTHONPATH=str(ROOT / "scripts"))
        return subprocess.run([sys.executable, "-c", code], cwd=ROOT, env=env, text=True, capture_output=True)


@unittest.skipUnless(HAS_SUITE, "requires sibling client repositories")
class SourceParityProbeMutationTests(unittest.TestCase):
    def assert_fails_with(self, result, expected):
        self.assertNotEqual(result.returncode, 0, f"mutated probe unexpectedly passed:\n{result.stdout}")
        combined = result.stdout + "\n" + result.stderr
        self.assertIn(expected, combined)

    def test_trusted_clock_catches_desktop_shift_sign_mutation(self):
        code = (
            "import trusted_clock_source_probe as p\n"
            "cases = [c for c in p.FIXTURE['cases'] if c['profile'] == 'desktopTrustedClock' and not c.get('coreOnly')]\n"
            "rows = [p.request(c) for c in cases]\n"
            "for c, r, obs in zip(cases, rows, p.desktop(rows, None)):\n"
            "    if not c.get('reject'):\n"
            "        res = p.core(r); res.pop('schemaVersion'); res.pop('compatibility')\n"
            "        assert obs == res, (c['name'], obs, res)\n"
        )
        result = run_in_mutated_suite(
            "desktop/src/pomodorough/storage.py",
            "physical_ms = trusted_ms - offset_ms",
            "physical_ms = trusted_ms + offset_ms",
            code,
        )
        self.assert_fails_with(result, "AssertionError")

    def test_completion_mutation_catches_desktop_elapsed_mutation(self):
        result = run_in_mutated_suite(
            "desktop/src/pomodorough/core.py",
            "elapsed += max(0, now_ms - anchor_ms)",
            "elapsed += 0",
            "import completion_mutation_source_probe as p; p.desktop()",
        )
        self.assert_fails_with(result, "AssertionError")

    def test_read_model_catches_desktop_cadence_mutation(self):
        code = (
            "import os, time, read_model_source_probe as p\n"
            "os.environ['TZ'] = 'America/New_York'\n"
            "if hasattr(time, 'tzset'): time.tzset()\n"
            "p.compare_runtime()\n"
        )
        result = run_in_mutated_suite(
            "desktop/src/pomodorough/core.py",
            "            count += 1",
            "            count += 2",
            code,
        )
        self.assert_fails_with(result, "AssertionError")

    def test_read_model_catches_apple_focus_totals_and_android_predicate_mutations(self):
        apple_code = (
            "import copy, os, time, read_model_source_probe as p\n"
            "os.environ['TZ'] = 'America/New_York'\n"
            "if hasattr(time, 'tzset'): time.tzset()\n"
            "req = copy.deepcopy(p.FIXTURE['request'])\n"
            "p.compare_task_totals(req, p.desktop_methods(), p.RuntimeChecks())\n"
        )
        apple_result = run_in_mutated_suite(
            "apple/Sources/AppStatePublisher.swift",
            "            timeMs += item.recordedElapsedMs",
            "            timeMs += 0",
            apple_code,
        )
        self.assert_fails_with(apple_result, "AssertionError")
        android_result = run_in_mutated_suite(
            "android/app/src/main/java/me/egigoka/pomodorough/ui/TimerHero.kt",
            "timer.status == TimerStatus.Completed) return 0",
            "timer.status == TimerStatus.Completed) return 1",
            "import read_model_source_probe as p; p.source_predicates()",
        )
        self.assert_fails_with(android_result, "AssertionError")

    def test_workspace_intent_catches_desktop_phase_version_mutation(self):
        result = run_in_mutated_suite(
            "desktop/src/pomodorough/storage.py",
            'version = int(self.get_meta("selectedPhaseVersion", 0)) + 1',
            'version = int(self.get_meta("selectedPhaseVersion", 0)) + 2',
            "import workspace_intent_source_probe as p; p.desktop()",
        )
        self.assert_fails_with(result, "AssertionError")

    def test_workspace_mutation_catches_android_add_task_mutation(self):
        code = (
            "from pathlib import Path; import tempfile, workspace_mutation_source_probe as p\n"
            "with tempfile.TemporaryDirectory() as d: p.android_add(Path(d))\n"
        )
        result = run_in_mutated_suite(
            "android/app/src/main/java/me/egigoka/pomodorough/data/TimerRepository.kt",
            "if (tasks.any { it.id == task.id }) return TaskEdit(accepted = true, saved = selectTaskLocked(task.id))",
            "if (tasks.any { it.id == task.id }) return TaskEdit.Refused",
            code,
        )
        self.assert_fails_with(result, "AssertionError")

    def test_completion_lifecycle_catches_android_expiry_mutation(self):
        code = (
            "from pathlib import Path; import tempfile, completion_lifecycle_source_probe as p\n"
            "with tempfile.TemporaryDirectory() as d: p.android_expiry(Path(d))\n"
        )
        result = run_in_mutated_suite(
            "android/app/src/main/java/me/egigoka/pomodorough/data/TimerRepository.kt",
            "            expiry.expired",
            "            !expiry.expired",
            code,
        )
        self.assert_fails_with(result, "AssertionError")

    def test_bootstrap_workspace_catches_desktop_and_android_mutations(self):
        desktop_result = run_in_mutated_suite(
            "desktop/src/pomodorough/storage_sync.py",
            '    def _has_bootstrap_state(state: dict[str, Any], timer: Any = None) -> bool:\n'
            '        settings = state.get("settings", state)',
            '    def _has_bootstrap_state(state: dict[str, Any], timer: Any = None) -> bool:\n'
            '        return False\n'
            '        settings = state.get("settings", state)',
            "import sys, bootstrap_workspace_source_probe as p\n"
            "sys.argv = ['bootstrap_workspace_source_probe.py', '--profile', 'desktopStorage']\n"
            "p.main()\n",
        )
        self.assert_fails_with(desktop_result, "AssertionError")
        android_code = (
            "from pathlib import Path; import tempfile, bootstrap_workspace_source_probe as p\n"
            "from bootstrap_workspace_fixtures import cases\n"
            "row = next((n, v) for n, v in cases() if n == 'local_custom_duration')\n"
            "row[1]['profile'] = 'androidRepository'\n"
            "with tempfile.TemporaryDirectory() as d:\n"
            "    obs = p.android([row], Path(d))[0]\n"
            "    p.assert_result('androidRepository', row[0], row[1], obs, [])\n"
        )
        android_result = run_in_mutated_suite(
            "android/app/src/main/java/me/egigoka/pomodorough/data/TimerRepository.kt",
            "    private fun hasLocalSyncState(): Boolean {\n        return projection.timer != null ||",
            "    private fun hasLocalSyncState(): Boolean {\n        return false\n        return projection.timer != null ||",
            android_code,
        )
        self.assert_fails_with(android_result, "local presence")

    def test_durable_admission_android_catches_reserve_and_coordinator_mutations(self):
        reserve_result = run_in_mutated_suite(
            "android/app/src/main/java/me/egigoka/pomodorough/data/TimerRepository.kt",
            "    private fun reserveMutation(",
            "    private fun reserveMutation(/* mutated */ ",
            "import durable_admission_android_probe as p; p.assert_reserve_mirror_current()",
        )
        self.assert_fails_with(reserve_result, "TimerRepository.reserveMutation changed")
        coord_code = (
            "import json, subprocess, tempfile\n"
            "from pathlib import Path\n"
            "import durable_admission_android_probe as p\n"
            "kind, value, task = next(row for row in p.inputs() if row[0] == 'setAutoStart')\n"
            "raw = p.native_request(value, task)\n"
            "with tempfile.TemporaryDirectory() as d:\n"
            "    cmd = p.compile_probe(Path(d)) + [str(p.fixture.BRIDGE)]\n"
            "    run = subprocess.run(cmd, input=json.dumps(raw) + '\\n', text=True, capture_output=True, check=True)\n"
            "returned = json.loads(run.stdout.splitlines()[0])\n"
            "planned = p.core_plan(kind, value, returned)\n"
            "p.assert_durable_operations(kind, returned, planned)\n"
        )
        coord_result = run_in_mutated_suite(
            "android/app/src/main/java/me/egigoka/pomodorough/data/TimerMutationCoordinator.kt",
            "enabled = input.enabled,",
            "enabled = !input.enabled,",
            coord_code,
        )
        self.assert_fails_with(coord_result, "AssertionError")


if __name__ == "__main__":
    unittest.main()

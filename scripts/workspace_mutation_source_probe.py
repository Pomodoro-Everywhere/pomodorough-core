#!/usr/bin/env python3
"""Compare production mutation decisions with native Core intent plans.

Desktop, Apple, and Android methods are extracted; the PWA retarget runs
through its browser modules over fake IndexedDB.
"""

import ast
from datetime import datetime
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from client_declarations import declaration_block, suite_root

ROOT = Path(__file__).resolve().parents[1]
SUITE = suite_root(ROOT)
BRIDGE = ROOT / "target/debug/examples/completion_policy_probe"
FIXTURE = json.loads((ROOT / "fixtures/workspace-intent-v1.json").read_text())["request"]
TIMER = json.loads((ROOT / "fixtures/workspace-intent-v1.json").read_text())["timer"]
MUTATION_CASES = json.loads((ROOT / "fixtures/workspace-intent-mutations-v1.json").read_text())


def core(operation, value):
    result = subprocess.run([str(BRIDGE)], input=json.dumps({"operation": operation, "input": value}) + "\n",
                            capture_output=True, text=True, check=True)
    return json.loads(result.stdout)


def request(profile, intent):
    value = json.loads(json.dumps(FIXTURE))
    value["compatibility"] = profile
    value["intent"] = intent
    value["ownership"] = {"ownerId": "account-a", "expectedOwnerId": "account-a"}
    value["durability"] = {"outgoingDurationOperationIds": [], "localTabId": "tab-a"}
    if profile == "appleWorkspace" and intent["kind"] == "setDuration" or intent["kind"] == "changeDuration":
        value["localDurationsMs"] = dict(value["workspace"]["base"]["durationsMs"])
    return value


def section(path, begin, end):
    source = path.read_text()
    start = source.index(begin)
    return source[start:source.index(end, start)]


def source_function(path, name, scope):
    tree = ast.parse(path.read_text())
    function = next(node for node in ast.walk(tree) if isinstance(node, ast.FunctionDef) and node.name == name)
    function.decorator_list = []
    exec(compile(ast.Module(body=[function], type_ignores=[]), str(path), "exec"), scope)
    return scope[name]


def desktop():
    storage = SUITE / "desktop/src/pomodorough/storage.py"
    source = SUITE / "desktop/src/pomodorough/core.py"
    scope = {"Any": object, "datetime": datetime, "re": re}
    regex = next(node for node in ast.parse(source.read_text()).body if isinstance(node, ast.Assign)
                 and any(isinstance(target, ast.Name) and target.id == "_RFC3339_OFFSET" for target in node.targets))
    exec(compile(ast.Module(body=[regex], type_ignores=[]), str(source), "exec"), scope)
    parser = source_function(source, "parse_timestamp_ms", scope)
    scope["parse_timestamp_ms"] = parser
    elapsed = source_function(source, "elapsed_ms", scope)
    scope["elapsed_ms"] = elapsed
    observed = source_function(storage, "_retarget_observed_ms", scope)
    for status in ("running", "paused"):
        value = request("desktopStorage", {"kind": "selectTask", "taskId": None})
        value["workspace"]["base"]["canonicalTimer"] = {**TIMER, "status": status, "taskId": "legacy-task"}
        planned = core("workspace.intent.v1", value)["commands"][0]
        assert planned["observedElapsedMs"] == observed(TIMER | {"status": status}, 1784548810000, 60000)
    return 2


def apple(tmp):
    source = SUITE / "apple/Sources/SynchronizedWorkspaceMutationController.swift"
    expression = section(source, "        let minutes = min(180, max(1, requestedMinutes))", "\n",)
    program = "for requestedMinutes in [0, 1, 40, 180, 181] {\n" + expression + "\nprint(minutes)\n}\n"
    path = tmp / "duration.swift"
    path.write_text(program)
    values = subprocess.run(["swift", str(path)], capture_output=True, text=True, check=True).stdout.splitlines()
    for minutes, expected in zip((0, 1, 40, 180, 181), values, strict=True):
        value = request("appleWorkspace", {"kind": "setDuration", "phase": "focus", "minutes": minutes})
        actual = core("workspace.intent.v1", value)["projection"]["durationsMs"]["focus"]
        assert actual == int(expected) * 60000
    return len(values)


def android(tmp):
    source = SUITE / "android/app/src/main/java/me/egigoka/pomodorough/data/TimerMutationCoordinator.kt"
    method = section(source, "    private fun changedDurationMs(", "    private fun selectedTaskForStart(")
    method = method.replace("private fun changedDurationMs", "fun changedDurationMs", 1)
    program = "object DurationLimits { const val MinuteMs = 60000L; const val MaxMs = 10800000L }\n"
    program += "class TimerSettings(val duration: Long) { fun durationMsFor(phase: String) = duration }\nclass Probe {\n" + method + "}\n"
    cases = [(60000, 60000, delta) for delta in (-2, 0, 1, 180)]
    cases += [(case["localMs"], case["projectedMs"], case["delta"])
              for case in MUTATION_CASES["androidDurationDivergence"]]
    rows = ", ".join(f"Pair({local}L, {delta})" for local, _, delta in cases)
    program += f'fun main() {{ for ((local, delta) in listOf({rows})) println(Probe().changedDurationMs(TimerSettings(local), "focus", delta)) }}\n'
    path = tmp / "duration.kt"
    path.write_text(program)
    compiler = os.environ.get("KOTLINC", "/Applications/Android Studio.app/Contents/plugins/Kotlin/kotlinc/bin/kotlinc")
    java = os.environ.get("JAVA_HOME", "/Applications/Android Studio.app/Contents/jbr/Contents/Home")
    jar = tmp / "duration.jar"
    subprocess.run([compiler, str(path), "-include-runtime", "-d", str(jar)],
                   env=dict(os.environ, JAVA_HOME=java), capture_output=True, check=True)
    output = subprocess.run([str(Path(java) / "bin/java"), "-jar", str(jar)],
                            capture_output=True, text=True, check=True).stdout.splitlines()
    for (local, projected, delta), expected in zip(cases, output, strict=True):
        value = request("androidCoordinator", {"kind": "changeDuration", "phase": "focus", "delta": delta})
        value["localDurationsMs"]["focus"] = local
        value["workspace"]["base"]["durationsMs"]["focus"] = projected
        planned = core("workspace.intent.v1", value)
        operations = planned["operations"]["durationOperations"]
        if expected == "null":
            assert operations == [] and planned["outcome"] == "noop", (local, projected, delta)
        else:
            assert len(operations) == 1 and operations[0]["durationMs"] == int(expected), (local, projected, delta, expected, planned)
    return len(output)


def android_add_program(identity):
    """Kotlin program running the unchanged addTask and addTaskLocked once per androidAdd case."""
    source = SUITE / "android/app/src/main/java/me/egigoka/pomodorough/data/TimerRepository.kt"
    method = section(source, "    override suspend fun addTask(title: String): Boolean {",
                     "    override suspend fun deleteTask(taskId: String) {")
    method = method.replace("override suspend fun addTask", "suspend fun addTask", 1)
    task_edit = declaration_block(source.parent, "data class TaskEdit", "TimerRepository.kt")
    program = "import kotlin.coroutines.*\n" + task_edit
    program += "data class FocusTask(val id: String, val title: String)\n"
    program += "object TaskOperationType { const val Upsert = \"upsert\" }\n"
    program += "class MutationLock { suspend fun <T> withLock(block: suspend () -> T): T = block() }\n"
    program += "class Probe(val known: Boolean, val active: Boolean) {\n"
    program += f'val canonical = FocusTask("{identity["id"]}", "{identity["title"]}")\n'
    program += "val tasks = if (known) listOf(canonical) else emptyList()\nvar route = \"none\"\n"
    program += "val mutationLock = MutationLock()\n"
    program += "suspend fun initialize() {}\nfun taskFromSharedCore(title: String) = canonical\n"
    # addTask refuses before a local workspace exists (R54-A09, released in
    # Android 0.56.0 at 86a884c) and settles a pending task deletion inside the
    # mutation lock (R55-AV21); the probe's workspace is loaded with no pending deletion.
    program += "lateinit var local: Any\ninit { local = Unit }\n"
    program += "suspend fun finishPendingTaskDeletionLocked(): Boolean = false\n"
    program += "fun mutationsBlocked(): Boolean = false\n"
    program += "suspend fun selectTaskLocked(taskId: String?): Boolean { route = \"select\"; return true }\n"
    program += "suspend fun commitTaskOperationLocked(type: String, task: FocusTask, select: Boolean, identityValidated: Boolean): Boolean { route = \"upsert\"; return !active }\n"
    program += "suspend fun afterLocalMutation() {}\n"
    program += method + "}\n"
    program += "fun <T> runSync(block: suspend () -> T): T { var result: Result<T>? = null; block.startCoroutine(object: Continuation<T> { override val context = EmptyCoroutineContext; override fun resumeWith(value: Result<T>) { result = value } }); return result!!.getOrThrow() }\n"
    program += "fun main() {\n"
    for case in MUTATION_CASES["androidAdd"]:
        known = str(case["existing"]).lower()
        active = str(case["status"] in ("running", "paused")).lower()
        program += f'run {{ val probe = Probe({known}, {active}); val saved = runSync {{ probe.addTask("Cafe\\u0301") }}; println("${{probe.route}}|$saved") }}\n'
    return program + "}\n"


def android_add(tmp):
    identity = core("task.identity.v1", {"title": "Café"})
    program = android_add_program(identity)
    path = tmp / "add-task.kt"
    path.write_text(program)
    compiler = os.environ.get("KOTLINC", "/Applications/Android Studio.app/Contents/plugins/Kotlin/kotlinc/bin/kotlinc")
    java = os.environ.get("JAVA_HOME", "/Applications/Android Studio.app/Contents/jbr/Contents/Home")
    jar = tmp / "add-task.jar"
    subprocess.run([compiler, str(path), "-include-runtime", "-d", str(jar)],
                   env=dict(os.environ, JAVA_HOME=java), capture_output=True, text=True, check=True)
    lines = subprocess.run([str(Path(java) / "bin/java"), "-jar", str(jar)],
                           capture_output=True, text=True, check=True).stdout.splitlines()
    for case, line in zip(MUTATION_CASES["androidAdd"], lines, strict=True):
        route, saved = line.split("|")
        expected_route = "select" if case["existing"] else "upsert"
        assert route == expected_route, (case, line)
        value = request("androidCoordinator", {"kind": "addAndSelectTask", "title": case["title"]})
        if case["existing"]:
            value["workspace"]["base"]["tasks"] = [{"id": identity["id"], "title": identity["title"]}]
        if case["selected"]:
            value["workspace"]["base"]["selectedTaskId"] = identity["id"]
        if case["status"] != "idle":
            timer = dict(TIMER, phase=case["phase"], status=case["status"])
            if case["phase"] != "focus":
                timer["plannedDurationMs"] = 120000
            if case["timerTask"]:
                timer["taskId"] = identity["id"]
            value["workspace"]["base"]["canonicalTimer"] = timer
        planned = core("workspace.intent.v1", value)["operations"]
        assert [len(planned[domain]) for domain in ("taskOperations", "selectedTaskOperations", "commands")] == [case[key] for key in ("tasks", "selection", "commands")], case
        if case["existing"]:
            assert saved == "true" and case["tasks"] == 0, (case, line)
        elif case["status"] != "idle":
            assert saved == "false" and case["tasks"] == 0, (case, line)
        else:
            assert saved == "true" and case["tasks"] == 1, (case, line)
    return len(lines)


def pwa():
    # Since server 2ac5fed persistRetargetOperation hands Core a selectTask
    # intent with the displayed timer and keeps the command Core builds.
    value = request("pwaStorage", {"kind": "selectTask", "taskId": None})
    identity = core("task.identity.v1", {"title": "Café"})
    value["workspace"]["base"]["tasks"] = [{"id": identity["id"], "title": identity["title"]}]
    value["workspace"]["base"]["selectedTaskId"] = identity["id"]
    value["workspace"]["base"]["canonicalTimer"] = {**TIMER, "taskId": identity["id"]}
    run = subprocess.run(["node", str(ROOT / "scripts/workspace_intent_probe_pwa.cjs")],
                         input=json.dumps({"leg": "retarget", "cases": [{"input": value}]}),
                         capture_output=True, text=True, env=dict(os.environ, POMODOROUGH_CORE_BRIDGE=str(BRIDGE)))
    assert run.returncode == 0, run.stderr
    actual, = json.loads(run.stdout)
    assert actual["intent"] == value["intent"], actual["intent"]
    assert actual["requestedTimer"] == value["workspace"]["base"]["canonicalTimer"], actual["requestedTimer"]
    value["requestedTimer"] = actual["requestedTimer"]
    result = core("workspace.intent.v1", value)["commands"]
    assert len(result) == 1 and result[0]["type"] == "retarget", result
    assert actual["command"] == result[0], (actual["command"], result[0])
    return 1


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        temporary = Path(directory)
        print({"desktop": desktop(), "apple": apple(temporary),
               "androidDuration": android(temporary), "androidAdd": android_add(temporary),
               "pwa": pwa()})

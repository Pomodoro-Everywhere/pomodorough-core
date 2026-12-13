#!/usr/bin/env python3
"""Run production-source intent probes against the native Core dispatcher.

Desktop, Apple, and Android methods are extracted and execute unchanged; stubs
provide storage, clocks, model constants, and localization only. The PWA leg
composes the unchanged browser modules over fake IndexedDB
(scripts/pwa_probe_runtime.cjs). This is partial source parity, not a client
integration test.
"""
import ast
import copy
from datetime import datetime
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
import tempfile
import types

from client_declarations import declaration_block, declaring_file, suite_root

ROOT = Path(__file__).resolve().parents[1]
SUITE = suite_root(ROOT)
BRIDGE = ROOT / "target/debug/examples/completion_policy_probe"
FIXTURE = json.loads((ROOT / "fixtures/workspace-intent-v1.json").read_text())
APPLE_SOURCES = SUITE / "apple/Sources"
ANDROID_MAIN = SUITE / "android/app/src/main/java"
# Apple and Android declarations are found wherever the client keeps them.
DECLARATIONS = {
    "apple": (APPLE_SOURCES, "func nextPhaseGeneration", "*.swift"),
    "skip": (APPLE_SOURCES, "func skipDestinationFromFocus", "*.swift"),
    "android": (ANDROID_MAIN, "fun validTransition", "*.kt"),
    "android_cancel": (ANDROID_MAIN, "fun cancelAndClearTypes", "*.kt"),
}
SOURCES = {
    **{name: declaring_file(*declaration) for name, declaration in DECLARATIONS.items()},
    "desktop": SUITE / "desktop/src/pomodorough/terminal.py",
    "storage": SUITE / "desktop/src/pomodorough/storage.py",
    "desktop_core": SUITE / "desktop/src/pomodorough/core.py",
    "pwa": SUITE / "server/web/app-storage.js",
    "pwa_clock": SUITE / "server/web/app-state.js",
    "pwa_view": SUITE / "server/web/app-view.js",
    "pwa_requests": SUITE / "server/web/sync-storage.js",
}


def request(profile, action, status="idle"):
    value = copy.deepcopy(FIXTURE["request"])
    value["compatibility"] = profile
    value["intent"] = {"kind": action}
    if status != "idle":
        timer = copy.deepcopy(FIXTURE["timer"])
        timer["status"] = status
        if status == "completed":
            timer["elapsedAtAnchorMs"] = timer["plannedDurationMs"]
        value["workspace"]["base"]["canonicalTimer"] = timer
        if (profile in ("desktopStorage", "desktopTerminal", "pwaStorage")
                and action in ("restart", "cancelAndClear")
                or profile == "desktopTerminal" and action == "cancel"):
            value["requestedTimer"] = copy.deepcopy(timer)
    return value


def core(value):
    payload = {"operation": "workspace.intent.v1", "input": value}
    result = subprocess.run([str(BRIDGE)], input=json.dumps(payload) + "\n",
                            text=True, capture_output=True, check=True)
    output = json.loads(result.stdout)
    assert "error" not in output, output
    return output


def python_method(path, name):
    tree = ast.parse(path.read_text())
    method = next(node for node in ast.walk(tree)
                  if isinstance(node, ast.FunctionDef) and node.name == name)
    module = ast.Module(body=[method], type_ignores=[])
    namespace = {"Any": object, **desktop_constants(), "InvalidAction": ValueError}
    exec(compile(module, str(path), "exec"), namespace)
    return namespace[name]


def desktop_store(methods, functions):
    """Build Desktop's `Store` holding only the named production methods.

    The methods keep their decorators and call each other through the class as
    in production; the named module-level functions are compiled beside them.
    Callers set storage reads on the instance.
    """
    path = SOURCES["storage"]
    tree = ast.parse(path.read_text())
    store = next(node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == "Store")
    store.body = [node for node in store.body if isinstance(node, ast.FunctionDef) and node.name in methods]
    helpers = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name in functions]
    found = {node.name for node in store.body + helpers}
    assert found == set(methods) | set(functions), sorted(set(methods) | set(functions) - found)
    future = ast.ImportFrom(module="__future__", names=[ast.alias(name="annotations")], level=0)
    namespace = {"Any": object, **desktop_constants()}
    module = ast.Module(body=[future, *helpers, store], type_ignores=[])
    exec(compile(ast.fix_missing_locations(module), str(path), "exec"), namespace)
    return namespace["Store"]


def desktop_constants():
    """Return Desktop's production phase and timer status constants."""
    tree = ast.parse(SOURCES["desktop_core"].read_text())
    names = {"ACTIVE_STATUSES", "TERMINAL_STATUSES", "PHASES"}
    assigns = [node for node in tree.body if isinstance(node, ast.Assign)
               and any(isinstance(target, ast.Name) and target.id in names for target in node.targets)]
    namespace = {}
    exec(compile(ast.Module(body=assigns, type_ignores=[]), str(SOURCES["desktop_core"]), "exec"), namespace)
    assert names <= namespace.keys(), sorted(names - namespace.keys())
    return {name: namespace[name] for name in names}


# Probe-only checker cases. The shared fixture's seven checker cases are also
# read by name by the Rust tests, so these stay here. Each reaches a Desktop
# branch the fixture cases do not: a pending queue (`_ends_timer`) and the
# terminal statuses only the real `queue_restart` caller admits.
DESKTOP_CHECKER_CASES = (
    {"name": "storageRestartEvictedBehindQueuedRestart", "profile": "desktopStorage", "intent": "restart",
     "status": "completed", "retainedHistory": True, "pending": "queuedRestart", "commands": []},
    {"name": "storageRestartEvictedBehindQueuedClear", "profile": "desktopStorage", "intent": "restart",
     "status": "completed", "retainedHistory": True, "pending": "queuedClear", "commands": []},
    {"name": "storageRestartEvictedBehindCancelAndUnrelatedStart", "profile": "desktopStorage", "intent": "restart",
     "status": "completed", "retainedHistory": True, "pending": "cancelThenUnrelatedStart", "commands": []},
    {"name": "storageRestartEvictedBehindUnrelatedCancel", "profile": "desktopStorage", "intent": "restart",
     "status": "completed", "retainedHistory": True, "pending": "unrelatedCancel", "commands": []},
    {"name": "storageRestartEvictedCancelled", "profile": "desktopStorage", "intent": "restart",
     "status": "cancelled", "retainedHistory": True, "commands": ["clear", "start"]},
    {"name": "storageRestartEvictedSuperseded", "profile": "desktopStorage", "intent": "restart",
     "status": "superseded", "retainedHistory": True, "commands": ["clear", "start"]},
)
CHECKER_NOW_MS = 1784548810000


def pending_queue(name):
    """Return the Core commands and never-sent ids of a named local queue."""
    restart = core(checker_request(next(item for item in FIXTURE["checkerCases"]
                                        if item["name"] == "storageRestartEvicted")))
    cancel = core(request("desktopStorage", "cancel", "running"))
    unrelated_cancel = copy.deepcopy(cancel["commands"])
    unrelated_cancel[0]["timerId"] = "other-timer"
    commands = {"queuedRestart": restart["commands"], "queuedClear": restart["commands"][:1],
                "cancelThenUnrelatedStart": cancel["commands"] + restart["commands"][1:],
                "unrelatedCancel": unrelated_cancel}[name]
    return commands, [command["id"] for command in commands]


def checker_request(case):
    value = request(case["profile"], case["intent"], case["status"])
    value["replicationMode"] = case.get("replicationMode", "centralized")
    if case.get("retainedHistory"):
        value["workspace"]["base"]["canonicalTimer"] = None
        value["workspace"]["base"]["history"] = [copy.deepcopy(FIXTURE["retainedCompletion"])]
    if case.get("presentedAnchorAt"):
        value["requestedTimer"]["anchorAt"] = case["presentedAnchorAt"]
    if case.get("presentedTimerId"):
        value["requestedTimer"]["id"] = case["presentedTimerId"]
    if case.get("pending"):
        local, never_sent = pending_queue(case["pending"])
        value["workspace"]["local"]["commands"] = local
        value["workspace"]["neverSent"]["commands"] = never_sent
    return value


def desktop_checker_cases():
    count = 0
    for case in [*FIXTURE["checkerCases"], *DESKTOP_CHECKER_CASES]:
        value = checker_request(case)
        output = core(value)
        actual = [command["type"] for command in output["commands"]]
        assert actual == case["commands"], (case["name"], actual)
        if case["intent"] == "start":
            owner = desktop_checker_store()()
            assert desktop_start_ownership(owner, case, output) == case["centralOwnership"], case["name"]
        else:
            assert desktop_queued(value)[0] == actual, (case["name"], actual)
        count += 1
    for profile, action in (("desktopStorage", "restart"), ("desktopStorage", "cancelAndClear"),
                            ("desktopTerminal", "restart"), ("desktopTerminal", "cancel")):
        for status in FIXTURE["statuses"]:
            value = request(profile, action, status)
            actual = [command["type"] for command in core(value)["commands"]]
            assert desktop_queued(value)[0] == actual, (profile, action, status, actual)
            count += 1
    return count + desktop_restart_task_cases() + desktop_divergence_cases()


def other_device_finish_request():
    """Return a restart of a completed timer whose finish on record came from another device."""
    value = request("desktopStorage", "restart", "completed")
    for timer, command_id in ((value["requestedTimer"], "finish-on-screen"),
                              (value["workspace"]["base"]["canonicalTimer"], "finish-from-other-device")):
        timer["lastIntent"] = {"type": "finish", "commandId": command_id, "occurredAt": timer["anchorAt"]}
    return value


def retained_behind_pending_cancel_request():
    """Return a restart of a retained completion while a cancel of that same timer is still queued."""
    value = checker_request(next(item for item in FIXTURE["checkerCases"] if item["name"] == "storageRestartEvicted"))
    queued = core(request("desktopStorage", "cancel", "running"))["commands"]
    value["workspace"]["local"]["commands"] = queued
    value["workspace"]["neverSent"]["commands"] = [command["id"] for command in queued]
    return value


# Desktop restarts in these states and the Core plan does not. Both sides are
# pinned so either one changing fails here; R55-C16-lows reports the split.
# Desktop's `_is_action_timer` accepts any finish of the same terminal timer,
# and `_retained_terminal_context` accepts a queue that only ends that timer;
# Core's `stale_target` compares the finish command id and `target` needs an
# empty local queue.
DESKTOP_CORE_DIVERGENCES = (
    ("sameIdTerminalOtherDeviceFinish", other_device_finish_request, ["clear", "start"], []),
    ("retainedBehindPendingCancel", retained_behind_pending_cancel_request, ["clear", "start"], []),
)


def desktop_divergence_cases():
    for name, build, desktop_commands, core_commands in DESKTOP_CORE_DIVERGENCES:
        value = build()
        planned = [command["type"] for command in core(value)["commands"]]
        assert planned == core_commands, (name, "core", planned)
        assert desktop_queued(value)[0] == desktop_commands, (name, "desktop")
    return len(DESKTOP_CORE_DIVERGENCES)


def desktop_checker_store():
    return desktop_store({"queue_restart", "queue_cancel_and_clear", "_terminal_action_context",
                          "_is_action_timer", "_retained_terminal_context", "_timer_fingerprint",
                          "_apply_timer_command_side_effects"}, {"_ends_timer"})


def desktop_start_ownership(owner, case, output):
    """Return whether Desktop and Core both record centralized ownership for a start."""
    writes = []
    owner.replication_mode, owner.device_id = case["replicationMode"], "device-local"
    owner._set_meta = lambda key, data: writes.append((key, data))
    owner._apply_finish_command = lambda *_: None
    owner._apply_timer_command_side_effects(output["commands"][0], None)
    source = any(key == "centralizedTimerOwnership" for key, _ in writes)
    planned = any(write["kind"] == "recordStart" for write in output["ownershipWrites"])
    assert source == planned, (case["name"], source, planned)
    return source


def desktop_queued(value, selected_task_id=None):
    """Return the command types and selected task Desktop's real caller queues for `value`; stale gives `([], None)`.

    Restart goes through `queue_restart` and both cancels through
    `queue_cancel_and_clear`, so each caller passes its own status set and
    task validation. Storage reads come from `value`; reservation and the
    queue write are recorded instead of stored.
    """
    from contextlib import nullcontext
    owner, base, queued = desktop_checker_store()(), value["workspace"]["base"], []
    state = {"snapshot": {"history": base["history"]}, "pending": value["workspace"]["local"]["commands"]}
    projected = types.SimpleNamespace(canonical_timer=base["canonicalTimer"], tasks=base["tasks"])
    owner.load = lambda **_: state
    owner.projected_state = lambda **_: projected
    owner.projected_settings = lambda *_: {"selectedPhase": "focus", "durationsMs": base["durationsMs"],
                                           "selectedTaskId": selected_task_id}
    owner._immediate_transaction, owner._ensure_no_pending_resolution = nullcontext, lambda: None
    owner._after_local_mutation_locked = lambda: None
    owner._reserve_generation = lambda *_, **__: (CHECKER_NOW_MS, [1, 2], [(CHECKER_NOW_MS, 0)] * 2)
    owner._reserve_uuid7_ids = lambda _, count: FIXTURE["request"]["identities"]["commandUuids"][:count]
    owner._queue_reserved_pair = lambda first, second, *rest: queued.append(([first[0], second[0]], rest[2])) or (
        first, second)
    caller = owner.queue_restart if value["intent"]["kind"] == "restart" else owner.queue_cancel_and_clear
    try:
        caller(value.get("requestedTimer"), "focus", base["durationsMs"], now_ms=CHECKER_NOW_MS)
    except ValueError as error:
        if not str(error).startswith("Timer changed before"):
            raise
        return [], None
    (commands, task), = queued
    return commands, task


def desktop_restart_task_cases():
    """Check that restart drops a selected task the projection no longer has; cancel passes it through."""
    count = 0
    for action, status, dropped in (("restart", "completed", None), ("cancelAndClear", "running", "task-present")):
        value = request("desktopStorage", action, status)
        for tasks, expected in (([{"id": "task-present"}], "task-present"), ([], dropped)):
            value["workspace"]["base"]["tasks"] = tasks
            assert desktop_queued(value, "task-present")[1] == expected, (action, tasks)
            count += 1
    return count


def desktop():
    validate = python_method(SOURCES["desktop"], "_validated_command")
    owner = types.SimpleNamespace(strings=types.SimpleNamespace(text=lambda key, **_: key))
    count = 0
    for action in ("start", "pause", "resume", "cancel", "clear"):
        for status in FIXTURE["statuses"]:
            try:
                validate(owner, action, {"status": status})
                accepted = True
            except ValueError as error:
                assert str(error) == "error.invalid_transition", (action, status, error)
                accepted = False
            output = core(request("desktopTerminal", action, status))
            assert accepted == bool(output["commands"]), (action, status)
            count += 1
    select = python_method(SOURCES["storage"], "set_selected_phase")
    from contextlib import nullcontext
    for before in (5, 2**63 - 1, 10**25 - 1):
        saved = {"settings": {"selectedPhase": "focus"}, "selectedPhaseVersion": before}
        owner = types.SimpleNamespace(_immediate_transaction=nullcontext,
            _ensure_no_pending_resolution=lambda: None, _normalize_settings=lambda value: value,
            get_meta=lambda key, default: saved.get(key, default),
            _set_meta=lambda key, value: saved.__setitem__(key, value),
            _after_local_mutation_locked=lambda: None)
        select(owner, "short_break")
        value = request("desktopStorage", "selectPhase")
        value["intent"]["phase"] = "short_break"
        value["selection"]["generation"] = str(before)
        assert core(value)["selection"]["generation"] == str(saved["selectedPhaseVersion"])
        count += 1
    return count


def apple(temporary):
    generation = declaration_block(*DECLARATIONS["apple"])
    skip = declaration_block(*DECLARATIONS["skip"])
    program = "enum TimerPhase: String { case shortBreak = \"short_break\", longBreak = \"long_break\" }\n"
    program += "struct Probe { var completedFocusCountToday: Int\n" + generation + skip + "}\n"
    program += 'for i in 0...12 { print(Probe(completedFocusCountToday: i).skipDestinationFromFocus().rawValue) }\n'
    program += 'print(Probe.nextPhaseGeneration(after: Int64.max))\n'
    path = temporary / "probe.swift"
    path.write_text(program)
    results = subprocess.run(["swift", str(path)], text=True, capture_output=True, check=True).stdout.splitlines()
    for count, phase in enumerate(results[:13]):
        value = request("appleWorkspace", "skip")
        value["workspace"]["base"]["history"] = [dict(id=f"h-{i}", timerId=f"t-{i}",
            phase="focus", status="completed", plannedDurationMs=60000,
            completedAt="2026-07-20T10:00:00Z") for i in range(count)]
        assert core(value)["selection"]["phase"] == phase
    value = request("appleWorkspace", "selectPhase")
    value["intent"]["phase"] = "focus"
    value["selection"]["generation"] = str(2**63 - 1)
    assert core(value)["selection"]["generation"] == results[-1]
    return 14


def android(temporary):
    valid = declaration_block(*DECLARATIONS["android"])
    valid = valid.replace("private fun validTransition", "fun validTransition", 1)
    cancel = declaration_block(*DECLARATIONS["android_cancel"])
    constants = 'object CommandType { ' + '; '.join(f'const val {s.title()} = "{s}"' for s in
        ["start", "pause", "resume", "finish", "cancel", "clear"]) + ' }\n'
    constants += 'object TimerStatus { ' + '; '.join(f'const val {s.title()} = "{s}"' for s in
        FIXTURE["statuses"]) + ' }\n'
    program = constants + 'data class CanonicalTimer(val status: String)\nclass Probe {\n'
    program += 'val ActiveStatuses = setOf("running", "paused")\n' + valid + cancel + '}\nfun main() { val p = Probe()\n'
    cases = [(a, s) for a in ("start", "pause", "resume", "cancel", "clear", "cancelAndClear")
             for s in FIXTURE["statuses"]]
    for action, status in cases:
        timer = "null" if status == "idle" else f'CanonicalTimer("{status}")'
        call = (f'p.cancelAndClearTypes({timer}).joinToString(",")' if status != "idle" else '""') if action == "cancelAndClear" else f'p.validTransition("{action}", {timer}).toString()'
        program += f'println({call})\n'
    path = temporary / "probe.kt"
    path.write_text(program + '}\n')
    compiler = os.environ.get("KOTLINC", "/Applications/Android Studio.app/Contents/plugins/Kotlin/kotlinc/bin/kotlinc")
    java = os.environ.get("JAVA_HOME", "/Applications/Android Studio.app/Contents/jbr/Contents/Home")
    jar = temporary / "probe.jar"
    subprocess.run([compiler, str(path), "-include-runtime", "-d", str(jar)], env=dict(os.environ, JAVA_HOME=java), check=True, capture_output=True)
    results = subprocess.run([str(Path(java) / "bin/java"), "-jar", str(jar)], text=True, capture_output=True, check=True).stdout.splitlines()
    for (action, status), expected in zip(cases, results, strict=True):
        commands = core(request("androidCoordinator", action, status))["commands"]
        actual = ",".join(c["type"] for c in commands) if action == "cancelAndClear" else str(bool(commands)).lower()
        assert actual == expected, (action, status, actual, expected)
    return len(cases)


def pwa_steps(steps):
    """Run each step in a fresh PWA tab whose IndexedDB holds the step's request records."""
    run = subprocess.run(["node", str(ROOT / "scripts/workspace_intent_probe_pwa.cjs")],
                         input=json.dumps({"leg": "step", "cases": steps}), text=True, capture_output=True,
                         env={**os.environ, "POMODOROUGH_CORE_BRIDGE": str(BRIDGE), "TZ": "UTC"})
    assert run.returncode == 0, run.stderr
    return json.loads(run.stdout)


def pwa(temporary):
    cases = []
    for action, status in [("start", "idle"), ("pause", "running"), ("resume", "paused"), ("cancel", "running"), ("clear", "completed")]:
        for phase in ("focus", "short_break", "long_break"):
            value = request("pwaStorage", action, status)
            value["selection"]["phase"] = phase
            output = core(value)
            cases.append({"input": value, "command": output["commands"][0]})
    # A sequence step's records carry the observation the previous Core result
    # persisted, so each step replays in a fresh tab without losing continuity.
    steps = [step for sequence in pwa_active_sequences() for step in sequence]
    observed = pwa_steps([{"input": case["input"], "read": False} for case in cases]
                         + [{"input": step["input"], "read": step["command"] is None} for step in steps])
    assert observed[:len(cases)] == [case["command"] for case in cases]
    for step, source in zip(steps, observed[len(cases):], strict=True):
        expected = step["command"] or pwa_display(step["reading"])
        assert source == expected, (step["input"]["intent"], source, expected)
    return len(cases) + len(steps)


def pwa_display(reading):
    remaining = reading["remainingMs"]
    seconds = math.ceil(remaining / 1000)
    return {"elapsedMs": reading["elapsedMs"], "remainingMs": remaining,
            "totalSeconds": seconds, "timeText": f"{seconds // 60:02d}:{seconds % 60:02d}"}


def pwa_step(value, timer, command=None, reading=None, reset=False):
    return {"input": value, "timer": timer, "command": command,
            "reading": reading, "resetClock": reset}


def pwa_at(value, at, monotonic, identity="browser-session-1"):
    value = copy.deepcopy(value)
    value["clock"].update(physicalNow=at, observedAt=at, occurredAt=at,
                          monotonicNowMs=monotonic, continuityId=identity)
    wall = int(datetime.fromisoformat(at.replace("Z", "+00:00")).timestamp() * 1000)
    wall = max(wall, value["allocation"]["hlc"]["wallMs"])
    stamp = f"{wall:012x}"
    value["identities"]["commandUuids"] = [f"{stamp[:8]}-{stamp[8:]}-7000-8000-000000000001"]
    return value


def pwa_active_sequences():
    seed = request("pwaStorage", "selectPhase", "running")
    seed["intent"]["phase"] = "focus"
    seed = pwa_at(seed, "2026-07-20T12:00:10Z", 100)
    sampled = core(seed)
    timer = seed["workspace"]["base"]["canonicalTimer"]
    assert sampled["observation"]["monotonicAnchor"]["sampledTrustedNowMs"] == 1784548810000
    sequence = [pwa_step(seed, timer, reading=sampled["timerObservation"])]
    value = copy.deepcopy(seed)
    value["observation"] = sampled["observation"]
    value["intent"] = {"kind": "pause"}
    pause = pwa_at(value, "2026-07-20T12:01:20Z", 1100)
    paused = core(pause)
    assert paused["commands"][0]["observedElapsedMs"] == 16000
    sequence.append(pwa_step(pause, timer, paused["commands"][0]))
    paused_timer = paused["projection"]["canonicalTimer"]
    sequence.append(pwa_step(pause, paused_timer, reading=paused["timerObservation"]))
    value["workspace"] = paused["workspace"]
    value["allocation"] = paused["allocation"]
    value["observation"] = paused["observation"]
    value["intent"] = {"kind": "resume"}
    resume = pwa_at(value, "2026-07-20T12:01:21Z", 2100)
    resumed = core(resume)
    sequence.append(pwa_step(resume, paused_timer, resumed["commands"][0]))
    running = resumed["projection"]["canonicalTimer"]
    sequence.append(pwa_step(resume, running, reading=resumed["timerObservation"]))
    value["workspace"] = resumed["workspace"]
    value["allocation"] = resumed["allocation"]
    value["observation"] = resumed["observation"]
    value["intent"] = {"kind": "pause"}
    backwards = pwa_at(value, "2026-07-20T11:59:20Z", 3100)
    backwards["identities"]["commandUuids"] = ["019f7f66-f268-7000-8000-000000000002"]
    reverse = core(backwards)
    assert reverse["commands"][0]["observedElapsedMs"] == 17000
    sequence.append(pwa_step(backwards, running, reverse["commands"][0]))
    return [sequence, *pwa_discontinuous_sequences(seed, sampled, timer),
            *pwa_absent_sequences(seed, sampled, timer),
            pwa_fractional_sequence(), pwa_deadline_sequence()]


def pwa_fractional_sequence():
    seed = request("pwaStorage", "selectPhase", "running")
    seed["intent"]["phase"] = "focus"
    seed = pwa_at(seed, "2026-07-20T12:00:10Z", 100.25)
    sampled = core(seed)
    timer = seed["workspace"]["base"]["canonicalTimer"]
    value = copy.deepcopy(seed)
    value["intent"] = {"kind": "pause"}
    value["observation"] = sampled["observation"]
    value["clock"]["monotonicNowMs"] = 1099.75
    reading = copy.deepcopy(value)
    reading["intent"] = {"kind": "selectPhase", "phase": "focus"}
    live = core(reading)
    output = core(value)
    assert output["commands"][0]["observedElapsedMs"] == 16000
    return [pwa_step(seed, timer, reading=sampled["timerObservation"]),
            pwa_step(reading, timer, reading=live["timerObservation"]),
            pwa_step(value, timer, output["commands"][0])]


def pwa_deadline_sequence():
    seed = request("pwaStorage", "selectPhase", "running")
    seed["intent"]["phase"] = "focus"
    seed = pwa_at(seed, "2026-07-20T12:00:10Z", 100.25)
    sampled = core(seed)
    near = copy.deepcopy(seed)
    near["observation"] = sampled["observation"]
    near["clock"]["monotonicNowMs"] = 45099.75
    live = core(near)
    timer = seed["workspace"]["base"]["canonicalTimer"]
    return [pwa_step(seed, timer, reading=sampled["timerObservation"]),
            pwa_step(near, timer, reading=live["timerObservation"])]


def pwa_absent_sequences(seed, sampled, timer):
    missing = copy.deepcopy(seed)
    missing["observation"] = sampled["observation"]
    missing["clock"].pop("monotonicNowMs")
    missing["clock"].pop("continuityId")
    missing["clock"].update(physicalNow="2026-07-20T12:00:20Z",
                            observedAt="2026-07-20T12:00:20Z", occurredAt="2026-07-20T12:00:20Z")
    absent = core(missing)
    resumed = pwa_at(missing, "2026-07-20T12:00:40Z", 2100)
    resumed["observation"] = absent["observation"]
    live = core(resumed)
    backward = pwa_at(missing, "2026-07-20T12:00:40Z", 50)
    backward["observation"] = absent["observation"]
    reset = core(backward)
    prefix = [pwa_step(seed, timer, reading=sampled["timerObservation"]),
              pwa_step(missing, timer, reading=absent["timerObservation"])]
    reboot = copy.deepcopy(missing)
    reboot["clock"]["continuityId"] = "browser-session-2"
    restarted = core(reboot)
    next_boot = pwa_at(reboot, "2026-07-20T12:00:40Z", 2100, "browser-session-2")
    next_boot["observation"] = restarted["observation"]
    next_reading = core(next_boot)
    return [
        [*prefix, pwa_step(resumed, timer, reading=live["timerObservation"])],
        [*prefix, pwa_step(backward, timer, reading=reset["timerObservation"])],
        [prefix[0], pwa_step(reboot, timer, reading=restarted["timerObservation"], reset=True),
         pwa_step(next_boot, timer, reading=next_reading["timerObservation"])],
    ]


def pwa_discontinuous_sequences(seed, sampled, timer):
    sequences = []
    for name, monotonic, identity, anchor in [
        ("null", 1100, "browser-session-1", None),
        ("backwards", 50, "browser-session-1", sampled["observation"]["monotonicAnchor"]),
        ("restart", 1100, "browser-session-2", sampled["observation"]["monotonicAnchor"]),
    ]:
        value = copy.deepcopy(seed)
        value["intent"] = {"kind": "pause"}
        value["observation"]["monotonicAnchor"] = anchor
        value = pwa_at(value, "2026-07-20T12:00:12Z", monotonic, identity)
        output = core(value)
        assert output["commands"][0]["observedElapsedMs"] == 17000, name
        if name == "backwards":
            sequences.append([pwa_step(seed, timer, reading=sampled["timerObservation"]),
                              pwa_step(value, timer, output["commands"][0])])
        else:
            sequences.append([pwa_step(value, timer, output["commands"][0], name == "restart")])
    replacement = copy.deepcopy(seed)
    replacement["intent"] = {"kind": "pause"}
    replacement["observation"] = sampled["observation"]
    replacement["workspace"]["base"]["canonicalTimer"]["id"] = "replacement-timer"
    replacement = pwa_at(replacement, "2026-07-20T12:00:12Z", 1100)
    output = core(replacement)
    assert output["commands"][0]["observedElapsedMs"] == 17000
    sequences.append([pwa_step(seed, timer, reading=sampled["timerObservation"]), pwa_step(replacement,
        replacement["workspace"]["base"]["canonicalTimer"], output["commands"][0])])
    return sequences


def main():
    with tempfile.TemporaryDirectory(prefix="workspace-intent-probe-") as directory:
        temporary = Path(directory)
        for name, count in [("desktop", desktop()), ("desktop checker", desktop_checker_cases()), ("apple", apple(temporary)),
                            ("android", android(temporary)), ("pwa", pwa(temporary))]:
            print(f"{name}: {count} production-source parity cases passed")
    for path in dict.fromkeys(SOURCES.values()):
        print(f"{path.relative_to(SUITE)} sha256={hashlib.sha256(path.read_bytes()).hexdigest()}")


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        print(error.stdout or "")
        print(error.stderr or "")
        raise

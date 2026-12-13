#!/usr/bin/env python3
"""Execute Desktop and PWA production methods; pin Apple/Android source predicates.

Partial source parity, not client integration. Core output comes from native bridge.
"""
import ast
import copy
from datetime import datetime
from functools import lru_cache
import hashlib
import json
from pathlib import Path
import subprocess
import os
import time
import types

from client_declarations import suite_root

ROOT = Path(__file__).resolve().parents[1]
SUITE = suite_root(ROOT)
FIXTURE = json.loads((ROOT / "fixtures/read-model-v1.json").read_text())
BRIDGE = ROOT / "target/debug/examples/read_model_probe"


def core(request):
    result = subprocess.run([str(BRIDGE)], input=json.dumps({"operation": "workspace.readModel.v1", "input": request}) + "\n",
                            text=True, capture_output=True, check=True)
    value = json.loads(result.stdout)
    assert "error" not in value, value
    return value


def core_task_id():
    result = subprocess.run([str(BRIDGE)], input=json.dumps({"operation": "task.identity.v1", "input": {"title":"Study"}}) + "\n",
                            text=True, capture_output=True, check=True)
    return json.loads(result.stdout)["id"]


def core_projected_history(request):
    """History as Apple publishes it: Core's projection output, which records elapsedMs on every row."""
    value = request["source"]["value"]
    projected = core_dispatch("projection.apply.v2", {"base": value["base"], "pending": value["local"],
                                                      "now": request["observedAt"]})
    assert all(type(item.get("elapsedMs")) is int for item in projected["history"]), projected["history"]
    return projected["history"]


def core_dispatch(operation, value):
    result = subprocess.run([str(BRIDGE)], input=json.dumps({"operation": operation, "input": value}) + "\n",
                            text=True, capture_output=True, check=True)
    output = json.loads(result.stdout)
    assert "error" not in output, output
    return output


def core_rejects(request):
    result = subprocess.run([str(BRIDGE)], input=json.dumps({"operation": "workspace.readModel.v1", "input": request}) + "\n",
                            text=True, capture_output=True, check=True)
    return "error" in json.loads(result.stdout)


def pwa_reads(cases):
    """Run the PWA read path on each case; its Core calls use the same native bridge."""
    run = subprocess.run(["node", str(ROOT / "scripts/read_model_probe_pwa.cjs")],
                         input=json.dumps({"leg": "read", "cases": cases}), text=True, capture_output=True,
                         env={**os.environ, "POMODOROUGH_CORE_BRIDGE": str(BRIDGE)})
    assert run.returncode == 0, run.stderr
    return json.loads(run.stdout)


def pwa_case(request, **flags):
    return {"workspace": copy.deepcopy(request["source"]["value"]), "selectedPhase": request["selectedPhase"],
            "observedAt": request["observedAt"], **flags}


# The PWA rings a finished timer before its clear control appears, so only the
# completed rows vary the completion alert.
PWA_READINESS = [(status, blocked, ringing) for status in ("running", "paused", "completed")
                 for blocked in (False, True) for ringing in ((False, True) if status == "completed" else (False,))]


class RuntimeChecks:
    """Count every runtime parity check that held, so the report counts real asserts."""

    def __init__(self):
        self.passed = 0

    def __call__(self, condition, *detail):
        assert condition, detail
        self.passed += 1


def compare_pwa_readiness(request, check):
    reads, cases = [], []
    for status, blocked, ringing in PWA_READINESS:
        timer = {**FIXTURE["timer"], "status": status}
        if status == "completed":
            timer["elapsedAtAnchorMs"] = timer["plannedDurationMs"]
        request["source"]["value"]["base"]["canonicalTimer"] = timer
        request["profile"] = "pwaStorage"
        reads.append(core(request))
        cases.append(pwa_case(request, blocked=blocked, ringing=ringing))
    for row, read, pwa in zip(PWA_READINESS, reads, pwa_reads(cases), strict=True):
        status, blocked, ringing = row
        available, shown = read["availableIntents"], pwa["controls"]
        check(shown["toggle"] == (not blocked and any(item in available for item in ("start", "pause", "resume"))), row)
        check(shown["finish"] == ("finish" in available and not blocked), row)
        check(shown["cancel"] == ("cancelAndClear" in available and not blocked), row)
        check(shown["clear"] == (ringing and not blocked), row)
        check(shown["skip"] == (read["cadence"]["skipDestination"] is not None and not blocked), row)


def cadence_history(count):
    return [{"id": f"h{i}", "timerId": f"t{i}", "phase": "focus", "status": "completed",
             "plannedDurationMs": 1500000, "completedAt": "2026-03-08T05:00:00Z"} for i in range(count)]


def compare_cadence(request, desktop, check):
    cases = []
    for row in FIXTURE["cadence"]:
        request["source"]["value"]["base"]["history"] = cadence_history(row["count"])
        cases.append(pwa_case(request))
    for row, measured in zip(FIXTURE["cadence"], pwa_reads(cases), strict=True):
        count = row["count"]
        history = cadence_history(count)
        request["source"]["value"]["base"]["history"] = history
        canonical = core(request)["cadence"]
        check(canonical["completedFocusToday"] == measured["count"] == count)
        check(desktop["completed_focus_count_for_day"](history, request["observedAt"]) == count)
        check(canonical["longBreakProgress"] == measured["longBreakProgress"] == desktop["long_break_progress"](count))
        check(canonical["skipDestination"] == row["skip"])


def desktop_methods():
    path = SUITE / "desktop/src/pomodorough/core.py"
    tree = ast.parse(path.read_text())
    names = {"elapsed_ms", "completed_focus_count_for_day", "long_break_progress", "task_summaries_today", "timer_for_display",
             "counted_run_ms", "recorded_elapsed_ms", "_local_tz_signature", "_local_day_for_timestamp"}
    methods = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name in names]
    assert len(methods) == len(names)
    module = ast.Module(body=[ast.ImportFrom(module="__future__", names=[ast.alias(name="annotations")], level=0),
                              *methods], type_ignores=[])
    namespace = {"datetime": datetime, "lru_cache": lru_cache, "os": os, "time": time,
                 "parse_timestamp_ms": lambda value: int(datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000)}
    exec(compile(ast.fix_missing_locations(module), str(path), "exec"), namespace)
    timer_screen = SUITE / "desktop/src/pomodorough/timer_screen.py"
    tree = ast.parse(timer_screen.read_text())
    presentation = next(node for node in ast.walk(tree) if isinstance(node, ast.FunctionDef) and node.name == "presentation")
    presentation.decorator_list = []
    module = ast.Module(body=[ast.ImportFrom(module="__future__", names=[ast.alias(name="annotations")], level=0), presentation], type_ignores=[])
    namespace.update(PHASES={"focus": {}, "short_break": {}, "long_break": {}},
        _coerced_durations_ms=lambda settings: settings["durationsMs"],
        _coerced_planned_ms=lambda timer, fallback: timer["plannedDurationMs"],
        TimerRenderState=lambda *args: types.SimpleNamespace(status=args[2], elapsed=args[3], remaining=args[5]))
    exec(compile(ast.fix_missing_locations(module), str(timer_screen), "exec"), namespace)
    controller = SUITE / "desktop/src/pomodorough/timer_interaction_controller.py"
    tree = ast.parse(controller.read_text())
    # primary_action settles a pending task delete first when the controller has one.
    names = {"primary_action", "_complete_pending_task_delete"}
    methods = [node for node in ast.walk(tree) if isinstance(node, ast.FunctionDef) and node.name in names]
    assert "primary_action" in {node.name for node in methods}
    module = ast.Module(body=[ast.ImportFrom(module="__future__", names=[ast.alias(name="annotations")], level=0), *methods], type_ignores=[])
    namespace.update(TERMINAL_STATUSES={"completed", "cancelled", "superseded"}, ACTIVE_STATUSES={"running", "paused"},
        done=lambda *effects: effects, LoadState=lambda: None, Render=lambda: None,
        Synchronize=lambda: None)
    exec(compile(ast.fix_missing_locations(module), str(controller), "exec"), namespace)
    return namespace


def desktop_gui_primary(action, status, pending_delete=None):
    calls = []
    context = types.SimpleNamespace(timer={"status": status},
        settings={"durationsMs": FIXTURE["request"]["source"]["value"]["base"]["durationsMs"]},
        store=types.SimpleNamespace(queue_restart=lambda *args: calls.append("restart")))
    owner = types.SimpleNamespace(_context=lambda: context,
        _current_timer_value=lambda current: current.timer,
        _claim_unfinished_completion=lambda current: current,
        _selected_phase_value=lambda current: "focus",
        _task_delete_attempts=0, _pending_task_delete_id=None,
        _ports=types.SimpleNamespace(issue_command=lambda name, _: calls.append(name),
            mutation_blocked=lambda: False, complete_pending_task_delete=lambda: None))
    if pending_delete is not None:
        owner._complete_pending_task_delete = types.MethodType(pending_delete, owner)
    action(owner)
    return calls


def apple_day_focus_totals(history, observed_at):
    source = (SUITE / "apple/Sources/AppStatePublisher.swift").read_text()
    methods, cursor = [], 0
    while (start := source.find("    func dayFocusTotals(", cursor)) != -1:
        end = source.index("\n    }", start) + len("\n    }")
        methods.append(source[start:end])
        cursor = end
    assert methods, "missing dayFocusTotals in AppStatePublisher.swift"
    method = "\n\n".join(methods)
    models = (SUITE / "apple/Sources/TaskHistoryModels.swift").read_text()
    start = models.index("    var recordedElapsedMs: Int64 {")
    recorded = models[start:models.index("\n", start)]
    assert recorded.endswith("}"), recorded
    program = '''import Foundation
enum TimerPhase: String, Decodable { case focus, short_break, long_break }
struct HistoryItem: Decodable {
    let phase: TimerPhase
    let status: String
    let completedAt: Date?
    let plannedDurationMs: Int64
    var elapsedMs: Int64? = nil
}
extension HistoryItem {
''' + recorded + '''
}
struct Snapshot { let history: [HistoryItem] }
class SourceProbe {
''' + method + '''
}
var calendar = Calendar(identifier: .gregorian)
calendar.timeZone = TimeZone(identifier: "America/New_York")!
let decoder = JSONDecoder()
decoder.dateDecodingStrategy = .iso8601
let history = try! decoder.decode([HistoryItem].self, from: Data(''' + json.dumps(json.dumps(history)) + '''.utf8))
let reference = ISO8601DateFormatter().date(from: ''' + json.dumps(observed_at) + ''')!
let result = SourceProbe().dayFocusTotals(for: reference, calendar: calendar, snapshot: Snapshot(history: history))
print("\\(result.finishedPomodoros) \\(result.timeSpentMs)")
'''
    run = subprocess.run(["swift", "-"], input=program, text=True,
                         capture_output=True, check=True, timeout=90)
    return tuple(map(int, run.stdout.strip().split()))


def compare_desktop_primary(desktop, check):
    """Desktop's primary action against Core's available intents per status."""
    for profile in ("desktopStorage", "desktopTerminal"):
        for row in FIXTURE["desktopPrimary"]:
            case = copy.deepcopy(FIXTURE["request"])
            case["profile"] = profile
            status = row["status"]
            if status != "idle":
                case["source"]["value"]["base"]["canonicalTimer"] = {**FIXTURE["timer"], "status": status}
                if status == "completed":
                    case["source"]["value"]["base"]["canonicalTimer"]["elapsedAtAnchorMs"] = FIXTURE["timer"]["plannedDurationMs"]
            primary = desktop_gui_primary(desktop["primary_action"], status, desktop.get("_complete_pending_task_delete"))
            available = core(case)["availableIntents"]
            check(available == row["intents"], (profile, status, available, primary))
            check(primary == (["start"] if status == "idle" else ["restart"]))


def compare_terminal_displays(request, desktop, check):
    """Cancelled, completed, and superseded timers display as Core reads them."""
    cancelled = FIXTURE["timer"].copy()
    cancelled["status"] = "cancelled"
    request["profile"] = "desktopStorage"
    request["source"]["value"]["base"]["canonicalTimer"] = cancelled
    measured = desktop["presentation"](cancelled, selected_phase="focus",
        settings={"durationsMs": request["source"]["value"]["base"]["durationsMs"]},
        now_ms=int(datetime.fromisoformat(request["observedAt"].replace("Z", "+00:00")).timestamp() * 1000))
    check(core(request)["display"]["elapsedMs"] == measured.elapsed == 0)
    completed = {**FIXTURE["timer"], "status": "completed", "elapsedAtAnchorMs": FIXTURE["timer"]["plannedDurationMs"]}
    request["source"]["value"]["base"]["canonicalTimer"] = completed
    check(core(request)["canonical"]["remainingMs"] == 0)
    superseded = {**FIXTURE["timer"], "status": "superseded"}
    request["profile"] = "appleWorkspace"
    request["selectedPhase"] = "short_break"
    request["source"]["value"]["base"]["canonicalTimer"] = superseded
    display = core(request)["display"]
    check((display["status"], display["phase"], display["elapsedMs"]) == ("idle", "short_break", 0))
    request["selectedPhase"] = "focus"
    request["source"]["value"]["base"]["canonicalTimer"] = FIXTURE["timer"]


def compare_task_totals(request, desktop, check):
    """Desktop, PWA, and Apple daily task and focus totals against Core."""
    task_id = core_task_id()
    history = [{**item, "taskId": task_id if item["taskId"] == "current" else item["taskId"]}
               for item in FIXTURE["checkerHistory"]]
    now = datetime.fromisoformat(request["observedAt"].replace("Z", "+00:00"))
    desktop_task = desktop["task_summaries_today"]([{"id": task_id}], history, now)[task_id]
    request["source"]["value"]["base"]["tasks"] = [{"id": task_id, "title": "Study"}]
    request["source"]["value"]["base"]["history"] = history
    read = core(request)
    pwa_tasks = pwa_reads([pwa_case(request)])[0]["tasks"]
    expected = FIXTURE["checkerDailyTotals"]
    check(desktop_task == {"finished": expected["currentTaskCount"],
        "timeMs": expected["currentTaskElapsedMs"]})
    check(read["tasks"]["completedFocusTodayByTask"][task_id] == {"count": desktop_task["finished"],
        "elapsedMs": desktop_task["timeMs"]})
    # The PWA renders Core's per-task totals; deleted and unassigned history has no row.
    check(pwa_tasks == {task_id: {"count": desktop_task["finished"], "durationMs": desktop_task["timeMs"]}}, pwa_tasks)
    check(read["cadence"]["completedFocusToday"] == expected["focusCount"])
    apple_count, apple_duration = apple_day_focus_totals(core_projected_history(request), request["observedAt"])
    check((apple_count, apple_duration) == (expected["focusCount"], expected["focusElapsedMs"]))
    check((read["cadence"]["completedFocusToday"],
        read["cadence"]["completedFocusTodayElapsedMs"]) == (apple_count, apple_duration))
    check("removed" not in read["tasks"]["completedFocusTodayByTask"])


def compare_rejections(check):
    """Malformed projection sources and calendar intervals stay rejected."""
    for variant in ["projection", "timer", "history", "queue", "shortDay", "longDay"]:
        broken = copy.deepcopy(FIXTURE["request"])
        if variant in ("projection", "timer", "history", "queue"):
            broken["source"] = {"kind": "projectionResult", "value": {"projectionPending": {
                "commands": [{"garbage": True}] if variant == "queue" else []},
                "workspace": {"canonicalTimer": {"id": "forged"} if variant == "timer" else None,
                    "history": [{"id": "forged"}] if variant == "history" else []}}}
        else:
            broken["calendarIntervals"] = [{"start": "2026-03-08T07:30:00Z",
                "end": "2026-03-08T07:30:01Z" if variant == "shortDay" else "2026-03-10T07:30:00Z"}]
        check(core_rejects(broken), variant)


def compare_runtime():
    request = copy.deepcopy(FIXTURE["request"])
    request["source"]["value"]["base"]["canonicalTimer"] = FIXTURE["timer"]
    result = core(request)
    desktop = desktop_methods()
    check = RuntimeChecks()
    compare_desktop_primary(desktop, check)
    elapsed = desktop["elapsed_ms"](FIXTURE["timer"], int(datetime.fromisoformat(request["observedAt"].replace("Z", "+00:00")).timestamp() * 1000))
    check(elapsed == result["canonical"]["elapsedMs"] == 180000)
    pwa, = pwa_reads([pwa_case(request)])
    check(pwa["elapsed"] == elapsed)
    check(pwa["remaining"] == result["canonical"]["remainingMs"])
    check(pwa["progress"] == result["canonical"]["progress"])
    compare_terminal_displays(request, desktop, check)
    compare_cadence(request, desktop, check)
    compare_task_totals(request, desktop, check)
    request["source"]["value"]["base"]["history"] = []
    compare_pwa_readiness(request, check)
    compare_rejections(check)
    return check.passed


def source_predicates():
    paths = {
        "apple": SUITE / "apple/Sources/AppModel.swift",
        "apple_tasks": SUITE / "apple/Sources/AppStatePublisher.swift",
        "watch": SUITE / "apple/Sources/WatchSyncPayload.swift",
        "dial": SUITE / "apple/Sources/Views/TimerDial.swift",
        "machine": SUITE / "apple/Sources/Views/TimerMachineCard.swift",
        "android": SUITE / "android/app/src/main/java/me/egigoka/pomodorough/domain/TimerPresentation.kt",
        "hero": SUITE / "android/app/src/main/java/me/egigoka/pomodorough/ui/TimerHero.kt",
        "android_tasks": SUITE / "android/app/src/main/java/me/egigoka/pomodorough/ui/PatternHistoryViews.kt",
        "android_elapsed": SUITE / "android/app/src/main/java/me/egigoka/pomodorough/domain/HistoryElapsed.kt",
        "controls": SUITE / "android/app/src/main/java/me/egigoka/pomodorough/ui/UiComponents.kt",
        "desktop_screen": SUITE / "desktop/src/pomodorough/timer_screen.py",
        "desktop_controller": SUITE / "desktop/src/pomodorough/timer_interaction_controller.py",
        "pwa_view": SUITE / "server/web/app-view.js",
    }
    predicates = {
        "apple": ["completedFocusCountToday % 4 == 3", "let count = completedFocusCountToday", "return count == 0 ? 0 : ((count - 1) % 4) + 1", "selectedPhase.isBreak ? .focus", "timer.remaining(at: effectivePhysicalNow() ?? now())", "canonicalTimer?.status == .running || canonicalTimer?.status == .paused"],
        "apple_tasks": ["calendar.isDate(completedAt, inSameDayAs: date)", "current.timeMs + item.recordedElapsedMs", "func dayFocusTotals(", "timeMs += item.recordedElapsedMs"],
        "watch": ["if isRunning {", "anchored + max(0, date.timeIntervalSince(anchorAt))"],
        "dial": ["let elapsed = model.elapsedForDisplay(timer)", "let remaining = model.remainingForDisplay(timer)"],
        "machine": ["if let timer = model.activeTimer", "IdleTimerDial("],
        "android": ["item.completedAt ?: item.endedAt", "((completedFocusCount - 1) % 4) + 1", "timer.status == TimerStatus.Running"],
        "hero": ["timer.status == TimerStatus.Completed) return 0", "enabled = state.ready", "status == TimerStatus.Running || status == TimerStatus.Paused"],
        "android_tasks": ["items.sumOf { it.countedElapsedMs() }", "val unassignedLabel = stringResource(R.string.unassigned)", "taskId == null -> unassignedLabel"],
        # Android, like Apple, counts the elapsedMs that Core's projection records on every row.
        "android_elapsed": ["fun HistoryItem.countedElapsedMs(): Long = elapsedMs ?: 0L"],
        "controls": ["timer?.status == TimerStatus.Completed", "settings.durationMsFor(phase)"],
        "desktop_screen": ['if status == "cancelled":', "elapsed = 0"],
        "desktop_controller": ['elif status == "idle":', 'elif status in TERMINAL_STATUSES:', 'context.store.queue_restart('],
        "pwa_view": ["the clear control stops the", "use.stopCompletionAlert();"],
    }
    for name, path in paths.items():
        text = path.read_text()
        for predicate in predicates[name]:
            assert predicate in text, (name, predicate)
        print(f"{path.relative_to(SUITE)} sha256={hashlib.sha256(path.read_bytes()).hexdigest()}")
    return sum(map(len, predicates.values()))


if __name__ == "__main__":
    os.environ["TZ"] = "America/New_York"
    if hasattr(__import__("time"), "tzset"):
        __import__("time").tzset()
    print(f"runtime parity checks: {compare_runtime()}")
    print(f"production source predicates: {source_predicates()}")

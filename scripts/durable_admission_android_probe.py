#!/usr/bin/env python3
"""Execute the unchanged Android coordinator and serialize every returned field.

The probe compiles every production file it uses, found from declarations in
the `data`, `data/local`, and `domain` packages, against the real Room
annotations. The repository's `retireNeverSent` DAO method runs unchanged on
test storage callbacks. Core is reached only through the production
dispatchers; a Core error envelope is reported as `productionError`, and any
other exception fails the run. This is method extraction, not an Android Room
runtime.
"""
from copy import deepcopy
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

import bootstrap_workspace_android_probe as build
from client_declarations import declaration_block, declaring_file, fill_marker, kotlin_source_closure
import workspace_mutation_source_probe as fixture

ROOT = build.ROOT
ANDROID = build.ANDROID
PACKAGES = (ANDROID, ANDROID / "local", ANDROID.parent / "domain")
ROOM_VERSION = "2.7.2"
# Entry points the probe must compile from production, never from a stand-in.
REQUIRED = ("class TimerMutationCoordinator", "data class TimerMutationState", "data class PendingSyncQueues",
            "data class CoreNeverSentProof", "data class LocalStateEntity", "object SyncWireBounds",
            "class CoreHlcDispatcher", "class CoreProjectionDispatcher", "class CoreCompletionDispatcher")


# SHA-256 of `TimerRepository.reserveMutation`, which the probe's `reserve()`
# mirrors: it reads the trusted clock, retained HLC and UUID entropy of a live
# repository, so it cannot run here. Recheck `reserve()` whenever this fails.
RESERVE_MUTATION_SHA256 = "601773950a3afa562eceb58952d2e802e9734214a511b4c25498d798f976af2f"
EXPECTED_CASES = 34


def assert_reserve_mirror_current():
    """Fail when the production reservation the probe mirrors has changed."""
    source = declaration_block(ANDROID, "private fun reserveMutation", "*.kt")
    digest = hashlib.sha256(source.encode()).hexdigest()
    assert digest == RESERVE_MUTATION_SHA256, (
        f"TimerRepository.reserveMutation changed (sha256 {digest}); update reserve() in "
        "durable_admission_android.kt to match, then RESERVE_MUTATION_SHA256")


def probe_program():
    """The probe's Kotlin program with the DAO's never-sent retirement inserted unchanged."""
    assert_reserve_mirror_current()
    retire = declaration_block(ANDROID / "local", "suspend fun retireNeverSent", "*.kt")
    program = (ROOT / "scripts/durable_admission_android.kt").read_text()
    return fill_marker(program, "// INSERT_RETIRE_METHOD", retire)


def production_sources(program):
    """Every production file the probe program uses, directly or not."""
    sources = kotlin_source_closure(PACKAGES, program)
    for required in REQUIRED:
        path = declaring_file(ANDROID.parent, required, "*.kt")
        assert path in sources, f"{path} declares {required!r} but is not compiled"
    return sources


def classpath(libraries):
    gradle = Path.home() / ".gradle"
    serialization = [next((gradle / "wrapper/dists").glob(f"**/{name}-1.6.2.jar")) for name in
                     ("kotlinx-serialization-json-jvm", "kotlinx-serialization-core-jvm")]
    room = next((gradle / "caches/modules-2/files-2.1/androidx.room/room-common-jvm").glob(
        f"{ROOM_VERSION}/*/room-common-jvm-{ROOM_VERSION}.jar"))
    return os.pathsep.join(map(str, [*serialization, room, libraries / "kotlinx-coroutines-core-jvm.jar"]))


def shared_core_exception_source():
    """Extract Android's production SharedCoreException needed by CheckpointedProjection."""
    body = declaration_block(ANDROID.parent / "core", "sealed class SharedCoreException", "*.kt")
    return "package me.egigoka.pomodorough.core\n\n" + body


def compile_probe(temporary):
    compiler = Path(os.environ.get("KOTLINC", "/Applications/Android Studio.app/Contents/plugins/Kotlin/kotlinc/bin/kotlinc"))
    libraries = compiler.parent.parent / "lib"
    program = probe_program()
    source = temporary / "Probe.kt"
    source.write_text(program)
    core_exception = temporary / "SharedCoreException.kt"
    core_exception.write_text(shared_core_exception_source())
    jar = temporary / "probe.jar"
    env = dict(os.environ, JAVA_HOME=os.environ.get("JAVA_HOME", "/Applications/Android Studio.app/Contents/jbr/Contents/Home"))
    libraries_path = classpath(libraries)
    result = subprocess.run([str(compiler), str(source), str(core_exception), *map(str, production_sources(program)), "-cp", libraries_path,
        "-Xplugin=" + str(libraries / "kotlinx-serialization-compiler-plugin.jar"), "-include-runtime", "-d", str(jar)],
        env=env, capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(result.stderr)
    return [str(Path(env["JAVA_HOME"]) / "bin/java"), "-cp", str(jar) + os.pathsep + libraries_path, "me.egigoka.pomodorough.data.ProbeKt"]


def inputs():
    rows = list(intent_inputs())
    yield from rows
    yield from auto_start_finish_rows(rows)
    yield from head_boundary_rows(rows)
    yield from unclaimed_command_rows(rows)


def auto_start_finish_rows(rows):
    """Finish with auto-start on: the plan carries the generated break Start (R55-C19 follow-up)."""
    for kind, value, task in rows:
        if kind == "finish":
            value = deepcopy(value)
            value["workspace"]["base"]["autoStartBreaks"] = True
            yield kind, value, task


def head_boundary_rows(rows):
    """Starts whose selection was queued after the claim, one HLC tick above and exactly at the stored head.

    The selection is queued after the claim, so it keeps its never-sent proof
    and is not in the outgoing payload. It projects only while its HLC is
    strictly above the stored canonical head: above, the Start carries its
    task; at the head, the selection drops and the Start keeps the base task.
    """
    kind, value, task = next(row for row in rows if row[0] == "start" and row[1]["workspace"]["canonicalHead"] is not None)
    now = int(datetime.fromisoformat(value["clock"]["occurredAt"]).timestamp() * 1000)
    for counter in (1, 0):
        case = deepcopy(value)
        case["workspace"]["canonicalHead"] = {"wallMs": now, "counter": 0}
        case["allocation"]["hlc"] = {"wallMs": now, "counter": 1}
        case["workspace"]["local"]["selectedTaskOperations"] = [{"id": "after-head-selection", "deviceId": "device-local",
            "taskId": task["id"], "occurredAt": case["clock"]["occurredAt"], "hlcWallMs": now, "hlcCounter": counter}]
        case["unclaimed"] = ["after-head-selection"]
        yield kind, case, task


def unclaimed_command_rows(rows):
    """Unclaimed Start queued after the claim, one HLC tick above the stored head.

    The claimed copy loses the Start's proof so its domain drops. Keeping proof
    and an above-head HLC lets Pause target it and lets a non-command mutation
    (setAutoStart, where commandsFor uses safe.commands alone) keep projecting it.
    """
    kind, value, task = next(row for row in rows if row[1]["workspace"]["local"]["commands"][:1]
                             and row[1]["workspace"]["local"]["commands"][0]["id"] == "pending-only-start"
                             and row[1]["workspace"]["canonicalHead"] is not None)
    case = deepcopy(value)
    case["unclaimed"] = ["pending-only-start"]
    yield kind, case, task
    auto_kind, auto_value, auto_task = next(row for row in rows if row[0] == "setAutoStart"
                                            and row[1]["workspace"]["canonicalHead"] is not None)
    auto_case = deepcopy(auto_value)
    auto_case["workspace"]["local"]["commands"] = deepcopy(value["workspace"]["local"]["commands"])
    auto_case["unclaimed"] = ["pending-only-start"]
    yield auto_kind, auto_case, auto_task


def intent_inputs():
    task = fixture.core("task.identity.v1", {"title": "Café"})
    task = {key: task[key] for key in ("id", "title")}
    for null_head in (False, True):
        for kind in ("upsertTask", "addAndSelectTask", "deleteTask", "selectTask", "changeDuration", "setAutoStart", "start", "pause", "resume", "cancel", "clear", "cancelAndClear", "finish"):
            intent = {"kind": kind}
            intent.update({"title": "Durable task" if kind == "addAndSelectTask" else "Café"} if kind in ("upsertTask", "addAndSelectTask") else {"taskId": task["id"]} if kind in ("deleteTask", "selectTask") else
                {"phase": "focus", "delta": 1} if kind == "changeDuration" else {"enabled": True} if kind == "setAutoStart" else {})
            value = fixture.request("androidCoordinator", intent)
            if kind not in ("upsertTask", "addAndSelectTask", "deleteTask", "selectTask", "changeDuration", "setAutoStart"):
                value.pop("ownership"); value.pop("durability")
            value["workspace"]["base"]["tasks"] = [task]
            if kind not in ("start", "changeDuration", "upsertTask", "addAndSelectTask", "deleteTask", "selectTask", "setAutoStart"):
                value["workspace"]["base"]["canonicalTimer"] = deepcopy(fixture.TIMER)
            if kind == "resume": value["workspace"]["base"]["canonicalTimer"]["status"] = "paused"
            if kind == "clear": value["workspace"]["base"]["canonicalTimer"].update(status="completed", elapsedAtAnchorMs=60000)
            domain = {"upsertTask": "taskOperations", "addAndSelectTask": "taskOperations", "deleteTask": "taskOperations", "selectTask": "selectedTaskOperations", "changeDuration": "durationOperations", "setAutoStart": "autoStartOperations"}.get(kind, "commands")
            old = {"id": "old-operation", "deviceId": "device-local", "occurredAt": "2026-07-20T12:00:00Z", "hlcWallMs": 1784548800000, "hlcCounter": 1}
            old.update({"taskId": task["id"], "type": "upsert", "title": task["title"]} if domain == "taskOperations" else
                {"taskId": None} if domain == "selectedTaskOperations" else {"phase": "focus", "durationMs": 120000} if domain == "durationOperations" else
                {"enabled": False} if domain == "autoStartOperations" else {"type": "retarget", "timerId": "existing-timer", "deviceSequence": 7, "phase": "focus", "plannedDurationMs": 60000, "observedElapsedMs": 0, "taskId": None})
            # Timer cases retain an unrelated stale session. Fresh actions still
            # target the canonical timer. No hand-written mutation outcome.
            if domain == "commands": old["hlcWallMs"] = 1784548790000; old["occurredAt"] = "2026-07-20T11:59:50Z"
            value["workspace"]["local"][domain] = [old]
            value["allocation"]["hlc"]["counter"] = 1
            if null_head: value["workspace"]["canonicalHead"] = None
            new_task = fixture.core("task.identity.v1", {"title": "Durable task"}) if kind == "addAndSelectTask" else task
            yield kind, value, {key: new_task[key] for key in ("id", "title")}
    for null_head in (False, True):
        value = fixture.request("androidCoordinator", {"kind": "pause"})
        value.pop("ownership"); value.pop("durability")
        value["workspace"]["base"]["tasks"] = [task]
        value["workspace"]["local"]["commands"] = [{"id": "pending-only-start", "deviceId": "device-local",
            "deviceSequence": 7, "timerId": "pending-only-timer", "type": "start", "phase": "focus", "plannedDurationMs": 60000,
            "occurredAt": "2026-07-20T12:00:00Z", "hlcWallMs": 1784548800000, "hlcCounter": 1, "observedElapsedMs": 0}]
        value["allocation"]["hlc"]["counter"] = 1
        if null_head: value["workspace"]["canonicalHead"] = None
        yield "pause", value, task


def native_queues(queues):
    result = deepcopy(queues)
    for domain, operations in result.items():
        for item in operations:
            if domain != "autoStartOperations": item.pop("deviceId", None)
            if domain == "commands":
                if item["type"] == "retarget": item.setdefault("taskId", None)
                elif item.get("taskId") is None: item.pop("taskId", None)
            elif domain == "taskOperations": item.setdefault("title", None)
    return result


def normalize_optional(value):
    if isinstance(value, list): return [normalize_optional(item) for item in value]
    if isinstance(value, dict): return {key: normalize_optional(item) for key, item in value.items() if item is not None}
    return value


def local_values(value, settings):
    result = {key: json.loads(item) if key.endswith("Json") and item is not None else item for key, item in value.items()}
    result["settingsJson"] = settings
    return result


def assert_claim(raw, returned):
    """The DAO retired every claimed row's proof, and the saved rows reopen unchanged.

    Rows the case queued after the claim keep their proof and stay out of the outgoing payload.
    """
    claim = returned["claim"]
    unclaimed = set(raw["unclaimed"])
    assert claim["proofAfter"] == {domain: [item["id"] for item in items if item["id"] in unclaimed]
                                   for domain, items in raw["workspace"]["local"].items()}
    assert claim["queuesAfter"] == returned["rawQueuesBefore"]
    assert json.loads(claim["savedRaw"]) == claim["restored"]
    assert claim["restored"]["outgoing"] == {domain: [item for item in items if item["id"] not in unclaimed]
                                             for domain, items in returned["rawQueuesBefore"].items()}
    for domain, old_rows in claim["rowsBefore"].items():
        assert all(row["neverSent"] for row in old_rows)
        assert claim["rowsAfter"][domain] == [row if row["id"] in unclaimed else row | {"neverSent": False} for row in old_rows]


def assert_raw_local(old, raw):
    """The local row the coordinator started from is the fixture's persisted state."""
    assert old["deviceId"] == raw["allocation"]["deviceId"]
    assert old["deviceSequence"] == raw["allocation"]["deviceSequence"]
    assert old["hlcWallMs"] == raw["allocation"]["hlc"]["wallMs"]
    assert old["hlcCounter"] == raw["allocation"]["hlc"]["counter"]
    assert old["settingsJson"] == raw["nativeSettings"]
    assert normalize_optional(old["canonicalTimerJson"]) == normalize_optional(raw["workspace"]["base"]["canonicalTimer"])
    assert old["tasksJson"] == raw["workspace"]["base"]["tasks"]
    assert old["historyJson"] == raw["workspace"]["base"]["history"]
    assert old["canonicalAutoStartBreaks"] == raw["workspace"]["base"]["autoStartBreaks"]
    head = raw["workspace"]["canonicalHead"]
    stored = (old["safeCanonicalHeadWallMs"], old["safeCanonicalHeadCounter"])
    assert stored == ((head["wallMs"], head["counter"]) if head else (None, None)), (stored, head)


def returned_fields(kind):
    common = {"outcome", "local", "projection", "rawLocalBefore", "rawQueuesBefore", "rawDecodedSettings", "localDecodedSettings", "claim"}
    extra = {"operation", "selectedOperation", "knownTasks", "taskOperations", "selectedTaskOperations"} if kind in ("upsertTask", "deleteTask", "addAndSelectTask") else {"operation", "operations"} if kind == "selectTask" else {"operation", "operations", "settings"} if kind in ("changeDuration", "setAutoStart") else {"commands", "commandPhysicalTimes", "dependencies", "settings"}
    return common | extra


def assert_complete(kind, raw, returned, planned, task):
    queues = native_queues(planned["workspace"]["local"])
    assert returned["rawQueuesBefore"] == native_queues(raw["workspace"]["local"]), (kind, returned["rawQueuesBefore"], native_queues(raw["workspace"]["local"]))
    old = local_values(returned["rawLocalBefore"], returned["rawDecodedSettings"])
    assert_claim(raw, returned)
    assert_raw_local(old, raw)
    expected = deepcopy(old)
    expected.update(deviceSequence=planned["allocation"]["deviceSequence"], hlcWallMs=planned["allocation"]["hlc"]["wallMs"],
        hlcCounter=planned["allocation"]["hlc"]["counter"], lastUuidV7=planned["allocation"]["lastUuid"])
    if kind in ("upsertTask", "deleteTask", "addAndSelectTask"):
        known = {item["id"]: item for item in raw["workspace"]["base"]["tasks"]} | {task["id"]: task}
        expected["knownTasksJson"] = sorted(known.values(), key=lambda item: item["id"])
        assert returned["knownTasks"] == known
        assert returned["taskOperations"] == queues["taskOperations"]
        assert returned["selectedTaskOperations"] == queues["selectedTaskOperations"]
        if kind == "addAndSelectTask":
            assert returned["selectedOperation"] == queues["selectedTaskOperations"][-1]
            expected["selectedTaskId"] = task["id"]
        else: assert returned["selectedOperation"] is None
    elif kind == "selectTask": expected["selectedTaskId"] = raw["intent"]["taskId"]
    if kind in ("changeDuration", "setAutoStart"):
        settings = deepcopy(raw["nativeSettings"])
        if kind == "changeDuration":
            settings["durationsMs"][raw["intent"]["phase"]] = planned["operations"]["durationOperations"][0]["durationMs"]
            settings["focusMinutes"] = settings["durationsMs"]["focus"] // 60000
            # The old Android coordinator drops all same-phase rows. Core now
            # keeps claimed payloads. Record this required adapter correction.
            assert returned["operations"] == queues["durationOperations"][-1:]
        else:
            settings["autoStartBreaks"] = raw["intent"]["enabled"]
            assert returned["operations"] == queues["autoStartOperations"]
        expected["settingsJson"] = settings
        assert returned["settings"] == settings
    elif kind == "selectTask": assert returned["operations"] == queues["selectedTaskOperations"]
    elif "commands" in returned: assert_command_plan(kind, raw, returned, planned, expected)
    assert local_values(returned["local"], returned["localDecodedSettings"]) == expected, (kind, returned["local"], expected)
    projected = fixture.core("projection.apply.v2", {"base": planned["workspace"]["base"],
        "pending": safe_projected_queues(raw, planned), "now": raw["clock"]["physicalNow"]})
    for row in projected["history"]: row["pending"] = False
    assert normalize_optional(returned["projection"]) == normalize_optional(projected), (kind, returned["projection"], projected)
    if kind == "setAutoStart" and raw["unclaimed"]:
        assert returned["projection"]["canonicalTimer"]["id"] == "pending-only-timer", returned["projection"]
    assert set(returned) == returned_fields(kind)


def safe_projected_queues(raw, planned):
    """Exact R51-A01 queues Android's coordinator projects: safe retained domains plus new operations and same-timer lineage."""
    head = raw["workspace"]["canonicalHead"]
    unclaimed = set(raw["unclaimed"])
    before, after = raw["workspace"]["local"], planned["workspace"]["local"]
    result = {}
    for domain, items in after.items():
        retained = before[domain]
        retained_ids = {item["id"] for item in retained}
        added = [item for item in items if item["id"] not in retained_ids]
        safe = (retained if head is None or all(item["id"] in unclaimed and
                (item["hlcWallMs"], item["hlcCounter"]) > (head["wallMs"], head["counter"]) for item in retained) else [])
        if domain == "commands" and added:
            keep = {item["id"] for item in safe} | {item["id"] for item in added}
            timers = {item["timerId"] for item in added}
            keep |= {item["id"] for item in retained if item["timerId"] in timers}
            result[domain] = [item for item in items if item["id"] in keep]
        else:
            result[domain] = safe + added
    return result


def assert_command_plan(kind, raw, returned, planned, expected):
    """Settings, dependencies and the owned timer of a timer command plan, as Core plans them."""
    settings = deepcopy(raw["nativeSettings"])
    settings["selectedPhase"] = planned["selection"]["phase"]
    assert returned["settings"] == settings
    assert returned["dependencies"] == {item["operationId"]: item["dependsOnOperationId"]
                                        for item in planned["workspace"]["timerDependencies"]}, (kind, returned["dependencies"])
    if kind == "finish":
        expected["settingsJson"] = settings
        generated = [write["timerId"] for write in planned["ownershipWrites"] if write["kind"] == "setOwnedTimerId"]
        expected["ownedTimerId"] = generated[0] if generated else expected["ownedTimerId"]
        # Each case must reach the path it is for: auto-start queues the generated break.
        assert len(planned["commands"]) == (2 if raw["workspace"]["base"]["autoStartBreaks"] else 1), planned["commands"]
    if kind == "start": expected["ownedTimerId"] = planned["commands"][0]["timerId"]
    if kind == "start" and raw["unclaimed"]:
        # Admission uses Android's complete retained queue; safe display obeys the HLC head boundary.
        assert planned["commands"][0].get("taskId") == raw["task"]["id"], planned["commands"]
        boundary = expected_start_task(raw)
        assert returned["projection"].get("selectedTaskId") == boundary, (returned["projection"], boundary)
        assert planned["projection"].get("selectedTaskId") == boundary, (planned["projection"], boundary)
    if kind == "pause" and raw["unclaimed"]:
        assert planned["commands"][0]["timerId"] == "pending-only-timer", planned["commands"]


def expected_start_task(raw):
    """The task a Start after a queued-after-claim selection carries: the selection's only above the stored head."""
    head = raw["workspace"]["canonicalHead"]
    selection = raw["workspace"]["local"]["selectedTaskOperations"][-1]
    base = raw["workspace"]["base"].get("selectedTaskId")
    assert base != selection["taskId"], "the selection must change the task for the case to reach the head check"
    above = (selection["hlcWallMs"], selection["hlcCounter"]) > (head["wallMs"], head["counter"])
    return selection["taskId"] if above else base


def sync_response(value):
    """The last successful sync body: the server's canonical state and the canonical head the case stores."""
    head = value["workspace"]["canonicalHead"]
    base = value["workspace"]["base"]
    server = head["wallMs"] + 1000
    return {"acknowledgements": [], "revision": 0, "canonicalTimer": base["canonicalTimer"], "history": base["history"],
            "serverTime": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(server // 1000)),
            "serverHlcWallMs": server, "serverHlcCounter": 0, "durationAcknowledgements": [],
            "durationsMs": base["durationsMs"], "taskAcknowledgements": [], "tasks": base["tasks"],
            "autoStartAcknowledgements": [], "selectedTaskAcknowledgements": [],
            "autoStartBreaks": base["autoStartBreaks"], "selectedTaskId": base.get("selectedTaskId"),
            "canonicalHlcWallMs": head["wallMs"], "canonicalHlcCounter": head["counter"]}


def native_request(value, task):
    """The Kotlin probe's request; `value` keeps only what Core accepts."""
    unclaimed = value.pop("unclaimed", [])
    raw = deepcopy(value)
    raw.update(task=task, unclaimed=unclaimed)
    raw["nativeSettings"] = {"selectedPhase": "focus", "focusMinutes": 1, "shortBreakMinutes": 2, "longBreakMinutes": 3,
                             "autoStartBreaks": value["workspace"]["base"]["autoStartBreaks"],
                             "durationsMs": value["workspace"]["base"]["durationsMs"]}
    if value["workspace"]["canonicalHead"] is not None:
        raw["syncResponse"] = sync_response(value)
    return raw


def main():
    bridge = Path(os.environ.get("CORE_PROBE", ROOT / "target/debug/examples/completion_policy_probe"))
    fixture.BRIDGE = bridge
    rows = list(inputs())
    assert len(rows) == EXPECTED_CASES, len(rows)
    requests = [native_request(value, task) for _, value, task in rows]
    with tempfile.TemporaryDirectory(prefix="durable-android-") as directory:
        command = compile_probe(Path(directory)) + [str(bridge)]
        result = subprocess.run(command, input="".join(json.dumps(row) + "\n" for row in requests), text=True, capture_output=True, check=True)
    actual = [json.loads(line) for line in result.stdout.splitlines()]
    assert len(actual) == len(rows)
    receipts = []
    for (kind, value, task), raw, returned in zip(rows, requests, actual, strict=True):
        assert "productionError" not in returned, (kind, returned)
        assert returned["outcome"] == "planned", (kind, returned)
        planned = core_plan(kind, value, returned)
        assert_durable_operations(kind, returned, planned)
        local = returned["local"]
        assert {"deviceId": local["deviceId"], "deviceSequence": local["deviceSequence"], "hlc": {"wallMs": local["hlcWallMs"], "counter": local["hlcCounter"]}, "lastUuid": local["lastUuidV7"]} == planned["allocation"]
        assert_complete(kind, raw, returned, planned, task)
        receipts.append({"rawRequest": raw, "productionReturn": returned, "coreRequest": value, "core": planned,
            "compatibilityRequired": ["androidDurationCoalescingDropsClaimedRow"] if kind == "changeDuration" else []})
    evidence = os.environ.get("PROBE_EVIDENCE")
    if evidence: Path(evidence).write_text(json.dumps(receipts, indent=2) + "\n")
    print(f"{len(rows)} extracted Android complete plan returns compared; duration retention difference recorded")


def core_plan(kind, value, returned):
    """Ask Core for the plan of the same intent over the claimed workspace; `value` becomes the Core request."""
    value["workspace"]["neverSent"] = returned["claim"]["proofAfter"]
    assert native_queues(value["workspace"]["local"]) == returned["claim"]["queuesAfter"]
    if "ownership" in value:
        owner = returned["rawLocalBefore"]["ownerUserId"]
        value["ownership"] = {"ownerId": owner, "expectedOwnerId": owner}
    operation = "workspace.intent.v1"
    if kind == "finish":
        # The production command request names the owned timer and this device.
        owner = returned["rawLocalBefore"]["ownedTimerId"]
        value.pop("intent"); value.update(stage="finishCommit", requestedTimer=value["workspace"]["base"]["canonicalTimer"],
            ownership={"timerId": owner, "deviceId": value["allocation"]["deviceId"]} if owner else None)
        count = 2 if value["workspace"]["base"]["autoStartBreaks"] else 1
        value["identities"]["commandUuids"] = value["identities"]["commandUuids"][:count]
        operation = "workspace.completionMutation.v1"
    elif kind == "cancelAndClear": value["requestedTimer"] = value["workspace"]["base"]["canonicalTimer"]
    return fixture.core(operation, value)


def assert_durable_operations(kind, returned, planned):
    """The production plan queues exactly the durable rows Core plans."""
    expected = planned.get("durableOperations", {"commands": planned.get("durableCommands",
        [{key: item for key, item in command.items() if key != "deviceId"} for command in planned["commands"]])})
    if "commands" in returned:
        commands = deepcopy(returned["commands"])
        assert returned["commandPhysicalTimes"] == {command["id"]: planned["observation"]["commandTimes"][command["id"]] for command in planned["commands"]}
        for item in commands:
            for field in ("physicalOccurredAt", "taskId"):
                if item.get(field) is None: item.pop(field, None)
            item.pop("physicalOccurredAt", None)
        assert commands == expected["commands"], (kind, commands, expected)
    else:
        domain = {"upsertTask": "taskOperations", "addAndSelectTask": "taskOperations", "deleteTask": "taskOperations", "selectTask": "selectedTaskOperations", "changeDuration": "durationOperations", "setAutoStart": "autoStartOperations"}[kind]
        item = deepcopy(returned["operation"])
        if item.get("title") is None: item.pop("title", None)
        assert [item] == expected[domain], (kind, item, expected)


if __name__ == "__main__": main()

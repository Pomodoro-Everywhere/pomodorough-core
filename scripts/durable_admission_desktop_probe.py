#!/usr/bin/env python3
"""Compare complete real SQLite queue returns with durable Core admission.

Run with desktop/.venv/bin/python. CORE_PROBE selects the baseline or fixed
native dispatcher. Each case claims an outgoing payload, loses its response,
closes SQLite, reopens it, then invokes an unchanged production Store method.
"""
import argparse
from contextlib import ExitStack
from copy import deepcopy
import json
import os
from pathlib import Path
import tempfile
from unittest.mock import patch

import desktop_known_task_source_probe as source


def controlled():
    stack = ExitStack()
    stack.enter_context(patch("pomodorough.storage.time.time", return_value=source.NOW / 1000))
    stack.enter_context(patch("pomodorough.storage.uuid.uuid4", return_value="12345678-1234-4234-8234-123456789012"))
    stack.enter_context(patch("pomodorough.storage.reserve_uuid7", side_effect=lambda wall, count, previous:
        source.uuid7.reserve_uuid7(wall, count, previous, entropy=lambda size: (1).to_bytes(size, "big"))))
    return stack


def request(store, intent):
    state = store.load(projection=True)
    value = deepcopy(source.FIXTURE["request"])
    queues = {domain: [store._with_device_id(item) for item in state[field]]
              for domain, field in source.QUEUES.items()}
    metadata = source.delivery_metadata(store, queues)
    value.update(compatibility="desktopStorage", intent=intent)
    value["workspace"].update(base={key: deepcopy(state["snapshot"][key]) for key in value["workspace"]["base"]},
        local=queues, neverSent=metadata["proof"], canonicalHead=metadata["head"], timerDependencies=metadata["dependencies"])
    value["allocation"] = source.allocation(store)
    first = source.uuid7.uuid7_parts(value["allocation"]["lastUuid"])[1] + 1 if value["allocation"]["lastUuid"] else 1
    value["identities"]["commandUuids"] = [source.uuid7.uuid7_from_parts(source.NOW, first + index) for index in range(3)]
    raw_times = store.get_meta("commandPhysicalTimes")
    value["observation"] = {"canonicalAnchorAt": None,
        "commandTimes": {key: source.utc_timestamp(ms) for key, ms in raw_times.items()}}
    assert {key: source.parse_timestamp_ms(at) for key, at in value["observation"]["commandTimes"].items()} == raw_times
    value["clock"] = {key: source.utc_timestamp(source.NOW) for key in ("occurredAt", "physicalNow", "observedAt")}
    if intent["kind"] in ("upsertTask", "addAndSelectTask", "deleteTask", "selectTask", "setDuration", "setAutoStart"):
        raw_owner = state["snapshot"].get("user")
        owner = raw_owner.get("id") if isinstance(raw_owner, dict) else None
        value.update(ownership={"ownerId": owner, "expectedOwnerId": owner},
            durability={"outgoingDurationOperationIds": [op["id"] for op in (metadata["outgoing"] or {}).get("durationOperations", [])]})
        if intent["kind"] == "deleteTask":
            value["knownTasks"] = deepcopy(state["snapshot"]["knownTasks"])
    else:
        value["identities"]["commandUuids"] = value["identities"]["commandUuids"][:2]
    return value, state, metadata, raw_times


def action(store, intent):
    kind = intent["kind"]
    state = store.load(projection=True)
    projected = store.projected_state(now_ms=source.NOW, state=state)
    settings = store.projected_settings(state, projected)
    if kind == "deleteTask":
        outcome, calls, _, commits = source.interact(store, state, intent["taskId"])
        return {"outcome": source.asdict(outcome), "calls": calls, "commits": commits,
                "effects": [type(effect).__name__ for effect in outcome.effects]}
    if kind == "addAndSelectTask":
        instance, _ = source.controller(store, state, inert=("clear_task_input",))
        calls = []
        with ExitStack() as stack:
            for method in source.RECORDED:
                stack.enter_context(patch.object(store, method, source.record_call(getattr(store, method), calls, method)))
            outcome = instance.add_task(intent["title"])
        return {"outcome": source.asdict(outcome), "calls": calls,
                "effects": [type(effect).__name__ for effect in outcome.effects]}
    if kind == "upsertTask":
        task = source.CASES["knownTasks"][0]
        return store.queue_task_operation("upsert" if kind == "upsertTask" else "delete", task, now_ms=source.NOW)
    if kind == "selectTask":
        return store.set_selected_task_id(intent["taskId"], now_ms=source.NOW)
    if kind == "setDuration":
        return store.queue_duration_operation(intent["phase"], intent["minutes"] * 60000, now_ms=source.NOW)
    if kind == "setAutoStart":
        return store.set_auto_start_breaks(intent["enabled"], now_ms=source.NOW)
    if kind in ("restart", "cancelAndClear"):
        method = store.queue_restart if kind == "restart" else store.queue_cancel_and_clear
        return method(projected.canonical_timer, settings["selectedPhase"], settings["durationsMs"], now_ms=source.NOW)
    # A manual finish asks for the generated break, as the terminal action does.
    return store.queue_command(kind, projected.canonical_timer, settings["selectedPhase"], settings["durationsMs"], now_ms=source.NOW,
                               generate_auto_break=kind == "finish")


def seed_variant(store, variant):
    """Stored state a follow-up case adds to the seeded fixture (R55-C19 follow-up)."""
    if variant == "autoStart":
        # Auto-start on, and this device owns the running timer it started.
        store.set_meta("snapshot", store.get_meta("snapshot") | {"autoStartBreaks": True})
        store.set_meta("centralizedTimerOwnership", {"timerId": source.FIXTURE["timer"]["id"],
                                                     "deviceId": "device-local", "startCommandId": "existing-start"})


def queue_after_head(store, variant):
    """A head-boundary case: the server's head covers the claimed rows, and a selection follows it by one tick."""
    if variant != "headBoundary":
        return
    store.set_meta("canonicalHead", store.get_meta("hlc"))
    with controlled():
        action(store, {"kind": "selectTask", "taskId": source.CASES["knownTasks"][0]["id"]})


def prepare(path, native, intent, null_head, pending_source=None, variant=None):
    store = source.Store(path, shared_core=native)
    case = deepcopy(source.CASES["cases"][3])
    # The boundary Start must take its task from the selection queued after the head.
    case["selected"] = case["selected"] and variant != "headBoundary"
    if intent["kind"] == "resume":
        case["status"] = "paused"
    elif intent["kind"] in ("clear", "restart"):
        case["status"] = "completed"
    elif intent["kind"] in ("start", "setDuration") or pending_source:
        case["status"] = "idle"
    if pending_source == "task":
        case["current"] = case["selected"] = False
    source.seed(store, case)
    seed_variant(store, variant)
    with controlled():
        if pending_source == "task":
            action(store, {"kind": "upsertTask", "title": source.CASES["knownTasks"][0]["title"]})
        elif pending_source == "start":
            action(store, {"kind": "start"})
        elif intent["kind"] in ("clear", "restart") or variant == "headBoundary":
            action(store, {"kind": "setAutoStart", "enabled": True})
        elif intent["kind"] in ("pause", "resume", "cancel", "finish", "start", "cancelAndClear", "selectTask", "addAndSelectTask"):
            action(store, {"kind": "selectTask", "taskId": None})
        else:
            action(store, intent)
    claimed = store.sync_payload()
    assert any(claimed[domain] for domain in source.QUEUES)
    if null_head:
        store.set_meta("canonicalHead", None)
    queue_after_head(store, variant)
    rows = source.durable_rows(store)
    store.close()
    store = source.Store(path, shared_core=native)
    assert source.durable_rows(store) == rows and store.sync_payload() == claimed
    return store, rows, claimed


def core_request(value, store, intent):
    if intent["kind"] == "finish":
        owner = store.get_meta("centralizedTimerOwnership")
        value.pop("intent")
        value.update(stage="finishCommit", requestedTimer=store.projected_state(now_ms=source.NOW).canonical_timer,
                     ownership={"timerId": owner["timerId"], "deviceId": owner["deviceId"]} if owner else None)
        # desktopStorage gets no Core-generated break, so Core plans the finish only.
        value["identities"]["commandUuids"] = value["identities"]["commandUuids"][:1]
        return "workspace.completionMutation.v1"
    if intent["kind"] in ("restart", "cancelAndClear"):
        value["requestedTimer"] = store.projected_state(now_ms=source.NOW).canonical_timer
    return "workspace.intent.v1"


def compare_return(store, intent, returned, calls, planned):
    kind = intent["kind"]
    if kind in ("deleteTask", "addAndSelectTask"):
        assert returned["outcome"] == {"value": None, "effects": ({}, {}, {})}
        assert returned["effects"] == ["LoadState", "Render", "Synchronize"]
        assert source.returned_domains(returned["calls"]) == planned["durableOperations"], (returned, planned)
        return planned["durableOperations"]
    if kind in ("upsertTask", "deleteTask", "selectTask", "setDuration", "setAutoStart"):
        domain = {"upsertTask": "taskOperations", "deleteTask": "taskOperations", "selectTask": "selectedTaskOperations",
                  "setDuration": "durationOperations", "setAutoStart": "autoStartOperations"}[kind]
        assert planned["durableOperations"][domain] == [returned], (kind, returned, planned)
        if kind == "selectTask":
            assert planned["durableOperations"]["commands"] == calls
        return planned["durableOperations"]
    commands = returned if isinstance(returned, list) else [returned]
    expected = planned.get("durableCommands", [{key: item for key, item in command.items() if key != "deviceId"}
                                               for command in planned["commands"]])
    # A finish returns its own command; the generated break it queued is checked in the queue.
    assert commands == (expected[:1] if kind == "finish" else expected), (kind, commands, planned)
    return {domain: expected if domain == "commands" else [] for domain in source.QUEUES}


def verify_metadata(store, before, input_value, planned, created):
    after = store.load()
    compatibility = []
    for domain, field in source.QUEUES.items():
        actual = [store._with_device_id(item) for item in after[field]]
        expected = planned["workspace"]["local"][domain]
        if domain == "durationOperations" and len(actual) < len(expected):
            # SQLite's phase-unique schema replaces claimed duration rows. Core
            # retains them. The immutable outgoing payload is still unchanged.
            assert actual == [store._with_device_id(item) for item in created[domain]]
            compatibility.append("desktopPhaseUniqueDurationQueue")
        else:
            assert actual == expected, (domain, actual, expected)
    assert source.allocation(store) == planned["allocation"]
    physical = {key: source.parse_timestamp_ms(at) for key, at in planned["observation"]["commandTimes"].items()}
    assert store.get_meta("commandPhysicalTimes") == physical, (store.get_meta("commandPhysicalTimes"), physical)
    assert source.durable_rows(store)["outgoing"] == before["outgoing"]
    assert store.canonical_head() == (None if input_value["workspace"]["canonicalHead"] is None else
        tuple(input_value["workspace"]["canonicalHead"][key] for key in ("wallMs", "counter")))
    assert store.delivery_proof() == {key: planned["workspace"]["neverSent"].get(key, []) for key in source.QUEUES}
    queues = {domain: [store._with_device_id(item) for item in after[field]] for domain, field in source.QUEUES.items()}
    dependencies = store._canonical_storage._core_timer_dependencies(queues)
    assert dependencies == planned["workspace"]["timerDependencies"], (dependencies, planned["workspace"]["timerDependencies"])
    return compatibility


def with_generated_break(store, planned):
    """Desktop queues the auto-start break itself after Core's finishCommit plan.

    Core plans the finish only for desktopStorage. The probe checks the one
    extra Start the Store queued, then extends the plan with it so the rest of
    the queue and metadata comparison stays exact.
    """
    commands = [store._with_device_id(item) for item in store.load()[source.QUEUES["commands"]]]
    local = planned["workspace"]["local"]["commands"]
    assert commands[:-1] == local and len(commands) == len(local) + 1, (commands, local)
    finish, start = local[-1], commands[-1]
    wall, random = source.uuid7.uuid7_parts(finish["id"])
    assert finish["type"] == "finish" and start["type"] == "start", commands
    assert start["id"] == source.uuid7.uuid7_from_parts(wall, random + 1), (finish, start)
    assert start["phase"] == planned["selection"]["phase"] == "short_break", (start, planned["selection"])
    assert start["observedElapsedMs"] == 0 and start.get("taskId") is None, start
    assert start["deviceSequence"] == finish["deviceSequence"] + 1, (finish, start)
    assert (start["hlcWallMs"], start["hlcCounter"]) > (finish["hlcWallMs"], finish["hlcCounter"]), (finish, start)
    extended = deepcopy(planned)
    extended["workspace"]["local"]["commands"] = commands
    extended["workspace"]["neverSent"]["commands"] = planned["workspace"]["neverSent"]["commands"] + [start["id"]]
    # The break Start keeps the finish's physical time and records its local-day bounds.
    times = planned["observation"]["commandTimes"]
    day_start, day_end = store._canonical_storage._generated_break_day_bounds(source.parse_timestamp_ms(times[finish["id"]]))
    assert day_start <= times[finish["id"]] < day_end, (day_start, times[finish["id"]], day_end)
    extended["workspace"]["timerDependencies"] = planned["workspace"]["timerDependencies"] + [
        {"operationId": start["id"], "dependsOnOperationId": finish["id"],
         "generatedBreak": True, "sourceDayStart": day_start, "sourceDayEnd": day_end}]
    extended["observation"]["commandTimes"] = times | {start["id"]: times[finish["id"]]}
    extended["allocation"] = {"deviceId": start["deviceId"], "deviceSequence": start["deviceSequence"],
                              "hlc": {"counter": start["hlcCounter"], "wallMs": start["hlcWallMs"]}, "lastUuid": start["id"]}
    return extended


def assert_reached(name, variant, planned):
    """Each follow-up case must reach the path it is for."""
    if variant == "autoStart":
        assert [command["type"] for command in planned["commands"]] == ["finish"], (name, planned["commands"])
    if variant == "headBoundary":
        assert planned["commands"][0]["taskId"] == source.CASES["knownTasks"][0]["id"], (name, planned["commands"])


def run_case(directory, native, intent, null_head, pending_source=None, variant=None):
    name = (intent["kind"] + ("NullHead" if null_head else "Claimed") + ("Pending" + pending_source.title() if pending_source else "")
            + (variant[0].upper() + variant[1:] if variant else ""))
    store, rows, claimed = prepare(directory / (name + ".sqlite3"), native, intent, null_head, pending_source, variant)
    try:
        value, state, metadata, raw_times = request(store, intent)
        operation = core_request(value, store, intent)
        calls = []
        original = store._insert_retarget_command
        with controlled(), patch.object(store, "_insert_retarget_command", side_effect=lambda *args, **kwargs:
            calls.append(original(*args, **kwargs)) or calls[-1]):
            returned = action(store, intent)
        planned = native.dispatch(operation, value)
        assert planned["outcome"] == "planned", (name, planned)
        assert_reached(name, variant, planned)
        created = compare_return(store, intent, returned, calls, planned)
        stored = with_generated_break(store, planned) if variant == "autoStart" else planned
        compatibility = verify_metadata(store, rows, value, stored, created)
        assert store.sync_payload() == claimed
        assert planned == native.dispatch(operation, json.loads(json.dumps(value))), "complete restored output"
        outcomes = planned.get("commandOutcomes", planned.get("groupOutcomes"))
        assert outcomes is not None
        return {"case": name, "rawRequest": value, "rawPhysicalTimes": raw_times,
            "metadataBefore": metadata, "rowsBefore": rows, "rowsAfter": source.durable_rows(store),
            "productionReturn": returned, "retargetReturns": calls, "core": planned,
            "productionProjection": source.serialized_projection(store.projected_state(now_ms=source.NOW)),
            "compatibilityRequired": compatibility}
    finally:
        store.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--case")
    parser.add_argument("--evidence", type=Path)
    args = parser.parse_args()
    native = source.NativeCore(Path(os.environ.get("CORE_PROBE", source.ROOT / "target/debug/examples/completion_policy_probe")))
    intents = [{"kind": "upsertTask", "title": source.CASES["knownTasks"][0]["title"]},
        {"kind": "addAndSelectTask", "title": "Durable task"},
        {"kind": "deleteTask", "taskId": source.CASES["knownTasks"][0]["id"]},
        {"kind": "selectTask", "taskId": source.CASES["knownTasks"][0]["id"]},
        {"kind": "setDuration", "phase": "short_break", "minutes": 3}, {"kind": "setAutoStart", "enabled": True}]
    intents += [{"kind": kind} for kind in ("start", "pause", "resume", "cancel", "clear", "restart", "cancelAndClear", "finish")]
    results = []
    with tempfile.TemporaryDirectory(prefix="durable-admission-") as directory:
        for null_head in (False, True):
            for intent in intents:
                if args.case is None or args.case == intent["kind"]:
                    results.append(run_case(Path(directory), native, intent, null_head))
        if args.case is None or args.case == "pendingStart":
            results.append(run_case(Path(directory), native, {"kind": "pause"}, True, "start"))
        if args.case is None or args.case == "pendingTask":
            results.append(run_case(Path(directory), native, {"kind": "selectTask", "taskId": source.CASES["knownTasks"][0]["id"]}, False, "task"))
        if args.case is None or args.case == "autoStartFinish":
            for null_head in (False, True):
                results.append(run_case(Path(directory), native, {"kind": "finish"}, null_head, variant="autoStart"))
        if args.case is None or args.case == "headBoundary":
            results.append(run_case(Path(directory), native, {"kind": "start"}, False, variant="headBoundary"))
    if args.case is None:
        assert len(results) == 33, len(results)
    if args.evidence:
        args.evidence.write_text(json.dumps(results, indent=2) + "\n")
    print(f"{len(results)} real SQLite claim/lost-response/reopen complete queue-return cases passed")


if __name__ == "__main__":
    main()

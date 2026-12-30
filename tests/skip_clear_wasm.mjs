// Native/WASM parity for the skip request that names a session to clear, and
// for the `peerClear` request that follows such a clear on another device.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { invoke } from "./aggregate_artifact/abi_host.mjs";
import { nativeResponses, assertParity } from "./aggregate_artifact/native_oracle.mjs";

const artifact = process.argv[2];
assert.ok(artifact, "usage: node tests/skip_clear_wasm.mjs <exact-release.wasm>");
const { instance } = await WebAssembly.instantiate(readFileSync(artifact));
const OPERATION = "timer.completionState.v1";
const AT = "2026-08-25T12:00:00.000Z";
const cases = [];

function add(name, input, ok, check) {
  cases.push({ name, operation: OPERATION, input: JSON.stringify(input), ok, check });
}

function timer(status) {
  return { id: "timer-a", taskId: null, phase: "focus", status,
    plannedDurationMs: 60_000, elapsedAtAnchorMs: 60_000, anchorAt: AT };
}

const history = [{ id: "history-a", timerId: "timer-a", commandId: "finish-a", phase: "focus",
  status: "completed", plannedDurationMs: 60_000, completedAt: AT, endedAt: AT }];

function selection(explicit) {
  return { phase: "short_break", generation: "4", explicit };
}

const plainSkip = { kind: "skip", selection: selection(false), sourcePhase: "short_break", history,
  referenceTime: AT, calendarIntervals: [{ start: "2026-08-25T00:00:00Z", end: "2026-08-26T00:00:00Z" }] };

function skipped(clearTimerId) {
  return (value) => {
    assert.equal(value.selection.phase, "focus");
    assert.equal(value.reason, "skipSelected");
    assert.equal(value.clearTimerId, clearTimerId);
  };
}

function peerClear(explicit, afterTimer) {
  return { kind: "peerClear", selection: selection(explicit), beforeTimer: timer("completed"), afterTimer, history };
}

function followed(phase, reason) {
  return (value) => {
    assert.deepEqual(value.selection, { ...selection(reason === "explicitSelection"), phase });
    assert.equal(value.reason, reason);
  };
}

function rejects(pattern) {
  return (error) => assert.match(error, pattern);
}

add("skip-without-timer", plainSkip, true, skipped(undefined));
for (const status of ["completed", "cancelled", "superseded"]) {
  add(`skip-${status}`, { ...plainSkip, canonicalTimer: timer(status) }, true, skipped("timer-a"));
}
add("skip-into-break", { ...plainSkip, sourcePhase: "focus", canonicalTimer: timer("completed") }, true, (value) => {
  assert.equal(value.selection.phase, "short_break");
  assert.equal(value.clearTimerId, undefined);
});
add("skip-running", { ...plainSkip, canonicalTimer: timer("running") }, true, skipped(undefined));
add("skip-malformed-timer", { ...plainSkip, canonicalTimer: [] }, false, rejects(/canonicalTimer must be a JSON object/));
add("skip-positional-selection", { ...plainSkip, selection: ["short_break", "4", false], canonicalTimer: timer("completed") },
  false, rejects(/selection must be a JSON object/));
add("peer-clear-break-row", { ...peerClear(false, null), history: [{ ...history[0], phase: "short_break" }] },
  true, followed("short_break", "noClearedCompletion"));
add("peer-clear", peerClear(false, null), true, followed("focus", "completionCleared"));
add("peer-clear-explicit", peerClear(true, null), true, followed("short_break", "explicitSelection"));
add("peer-clear-replaced", peerClear(false, timer("running")), true, followed("short_break", "noClearedCompletion"));
add("peer-clear-missing-after", peerClear(false), false, rejects(/afterTimer/));

const expected = nativeResponses(cases);
for (const [index, item] of cases.entries()) {
  const actual = invoke(instance.exports, item);
  assertParity(item, expected[index], actual);
  const envelope = JSON.parse(actual);
  assert.equal(envelope.ok, item.ok, `${item.name}: ${envelope.error ?? "unexpected success"}`);
  item.check(item.ok ? envelope.value : envelope.error);
}
assert.deepEqual([cases.length, cases.filter((item) => !item.ok).length], [13, 3], "skip clear case counts");
console.log(`Skip clear: ${cases.length} raw native/WASM parity calls passed (3 rejections)`);

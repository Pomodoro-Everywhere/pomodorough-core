import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

const manifest = await readFile(new URL("../Cargo.toml", import.meta.url), "utf8");
const packageVersion = /^version = "([^"]+)"$/m.exec(manifest)[1];
const wasm = await readFile(process.argv[2]);
const { instance } = await WebAssembly.instantiate(wasm);
const {
  memory,
  pomodorough_alloc: alloc,
  pomodorough_free: free,
  pomodorough_free_v2: freeV2,
  pomodorough_dispatch: dispatch,
} = instance.exports;

for (const name of [
  "memory",
  "pomodorough_alloc",
  "pomodorough_free",
  "pomodorough_free_v2",
  "pomodorough_dispatch",
]) {
  assert.ok(instance.exports[name], `missing export ${name}`);
}

function allocate(bytes) {
  const pointer = alloc(bytes.length) >>> 0;
  assert.notEqual(pointer, 0);
  new Uint8Array(memory.buffer, pointer, bytes.length).set(bytes);
  return pointer;
}

function release(buffer) {
  assert.equal(freeV2(buffer.pointer, buffer.bytes.length), 1);
}

function unpack(packed) {
  const pointer = Number(packed & 0xffff_ffffn) >>> 0;
  const length = Number((packed >> 32n) & 0xffff_ffffn) >>> 0;
  const bytes = new Uint8Array(memory.buffer, pointer, length).slice();
  assert.equal(freeV2(pointer, length), 1);
  return JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
}

function invoke(operationBytes, inputBytes, override = {}) {
  const operation = { bytes: operationBytes, pointer: allocate(operationBytes) };
  const input = { bytes: inputBytes, pointer: allocate(inputBytes) };
  const packed = dispatch(
    override.operationPointer ?? operation.pointer,
    override.operationLength ?? operation.bytes.length,
    override.inputPointer ?? input.pointer,
    override.inputLength ?? input.bytes.length,
  );
  const result = unpack(packed);
  release(input);
  release(operation);
  return result;
}

const encoder = new TextEncoder();
verifyImmutableReconciliation();

function verifyImmutableReconciliation() {
  const queues = { commands: [], taskOperations: [], durationOperations: [], autoStartOperations: [], selectedTaskOperations: [] };
  const start = {
    id: "start-immutable", deviceId: "device-immutable", deviceSequence: 1, timerId: "timer-immutable",
    taskId: "task-original", type: "start", phase: "focus", plannedDurationMs: 60000,
    occurredAt: "2026-09-13T12:00:00Z", hlcWallMs: 1789300800000, hlcCounter: 0, observedElapsedMs: 0,
  };
  const retarget = { ...start, id: "retarget-immutable", deviceSequence: 2, type: "retarget", taskId: null, hlcCounter: 1 };
  const request = {
    local: { ...queues, commands: [start, retarget] }, sent: queues, timerDependencies: [],
    response: {
      revision: 1, acknowledgements: [], taskAcknowledgements: [], durationAcknowledgements: [],
      autoStartAcknowledgements: [], selectedTaskAcknowledgements: [], canonicalTimer: null, history: [], tasks: [],
      durationsMs: { focus: 1500000, short_break: 300000, long_break: 900000 },
      autoStartBreaks: false, selectedTaskId: null, serverTime: "2026-09-13T12:10:00Z",
      serverHlcWallMs: 1789301400000, serverHlcCounter: 10,
    },
  };
  for (let attempt = 0; attempt < 2; attempt++) {
    const result = invoke(encoder.encode("reconcile.rebase.v2"), encoder.encode(JSON.stringify(request)));
    assert.equal(result.ok, true, result.error);
    assert.deepEqual(result.value.pending, [start, retarget]);
    request.local.commands = JSON.parse(JSON.stringify(result.value.pending));
    request.response.serverHlcCounter++;
  }
}

const operation = encoder.encode("core.version");
const input = encoder.encode("{}");
assert.deepEqual(invoke(operation, input), {
  ok: true,
  value: { schemaVersion: 1, coreVersion: packageVersion },
});
assert.deepEqual(
  invoke(
    encoder.encode("hlc.head.v1"),
    encoder.encode(JSON.stringify({
      physicalNowMs: 100,
      observed: [
        { wallMs: 101, counter: 2 },
        { wallMs: 101, counter: 7 },
        { wallMs: 99, counter: 99 },
      ],
    })),
  ),
  { ok: true, value: { wallMs: 101, counter: 7 } },
);

for (const override of [
  { operationPointer: 0, operationLength: 1 },
  { operationLength: 0 },
  { operationLength: 0xffff_ffff },
  { inputPointer: 0, inputLength: 1 },
  { inputLength: 0 },
  { inputLength: 0xffff_ffff },
]) {
  const result = invoke(operation, input, override);
  assert.equal(result.ok, false);
  assert.match(result.error, /binding (operation|input) range is invalid/);
}

for (const invalid of [
  [new Uint8Array([0xff]), input],
  [operation, new Uint8Array([0xff])],
]) {
  assert.deepEqual(invoke(...invalid), {
    ok: false,
    error: "binding input is not UTF-8",
  });
}

const live = { bytes: operation, pointer: allocate(operation) };
const liveInput = { bytes: input, pointer: allocate(input) };
assert.equal(freeV2(0, 1), 0);
assert.equal(freeV2(live.pointer, 0), 0);
assert.equal(freeV2(live.pointer, 0xffff_ffff), 0);
assert.equal(
  unpack(dispatch(live.pointer, live.bytes.length, liveInput.pointer, input.length)).ok,
  true,
);
release(liveInput);
assert.equal(freeV2(live.pointer, live.bytes.length), 1);
assert.equal(freeV2(live.pointer, live.bytes.length), 0);
free(0, 1);
assert.equal(invoke(operation, input).ok, true);

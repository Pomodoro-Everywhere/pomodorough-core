import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { invoke } from "./aggregate_artifact/abi_host.mjs";
import { nativeResponses, assertParity } from "./aggregate_artifact/native_oracle.mjs";

const artifact = process.argv[2];
assert.ok(artifact, "usage: node tests/r55_c13_nested_fields.mjs <exact-release.wasm>");
const { rows } = JSON.parse(readFileSync(new URL("../fixtures/r55-c13-nested-fields-v1.json", import.meta.url)));
const { instance } = await WebAssembly.instantiate(readFileSync(artifact));

// Before R55-C13 a required field missing from, or an unknown field added to,
// an object nested inside a request answered with raw Serde text. missing and
// unknown rows now pin the Core message, which names the field from the
// operation input root (a recovery wrapper keeps its prefix); precedence rows
// pin which fault answers first for an extra display context field plus a
// missing projectionPending (VL2); root rows keep raw Serde text (R55-C07);
// unshaped rows are leaf type faults in a string map; control rows are
// byte-identical ok bases.
const LABELS = { missing: "missing required JSON field", unknown: "unknown JSON field" };
const WRAPPER = "bootstrap workspace requires recovery: invalid shared-core input: ";
const PRECEDENCE = {
  "workspace.legacyDependencyPlan.v1": "unknown JSON field workspace.displayContext.x",
};
const shaped = (message) => ({ error: `invalid shared-core input: ${message}`, ok: false });

function checkRow(row, expected) {
  if (row.kind in LABELS) {
    assert.deepEqual(expected, shaped(row.message), row.name);
    assert.match(row.before, /invalid shared-core JSON: /, `${row.name} leaked raw Serde text before R55-C13`);
    const reason = row.message.startsWith(WRAPPER) ? row.message.slice(WRAPPER.length) : row.message;
    assert.ok(reason.startsWith(`${LABELS[row.kind]} ${row.path}.`), `${row.name}: ${reason}`);
  } else if (row.kind === "precedence") {
    const message = PRECEDENCE[row.operation] ?? "missing displayContext.projectionPending";
    assert.deepEqual(expected, shaped(message), row.name);
  } else {
    assert.equal(row.expected, row.before, row.name);
    assert.equal(expected.ok, row.kind === "control", row.name);
    if (!expected.ok) assert.match(expected.error, /^invalid shared-core JSON: /, row.name);
  }
}

const cases = rows.map((row) => {
  const expected = JSON.parse(row.expected);
  checkRow(row, expected);
  return { name: row.name, operation: row.operation, input: row.input, ok: expected.ok, error: expected.error ?? null };
});
const native = nativeResponses(cases);
for (const [index, row] of rows.entries()) {
  let actual;
  try {
    actual = invoke(instance.exports, cases[index]);
  } catch (error) {
    assert.fail(`${row.name} trapped: ${error}`);
  }
  assertParity(cases[index], native[index], actual);
  assert.equal(actual, row.expected, `${row.name} pinned envelope`);
}

// R55-C13 rework 2: locating a fault is bounded by peak memory. A workspace
// with one unknown key is located while its rerun text fits the budget, and a
// 14 MiB one keeps Serde's text instead of reaching the WASM memory cap.
// Rework 3: a scan estimates the parsed value's memory before the parse, so a
// 3 MiB workspace whose unknown key holds dense one-key objects keeps Serde's
// text, and a root key Serde already names keeps its text without a parse.
// All three run in sequence on one instance, which then still answers a valid
// call and a nested field fault.
function controlInput(operation) {
  return JSON.parse(rows.find((row) => row.name === `${operation}-valid`).input);
}

function workspaceWithUnknownKey(bytes) {
  const input = controlInput("projection.apply.v2");
  const [task] = input.base.tasks;
  input.base.tasks = [];
  input.base.vUnknown = 1;
  let length = JSON.stringify(input).length;
  for (let index = 0; length < bytes; index += 1) {
    const grown = { ...task, id: task.id.slice(0, 24) + String(index).padStart(12, "0"), title: `Big task ${index}` };
    input.base.tasks.push(grown);
    length += JSON.stringify(grown).length + 1;
  }
  return JSON.stringify(input);
}

// One-key objects ({"":0}) cost a B-tree leaf each once parsed: about 58
// bytes of wasm32 memory per input byte.
const denseObjects = (bytes) => "[" + Array(Math.floor(bytes / 7)).fill('{"":0}').join(",") + "]";

function workspaceWithDenseUnknownKey(bytes) {
  const input = controlInput("projection.apply.v2");
  const shell = JSON.stringify({ ...input, base: { ...input.base, vUnknown: "@@" } });
  return shell.replace('"@@"', denseObjects(bytes - shell.length));
}

// Rework 5: an input longer than 96 KiB keeps Serde's text without a parse,
// so a 60 KiB workspace is located and a 2 MiB one is not.
const KIB = 1024;
const MIB = 1024 * KIB;
const large = [
  { name: "unknown-key-60-kib", operation: "projection.apply.v2", input: workspaceWithUnknownKey(60 * KIB) },
  { name: "unknown-key-2-mib", operation: "projection.apply.v2", input: workspaceWithUnknownKey(2 * MIB) },
  { name: "dense-unknown-key-3-mib", operation: "projection.apply.v2", input: workspaceWithDenseUnknownKey(3 * MIB) },
  { name: "dense-root-key-3.9-mib", operation: "task.identity.v1", input: `{"title":"x","zz":${denseObjects(4000 * 1024 - 30)}}` },
  { name: "unknown-key-14-mib", operation: "projection.apply.v2", input: workspaceWithUnknownKey(14 * MIB) },
].map((item) => ({ ...item, ok: false, error: null }));
const largeNative = nativeResponses(large);
const serdeText = (index, field) => assert.match(JSON.parse(largeNative[index]).error,
  new RegExp(`^invalid shared-core JSON: unknown field \`${field}\`, `), `${large[index].name} keeps Serde text`);
assert.deepEqual(JSON.parse(largeNative[0]), shaped("unknown JSON field base.vUnknown"), "60 KiB workspace is located");
serdeText(1, "vUnknown");
serdeText(2, "vUnknown");
serdeText(3, "zz");
serdeText(4, "vUnknown");
for (const [index, item] of large.entries()) {
  let actual;
  try {
    actual = invoke(instance.exports, item);
  } catch (error) {
    assert.fail(`${item.name} trapped: ${error}`);
  }
  assertParity(item, largeNative[index], actual);
}
const REUSE = ["projection.apply.v2-valid", "projection.apply.v2-base.tasks[]-missing:id"];
function assertReuse(exports, after) {
  for (const name of REUSE) {
    const index = rows.findIndex((row) => row.name === name);
    assert.equal(invoke(exports, cases[index]), rows[index].expected, `${name} after ${after}`);
  }
}
assertReuse(instance.exports, "the large inputs");

// Rework 4: a located rerun runs the whole operation, which may take far more
// memory than the failed run before it. A 4 MB bootstrap workspace with a
// grown history and an unknown first key of `local` fails at once, but its
// rerun is a full valid run: once that trapped at the WASM memory cap and
// left the instance unable to answer a dense 2 MiB workspace it answers when
// fresh. Each rerun is now charged as a valid run of the heaviest operation,
// so both keep Serde's text on one fresh instance, which then still answers
// a valid call and a nested field fault.
function bootstrapWithHistory(bytes) {
  const input = controlInput("bootstrap.workspacePlan.v1");
  const seed = [
    { id: "same", timerId: "", status: "completed" },
    { id: "same", status: "completed" },
    { timerId: "same", status: "completed" },
  ];
  const per = JSON.stringify(seed).length / seed.length;
  const count = Math.floor((bytes - JSON.stringify(input).length) / per);
  input.local.workspace.base.history = Array.from({ length: count }, (_, index) => seed[index % seed.length]);
  return input;
}

function bootstrapWithHeavyHistory(bytes) {
  const input = bootstrapWithHistory(bytes);
  input.local = { zzUnknown: 0, ...input.local };
  return JSON.stringify(input);
}

const heavy = [
  { name: "heavy-bootstrap-rerun-4-mb", operation: "bootstrap.workspacePlan.v1", input: bootstrapWithHeavyHistory(4_150_000) },
  { name: "dense-unknown-key-2-mib", operation: "projection.apply.v2", input: workspaceWithDenseUnknownKey(2 * MIB) },
].map((item) => ({ ...item, ok: false, error: null }));
const heavyNative = nativeResponses(heavy);
assert.match(JSON.parse(heavyNative[0]).error, /^invalid shared-core JSON: unknown field `zzUnknown`, /,
  "heavy bootstrap keeps Serde text");
assert.match(JSON.parse(heavyNative[1]).error, /^invalid shared-core JSON: unknown field `vUnknown`, /,
  "dense 2 MiB workspace keeps Serde text");
const { instance: reused } = await WebAssembly.instantiate(readFileSync(artifact));
for (const [index, item] of heavy.entries()) {
  let actual;
  try {
    actual = invoke(reused.exports, item);
  } catch (error) {
    assert.fail(`${item.name} trapped: ${error}`);
  }
  assertParity(item, heavyNative[index], actual);
}
assertReuse(reused.exports, "the heavy rerun");

// Rework 5: valid reruns clone dense objects. Five inputs of 0.7 to 1.1 MB
// whose unknown root-level key sits beside about 100000 `{"a":{}}` objects
// in a history or a command `extension` passed rework 4's flat per-byte
// charge, then their rerun trapped at the WASM memory cap while Serde's own
// answer stays far below it, and natively the located answer differed from
// WASM. Each now keeps Serde's text on one instance, natively too, and the
// instance still answers a large valid bootstrap after each of them.
const { rows: traps } = JSON.parse(readFileSync(new URL("../fixtures/r55-c13-rerun-traps-v1.json", import.meta.url)));
function denseTrap(row) {
  const input = JSON.parse(row.skeleton);
  const parent = row.at.slice(0, -1).reduce((value, key) => value[key], input);
  parent[row.at.at(-1)] = Array.from({ length: row.count }, () => ({ a: {} }));
  const text = JSON.stringify(input);
  assert.equal(text.length, row.bytes, `${row.name} rebuilt`);
  return text;
}

const valid = {
  name: "valid-bootstrap-2-mib", operation: "bootstrap.workspacePlan.v1",
  input: JSON.stringify(bootstrapWithHistory(2 * MIB)), ok: true, error: null,
};
const trapCases = traps.flatMap((row) => [
  { name: row.name, operation: row.operation, input: denseTrap(row), ok: false, error: null },
  valid,
]);
const trapNative = nativeResponses(trapCases);
const { instance: trapped } = await WebAssembly.instantiate(readFileSync(artifact));
for (const [index, item] of trapCases.entries()) {
  if (!item.ok) {
    assert.match(JSON.parse(trapNative[index]).error, /^invalid shared-core JSON: unknown field `zzUnknown`, /,
      `${item.name} keeps Serde text natively`);
  }
  let actual;
  try {
    actual = invoke(trapped.exports, item);
  } catch (error) {
    assert.fail(`${item.name} trapped: ${error}`);
  }
  assertParity(item, trapNative[index], actual);
}
assertReuse(trapped.exports, "the dense reruns");

const kinds = ["missing", "unknown", "precedence", "root", "unshaped", "control"];
const count = (kind) => rows.filter((row) => row.kind === kind).length;
assert.deepEqual(kinds.map(count), [29, 17, 7, 6, 3, 28], "R55-C13 case matrix");
const operations = (wanted) => [...new Set(rows.filter((row) => wanted.includes(row.kind)).map((row) => row.operation))].sort();
assert.equal(operations(["missing", "unknown"]).length, 28, "R55-C13 operations with a nested field fault");
assert.deepEqual(operations(["missing", "unknown"]), operations(["control"]), "R55-C13 controls");
assert.ok(rows.some((row) => row.name === "workspace.intent.v1-durability-empty"), "R55-C13 first known case");
console.log(`R55-C13: ${rows.length} complete raw native/WASM parity calls passed (`
  + kinds.map((kind) => `${count(kind)} ${kind}`).join(", ") + `), plus ${large.length} large workspaces, ${heavy.length} heavy-rerun inputs, ${traps.length} dense reruns with `
  + `${traps.length} large valid calls and 6 reuse calls`);

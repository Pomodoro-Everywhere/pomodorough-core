// Native/WASM parity for the operations behind the Today screen: open focus,
// break length, typed start, day plan and landscape. The landscape is drawn
// with integers only, so every platform must return the same bytes.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { invoke } from "./aggregate_artifact/abi_host.mjs";
import { nativeResponses, assertParity } from "./aggregate_artifact/native_oracle.mjs";

const artifact = process.argv[2];
assert.ok(artifact, "usage: node tests/today_wasm.mjs <exact-release.wasm>");
const { instance } = await WebAssembly.instantiate(readFileSync(artifact));
const { cases: rows } = JSON.parse(readFileSync(new URL("../fixtures/today-v1.json", import.meta.url)));
const cases = rows.map(({ name, operation, input, error }) =>
  ({ name, operation, input: JSON.stringify(input), ok: error === undefined, error: error ?? null }));

const native = nativeResponses(cases);
for (const [index, item] of cases.entries()) {
  const actual = invoke(instance.exports, item);
  assertParity(item, native[index], actual);
  const { output: value, error } = rows[index];
  assert.deepEqual(JSON.parse(actual), item.ok ? { ok: true, value } : { ok: false, error }, item.name);
}
const refused = cases.filter((item) => !item.ok).length;
assert.deepEqual([cases.length, refused], [29, 6], "today case counts");
console.log(`Today: ${cases.length} raw native/WASM parity calls passed (${refused} refusals)`);

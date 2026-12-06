"use strict";

// R55-C19 follow-up: two durable IndexedDB cases for the PWA profile.
// - autoStartFinish: finish an owned focus timer with auto-start on, so Core
//   generates the break Start in the same transaction.
// - headBoundary: keep a non-null canonical head, then queue a selection after
//   the claimed rows; the next Start must carry that task.
// Each case seeds, claims through claimWorkspaceBatch, loses the response,
// reopens the database and runs the unchanged planWorkspaceMutation. The exact
// request production sends to its WASM Core is replayed through the native
// bridge, and both plans and the persisted rows must agree.
const fs = require("node:fs");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const assert = require("node:assert/strict");
const web = path.resolve(__dirname, "../../server/web");
const { indexedDB } = require(path.join(web, "../node_modules/fake-indexeddb"));
const storage = require(path.join(web, "sync-storage.js"));
const { SharedCore } = require(path.join(web, "shared-core.js"));
const fixture = JSON.parse(fs.readFileSync(path.join(__dirname, "../fixtures/workspace-intent-v1.json")));
const known = JSON.parse(fs.readFileSync(path.join(__dirname, "../fixtures/workspace-intent-desktop-known-tasks-v1.json"))).knownTasks[0];
const now = Date.parse(fixture.request.clock.occurredAt);
const domains = { commands: "pending", taskOperations: "pendingTasks", durationOperations: "pendingDurations",
  autoStartOperations: "pendingAutoStarts", selectedTaskOperations: "pendingSelectedTasks" };
const leaseMs = 60000;
let entropy = 0;
Object.defineProperty(globalThis, "crypto", { value: {
  subtle: require("node:crypto").webcrypto.subtle,
  getRandomValues: bytes => { entropy += 1; bytes.fill(0); bytes[bytes.length - 1] = entropy; return bytes; },
  randomUUID: () => fixture.request.identities.timerUuid
} });
Date.now = () => now;

function native(operation, input) {
  const binary = process.env.CORE_PROBE || path.join(__dirname, "../target/debug/examples/completion_policy_probe");
  const result = spawnSync(binary, [], { input: JSON.stringify({ operation, input }) + "\n", encoding: "utf8" });
  assert.equal(result.status, 0, result.stderr);
  const output = JSON.parse(result.stdout);
  if (output.error) throw new Error(`${operation}: ${output.error}`);
  return output;
}

function open(name) {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(name, 1);
    request.onupgradeneeded = () => {
      for (const store of ["meta", ...Object.values(domains)]) request.result.createObjectStore(store, { keyPath: store === "meta" ? "key" : "id" });
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

async function raw(database) {
  const transaction = database.transaction(["meta", ...Object.values(domains)], "readonly");
  const [meta, ...queues] = await Promise.all([storage.requestResult(transaction.objectStore("meta").getAll()),
    ...Object.values(domains).map(name => storage.requestResult(transaction.objectStore(name).getAll()))]);
  return { meta: Object.fromEntries(meta.map(row => [row.key, row.value])),
    queues: Object.fromEntries(Object.keys(domains).map((name, index) => [name, queues[index]])) };
}

async function putMeta(database, values) {
  const transaction = database.transaction(["meta"], "readwrite");
  for (const [key, value] of Object.entries(values)) transaction.objectStore("meta").put({ key, value });
  await storage.transactionDone(transaction);
}

function seedValues(variant) {
  const base = structuredClone(fixture.request.workspace.base);
  base.tasks = [known];
  const values = { snapshot: { ...base, user: { id: "user-1" }, revision: 0 }, deviceId: "device-local",
    deviceSequence: 7, hlc: fixture.request.allocation.hlc, canonicalHead: fixture.request.workspace.canonicalHead,
    settings: { selectedPhase: "focus" }, deliveryProof: storage.emptyDeliveryProof() };
  if (variant === "autoStartFinish") {
    Object.assign(values.snapshot, { canonicalTimer: structuredClone(fixture.timer), autoStartBreaks: true });
    values.timerOwner = { timerId: fixture.timer.id, deviceId: "device-local", tabId: "tab-a", leaseExpiresAtMs: now + leaseMs };
  }
  return values;
}

// Records every Core call production makes, so the native bridge replays the
// same request bytes. The wrapper does not change any request or answer.
function recording(core) {
  const calls = [];
  return { calls, call: (operation, input) => {
    const answer = core.call(operation, input);
    calls.push({ operation, input: JSON.parse(JSON.stringify(input)), answer });
    return answer;
  } };
}

function mutation(core, extra) {
  return { expectedUserId: "user-1", ownerId: "user-1", deviceId: "device-local", tabId: "tab-a",
    nowMs: now, localNowMs: now, leaseMs, monotonicMs: null, continuityId: null,
    timerUuid: fixture.request.identities.timerUuid, inFlightDurationOperationIds: [], sharedCore: core, ...extra };
}

async function claim(database, core) {
  const { plan, claim: saved } = await storage.claimWorkspaceBatch(database,
    { deviceId: "device-local", ownerId: "user-1", expectedUserId: "user-1", localNowMs: now, sharedCore: core });
  assert.equal(plan.status, "planned", JSON.stringify(plan));
  assert.ok(Object.values(saved.sent).some(items => items.length > 0), `empty claim: ${JSON.stringify(saved.sent)}`);
  return saved;
}

async function prepare(name, variant, nullHead, core) {
  let database = await open(name);
  await putMeta(database, seedValues(variant));
  // Seed one real mutation in a domain that does not block the follow-up case,
  // then claim it so outgoingSync holds a non-empty claimed payload.
  const seedIntent = variant === "headBoundary" ? { kind: "setAutoStart", enabled: true } : { kind: "upsertTask", title: "Durable task" };
  await storage.planWorkspaceMutation(database, mutation(core, { intent: seedIntent, preference: true }));
  const saved = await claim(database, core);
  if (nullHead) await putMeta(database, { canonicalHead: null });
  if (variant === "headBoundary") {
    const rows = await raw(database);
    await putMeta(database, { canonicalHead: rows.meta.hlc });
    await storage.planWorkspaceMutation(database, mutation(core, { intent: { kind: "selectTask", taskId: known.id }, preference: true }));
  }
  const closed = await raw(database);
  database.close();
  database = await open(name);
  assert.deepEqual(await raw(database), closed, "reopened rows");
  return { database, saved, before: closed };
}

function finalInput(variant, before, core) {
  if (variant === "autoStartFinish") return mutation(core, { stage: "finishCommit", requestedTimer: before.meta.snapshot.canonicalTimer });
  return mutation(core, { intent: { kind: "start" } });
}

function assertReached(variant, planned, before) {
  if (variant === "autoStartFinish") {
    assert.deepEqual(planned.commands.map(command => command.type), ["finish", "start"], JSON.stringify(planned.commands));
    assert.equal(planned.commands[1].observedElapsedMs, 0);
    assert.equal(planned.selection.phase, "short_break");
    return;
  }
  assert.ok(before.meta.canonicalHead, "head stays non-null");
  const after = before.queues.selectedTaskOperations.at(-1);
  const head = before.meta.canonicalHead;
  assert.ok(after.hlcWallMs > head.wallMs || (after.hlcWallMs === head.wallMs && after.hlcCounter > head.counter), JSON.stringify(after));
  assert.equal(planned.commands[0].type, "start");
  assert.equal(planned.commands[0].taskId, known.id, JSON.stringify(planned.commands));
}

function assertRows(planned, before, after) {
  assert.deepEqual(after.queues, planned.workspace.local);
  assert.deepEqual(after.meta.outgoingSync, before.meta.outgoingSync, "claim survives the mutation");
  assert.deepEqual(after.meta.deliveryProof, planned.workspace.neverSent);
  assert.deepEqual(after.meta.timerDependencies, planned.workspace.timerDependencies);
  assert.deepEqual({ deviceId: after.meta.deviceId, deviceSequence: after.meta.deviceSequence, hlc: after.meta.hlc,
    lastUuid: after.meta.uuidV7 }, planned.allocation);
  assert.deepEqual(after.meta.canonicalHead, before.meta.canonicalHead);
}

async function runCase(variant, nullHead, wasm) {
  const name = variant + (nullHead ? "NullHead" : "Claimed");
  const { database, saved, before } = await prepare(name, variant, nullHead, wasm);
  try {
    const core = recording(wasm);
    const returned = await storage.planWorkspaceMutation(database, finalInput(variant, before, core));
    const after = await raw(database);
    const { operation, input, answer } = core.calls.at(-1);
    assert.ok(["workspace.completionMutation.v1", "workspace.intent.v1"].includes(operation), operation);
    assert.deepEqual(input.workspace.canonicalHead, before.meta.canonicalHead ?? null);
    const planned = native(operation, input);
    assert.deepEqual(planned, answer, "native bridge equals production WASM plan");
    assert.deepEqual(returned, answer);
    assertReached(variant, planned, before);
    assertRows(planned, before, after);
    return { name, claim: saved, rawBefore: before, rawAfter: after, operation, input, productionReturn: returned, core: planned };
  } finally { database.close(); }
}

async function main() {
  const core = await SharedCore.fromBytes(fs.readFileSync(path.join(web, "pomodorough_core.wasm")));
  storage.setSharedCore(core);
  const results = [];
  for (const nullHead of [false, true]) results.push(await runCase("autoStartFinish", nullHead, core));
  results.push(await runCase("headBoundary", false, core));
  assert.equal(results.length, 3, `expected 3 cases, got ${results.length}`);
  if (process.env.PROBE_EVIDENCE) fs.writeFileSync(process.env.PROBE_EVIDENCE, JSON.stringify(results, null, 2) + "\n");
  console.log(`${results.length} real IndexedDB survivor cases passed (auto-start finish, non-null head boundary)`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });

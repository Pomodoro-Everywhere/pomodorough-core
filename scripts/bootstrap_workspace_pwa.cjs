"use strict";

// Run the PWA's production projection and bootstrap planning on each fixture.
// The unchanged state, storage, action and view modules come from the shared
// PWA probe runtime; the bootstrap module is the production one. projectOwnerState
// projects the fixture's state fields, and buildBootstrapPlan reads the same
// records back from IndexedDB through readSyncState. Core is reached only
// through sync-storage's call() to the native bridge. Only a Core error
// envelope is reported as a production rejection; any other error fails the run.
const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");

const [syncPath, storagePath, bridge] = process.argv.slice(2);
const web = path.dirname(storagePath);
const sync = require(syncPath);
const storage = require(storagePath);
const bootstrapModule = require(path.join(web, "app-bootstrap.js"));
// The runtime's own Core wrapper is replaced below; it only needs a bridge name.
process.env.POMODOROUGH_CORE_BRIDGE = bridge;
const { createPwa } = require("./pwa_probe_runtime.cjs");

const QUEUES = Object.freeze({ commands: "pending", taskOperations: "pendingTasks",
  durationOperations: "pendingDurations", autoStartOperations: "pendingAutoStarts",
  selectedTaskOperations: "pendingSelectedTasks" });
const DEVICE_ID = "device-a";

// A Core error envelope. It is the only failure a case may report as a rejection.
class CoreRejection extends Error {}

function envelopeCore(calls) {
  const call = (operation, input) => {
    const inputRaw = JSON.stringify(input);
    const result = spawnSync(bridge, [], { input: `{"operation":${JSON.stringify(operation)},"input":${inputRaw}}\n`, encoding: "utf8" });
    if (result.status !== 0) throw new Error(result.stderr);
    const envelope = JSON.parse(result.stdout);
    assert.deepStrictEqual(JSON.parse(envelope.inputRaw), envelope.inputDecoded, "Native request decode mismatch");
    assert.deepStrictEqual(envelope.inputDecoded, JSON.parse(inputRaw), "Raw request changed before Core");
    if (envelope.error) throw new CoreRejection(envelope.error);
    assert.deepStrictEqual(JSON.parse(envelope.raw), envelope.decoded, "Native response decode mismatch");
    calls.push({ operation, ...envelope });
    return envelope.decoded;
  };
  // Production reaches Core only through call(); setSharedCore also demands
  // the typed wrappers, which no probed path may use.
  const absent = (name) => () => { throw new Error(`probe Core wrapper used: ${name}`); };
  return { call, projectSynchronizedState: absent("projectSynchronizedState"), planBootstrap: absent("planBootstrap"),
    reconcileSynchronizedState: absent("reconcileSynchronizedState"), planTimerCompletion: absent("planTimerCompletion"),
    tickHlc: absent("tickHlc") };
}

function coreRejection(error) {
  for (let cause = error; cause; cause = cause.cause) if (cause instanceof CoreRejection) return cause.message;
  throw error;
}

// The state fields projectOwnerState reads, taken from the fixture's records.
function ownerState(input) {
  const workspace = input.local.workspace;
  const base = workspace.base;
  return {
    deviceId: DEVICE_ID, localOwnerId: input.local.ownerId, user: { id: input.currentUserId },
    baseTimer: base.canonicalTimer, baseHistory: base.history, baseTasks: base.tasks,
    baseDurationsMs: base.durationsMs, baseAutoStartBreaks: base.autoStartBreaks,
    baseSelectedTaskId: base.selectedTaskId, deliveryProof: workspace.neverSent,
    canonicalHead: workspace.canonicalHead, projectionPending: input.local.projectionPending || null,
    timerDependencies: workspace.timerDependencies ?? null,
    pending: workspace.local.commands, pendingTaskOperations: workspace.local.taskOperations,
    pendingDurationOperations: workspace.local.durationOperations, pendingAutoStartOperations: workspace.local.autoStartOperations,
    pendingSelectedTaskOperations: workspace.local.selectedTaskOperations, bootstrapPreview: input.remote
  };
}

// Write the fixture's records where readSyncState reads them.
async function seedRecords(pwa, input) {
  const workspace = input.local.workspace;
  const database = await pwa.call("openDatabase");
  const transaction = database.transaction(["meta", ...Object.values(QUEUES)], "readwrite");
  const user = input.local.ownerId == null ? {} : { user: { id: input.local.ownerId } };
  const records = { snapshot: { ...workspace.base, ...user, revision: 0 }, deviceId: DEVICE_ID,
    canonicalHead: workspace.canonicalHead, timerDependencies: workspace.timerDependencies,
    projectionPending: input.local.projectionPending,
    deliveryProof: Object.keys(workspace.neverSent || {}).length ? workspace.neverSent : null };
  for (const [key, value] of Object.entries(records)) if (value != null) transaction.objectStore("meta").put({ key, value });
  for (const [domain, store] of Object.entries(QUEUES)) {
    for (const item of workspace.local[domain] || []) transaction.objectStore(store).put(item);
  }
  await pwa.call("transactionDone", transaction);
  pwa.call("setDatabaseForTest", database);
}

function bootstrapActions(pwa) {
  return bootstrapModule.create({ state: pwa.state,
    external: { host: pwa.host, syncCore: sync, syncStorage: storage, elements: pwa.elements },
    use: { captureAccountContext: () => pwa.call("captureAccountContext"), database: () => pwa.call("database"),
      defaultDurationsMs: () => pwa.call("defaultDurationsMs") } });
}

function only(calls, operation) {
  const matches = calls.filter((call) => call.operation === operation);
  assert.equal(matches.length, 1, `expected one ${operation} call, saw ${matches.length}`);
  return matches[0];
}

async function plan(pwa, input) {
  const calls = [];
  storage.setSharedCore(envelopeCore(calls));
  await seedRecords(pwa, input);
  const result = await bootstrapActions(pwa).buildBootstrapPlan(pwa.call("captureAccountContext"));
  const emitted = calls.filter((call) => call.operation === "bootstrap.workspacePlan.v1").at(-1).inputDecoded;
  const classification = pwa.state.bootstrapClassification;
  return { hasLocalState: classification.local.hasState, hasRemoteState: classification.remote.hasState,
    localDisplayHistoryCount: classification.local.displayHistoryCount,
    remoteDisplayHistoryCount: classification.remote.displayHistoryCount,
    plan: result, emittedWorkspaceRequest: emitted };
}

async function run(input) {
  const pwa = createPwa();
  const calls = [];
  storage.setSharedCore(envelopeCore(calls));
  Object.assign(pwa.state, ownerState(input));
  const observationRaw = JSON.stringify(pwa.state);
  Date.now = () => Date.parse(input.local.workspace.now);
  try { pwa.call("projectOwnerState", pwa.state); }
  catch (error) { return { productionError: coreRejection(error) }; }
  const projectionCall = only(calls, "workspace.project.v1");
  const projectionRaw = JSON.stringify(pwa.state);
  try {
    return { ...await plan(pwa, input), projectionCall,
      observationRaw, observationDecoded: JSON.parse(observationRaw),
      projectionRaw, projectionDecoded: JSON.parse(projectionRaw) };
  } catch (error) { return { productionError: coreRejection(error) }; }
}

async function main() {
  const inputs = JSON.parse(fs.readFileSync(0, "utf8"));
  const results = [];
  for (const input of inputs) results.push(await run(input));
  process.stdout.write(JSON.stringify(results));
}

main().catch((error) => { console.error(error); process.exitCode = 1; });

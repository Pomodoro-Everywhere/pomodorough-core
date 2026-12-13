import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { MessageChannel, Worker, receiveMessageOnPort } from "node:worker_threads";
import { operations } from "./cases.mjs";
import { assertSemantics } from "./semantics.mjs";

export function validateResponses(cases, output) {
  const envelopes = output.trimEnd().split("\n");
  assert.equal(envelopes.length, cases.length, "native oracle response count");
  for (const [index, item] of cases.entries()) {
    const envelope = JSON.parse(envelopes[index]);
    const label = `${item.operation}/${item.name}`;
    assert.equal(envelope.ok, item.ok, `${label}: ${envelope.error ?? "unexpected success"}`);
    assert.deepEqual(Object.keys(envelope).sort(), item.ok ? ["ok", "value"] : ["error", "ok"], label);
    if (!item.ok) {
      assert.equal(typeof envelope.error, "string", label);
      assert.ok(envelope.error.length > 0, label);
      assert.doesNotMatch(envelope.error, /unsupported shared-core operation/, `${label}: ${envelope.error}`);
      if (item.error) assert.ok(envelope.error.includes(item.error), label);
    }
    if (envelope.ok) assertSemantics(item, envelope.value);
  }
  return envelopes;
}

export function validateEnvelopes(cases, output) {
  const envelopes = validateResponses(cases, output);
  const coverage = new Map();
  for (const item of cases) {
    const covered = coverage.get(item.operation) ?? new Set();
    covered.add(item.ok);
    coverage.set(item.operation, covered);
  }
  for (const operation of operations) {
    assert.deepEqual(coverage.get(operation), new Set([true, false]), `${operation} needs success and failure`);
  }
  return envelopes;
}

const ROOT = fileURLToPath(new URL("../../", import.meta.url));
const WORKER_SOURCE = `
const { spawn } = require("node:child_process");
const { workerData } = require("node:worker_threads");
const { binary, args = [], port, signal } = workerData;
let pending = null;
let buffer = "";
let stderr = "";
let spawnError = null;
let stdinError = null;
let exitStatus = null;
let child = null;
function send(message) {
  port.postMessage(message);
  Atomics.store(signal, 0, 1);
  Atomics.notify(signal, 0);
}
function reply(message) {
  const active = pending;
  pending = null;
  if (!active) return;
  send(message);
}
function failureMessage() {
  if (spawnError !== null) return spawnError;
  if (exitStatus !== null) return \`native oracle exited (\${exitStatus}): \${stderr}\`;
  if (child && (child.exitCode !== null || child.signalCode !== null)) {
    return \`native oracle exited (\${child.exitCode ?? child.signalCode}): \${stderr}\`;
  }
  if (stdinError !== null) return stdinError;
  return null;
}
function failPending() {
  const error = failureMessage();
  if (error !== null) reply({ ok: false, error });
}
try {
  child = spawn(binary, args, { stdio: ["pipe", "pipe", "pipe"] });
} catch (error) {
  spawnError = error.message;
}
if (child) {
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => { stderr += chunk; });
  child.stdout.setEncoding("utf8");
  child.stdout.on("data", (chunk) => {
    buffer += chunk;
    if (!pending) return;
    let start = 0;
    while (pending.received < pending.expected) {
      const nl = buffer.indexOf("\\n", start);
      if (nl === -1) break;
      pending.chunks.push(buffer.slice(start, nl + 1));
      start = nl + 1;
      pending.received += 1;
    }
    if (start > 0) buffer = buffer.slice(start);
    if (pending.received === pending.expected) {
      reply({ ok: true, output: pending.chunks.join("") });
    }
  });
  child.stdin.on("error", (error) => {
    if (stdinError === null) stdinError = error.message;
    failPending();
  });
  child.on("error", (error) => {
    if (spawnError === null) spawnError = error.message;
    failPending();
  });
  child.on("exit", (code, sig) => {
    if (exitStatus === null) exitStatus = code ?? sig;
    failPending();
  });
}
port.on("message", ({ input, expected }) => {
  const error = failureMessage();
  if (error !== null) {
    send({ ok: false, error });
    return;
  }
  pending = { expected, received: 0, chunks: [] };
  try {
    child.stdin.write(input);
  } catch (error) {
    if (stdinError === null) stdinError = error.message;
    failPending();
  }
});
port.on("close", () => {
  if (child?.stdin && !child.stdin.destroyed) child.stdin.end();
  child?.kill();
});
`;

let oracleClient = null;

function resolveOracleBinary() {
  const configured = process.env.POMODOROUGH_NATIVE_ORACLE;
  if (configured && existsSync(configured)) return configured;
  const result = spawnSync(
    "rustup",
    ["run", "1.97.1", "cargo", "build", "--quiet", "--locked", "--example", "artifact_parity_oracle"],
    { cwd: ROOT, encoding: "utf8", timeout: 120000 },
  );
  assert.ifError(result.error && new Error(`${result.error.message}: ${result.stderr}`));
  assert.equal(result.status, 0, `native oracle build failed: ${result.stderr}`);
  const targetDir = process.env.CARGO_TARGET_DIR || join(ROOT, "target");
  const suffix = process.platform === "win32" ? ".exe" : "";
  return join(targetDir, "debug", "examples", `artifact_parity_oracle${suffix}`);
}

export function createOracleClient(binary, args = []) {
  const { port1, port2 } = new MessageChannel();
  const signal = new Int32Array(new SharedArrayBuffer(4));
  const worker = new Worker(WORKER_SOURCE, {
    eval: true,
    workerData: { binary, args, port: port2, signal },
    transferList: [port2],
  });
  worker.unref();
  port1.unref();
  const close = () => {
    port1.close();
    return worker.terminate();
  };
  return { port: port1, signal, close };
}

function getOracleClient() {
  if (oracleClient) return oracleClient;
  oracleClient = createOracleClient(resolveOracleBinary());
  process.on("exit", () => oracleClient.close());
  return oracleClient;
}

export function requestOracle(client, input, expected, timeoutMs = 120000) {
  const { port, signal } = client;
  Atomics.store(signal, 0, 0);
  port.postMessage({ input, expected });
  const wait = Atomics.wait(signal, 0, 0, timeoutMs);
  assert.notEqual(wait, "timed-out", "native oracle timed out");
  const packet = receiveMessageOnPort(port);
  assert.ok(packet, "native oracle missing reply");
  assert.equal(packet.message.ok, true, packet.message.error ?? "native oracle failed");
  return packet.message.output;
}

// Runs one native oracle batch and returns its raw stdout, unvalidated.
export function nativeOutput(cases) {
  if (cases.length === 0) return "";
  const input = cases.map(({ operation, input }) => JSON.stringify({ operation, input })).join("\n") + "\n";
  return requestOracle(getOracleClient(), input, cases.length);
}

export function nativeResponses(cases) {
  return validateResponses(cases, nativeOutput(cases));
}

export function nativeEnvelopes(cases) {
  const envelopes = nativeResponses(cases);
  return validateEnvelopes(cases, envelopes.join("\n"));
}

export function assertParity(item, expected, actual) {
  const label = `${item.operation}/${item.name}`;
  assert.deepEqual(JSON.parse(actual), JSON.parse(expected), label);
  // Also compare raw envelopes: JS parsing must not hide numeric token drift.
  assert.equal(actual, expected, `${label} raw envelope`);
}

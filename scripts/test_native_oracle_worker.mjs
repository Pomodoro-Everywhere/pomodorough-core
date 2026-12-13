import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { createOracleClient, requestOracle } from "../tests/aggregate_artifact/native_oracle.mjs";

const PROMPT_LIMIT_MS = 5000;
const REQUEST_TIMEOUT_MS = 10000;

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function isProcessGone(pid) {
  try {
    process.kill(pid, 0);
    return false;
  } catch (error) {
    return error.code === "ESRCH";
  }
}

async function waitUntil(predicate, label, timeoutMs = 4000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await sleep(10);
  }
  throw new Error(`timed out waiting for ${label}`);
}

function withTempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "pomodorough-native-oracle-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function assertPromptFailure(client, pattern) {
  const started = performance.now();
  assert.throws(
    () => requestOracle(client, "{}\n", 1, REQUEST_TIMEOUT_MS),
    (error) => {
      assert.doesNotMatch(error.message, /timed out/i);
      assert.match(error.message, pattern);
      return true;
    },
  );
  const elapsed = performance.now() - started;
  assert.ok(elapsed < PROMPT_LIMIT_MS, `expected prompt failure (<${PROMPT_LIMIT_MS}ms), took ${elapsed.toFixed(1)}ms`);
}

async function waitForPidFileExit(pidFile) {
  await waitUntil(() => existsSync(pidFile) && readFileSync(pidFile, "utf8").trim().length > 0, "child pid file");
  const pid = Number(readFileSync(pidFile, "utf8").trim());
  await waitUntil(() => isProcessGone(pid), "child exit");
  await sleep(50);
}

test("pre-message child exit with stderr replies promptly instead of timing out", async (t) => {
  const dir = withTempDir(t);
  const pidFile = join(dir, "early-exit.pid");
  const script =
    "const fs = require('node:fs');" +
    "fs.writeFileSync(process.argv[1], String(process.pid));" +
    "fs.writeSync(2, 'early-exit-stderr');" +
    "process.exit(7);";
  const client = createOracleClient(process.execPath, ["-e", script, pidFile]);
  t.after(() => client.close());
  await waitForPidFileExit(pidFile);
  assertPromptFailure(client, /native oracle exited \(7\):.*early-exit-stderr/);
  assertPromptFailure(client, /native oracle exited \(7\):.*early-exit-stderr/);
});

test("pre-message child exit with code 0 replies promptly instead of timing out", async (t) => {
  const dir = withTempDir(t);
  const pidFile = join(dir, "zero-exit.pid");
  const script =
    "const fs = require('node:fs');" +
    "fs.writeFileSync(process.argv[1], String(process.pid));" +
    "process.exit(0);";
  const client = createOracleClient(process.execPath, ["-e", script, pidFile]);
  t.after(() => client.close());
  await waitForPidFileExit(pidFile);
  assertPromptFailure(client, /native oracle exited \(0\):/);
});

test("pre-message spawn ENOENT error replies promptly instead of timing out", async (t) => {
  const dir = withTempDir(t);
  const missingBinary = join(dir, "missing-native-oracle-binary");
  const client = createOracleClient(missingBinary);
  t.after(() => client.close());
  await sleep(200);
  assertPromptFailure(client, /ENOENT/);
  assertPromptFailure(client, /ENOENT/);
});

test("spawn ENOENT error during pending request replies promptly", async (t) => {
  const dir = withTempDir(t);
  const missingBinary = join(dir, "missing-immediate-oracle-binary");
  const client = createOracleClient(missingBinary);
  t.after(() => client.close());
  assertPromptFailure(client, /ENOENT|EPIPE/);
});

test("child exit during pending request replies promptly", async (t) => {
  const dir = withTempDir(t);
  const readyFile = join(dir, "ready");
  const script =
    "const fs = require('node:fs');" +
    "fs.writeFileSync(process.argv[1], 'ready');" +
    "process.stdin.once('data', () => { fs.writeSync(2, 'mid-request-crash'); process.exit(9); });";
  const client = createOracleClient(process.execPath, ["-e", script, readyFile]);
  t.after(() => client.close());
  await waitUntil(() => existsSync(readyFile), "child ready");
  assertPromptFailure(client, /native oracle exited \(9\)|EPIPE/);
});

test("healthy child responds across sequential multi-line requests", async (t) => {
  const script =
    "let buf = '';" +
    "process.stdin.setEncoding('utf8');" +
    "process.stdin.on('data', (chunk) => {" +
    "  buf += chunk;" +
    "  let nl;" +
    "  while ((nl = buf.indexOf('\\n')) !== -1) {" +
    "    const line = buf.slice(0, nl);" +
    "    buf = buf.slice(nl + 1);" +
    "    process.stdout.write(JSON.stringify({ ok: true, echo: line }) + '\\n');" +
    "  }" +
    "});";
  const client = createOracleClient(process.execPath, ["-e", script]);
  t.after(() => client.close());
  const first = requestOracle(client, "one\n", 1, REQUEST_TIMEOUT_MS);
  assert.equal(first, '{"ok":true,"echo":"one"}\n');
  const second = requestOracle(client, "two\nthree\n", 2, REQUEST_TIMEOUT_MS);
  assert.equal(second, '{"ok":true,"echo":"two"}\n{"ok":true,"echo":"three"}\n');
});

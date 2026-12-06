const fs = require("node:fs");
const sync = require(process.argv[2]);
const appState = require(process.argv[3]);
const syncStorage = require(process.argv[4]);
// The PWA asks Core for every clock decision through sync-storage; those calls
// reach the native Core bridge named by POMODOROUGH_CORE_BRIDGE.
const { nativeCore, CoreRejection } = require(process.argv[5]);
syncStorage.setSharedCore(nativeCore([]));
const rows = JSON.parse(fs.readFileSync(0, "utf8"));
const output = rows.map(row => {
  const raw = structuredClone(row.state);
  const state = { clockOffset: raw.clockOffset, hlcWallMs: raw.minimumWallMs || 0 };
  const clock = new TrustedClock(state, {}, syncStorage);
  clock.runtime = raw.runtime || null;
  try {
    let now = null;
    if (row.action === "sample") {
      const s = row.server;
      state.clockOffset = syncStorage.sampleClock(state.clockOffset, new Date(s.serverTimeMs).toISOString(),
        { requestAtMs: s.requestWallMs, receivedAtMs: s.responseWallMs, requestSequence: s.requestSequence });
    } else now = clock.trustedNow(row.reading.wallMs, row.reading.monotonicMs ?? null);
    // normalizeTimer projects through Core, which accepts only a complete duration set.
    state.durationsMs = { ...appState.DEFAULT_DURATIONS_MS, focus: 60000 };
    const actions = appState.create({ state, external: { host: {}, syncCore: sync, syncStorage }, use: {} });
    const anchorAt = new Date(row.trustedAnchorMs ?? 1000000).toISOString();
    const nativeTimer = actions.normalizeTimer({ id: "clock-probe", status: "running", phase: "focus",
      plannedDurationMs: 60000, elapsedAtAnchorMs: 0, anchorAt });
    const mapped = Date.parse(nativeTimer.anchorAt);
    return { state: { clockOffset: state.clockOffset, minimumWallMs: state.hlcWallMs, runtime: clock.runtime },
      trustedNowMs: now, physicalDeltaMs: mapped - Date.parse(anchorAt),
      physicalAnchorMs: row.trustedAnchorMs == null ? null : mapped };
  } catch (error) {
    if (!(error instanceof CoreRejection)) throw error;
    return { error: true };
  }
});
console.log(JSON.stringify(output));

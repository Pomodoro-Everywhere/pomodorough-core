// Runs the production policy with the production sync-storage adapter. The
// adapter builds the Core request itself; the native bridge answers it.
const fs = require("node:fs");
const syncStorage = require(process.argv[3]);
const { nativeCore, CoreRejection } = require(process.argv[4]);
process.env.POMODOROUGH_CORE_BRIDGE = process.argv[2];
syncStorage.setSharedCore(nativeCore([]));
const requests = JSON.parse(fs.readFileSync(0, "utf8"));
// The adapter stamps the selection with the current time; pin it to the
// fixture's reference time so the calendar day matches the Core request.
const SystemDate = Date;
function pinClock(iso) {
  const pinned = SystemDate.parse(iso);
  globalThis.Date = class extends SystemDate {
    constructor(...args) { super(...(args.length ? args : [pinned])); }
    static now() { return pinned; }
  };
}
const phases = requests.map((input) => {
  pinClock(input.referenceTime);
  const policy = new CompletionPlanPolicy({history: input.sentContext.rollbackHistory, deviceId: "probe"},
    {phaseConfig: () => ({focus: {}, short_break: {}, long_break: {}})}, syncStorage);
  try {
    return policy.selectedPhaseAfterCommandAcknowledgements(input.selection.phase,
      input.sentContext.commands, input.acknowledgements, input.sentContext.rollbackHistory);
  } catch (error) {
    if (!(error instanceof CoreRejection)) throw error;
    return "error:" + error.message;
  } finally {
    globalThis.Date = SystemDate;
  }
});
process.stdout.write(JSON.stringify(phases));

# Sync v2: Unified Append-Only Event Log & Compaction

Sync v2 replaces the 7-table, snapshot-reconciliation v1 sync pipeline with a
**single append-only event log** shared across:

- `pomodorough-core` (authoritative deterministic reducer, compactor, CRDT snapshot join)
- `server` (SQLite `sync_events` + `log_compaction` + `POST /api/v2/sync` + SSE `headSeq`)
- Iroh P2P rooms (identical event records + per-origin vector-clock delta exchange + CRDT snapshot join)
- All clients (Web PWA, Desktop, Android, Apple)

## 1. Event Envelope

Every domain mutation is one immutable event:

```json
{
  "id": "0195f1a2-7c00-7000-8000-000000000001",
  "deviceId": "dev-apple-01",
  "originSeq": 14,
  "atMs": 1766728800000,
  "action": { "type": "timer.start", "timerId": "t-1", "phase": "focus", "plannedDurationMs": 1500000 }
}
```

- `id`: globally unique client-generated ID (8..=128 ASCII chars). Idempotency key.
- `deviceId`: originating device ID (8..=128 ASCII chars).
- `originSeq`: strictly positive monotonic integer (`1..=MAX_SAFE_INTEGER`) per `deviceId`. Drives Iroh vector-clock delta sync and post-compaction duplicate detection.
- `atMs`: monotonic logical wall timestamp in UTC milliseconds (`1..=MAX_SAFE_INTEGER`), generated locally as `max(localWallNowMs, maxSeenAtMs + 1)`.
- Total deterministic order: `(atMs, deviceId, id)`.
- Server adds one monotonic cursor column on insert: `seq` (`1, 2, 3, ...`).

## 2. Action Union

All domain mutations live in one tagged enum (`action.type`):

| Domain | `action.type` | Fields |
| --- | --- | --- |
| Timer | `timer.start` | `timerId`, `phase`, `plannedDurationMs`, `taskId?`, `openEnded?`, `afterTimerId?` |
| Timer | `timer.pause` | `timerId`, `observedElapsedMs` |
| Timer | `timer.resume` | `timerId`, `observedElapsedMs` |
| Timer | `timer.finish` | `timerId` |
| Timer | `timer.cancel` | `timerId`, `observedElapsedMs` |
| Timer | `timer.clear` | `timerId` |
| Timer | `timer.retarget` | `timerId`, `taskId` (`string \| null`) |
| Task | `task.upsert` | `taskId`, `title` |
| Task | `task.startFocus` | `timerId`, `taskId`, `title`, `plannedDurationMs`, `openEnded?` |
| Task | `task.rename` | `taskId`, `newTaskId`, `title` |
| Task | `task.delete` | `taskId` |
| Task | `task.complete` | `taskId`, `done` |
| Task | `task.plan` | `taskId`, `day` (`YYYY-MM-DD \| null`), `rank`, `estimate` (`1..=12 \| null`) |
| Pref | `pref.duration` | `phase`, `durationMs` |
| Pref | `pref.autoStart` | `enabled` |
| Pref | `pref.selectedTask` | `taskId` (`string \| null`) |

Unknown `action.type` values are ignored cleanly (forward compatibility).

Outcomes describe the current projection. A late event can change which edit
applies, so retain acknowledged events until a checkpoint covers them.

Core 0.64.0 uses the event ID as the intent ID for `task.startFocus`.
Persist this one event before confirming the action. Each field retains the
newest change, so a later timer restart preserves the original task and
selection. A mixed outcome is `partial`. All readers must
understand this action before writers enable it.

The earliest explicit finish in event order closes the session. Later finishes
cannot extend it. An explicit finish wins over pause, resume or cancellation.
The last observation before the finish determines elapsed time. Snapshots
retain those observations so that a late finish can use the same anchor.

Set `includeFingerprint: true` on `eventLog.reduce.v1` to compare confirmed
projections. Compare only matching Core versions, epochs and complete frontiers.
The version-prefixed SHA-256 covers the projection at the latest event time,
excluding delivery outcomes. Keep pending events separate during comparison.
A log with an `originSeq` gap gets no fingerprint from `eventLog.reduce.v1`. When a
final page does carry one, a gap in the client's confirmed events means that an
event was lost locally. `applySyncResponse.v1` reports it as a mismatch, so the
client heals.

## 3. Server Delta Protocol (`POST /api/v2/sync`)

Request:

```json
{
  "deviceId": "dev-apple-01",
  "afterSeq": 41,
  "expectedLogEpoch": 1,
  "limit": 500,
  "push": [ ... ]
}
```

Response:

```json
{
  "serverTimeMs": 1766728900000,
  "logEpoch": 1,
  "reset": false,
  "headSeq": 45,
  "baseSeq": 0,
  "compactedSeq": 0,
  "hasMore": false,
  "snapshot": null,
  "acks": [ { "id": "...", "status": "accepted", "seq": 43 } ],
  "events": [ { "seq": 42, "id": "...", "deviceId": "...", "originSeq": 10, "atMs": ..., "action": ... } ]
}
```

- Normal delta sync returns only `events` with `seq > afterSeq` (`snapshot: null`).
- If `afterSeq < compactedSeq`, the server returns the snapshot, `baseSeq = compactedSeq` and tail events. A mismatched positive `expectedLogEpoch` rejects the push and returns replacement state. Keep rejected edits available for recovery.
- `compactedSeq` is the server's compaction cut. When a client has received every event up to it, `eventLog.engine.applySyncResponse.v1` folds the same prefix into the local snapshot. Pass the field through to Core unchanged. Without it, the client keeps its full log. Pending, rejected and unconfirmed events are never folded.
- Bootstrap `replace_remote` uses `POST /api/v2/sync/reset`, which increments `logEpoch`, clears `sync_events` and `log_compaction`, and inserts the replacement events atomically.

## 4. Log Shrinkage (Compaction) & Long-Offline Safety

Both the server and Iroh peers compact old events into an `EventLogSnapshot`:

- Every LWW register (`tasks` including tombstones, `renames`, `completions`, `plans`, `durations`, `autoStart`, `selectedTask`) retains its winning `VersionKey = (atMs, deviceId, id)`.
- Every timer session retains `startedVersion`, `lastVersion`, and terminal state.
- `vectorClock` tracks `{ deviceId -> maxCompactedOriginSeq }` so retried pre-compaction events are recognized as duplicates even after their rows are deleted.
- Compaction prefers `min(last_synced_seq)` across active devices (seen within 30 days) minus a retained tail, and enforces a hard cap (`maxUncompactedEvents`) so an abandoned offline device never blocks database shrinkage.
- When a long-offline device reconnects after compaction, its offline events replay cleanly on top of the compacted snapshot without clobbering newer edits or resurrecting deleted tasks.

## 5. Iroh P2P Sync

Iroh uses the exact same `Event` and `EventLogSnapshot` types:

- Peers exchange `{ deviceId, vectorClock, compactedClock }`.
- Core's `eventLog.planPeerDelta.v1` decides whether the remote peer needs the local compacted snapshot and computes the exact `(deviceId, afterOriginSeq)` delta ranges to send.
- When both peers have independently compacted, Core's `eventLog.mergeSnapshots.v1` performs a commutative, associative, idempotent CRDT join of their snapshots before applying the delta events. This applies while neither snapshot has sealed history. Section 7 describes the stricter rule for sealed snapshots.

## 6. Core Dispatch Operations

- `eventLog.reduce.v1`: `{ snapshot?, events, nowMs } -> ReducedState`
- `eventLog.compact.v1`: `{ snapshot?, events, compactedUpToSeq, nowMs } -> { snapshot, uncompactedEventIds }` advances each device's compacted `vectorClock` only across a contiguous prefix of known, dependency-resolved events. Keep every returned uncompacted event. Accepted dependent starts and their controls stay in `dependentEvents` inside the checkpoint. Reduction replays them against the parent so a late pause can invalidate an automatic break.
- New checkpoints use an 8 MiB minus 1 KiB output budget so two fit one 16 MiB peer merge request. Upgrade larger version-1 checkpoints by compacting with an empty event array first. Inputs already above the new budget keep the 12 MiB output allowance. If the pair exceeds the 16 MiB request limit or the join exceeds its output budget, keep both inputs and recover from the authoritative log before discarding either.
- Allocate a fresh `timerId` for every start. Controls address that ID alone. For imported histories that reused an ID, event order assigns each control to the preceding start. An offline finish cannot identify an older start across ID reuse.
  Compaction and merge read checkpoint versions 1 and 2 and write version 2.
  Upgrade all readers before publishing a new checkpoint. Older writers reject
  version 2, protecting elapsed-time observations from being silently discarded.
- `eventLog.mergeSnapshots.v1`: `{ left, right } -> { snapshot }`
- `eventLog.planPeerDelta.v1`: `{ localClock, localCompactedClock, remoteClock, remoteCompactedClock } -> { sendSnapshot, sendAfter, requestSnapshot }`
- `eventLog.projectSegments.v1`: `{ segments, expectedRefs?, snapshot? } -> { history, verifiedRefs }` verifies each immutable history segment against its SHA-256 reference and projects archived sessions into `HistoryItem` rows with current task renames resolved.

## 7. Bounded Snapshots & Immutable History Segments

Passing `sealHistoryBeforeMs` to `eventLog.compact.v1` moves closed terminal sessions (and closed parent/child dependent-break components) ending strictly before that cutoff out of `snapshot.sessions` and `snapshot.dependentEvents` into content-addressed UTC-month `emittedSegments` (chunked at 2,000 sessions per segment, `segmentId = "{YYYY-MM}:{sha256[..16]}"`).

- `snapshot.historySegments` stores only the small manifest references (`version: 3` when sealing is used; `version: 2` unchanged otherwise). `eventLog.reduce.v1` emits `historySegments` alongside recent `history` and uses a layout-scoped fingerprint prefix (`<coreVersion>-sealed-<historySealedBeforeMs>-<layout16>:<sha256>`, where `<layout16>` hashes the sorted `(segmentId, sha256)` manifest entries); callers must require the complete prefix (core version, cutoff, and layout) to match before comparing digests so incompatible archive layouts do not trigger false divergence checks while matching layouts verify strictly.
- When either input has sealed history, `eventLog.mergeSnapshots.v1` does not join session by session. A sealed session no longer carries the evidence that such a join needs. The snapshot whose `vectorClock` covers the other's clock wins whole. For equal clocks, the higher `historySealedBeforeMs` wins, then the greater segment IDs, then the greater serialized bytes. If neither clock covers the other, the call fails with `cannot merge sealed history with concurrent events`. The peers must exchange events, or reconcile from the authoritative log, before they merge again.
- When competing sealed rows describe one timer, `eventLog.projectSegments.v1` keeps the winning row with its own elapsed time. It does not combine observations from different rows.
- Late offline control events targeting an already-sealed timer are ignored with the reducer's standard reasons (`timer does not exist` for pause/resume, `timer is not active` for finish/cancel, `timer cannot be cleared` for clear, and `timer is not the active focus timer` for retarget).
- Late offline new sessions (`timer.start`) dated in an already-sealed month still apply into `snapshot.sessions` and seal into a new immutable addendum segment on the next compaction.
- Task renames continue to apply dynamically when projecting archived segments via `eventLog.projectSegments.v1`.

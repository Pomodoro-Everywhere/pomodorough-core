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

A session ends when its time stops, not when its finish is recorded. A finish
that arrives after the plan ran out keeps its own time only as the last intent.
A paused session, or one with an inferred elapsed time, ends at the finish.

A finish or cancel ends only its own session. It never supersedes another timer
and never makes its session the current one. Starts, pauses and resumes do.

`eventLog.engine.recordAction.v1` dates a break with `afterTimerId` one
millisecond after the end of its focus when the focus ran its whole plan before
the finish was recorded.
That event can be older than `maxAtMs`, which never goes back. Other actions
keep the recorded time. Clients must record through this operation to get it.
If another device paused that focus and the recorder did not know it yet, the
focus ends at the finish instead. Every device then ignores the dated break.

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
- Task completions, day plans and renames stay under the task ID that they were recorded for. A projection moves each completion, plan, session and the selected task along the renames that are newer than it. The result is therefore the same in every order of arrival. A task that is created again under an old name keeps its own edits and sessions. An edit of a task that is gone, because the device did not know the rename yet, follows the newest rename.
  - Two devices can rename one task to different titles before they see each other. Both titles stay as tasks. What was recorded before the first rename goes to the first title, and what was recorded between the two renames goes to the second. The "Displaced names" section of `TASK_RENAME.md` does not apply to the event log.
  - `earlier` holds the older edits of one task ID, newest first, and is absent when there are none. A snapshot keeps every rename. For completions and plans, it keeps the three newest edits and the newest edit before each known rename.
  - A rename can arrive after three or more newer edits of the same task ID were compacted. It then finds no older edit to move.
- Every timer session retains `startedVersion`, `lastVersion`, and terminal state.
- `vectorClock` tracks `{ deviceId -> maxCompactedOriginSeq }` so retried pre-compaction events are recognized as duplicates even after their rows are deleted.
- Compaction prefers `min(last_synced_seq)` across active devices (seen within 30 days) minus a retained tail, and enforces a hard cap (`maxUncompactedEvents`) so an abandoned offline device never blocks database shrinkage.
- When a long-offline device reconnects after compaction, its offline events replay cleanly on top of the compacted snapshot without clobbering newer edits or resurrecting deleted tasks.

## 5. Iroh P2P Sync

Iroh uses the exact same `Event` and `EventLogSnapshot` types:

- Peers exchange `{ deviceId, vectorClock, compactedClock }`.
- Core's `eventLog.planPeerDelta.v1` decides whether the remote peer needs the local compacted snapshot and computes the exact `(deviceId, afterOriginSeq)` delta ranges to send.
- When both peers have independently compacted, Core's `eventLog.mergeSnapshots.v1` performs a commutative, associative, idempotent CRDT join of their snapshots before applying the delta events. The full join needs every session, so a caller supplies `segments` when either snapshot has sealed history. Section 7 describes the stricter rule that applies without them.

## 6. Core Dispatch Operations

- `eventLog.reduce.v1`: `{ snapshot?, segments?, events, nowMs } -> ReducedState` (with `historyRequiredSegmentIds?`, see section 7)
- `eventLog.compact.v1`: `{ snapshot?, segments?, events, compactedUpToSeq, nowMs, sealHistoryBeforeMs? } -> { snapshot, uncompactedEventIds?, emittedSegments?, historyRequiredSegmentIds? }` advances each device's compacted `vectorClock` only across a contiguous prefix of known, dependency-resolved events. Keep every returned uncompacted event. Accepted dependent starts and their controls stay in `dependentEvents` inside the checkpoint. Reduction replays them against the parent so a late pause can invalidate an automatic break.
- New checkpoints use an 8 MiB minus 1 KiB output budget so two fit one 16 MiB peer merge request. Upgrade larger version-1 checkpoints by compacting with an empty event array first. Inputs already above the new budget keep the 12 MiB output allowance. If the pair exceeds the 16 MiB request limit or the join exceeds its output budget, keep both inputs and recover from the authoritative log before discarding either.
- Allocate a fresh `timerId` for every start. Controls address that ID alone. For imported histories that reused an ID, event order assigns each control to the preceding start. An offline finish cannot identify an older start across ID reuse.
  Compaction and merge read checkpoint versions 1 and 2 and write version 2.
  Upgrade all readers before publishing a new checkpoint. Older writers reject
  version 2, protecting elapsed-time observations from being silently discarded.
- `eventLog.mergeSnapshots.v1`: `{ left, right, segments? } -> { snapshot, emittedSegments? }`
- `eventLog.planPeerDelta.v1`: `{ localClock, localCompactedClock, remoteClock, remoteCompactedClock } -> { sendSnapshot, sendAfter, requestSnapshot }`
- `eventLog.projectSegments.v1`: `{ segments, expectedRefs?, snapshot?, events?, historySegments? } -> { history, verifiedRefs }` checks each history segment against `expectedRefs` and the snapshot's references when they are given, and projects archived sessions into `HistoryItem` rows with current task renames resolved.
- `eventLog.seedSnapshot.v1`: `{ state } -> { snapshot }` builds a checkpoint that reduces to `state`, a projection from any sync version. A client uses it to start an event log for a room from the records it already shows, both when it creates a room and when it moves an older room to the log.
  - Peers seed independently from their own copies and then exchange snapshots through `eventLog.mergeSnapshots.v1`. Each seed has its own `room-seed-…` clock entry, so `eventLog.planPeerDelta.v1` makes peers with different copies send them. The joined copies show the same state in any order.
  - Later events win over a seed. Between two seeds, the later start, end, task completion or day plan wins. Tasks, durations, automatic breaks and the selected task carry no edit time in the projection, so the join keeps both task lists and otherwise picks one value the same way on every peer. A task deleted on one peer before the move can return from another.
  - A projection does not say which device started an ended timer. Seeded history shows `!seed:start` there, except for the current timer.
  - The projection's current timer stays current, and its last change keeps its time. A timer that ended after that change is marked with `backgroundEnds`: its end does not take over, and does not hide what a peer did to the current timer later. Peers can mark different ends, so a join keeps them all. A new change to the marked timer lifts the mark.
  - A `superseded` current timer counts as no current timer. It stays in the history.
  - `compactedAtMs` is the time of the latest change in the state. Date later edits after it.
  - Task completions and day plans follow the rules of the shared task lists. A mark or plan from before those lists were shared can have `updatedAtMs: 0`.
  - A state with `historySegments` is refused, because its projection is incomplete.

## 7. Bounded Snapshots & Immutable History Segments

Passing `sealHistoryBeforeMs` to `eventLog.compact.v1` moves closed sessions that ended before that cutoff out of the snapshot. They go to content-addressed UTC-month `emittedSegments`, with at most 2,000 sessions per segment and `segmentId = "{YYYY-MM}:{sha256[..16]}"`. Sealing is invisible: a sealed log gives the same history and timer as an unsealed one.

**What a snapshot keeps**

- `historySegments` holds one small reference per segment. `archivedTimerKeys` holds sorted 8-digit hashes of the timers in each segment, and `timerKeysSha256` in the reference binds that list. `historySealedBeforeMs` holds the cutoff, which never moves backwards and must be later than every sealed session's end. Core refuses a snapshot that breaks either rule, with or without `segments`. A sealed snapshot has `version: 3`. Other snapshots keep `version: 2` and their exact bytes.
- A segment holds its history rows and the evidence needed to restore every sealed session: the session states, dependent events and recovered children. A row also carries `taskVersion`, the event that gave the session its task, when the stored session states do not show it. Later renames move only tasks that were assigned before them.
- A session stays in the snapshot while it is current, while a held event names it, or while it overlaps a session that stays. A parent and its dependent breaks are sealed together. A held start also lowers the cutoff to its own time.

**Late events**

- An event can reach sealed history when it starts a timer before the cutoff, or when it names a sealed timer. Without `segments`, `eventLog.reduce.v1` reports it with the reason `requires archived history`, lists it in `historyRequiredEventIds` and omits the fingerprint. `eventLog.compact.v1` leaves it uncompacted. Neither operation advances its device clock. A sealed checkpoint also keeps `compactedUpToSeq` below the `seq` of every event that it leaves uncompacted. The first sealing can therefore lower it.
- Both operations then return `historyRequiredSegmentIds`. To resolve the event, call again with `segments` set to exactly those segments, and repeat until the field is absent. Each answer names every segment to supply, including the ones already supplied, and is larger than the last, so the loop ends. Core restores these sessions, applies the event as in an unsealed log and, when it compacts, seals the result again. Unchanged segments keep their IDs. Only new segments are in `emittedSegments`. After a successful write, segments that the new snapshot does not reference can be deleted.
- The required segments are always the newest ones: an event for last month needs last month, not every year. Restoring them gives the checkpoint that an earlier cutoff would have made. Supplying more segments, or all of them, is also correct. Supplied segments that need others are ignored, and `historyRequiredSegmentIds` names them all. An extra, duplicate or changed segment is an error.
- After a partial restore, `historySegments` in the reduced state lists only the segments that are still sealed. Project those with `eventLog.projectSegments.v1`, in as many calls as their size needs, and add the rows of `history`. Pass the whole `historySegments` list from the reduced state to each call: a late event can bring a task back, and that decides the task of the rows that stay sealed.
- If the required segments do not fit in one request, keep the last valid result. The event stays uncompacted.
- A timer that is both sealed and retained is an error.
- A timer hash can match an unrelated timer. The event then waits for segments that it did not need. The result is still correct.
- An event that an unsealed log cannot compact, such as a retarget of a finished timer, stays uncompacted here too. The timer it names returns to the snapshot.

**Merging**

- With `segments`, `eventLog.mergeSnapshots.v1` restores both sides, performs the normal join and seals the result at the later cutoff. Supply every segment that either side references.
- Without `segments`, it cannot join sealed sessions. The snapshot whose `vectorClock` covers the other's clock wins whole. Only the greater `compactedAtMs` and `seq` of shared dependent events carry over from the other side, and `compactedUpToSeq` as described below. For equal clocks, the higher `historySealedBeforeMs` wins, then the greater segment IDs, then the greater serialized bytes. If neither clock covers the other, the call fails with `cannot merge sealed history with concurrent events`.
- A sealed result reports the greatest `compactedUpToSeq` of the sealed sides only. An unsealed snapshot can report a `seq` past an event that it holds back, and the join cannot see that event. The value can therefore be lower than an unsealed side's value, and it can depend on the order in which three or more snapshots are joined. It is always safe to acknowledge.

**Reading history**

- `eventLog.projectSegments.v1` applies current task renames to sealed rows. The renames and the live tasks decide the task of a row, so project the rows again when `renames` or `tasks` in the snapshot change. Pass the same `snapshot` and `events` as to `eventLog.reduce.v1`; without `events`, a rename that is not compacted yet changes only the recent rows. It reports only the segments that it receives, so pass every referenced segment or `expectedRefs` to get the full history. It rejects a timer that two segments archive, or that a segment archives and the snapshot retains, because two copies would need a guess between them.
- The fingerprint of a sealed snapshot has the prefix `<coreVersion>-sealed-<historySealedBeforeMs>-<layout16>:`, where `<layout16>` hashes the sorted `(segmentId, sha256)` entries. Compare digests only when the complete prefix matches.

**Limits**

- The segments that an event needs must fit in one 16 MiB request. An event for the oldest month needs all of them. `eventLog.mergeSnapshots.v1` always needs every segment that either side references.
- `eventLog.engine.*` operations do not accept `segments`. A caller must store segments and handle `historyRequiredEventIds` before it enables sealing. No caller passes `sealHistoryBeforeMs` yet.
- Each compaction that seals new sessions adds a segment. Small segments of one month are not combined.

# Pomodorough Core

[Core 0.46.0 release scope and evidence](RELEASE_0_46.md) covers legacy dependency
migration, zero-clock preference migration, natural completion, durable selection
and original Finish evidence, and pagehide lease release.

Shared deterministic domain models and synchronization reducers for all Pomodorough clients and the authoritative server.

## Boundary

The core owns pure, deterministic behavior:

- canonical timer reduction and terminal history;
- HLC/device/operation ordering;
- task, duration, auto-start, and selected-task projections;
- omission versus explicit-null selected-task decoding;
- optimistic replay, acknowledgement reconciliation, and bootstrap reduction;
- canonical/source versus display projection.

Persistence, authentication, HTTP/SSE, Iroh transport lifecycle, alarms, notifications, and UI stay platform-native behind adapters.

## Compatibility strategy

The stable binding boundary uses UTF-8 JSON so every language observes exactly the same omission/null and integer semantics. Rust owns the typed decoder and reducer. Native bindings are thin transport adapters and must not duplicate domain decisions.

Current host adapters:

- Swift through WasmKit;
- Kotlin through Chicory;
- Python through wasmtime;
- browsers through the native WebAssembly API;
- Go through wazero.

Every consumer runs the same WebAssembly artifact. The server route remains pure Go and does not require CGO.

### Canonical artifact provenance

Rust/LLVM can emit byte-different `wasm32-unknown-unknown` code sections from different host toolchain builds even when the source commit, Rust version, target, and behavior are identical. Therefore cross-host local rebuilds are semantic checks, not byte-provenance evidence.

The `ubuntu-24.04` Core CI job is the canonical producer. It uses pinned Rust `1.97.1`, removes non-semantic custom sections, validates the ABI, and uploads `pomodorough-core-wasm-${GITHUB_SHA}`. A release publishes those exact CI-produced bytes as `pomodorough_core.wasm`. Consumers pin the full Core commit and release digest, then verify their embedded bytes against that release artifact. They must not substitute bytes from a macOS or Windows rebuild.

## Development

The [immutable reconciliation contract](IMMUTABLE_RECONCILIATION.md) defines retarget retries, delivery proof, v2 projection queues, and client migration requirements.

The opt-in [terminal-aware reconciliation contract](TERMINAL_RECONCILIATION.md)
defines `reconcile.rebase.v3`, raw canonical evidence, safe terminal projection,
and completion-state composition. Reconciliation v1 and v2 retain strict overlap
rejection. Since 0.56.0, `projection.apply.v2` and `timer.reduce.v1` accept an
overlap only as a validated terminal pair ([workspace terminal contract](WORKSPACE_TERMINAL.md)).

The [dial definition](DIAL.md) holds the dial geometry and brand colours that every
client draws, and the script that writes them for each platform.

The [open-ended focus contract](OPEN_ENDED_FOCUS.md) defines `openEnded` starts
that count past their plan, the recorded session start, one-off start lengths,
and `timer.breakLength.v1`.

The [typed start contract](START_TEXT.md) defines `start.parse.v1`, which reads
lines such as `50 taxes`, `flow taxes` and `break 10` for every client.

The [landscape contract](LANDSCAPE.md) defines `history.landscape.v1`, which turns
finished sessions into the mountains every client draws.

[`fixtures/today-v1.json`](fixtures/today-v1.json) holds raw inputs and exact answers
for open-ended focus, break length, typed start, the day plan and the landscape.
Clients and the server can decode it to prove they read those answers correctly.

The [task rename contract](TASK_RENAME.md) defines the `rename` task operation
and `task.carryHistory.v1`, which move finished history to a renamed task.

The [task list order](TASK_LIST_ORDER.md) defines the natural, case-insensitive
title order of every task list Core builds, and names the lists that Core
passes through in the order it received them.

The [safe workspace projection contract](WORKSPACE_PROJECTION.md) defines
`workspace.project.v1`, which selects safe queues inside Core for later mutations
and restart. Its [adapter migration guide](WORKSPACE_PROJECTION_MIGRATION.md)
specifies separate canonical persistence and shared fixture verification.

The [PWA persisted display context](PWA_DISPLAY_CONTEXT.md) defines the opt-in
CORE-PWA04 schema, shared bootstrap validation, display and delivery separation,
and V3 context trimming.

The [PWA raw ownership plan](OWNERSHIP_PLAN.md) defines
`workspace.ownershipPlan.v1`, missing-owner installation, lease renewal, owner
removal, and [pagehide lease release](PWA_LEASE_RELEASE.md) at the guarded storage
transaction boundary.

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

The convergence corpus is copied byte-for-byte from the currently released clients/server during bootstrap. This repository becomes its canonical home once every consumer verifies the core artifact and pinned fixture revision in CI.

### Task completion

`task.completions.v1` accepts active `taskIds`, previously reduced `completions`,
up to 256 pending `changes` (one per task), and server `nowMs`. Each edit contains
a task UUID, `done`, a stable UUIDv4 `editId` and integer `updatedAtMs`.
Local completion migration uses timestamp zero only for completed tasks.
An explicit reopen is retained even when the task has no prior completion.
The greatest (timestamp, lowercase edit UUID) wins per active task. Output is
an array ordered by task UUID. Future edits beyond five minutes fail the batch.

### Day plan

`task.plans.v1` merges which day each task is planned for, its place in that day and
its estimate, by the same rules as task completions. `task.planDay.v1` applies one user
action and returns the lists every client shows. See [`DAY_PLAN.md`](DAY_PLAN.md).

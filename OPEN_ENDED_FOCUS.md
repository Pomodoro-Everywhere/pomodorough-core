# Open-ended focus, session start and break length

Two user needs drive this contract. A person in flow does not want the timer to
stop them at zero, and a history view needs to know when a session began.

## Open-ended focus

A `start` command may carry `"openEnded": true`. Only a focus start may; any
other command or phase with the field fails with `invalid timer command`. Core
writes the field only when it is true, so ordinary records keep their bytes.

The flag moves from the command to the canonical timer, the history row and the
wire session. It changes one number, the elapsed limit of the session:

| Session | Elapsed limit |
| --- | --- |
| Ordinary | The planned duration. |
| Open-ended focus | 14,400,000 ms (4 hours), the longest plan. |

`elapsed_limit_ms` in `src/timer.rs` is the only place that decides it. Every
clamp and every automatic completion uses that limit:

- The timer keeps running after its plan. It completes by itself only at the
  limit, with `elapsedMs` 14,400,000.
- Finish records the time measured to its `occurredAt`, which can be above the
  plan. Pause, Resume and Cancel store an observed elapsed up to the limit.
- A history row or canonical timer may record more than its plan only when it
  has `"openEnded": true`. Without the flag the old bound applies.

The plan stays the goal of the session. The read model and `timerObservation`
keep `deadlineAt` at the planned end, `remainingMs` at 0 after it, and
`progress` at 1. `elapsedMs` goes on. The start alarm rings once, at the planned
end. A Resume after the plan returns `cancelAlarm`, because that alarm already
rang.

A client must not send its automatic Finish at the planned end of an open-ended
focus. Core would accept that Finish as the wish of the user and end the session.

Older Core versions ignore the unknown field and complete the focus at its plan.
Replicas that share a workspace therefore need the same Core version. The Iroh
operation format rejects unknown fields, so its protocol version must change
before a client sends an open-ended start to a peer.

## One-off start options

The `start` and `restart` intents of `workspace.intent.v1` accept two optional
fields:

| Field | Meaning |
| --- | --- |
| `plannedDurationMs` | The length of this session only, 60,000 through 14,400,000 ms. The phase setting does not change. |
| `openEnded` | Starts an open-ended focus. |

A length outside the range fails with `invalid start length`. An explicit null is
not "use the setting" and fails. `openEnded` with a break phase selected fails
with `only a focus can be open-ended`. Core checks both fields before it looks at
the timer, so they fail also where the intent would change nothing: a `start`
while a session is under way, or a `restart` outside the Desktop profiles.

Whether open-ended focus is on is a preference of the device. The client passes
it with each start. Core has no synced setting for it.

## Session start

A canonical timer and a history row carry `startedAt`, the RFC 3339 instant of
the start command. The time from start to end that `elapsedMs` does not cover is
the pause total:

```text
pausedMs = (endedAt - startedAt) - elapsedMs
```

Records written before the field do not have it. Core does not invent a value:
those timers and rows stay without `startedAt`. A wire session always had a
`startedAt`, and for such records it repeats the anchor or the end. It now says
so with `"startEstimated": true`. A server that stores sessions must keep that
flag, and a client must not draw an estimated start as a real one.

Core checks that `startedAt` parses. It does not check that the start is before
the end, because another device with another clock can write the end.

## Break length

After an open-ended focus the break grows with the work:

```text
break = due break * elapsed / planned
```

The result is rounded to a whole minute. It is never shorter than the due break
and never longer than the longer of the two break settings. A 50-minute focus on
a 25-minute plan turns a 5-minute break into 10 minutes. An early Finish does not
shorten the break.

The newest completed focus or break decides. After a break ran, the focus before
it no longer counts. Cancelled and superseded focus sessions do not count. A
completed focus that so far only the canonical timer records counts like a row.

Core applies this to breaks that it generates, to a manual break start without
`plannedDurationMs`, and to the length that the read model shows for the next
break. A client that builds its own start commands asks `timer.breakLength.v1`:

```json
{
  "breakPhase": "short_break",
  "durationsMs": {"focus": 1500000, "short_break": 300000, "long_break": 900000},
  "history": []
}
```

`history` holds the projected history rows. The result is
`{"schemaVersion": 1, "durationMs": 300000}`. Missing, unknown, duplicate or
mistyped fields fail, a duration map outside the settings contract fails with
`invalid durationsMs`, and an invalid row fails with `invalid timer history`.

## Compatibility

No existing input changes its meaning. `fixtures/pwa-selection-preservation-v8.json`
pins the prior corpus. Of its 2151 earlier cases, 122 success results changed,
only by gaining `startedAt` on sessions whose start is in the input. No error
result changed.

`tests/open_ended_focus.rs`, `tests/break_length.rs` and `tests/start_options.rs`
cover the rules above, and `tests/completion_generated_break.rs` covers the
generated break.

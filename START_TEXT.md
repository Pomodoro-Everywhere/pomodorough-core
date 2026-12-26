# Typed start

`start.parse.v1` says what one typed line asks for. Desktop, web, the CLI, Siri and
Android shortcuts all send their text here, so `50 taxes` means the same everywhere.
The operation only reads. The client shows the answer while the user types and carries
it out on Enter.

## Request

```json
{
  "text": "50 taxes",
  "tasks": [{"id": "…", "title": "Taxes", "done": false}],
  "selectedTaskId": null,
  "nextBreakPhase": "short_break",
  "timerStatus": "idle"
}
```

`tasks` holds all tasks of the account, finished ones too. `selectedTaskId` is the task
of the dial, or null. An ID that is not in `tasks` counts as null. `nextBreakPhase` is
the break the client would start now. `timerStatus` is the status of the canonical
timer, or `idle` without one.

## Answer

```json
{
  "schemaVersion": 1,
  "action": "startFocus",
  "reason": null,
  "phase": "focus",
  "plannedDurationMs": 3000000,
  "openEnded": false,
  "task": {"taskId": "…", "title": "Taxes", "isNew": false},
  "position": null,
  "matches": ["…"]
}
```

| `action` | The client |
| --- | --- |
| `startFocus` | Starts a focus. `task` null means no task. |
| `startBreak` | Starts `phase`. |
| `plan` | Puts `task` into today at `position`, `first` or `last`. Starts nothing. |
| `pause`, `resume`, `finish`, `cancel` | Does that to the running timer. |
| `skip` | Moves on to the next phase. |
| `none` | Does nothing. `reason` says why. |

`plannedDurationMs` null means the usual length: the duration setting for a focus,
`timer.breakLength.v1` for a break. `openEnded` is true only when the text says `flow`;
a client whose user turned flow on for every focus adds that itself.

A task with `isNew` true has to be created first. When a known task is finished, the
client reopens it before it starts or plans it.

`matches` lists at most eight open tasks to offer below the field: titles that start
with the typed title, then titles with a later word that does.

`reason` is `empty`, `missingTitle` (a `+` alone), `invalidTitle` (longer than 512 bytes),
`timerActive` or `noActiveTimer`. These are answers, not errors. Errors are for malformed
requests, such as two tasks with one ID.

## Text

Letter case and repeated spaces do not matter. Invisible characters around a word, which
pasted text often has, are ignored.

| Text | Meaning |
| --- | --- |
| `taxes` | Focus on Taxes |
| `50 taxes`, `50m taxes`, `50 min taxes` | The same for 50 minutes |
| `2h taxes`, `1h30 taxes`, `1 h 30 min taxes` | Hours, with or without minutes |
| `50`, `flow` | The selected task |
| `flow taxes`, `flow 50 taxes`, `50 flow taxes` | Open-ended focus |
| `break`, `long break`, `break 10`, `10 min break` | A break |
| `+ milk` | Add to today |
| `pause`, `resume`, `finish`, `stop`, `cancel`, `skip` | Control the timer |
| `"50 cent"` | Quotes hold a title, never a command |

Lengths are whole minutes from 1 to 240. Any other number is part of the title, so
`1984 novel` and `1.5h taxes` name tasks.

Core reads the text in this order:

1. `+`, then the control words, then the break forms. Break forms take the whole line:
   `break the ice` is a task.
2. The title of an existing task. Once a task named `50 cent` exists, it needs no quotes.
3. A length and `flow` in either order. The rest is the title.

An existing task wins over a new one. The title may match in full, or a single open task
may start with the typed text. Quoted text and text after `+` match only in full, so
`+ tax` adds a task named "tax" next to "Taxes". A title that is itself in quotes is
matched before the quotes are taken off.

## While a timer runs

A typed focus never interrupts a running or paused session. With a task, the answer is
`plan` at `first`, so the task is next. A length alone or a break gives `timerActive`.

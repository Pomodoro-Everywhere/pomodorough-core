# The day plan

A task can be planned for a day. Its plan says which day, its place in that day
and how many focus sessions it should take. Every device of an account shows the
same day because the plan is shared and Core decides the order.

```json
{
  "taskId": "0b9f7f65-dd10-8000-8000-000000000001",
  "day": "2026-12-23",
  "rank": 1048576,
  "estimate": 3,
  "editId": "5c1f7f65-dd10-4000-8000-000000000001",
  "updatedAtMs": 1766476800000
}
```

- `day` is the user's calendar date, or null when the task is not planned.
- `rank` is a safe integer. Lower comes first. It is zero without a day.
- `estimate` is 1 to 12 focus sessions, or null.
- The plan with the greatest `(updatedAtMs, editId)` wins for each task. A
  cleared plan stays stored, so a delayed offline edit cannot bring it back.
- `updatedAtMs` is zero only for a plan that a device kept for itself before
  plans were shared. Such a plan needs a day or an estimate.

A task derives its ID from its title. A renamed task has a new ID and needs its
plan carried over, which the `rename` action below does.

## `task.plans.v1`

Merges edits, with the rules of `task.completions.v1`. The server runs it for
every upload.

Input: `{taskIds, plans, changes, nowMs}`. `taskIds` are the account's active
tasks, `plans` the stored winners and `changes` up to 256 edits, one per task.
Output: the winning plan of every active task, ordered by task ID. Plans of
other tasks are dropped. An edit more than five minutes ahead of `nowMs`, an
edit ID reused for different content or a second change for one task fails the
whole batch.

The five minutes count from the clock of the server that merges, and only there.
A device whose clock is slow can store plans from the server that look far ahead
to it, and its next edit is later still. `task.planDay.v1` accepts that, because
refusing it would lock the user of a slow clock out of the plan.

## `task.planDay.v1`

Applies one user action on the device and returns the lists to show. With
`change: null` it only returns the lists.

```json
{
  "today": "2026-12-23",
  "tasks": [{ "id": "...", "done": false }],
  "plans": [],
  "change": {
    "changeId": "a version 4 UUID",
    "nowMs": 1766476800000,
    "action": {
      "type": "plan",
      "taskId": "...",
      "position": "before",
      "anchorTaskId": "..."
    }
  }
}
```

| Action | Fields | Effect |
| --- | --- | --- |
| `plan` | `taskId`, `position`, `anchorTaskId` | Plans the task for today at `first`, `last`, `before` or `after`. The last two need an anchor in today's list; the first two take null. |
| `unplan` | `taskId` | Clears the day and keeps the estimate. |
| `estimate` | `taskId`, `estimate` | Sets or clears the estimate. |
| `rename` | `taskId`, `newTaskId` | Moves the plan to the task's new ID and clears the old one. A task that has a day or an estimate keeps its own. |
| `adopt` | `planned`, `estimates` | Takes over the plan a device kept for itself. Any shared plan wins over it. |

`tasks` is the account's task list after the action's own task operations: a new
or renamed task is in it. An action on a task that is not listed is an error, and
so is a list that names a task twice.

Output:

- `today`: `{taskId, estimate, carried}` for each open task planned for today or
  an earlier day, in order. `carried` tasks come first. Show them without blame.
- `later`: `{taskId, estimate, day}` for every other open task, in the order of
  `tasks`. `day` is set when another device planned the task for a later day.
- `plans`: all plans after the change. The device stores them.
- `edits`: the plans this change made. The device queues them for the server.

An action that changes nothing returns no edits. One action can edit several
tasks: a task placed above carried tasks moves those below it to today, and
today is renumbered when two ranks leave no room between them. Edit IDs derive
from `changeId` and the task ID, so a retry of the same change repeats them.

A client stores `plans` and queues `edits` in one transaction, together with the
task operations of the action. Otherwise a crash between them leaves a plan that
no other device ever sees.

A rename gives two edits, one for each ID. The one for the old ID matters when
that task still exists or comes back under its old name. `task.plans.v1` ignores
edits of tasks the account does not have, so a client drops a queued edit once
neither its own list nor the server's has the task. Another device that planned
the old name while it was offline loses that plan, as it loses other changes to a
renamed task.

An edit is always later than the plan it replaces, also when the clock is
behind: `updatedAtMs` is `nowMs` or one more than the replaced plan's.

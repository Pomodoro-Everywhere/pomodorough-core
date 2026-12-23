# The landscape

`history.landscape.v1` turns finished sessions into mountains. Longer focus is a
higher mountain, a break is a valley, and a day without focus is flat land. Every
client draws the points it returns, so the same day looks the same everywhere.

## Input

```json
{
  "spans": [
    { "start": "2026-12-22T19:00:00Z", "end": "2026-12-23T19:00:00Z" }
  ],
  "history": []
}
```

- `spans` are the local days, weeks or months to draw, in order and without
  overlap. The platform builds them because Core knows no time zone. There are 1
  to 62 spans, each 22 hours to 31 days and 2 hours long, which leaves room for
  a clock change.
- `history` are the timer history rows of the projection. Rows outside the spans
  are ignored, so the whole history is fine.

One span of 22 to 26 hours is a day and shows its sessions. Anything else shows
one mountain for each span. Good choices:

| View | Spans |
| --- | --- |
| Day | 1 day |
| Week | 7 days |
| Month | the days of the month |
| Quarter | 13 weeks |
| Year | 12 months |

## Output

```json
{
  "schemaVersion": 1,
  "window": { "start": "2026-12-23T04:00:00Z", "end": "2026-12-23T12:00:00Z" },
  "near": [[0, 500], [2500, 4153]],
  "far": [[0, 1100], [2500, 3200]],
  "peaks": []
}
```

`near` and `far` are two ridges. Each is a list of `[x, y]` points in ascending
`x` from 0 to 10,000. Zero `y` is the bottom of the picture and 10,000 the top.
Scale the points to the view, join them with straight lines and fill down to the
bottom. Draw `far` first, in the paler colour. It only gives depth.

`window` is the time from `x` 0 to `x` 10,000. A day shows whole hours around its
sessions, at least eight. An empty day shows all its hours. Hour marks and a line
for the present time follow from it.

`peaks` are the mountains in the order of time. `x` and `y` are the summit on the
near ridge, for a tap target or a marker. A day has one peak for each session:

- `historyId`, `startedAt`, `endedAt` and `elapsedMs`. `startedAt` is null when
  the row does not say when the session started. The mountain then stands where
  the elapsed time puts it.

Other pictures have one peak for each span with focus:

- `span`, the index into `spans`; `sessions`, the number of sessions;
  `elapsedMs`, their sum; and `longestHistoryId`.

## Rules

- Only completed focus makes a mountain, as only completed focus counts in the
  totals. A break makes a valley when it ran at all.
- A session belongs to the span in which it ended, also when it started before.
- Forty minutes of focus are half as high as the picture in a day. In the other
  pictures it is three hours for the average day of a span. No amount of focus
  reaches the top, so a very long session does not flatten the rest.
- All numbers are integers. The same input gives the same points on every
  platform.

The picture has no goal, streak or mark for a day off. The list of sessions
stays next to it as the version for screen readers.

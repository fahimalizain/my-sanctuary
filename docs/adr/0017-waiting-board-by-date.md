# ADR 0017: A dated Waiting column on the Board

Status: Accepted
Date: 2026-12-31

> Extends ADR 0014's date groups to the Board's Waiting column. ADR 0013
> remains the source of truth for the status/date split. Amends ADR 0011
> § Board (a plain hand-off no longer shows at the top of the column) and
> ADR 0014 ("only Planned gains date groups").

## Context

A `WAITING` task's agenda date says when the user means to look at it again:
"the agent finishes tonight, I'll review Thursday" (ADR 0011). Home groups
Waiting rows by day. The Board shows one flat list in `tasks.sort_order`, so
it hides that date, cannot change it, and does not show which hand-offs are
left over from past days.

## Decision

### Read model

`GET /api/board/planned` returns rows for living `PLANNED` **and** `WAITING`
tasks. The row shape, ordering, and `undated` rule are unchanged (ADR 0014).

- The path keeps its name so an installed PWA running an older bundle still
  works. Older bundles ignore the extra rows, because they group by task
  status.
- One read serves both columns because the agenda rank is per day across
  statuses (ADR 0013 § Two rank spaces): a move in one column can shift a row
  in the other. A task that changes between the two statuses keeps its row.
- Rows carry no status. The tasks read owns status; the client picks each
  column's rows by the task's current status.

### Rendering

- Dated groups ascending by `local_date`, cards by `agenda_sort_order`, as in
  Planned. Past groups come first, so a stale hand-off stays visible.
- There is **no Undated group**: the server dates an undated `WAITING` task
  today and rejects `unschedule` for it.
- The **Today** group is always rendered, even when empty or filtered empty.
- A `WAITING` task whose row is missing from the read uses the date on its own
  `agenda` field. If that is missing or undated too, it shows in Today, where
  the server's fill will place it. Such a card has no known day rank, so it
  sorts after the ranked cards of its group.
- If the read is unavailable, the column falls back to the flat list, as in
  Planned.

### DnD matrix

| From                    | Drop target                              | Write                                                               |
| ----------------------- | ---------------------------------------- | ------------------------------------------------------------------- |
| Waiting group           | card in the same group                   | `POST /api/agenda/items/:id/move { sort_order }`                    |
| Waiting group           | today/future group                       | `POST /api/agenda/items/:id/reschedule { date, sort_order? }`       |
| Waiting group           | another past group                       | refused, as in Planned                                              |
| Waiting group           | column body                              | none                                                                |
| Waiting, no row item id | any today/future group, its own included | `POST /api/tasks/:id/move { status: 'WAITING', date, sort_order? }` |
| another column          | today/future group                       | `POST /api/tasks/:id/move { status: 'WAITING', date, sort_order? }` |
| another column          | past group, or the column body           | `POST /api/tasks/:id/move { status: 'WAITING' }`                    |
| Waiting group           | Planned group or column body             | ADR 0014 § DnD matrix, unchanged                                    |
| Waiting group           | any other column                         | `POST /api/tasks/:id/move { status, sort_order }`; no date write    |

- The past-group row differs from Planned on purpose. Hand-off is the
  column's most common drop and past groups sit at the top, so refusing it
  there would block the usual loop. The task is handed off without a date:
  a dated task keeps its date and an undated one is dated today (ADR 0013).
- A drop that names no day shows no dashed placeholder, because it does not
  write a position (ADR 0014 § Rendering).
- A card shown in Today only because its row is missing or undated is not on
  that day yet. Dropping it inside Today is a date write, not a reorder.
- Header/body drops append after the group's own cards: the day rank is the
  highest rank among **that column's** cards on the day, plus one.

### Task modal

Rescheduling a `WAITING` task, or creating one with a date, paints the shared
read optimistically, as for `PLANNED`.

## Consequences

- The Board and Home agree on which day a Waiting task belongs to and on the
  order within the day.
- The date is not always a chosen review date. A hand-off keeps the date the
  task already had, so a past group means "not looked at since", not
  "overdue".
- A plain hand-off no longer lands at the top of the column. It lands in its
  day at its existing day rank, or at the end of Today.
- `tasks.sort_order` still orders Waiting in the flat fallback and is still
  written by `/move`, but the grouped column does not show it.

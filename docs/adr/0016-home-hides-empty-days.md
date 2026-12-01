# ADR 0016: Home hides a day that has nothing on it

Status: Accepted
Date: 2026-12-01

> Amends ADR 0006 § Home is a stream of days, not a date. ADR 0015 § The
> constants widened the default read to `anchor_date … today + MAX_LEAD_DAYS`;
> this ADR is what keeps that width off the screen. The read, the fill, the
> schema and the day spine are untouched: only which days are **painted**
> changes.

## Context

ADR 0015 replaced the fill's fixed seven-day window with the planning horizon
`MAX_LEAD_DAYS` (§ The constants there carries the value and why), and Home's
default read end moved with it because the two are the same constant. The
window is now `anchor_date … today + MAX_LEAD_DAYS`, and Home rendered every day
the spine held, painting a "Nothing planned" section for each empty one.

At the cap the forward window is `OCCURRENCE_HORIZON_DAYS` inclusive civil
days, and that is a wall of empty sections on an account that plans a few days
out. The wider read itself is cheap: `lead_days` defaults to 0, so a routine
only materializes the days it asked for, and the extra days cost a read rather
than a write. The **paint** was not opt-in, and that is the asymmetry this ADR
removes.

## Decision

### One rule, both directions

A day renders iff it has at least one item **or** it is today. Today always
renders, whatever it holds: it is the working surface and the landing anchor.

The filter is one pure helper — `visibleAgendaDays` in
`apps/web/app/modules/home/agenda-helpers.ts` — and the render list is the
**only** thing it changes. It never adds a day the spine does not hold (a today
missing from the spine stays absent) and never reorders.

### The spine holds every loaded day

The spine (`days`) holds every loaded day, painted or not, and each reader asks
it a different question:

- the render walks it through `visibleAgendaDays`, which only filters: it never
  reorders and never adds a day the spine does not hold;
- the one-time anchor landing scroll reads it only as "has the read committed
  at all" (`days.length > 0`), then queries the painted anchor element by id;
- the today-visibility observer and the Today button re-run when the spine
  changes, but find their target by querying the painted element's id: a day
  that is loaded and hidden is not in the DOM, which is exactly why today's
  absence reads as "not visible";
- the history prepend-height correction does not read the spine at all — it
  keys on the history pages' geometry (`historyPages`, `historyOldestFrom`, and
  `scrollHeight` captured before and after).

An empty day is loaded and unpainted at the same time. Collapsing the spine to
the painted list would tie every one of those cases to whether a day happens to
hold a row — the wrong question for all of them.

### What stays reachable, and why

Four cases look like they need a painted day, and none of them does:

- **Today.** Kept unconditionally by the rule.
- **A just-moved or highlighted row.** The row's own day is non-empty
  **because** the row is on it, so that day is painted by construction. "Show"
  on the success notice is user-initiated, so it runs after the optimistic
  cache patch has already committed the row into its page.
- **A row that left the stream for the Backlog.** A target past the stream end
  has no day group at all, so the jump falls back to the backlog day group and
  then the warehouse section, both of which always render.
- **Back-scroll.** History arming must not depend on a painted anchor day. The
  hidden-day rule makes a painted anchor conditional, so the landing decision
  moved into a pure `anchorLandingPlan` helper whose arming verdict is
  independent of whether the anchor day is in the DOM: a missing anchor day
  costs the landing scroll, never the ability to load history.

### Rescheduling to a hidden day is menu-only

The row's calendar menu already reaches any date: today-relative presets, a
month picker, and Unschedule / Backlog. That is the path onto an empty day —
Home is a stream, not a calendar grid, and it does not need every date to be a
target.

Empty days are deliberately **not** revealed during a drag. The stream must not
shift under the user at drag start, and a drop target that appears mid-gesture
is a worse affordance than a menu that is always there. Painting every hidden
day when a drag begins would also move the dragged row under the cursor before
the user has chosen anything.

### History paging is bounded to one page per intersection change

An all-hidden history page paints no height, so the top sentinel never leaves
the viewport and a naive "still intersecting ⇒ fetch another page" chains one
request per settle. Automatic paging is therefore bounded to **one page per
sentinel-intersection change**: `noteHistoryIntersection` resets the budget only
when `intersecting` actually flips, `mayAutoLoadHistory` refuses a second
automatic page, and `recordHistoryAutoPage` spends the budget. Which input
counts as deliberate is `historyScrollIntent`'s call, narrowed further by the
mechanisms below. Our
own `scrollTop` writes are dropped **by value**: a write site records a position
only when its write actually moved `scrollTop` — a write the browser clamps to
where the container already was dispatches no `scroll` event at all, so it
records nothing — and `isProgrammaticScroll` drops any event reporting that
recorded position within a pixel. A compensation write is never intent, even
mid-drag. A press is a **held state**, not an event: `pointerHeldRef` opens on
`pointerdown`/`mousedown` and `clearPointerHold` closes it on `pointerup`,
`pointercancel`, `mouseup`, a window `blur`, `document.hidden`, and
`onDragStart` — so an in-progress press or scrollbar drag spends no budget while
it is held, and one press walks as many pages as it scrolls. That holds only
where the engine delivers the press to the element: some engines hand native
scrollbar presses to the compositor, so no `pointerdown`/`mousedown` reaches the
element and that drag's scrolls are budgeted like any other scroll. An upward
`wheel`, a `touchmove`, and an UP key (`ArrowUp`, `PageUp`, `Home`) outside an
editable target, outside an open overlay, and not already consumed by a widget
(`defaultPrevented`) are intent; everything else — momentum after release, an
animated `scrollIntoView` — is budgeted to one page per intersection change. The
overlay exclusion is by role (`OPEN_OVERLAY_SELECTOR`: `[role="dialog"]`,
`[role="listbox"]`), because the window listener also hears keys aimed at the
task modal, the rename dialog, the reschedule popover and the category picker.
A click's two events start one page, not two: `pointerdown` and `mousedown`
dispatch in the same task, so `isFetchingOlderHistory` — rendered state — is
still false when the second asks, and `historyStartInFlightRef` is the
synchronous gate ahead of it, cleared when the eager fetch settles and, for the
enable path, once the `historyEnabled` flip has rendered. The walk still stops
at `earliest_date` via `previousHistoryWindow`.

## Accepted costs

A day with nothing on it is **not a drop target**. You cannot drag a row onto an
empty tomorrow; you reschedule it through the row's menu. That is the trade for
not painting an empty section for every day between the last planned one and
`today + MAX_LEAD_DAYS`.

## Rejected alternative: exempt the anchor day

`anchor_date` could have been kept alongside today as a second unconditional
clause: it is the oldest past date with pending work, so the server has already
promised that day is not empty. It was rejected.

The server computes the anchor with the same pending predicate it paints rows
with — pinned by `packages/api-core/src/repo/mod.rs:2249-2266`, which asserts
`AGENDA_ITEM_OLDEST_PENDING_LOCAL_DATE_BEFORE_SQL` contains `a.kind = 'task'`
with `t.status IN ('OPEN', 'PLANNED', 'IN_PROGRESS', 'WAITING')` and
`t.deleted_at IS NULL`, and `a.kind = 'occurrence'` with
`o.status IN ('pending', 'in_progress')` joined to a living routine.

That does not make the day safe to paint. The test pins the **SQL text**, not
the read's hydration filter, so the anchor query and the rows Home actually
receives can drift; the unconditional history arming above is the real guard,
not the query's shape. And on the day they do agree, painting an empty anchor
would render "Nothing planned" on a date the server just declared pending —
advertising an inconsistency instead of containing it. A third clause for a
defensive-only case would also weaken a rule that is otherwise one line.

## Rejected alternative: reveal empty days during a drag

Starting a drag could paint the hidden days and reclaim the old drop-target
behaviour. It was rejected: the stream would reflow under the cursor at drag
start, so the row the user just picked up would jump, and every drag would pay
a full-height repaint to make every untargeted day visible for the length of one
gesture. The menu is always there; a target that appears only mid-gesture is
the weaker affordance.

## Rejected alternative: paint only the last N days

Home could paint the nearest N days and hide the rest — "the next week of empty
days is fine". That is a second arbitrary rule on top of a window that already
has an owner (`MAX_LEAD_DAYS`), and it would need its own justification for N
while still painting empty sections the user did not plan. The rule that
survived needs no number: an empty day is not painted, full stop.

## Residual risk

- After an all-hidden history page the next page needs a **fresh** input: the
  automatic path has spent its budget and the sentinel is still in view, and at
  the clamped top edge there are no further `scroll` events to read — a held
  press has already seen all of its scrolls. A re-press, a wheel, a touch, a
  key, or a later intersection change is what arms the next page. The walk is
  bounded by `earliest_date`, so it terminates rather than looping — but it can
  read as a dead end until the user acts.
- Today still paints "Nothing planned" when it is genuinely empty. That is by
  design: today is the working surface, and hiding it would hide the one day the
  user is most likely to act on.

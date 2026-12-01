# ADR 0015: A per-routine materialization window

Status: Accepted
Date: 2026-12-01

> Amends ADR 0006 § The read and § The fill, and ADR 0004 § Editing a rule.
> The agenda stream, the read window's meaning, and ADR 0007 / ADR 0013 are
> untouched: only how far ahead the fill materializes a given routine changes.

## Context

The fill materialized one fixed `today … today + 6` window for every living
routine (`OCCURRENCE_HORIZON_DAYS = 7`), and Home renders that whole run — the
default read is `anchor_date … today + 6`. A daily routine therefore paints
seven identical pending rows and six of them are noise: seven
`routine_occurrences` rows, seven `agenda_items` rows, and all of it inside the
range-read payload.

The noise is per routine, not per day: a weekly routine does not need tomorrow,
and a monthly routine does not need next week.

## Decision

### The column

`routines.lead_days INTEGER NOT NULL DEFAULT 0` (migration
`0025_routine_lead_days.sql`). The value is set by hand and never derived from
the RRULE — there is no auto-mapping of `FREQ`. Intended usage: daily → 0,
weekly → 2, monthly → 4. It describes how far ahead the user wants a routine
painted; it is not something the server can infer.

The migration writes nothing else: no occurrence and no agenda row is touched,
so existing routines keep their materialized run until their next save that
carries `lead_days`.

### Deploy order

`0025` must be applied before the new build takes routine writes. Reads survive
an unmigrated database — `Routine::lead_days` is `#[serde(default)]` — but
`ROUTINE_INSERT_SQL` and `ROUTINE_UPDATE_SQL` both name the column, so a create
or update against a pre-migration database fails. The deploy job runs
`wrangler d1 migrations apply … --remote` before `nx deploy worker`
(`.github/workflows/ci.yml`); the `deploy` target alone does not.

### Semantics: a creation rule

An occurrence on rule date D is **created** for
`today <= D <= today + routine.lead_days`. This is a creation rule and never
"exists iff": rows already materialized outside the window are not deleted by
the fill. They outlive the window by design and drain when a save carries
`lead_days` (the prune below).

### The constants

`MAX_LEAD_DAYS = 6` is the primary constant, in `api_core::agenda_fill`,
because Home's default read ends at `today + 6`. `OCCURRENCE_HORIZON_DAYS =
MAX_LEAD_DAYS + 1` is derived from it, and `resolve_window`'s default read end,
the rule reconcile, the delete prune and the lead prune all use
`MAX_LEAD_DAYS` rather than a literal of their own — the coupling is
structural, not two numbers that happen to agree. The web form repeats the `6`
(`RoutinesPage.tsx`'s `<= 6` and `max={6}`), because it validates before the
server does; widen `MAX_LEAD_DAYS` and that form bound moves with it.

### The fill

- A routine's end is `today + clamp(lead_days, 0, MAX_LEAD_DAYS)`. A routine
  whose window would end before the window start is **skipped**, never
  inverted: `occurrence_dates` rejects `from > to`.
- One range read over `[window_start, max(ends)]` serves every routine, with an
  early return when no routine survives — nothing to read, nothing to write.
- Agenda memberships are appended only for an occurrence inside **its own**
  routine's window. The wider read also returns longer-lead routines' rows, and
  a shorter-lead routine's occurrence must not be attached past its end.
- The defensive `clamp` exists because `routines.lead_days` has no CHECK
  constraint: one hand-edited row must never fail a whole user's fill.

### Validation

`lead_days` must be `0..=6` on create and update. Anything else is a 400
(`lead_days must be between 0 and 6`), never a silent clamp.

### The prune

- A PATCH that carries **any** `lead_days` prunes untouched, already
  materialized rows from `today + lead_days + 1` through
  `today + MAX_LEAD_DAYS`, with their agenda rows, immediately.
- It is **presence-based, not decrease-based**. Migrated routines start at 0, so
  "decrease" is unreachable — a compare-based gate would leave every legacy
  seven-day wall stored forever.
- The prune runs **before** the routine row is written. A failure therefore
  leaves the old values stored, and the retried save prunes the same window
  again; saving first would make the failure unrepeatable.
- At `lead_days == MAX_LEAD_DAYS` the window is inverted (`today+7 … today+6`)
  and matches nothing, which is correct: there is nothing beyond the cap to
  drain.
- Rows the user touched — not `pending`, renamed, carrying a Google chip, or
  rescheduled — always survive, the same "untouched" definition ADR 0006 uses.

### The refill

After the save, the horizon is refilled when the rule changed **or** the body
carries `lead_days` (changed or not). That refill runs for **tomorrow …
today + lead_days** and still starts at **tomorrow**: an edit never
adds an occurrence or agenda row on today; the `*/15` tick owns today. A grown
lead therefore materializes `tomorrow … today + lead_days` at once.

### Web

- The routine form has a **Days ahead** field (integer, 0–6) and posts the whole
  payload on create and update, so every save from the UI carries `lead_days`
  and prunes.
- Each row on `/routines` shows `today only` / `N days ahead` next to the
  estimate. The existing 30-day `next:` preview stays a **rule** preview, not a
  materialization preview — the chip is what tells the truth about what is
  actually stored.

## Accepted costs

These are decisions, not bugs:

1. A weekly routine created on a non-rule day with lead 0 is invisible until
   its next rule date. The user asked for a one-day window; the window is
   honest.
2. The migration itself writes nothing, so a routine that is never re-saved
   keeps its legacy rows draining for up to 6 days.
3. A missed `*/15` tick at lead 0 never backfills, because the fill never
   writes the past. That day simply has no occurrence.

## Rejected alternative: collapse the rows client-side

Home could hide the redundant pending rows in the client and leave the fill at a
fixed seven days. It only hides rows: the `routine_occurrences` rows, the
`agenda_items` rows, the range-read payload and the per-date sort ranks are all
still paid for, and the prune/refill machinery would still be missing — a lead
would still be unexpressible.

## Residual risk

- A routine nobody touches keeps its previous stock. The fill is a creation
  rule, so those rows stay correct until a save prunes them.
- A hand-edited `lead_days` outside `0..=6` (the column has no CHECK) is only
  clamped by the fill. The API still 400s, so the web app cannot produce one.
- The cap is Home's read end. Widening Home's read without widening
  `MAX_LEAD_DAYS` would silently reinstate a fixed-looking wall for every
  routine whose lead equals the old cap.

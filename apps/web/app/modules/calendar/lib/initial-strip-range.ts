// The calendar strip's *landing* window: the events range a freshly mounted
// strip opens with. Shared by the strip (its mount initializer) and background
// sync (which keeps that exact query warm off-route), so both must compose the
// week-layout helpers in the same order rather than each hand-rolling the
// formula. The landing start is the stored viewport day when one exists, so a
// refresh or reroute returns to where the user left; otherwise it is the
// period containing today, which a 5- or 6-day view must shift off Monday so
// today is never off the right edge.

import {
  STRIP_OVERSCAN,
  addDays,
  clampPeriodLength,
  periodStartContaining,
  rangeIso,
  startOfDay,
  stripDayCount,
} from './week-layout';

/** localStorage key for the visible period's first day (`YYYY-MM-DD`). */
export const VIEWPORT_START_STORAGE_KEY = 'sanctuary.calendar.viewportStart';

/** Local civil day as `YYYY-MM-DD`, the format the viewport store persists. */
export function formatViewportStart(date: Date): string {
  const year = String(date.getFullYear()).padStart(4, '0');
  const month = String(date.getMonth() + 1).padStart(2, '0');
  const day = String(date.getDate()).padStart(2, '0');
  return `${year}-${month}-${day}`;
}

/**
 * Parse a stored `YYYY-MM-DD` into local midnight. Anything else — missing,
 * malformed, or a rolled-over civil date like `2026-02-31` — is null, so a
 * corrupt value falls back to today's period instead of landing on a wrong day.
 */
export function parseStoredViewportStart(raw: string | null): Date | null {
  if (raw == null) return null;
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(raw);
  if (!match) return null;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const date = new Date(year, month - 1, day);
  if (
    date.getFullYear() !== year ||
    date.getMonth() !== month - 1 ||
    date.getDate() !== day
  ) {
    return null;
  }
  return date;
}

/** First rendered day of a freshly mounted strip: the landing period start
 *  (stored viewport day, else the period containing today), then one overscan
 *  block before it. This is the mount initializer in useCalendarStrip — not the
 *  window after a scroll or rebase. */
export function initialStripWindowStart(
  now: Date,
  periodLength: number,
  viewportStart: Date | null = null,
): Date {
  const clamped = clampPeriodLength(periodLength);
  const start = viewportStart ?? periodStartContaining(now, clamped);
  return addDays(startOfDay(start), -STRIP_OVERSCAN);
}

/** Events query window for that mount. `timeMin`/`timeMax` are what
 *  `queryKeys.calendar.events` is built from, so this and the strip's first
 *  `rangeIso(windowStart, stripDayCount(periodLength))` must be identical. */
export function initialStripRange(
  now: Date,
  periodLength: number,
  viewportStart: Date | null = null,
): { timeMin: string; timeMax: string } {
  const clamped = clampPeriodLength(periodLength);
  return rangeIso(
    initialStripWindowStart(now, clamped, viewportStart),
    stripDayCount(clamped),
  );
}

/** Milliseconds until the next local midnight. Exactly midnight → a full
 *  day (the following midnight), never 0. DST-safe: build the next local
 *  midnight with the Date constructor, do not subtract from 86_400_000. */
export function msUntilLocalMidnight(now: Date = new Date()): number {
  const next = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1);
  const delta = next.getTime() - now.getTime();
  // Non-positive can happen where a DST rule skips or repeats local midnight
  // itself; a full day beats a 0ms timer that refires forever.
  return delta > 0 ? delta : 86_400_000;
}

/** Fired this long after local midnight so a timer that lands 1ms early
 *  does not recompute yesterday's window and then wait another day. */
export const LOCAL_MIDNIGHT_SKEW_MS = 1_000;

// Calendar viewport start (the visible period's first day) — module-level, like
// the period length: a UI preference the strip writes as the viewport settles
// and background sync reads to keep the matching events window warm off-route.
// localStorage is the source of truth; a failed write (private mode / quota)
// keeps the value in memory for this session only, so the strip still returns
// to where the user left after a reroute even though a reload would not.

import {
  VIEWPORT_START_STORAGE_KEY,
  formatViewportStart,
  parseStoredViewportStart,
} from './lib/initial-strip-range';
import { isSameDay, startOfDay } from './lib/week-layout';

/** Set only after localStorage rejects a write; undefined = read storage. */
let memoryStart: Date | null | undefined;
const listeners = new Set<() => void>();

function readStoredViewportStart(): Date | null {
  if (typeof window === 'undefined') return null;
  try {
    return parseStoredViewportStart(
      window.localStorage.getItem(VIEWPORT_START_STORAGE_KEY),
    );
  } catch {
    return null;
  }
}

/** Stored visible-period start, or null when the user has not navigated yet. */
export function getViewportStart(): Date | null {
  return memoryStart !== undefined ? memoryStart : readStoredViewportStart();
}

export function setViewportStart(date: Date): void {
  const day = startOfDay(date);
  const current = getViewportStart();
  // Unchanged: no notification, and no rewrite of the stored value.
  if (current && isSameDay(current, day)) return;
  try {
    window.localStorage.setItem(
      VIEWPORT_START_STORAGE_KEY,
      formatViewportStart(day),
    );
    memoryStart = undefined;
  } catch {
    // private mode / quota — this session still remembers the position
    memoryStart = day;
  }
  for (const listener of listeners) listener();
}

export function subscribeViewportStart(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

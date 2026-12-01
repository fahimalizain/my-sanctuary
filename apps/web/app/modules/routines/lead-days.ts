/**
 * Largest `lead_days` a routine may carry.
 *
 * Mirrors the server's `MAX_LEAD_DAYS` (`api_core::agenda_fill`): 30 is the
 * planning horizon and the API 400s anything outside `0..=MAX_LEAD_DAYS`. This
 * is the only place the client keeps the number — the form's validator, its
 * `max` attribute and its helper copy all read it. The server's own constant
 * sets Home's stream end (`today + MAX_LEAD_DAYS`, the default read's `to`), so
 * this one never widens or narrows the stream by itself.
 */
export const MAX_LEAD_DAYS = 30;

/**
 * The form's gate: `raw` is a non-negative integer at most `MAX_LEAD_DAYS`.
 *
 * Surrounding whitespace is tolerated; negative, fractional, empty and
 * whitespace-only input is invalid. Dependency-free and React-free so
 * `node:test` can cover it.
 */
export function isLeadDaysValid(raw: string): boolean {
  return /^\d+$/.test(raw.trim()) && Number(raw) <= MAX_LEAD_DAYS;
}

import type { RecordRangeKey } from '@/app/types';

export const queryKeys = {
  auth: {
    all: ['auth'] as const,
    me: () => [...queryKeys.auth.all, 'me'] as const,
    // The login page's sign-in methods. Deliberately under `auth.all` so
    // logout's `clear()` drops it with the rest of the session cache.
    providers: () => [...queryKeys.auth.all, 'providers'] as const,
  },
  lists: {
    all: ['lists'] as const,
  },
  categories: {
    all: ['categories'] as const,
  },
  tasks: {
    all: ['tasks'] as const,
  },
  routines: {
    all: ['routines'] as const,
  },
  rules: {
    all: ['rules'] as const,
    scoreboard: () => [...queryKeys.rules.all, 'scoreboard'] as const,
    archive: () => [...queryKeys.rules.all, 'archive'] as const,
    // `/api/pauses` lives under `rules` on purpose: every rule mutation
    // invalidates the pause list, so one prefix invalidation reaches it.
    pauses: () => [...queryKeys.rules.all, 'pauses'] as const,
  },
  // "The Record" (reports slice 5). Keyed by the range picker's value, so a
  // range change is a fresh read and `record.all` invalidates every range.
  record: {
    all: ['record'] as const,
    range: (range: RecordRangeKey) => [...queryKeys.record.all, range] as const,
  },
  // "Consumption" (reports slice 3). One fixed window, so one key and no
  // range: The Record's picker never reaches it.
  consumption: {
    all: ['consumption'] as const,
  },
  agenda: {
    all: ['agenda'] as const,
    // Home's two reads (ADR 0004 amendment, ADR 0007): the default window
    // (`anchor_date … today + MAX_LEAD_DAYS` plus the backlog) and the history
    // walk keyed by the anchor it walks behind. `agenda.all` stays the prefix
    // of both, so one invalidation refetches today together with every loaded
    // history week.
    current: () => [...queryKeys.agenda.all, 'current'] as const,
    history: (anchor: string) =>
      [...queryKeys.agenda.all, 'history', anchor] as const,
    // The Board's date-grouped columns (ADR 0014, ADR 0017). Deliberately under
    // `agenda.all`: every existing task/agenda invalidation already prefixes
    // `['agenda']`, so a status or date write reaches this read too.
    boardPlanned: () => [...queryKeys.agenda.all, 'board-planned'] as const,
  },
  calendar: {
    all: ['calendar'] as const,
    calendars: () => [...queryKeys.calendar.all, 'calendars'] as const,
    events: (timeMin: string, timeMax: string) =>
      [...queryKeys.calendar.all, 'events', timeMin, timeMax] as const,
  },
  // Settings' API keys. Named `apiKeys` because `keys` would read as this
  // file's own key factories.
  apiKeys: {
    all: ['apiKeys'] as const,
  },
};

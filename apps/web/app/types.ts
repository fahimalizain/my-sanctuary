export interface Task {
  id: string;
  title: string;
  duration: number;
  priority: 'high' | 'medium' | 'low';
  difficulty?: TaskDifficulty;
  completed?: boolean;
}

export interface TimeBlock {
  id: string;
  listId: string;
  listName: string;
  listColor: string;
  startTime: string;
  endTime: string;
  tasks: Task[];
}

export interface List {
  id: string;
  name: string;
  color: string;
}

// A task event that appears directly on the timeline (not inside a time block)
export interface TaskEvent extends Task {
  startTime: string;
  endTime: string;
}

// Union type for timeline items - can be a full time block or a task event
export type TimelineItem = TimeBlock | TaskEvent;

// A Google Calendar event synced from the backend
export interface CalendarEvent {
  id: string;
  calendar_id: string;
  google_event_id: string;
  title: string;
  description: string;
  start_time: string; // ISO 8601
  end_time: string; // ISO 8601
  last_synced_at: string;
  /** Matched category color from the API (`#rrggbb`). May be absent from older workers. */
  color?: string;
  /** Replica bool; missing/undefined means false. Included in GET range list. */
  is_all_day?: boolean;
  /** IANA zone; empty / missing = unset. */
  start_time_zone?: string;
  end_time_zone?: string;
  /** JSON array of RRULE strings as stored on the replica, e.g. `["RRULE:FREQ=DAILY"]`. Empty / missing = one-shot. Do not type this as string[]. */
  recurrence?: string;
  /** Google recurringEventId for instances; empty / missing = master or one-shot. */
  recurring_event_id?: string;
  /**
   * Stored leaf category id stamped at write time (slice 1). `null` /
   * missing = unclassified (never the `untracked` sink's id). No UI reads it
   * yet — later reports do.
   */
  category_id?: string | null;
  /**
   * Google `organizer.self` (or no organizer) → true; D1 INTEGER 0/1 read as
   * a boolean. Missing on legacy rows.
   */
  is_self_organized?: boolean;
  /**
   * Google `eventType` (`default` / `focusTime` / `outOfOffice` / `fromGmail`);
   * `''` / missing = unknown (legacy rows).
   */
  event_type?: string;
  /**
   * Integer seconds after fair overlap sharing (digest-derived). `null` /
   * missing = not computed yet — fall back to the raw `start_time`/`end_time`
   * span. Optional because optimistic/local rows and older workers omit it.
   */
  distributed_duration_seconds?: number | null;
}

export type CalendarSyncAggregateStatus =
  | 'ready'
  | 'degraded'
  | 'authorization_required';

export type CalendarReplicaState =
  | 'never_initialized'
  | 'ready'
  | 'retrying'
  | 'rebuilding'
  | 'authorization_required'
  | 'disabled';

export type CalendarWatchCoverage =
  | 'missing'
  | 'expiring'
  | 'no_successor'
  | 'covered';

export interface CalendarSyncHealth {
  calendar_id: string;
  state: CalendarReplicaState;
  initial_sync_complete: boolean;
  last_success_at: string | null;
  last_attempt_at: string | null;
  stale: boolean;
  error_code: string | null;
  retry_after_seconds: number | null;
  projection: 'timed_masters_and_exceptions' | string;
  cache_revision: number;
  /** Sanitized watch coverage; never channel secrets. */
  watch_coverage: CalendarWatchCoverage;
  /** Sanitized replica event coverage; never replay payloads. Optional for older fixtures. */
  event_coverage?: 'complete' | 'degraded';
  /** Independent operator warning (1h stale / escalated / auth). Optional for older fixtures. */
  operator_warning?: 'none' | 'stale' | 'escalated' | 'authorization_required';
}

export interface CalendarEventsSync {
  status: CalendarSyncAggregateStatus;
  calendars: CalendarSyncHealth[];
}

// The envelope returned by GET /api/calendar/events
export interface CalendarEventsResponse {
  events: CalendarEvent[];
  source: 'cache' | 'window' | 'mixed' | string;
  sync: CalendarEventsSync;
}

// Response from POST /api/calendar/calendars/:id/repair
export type CalendarRepairStatus = 'queued' | 'in_progress' | 'cooldown';

export interface CalendarRepairResponse {
  status: CalendarRepairStatus;
  retry_after_seconds: number | null;
}

// Request body for POST /api/calendar/events
export interface NewCalendarEventInput {
  /** Local `GoogleCalendar.id` (not the Google calendar id). */
  calendar_id: string;
  /**
   * When true, `calendar_id` is the user's explicit destination (inspector
   * pick or paste target) and the server must not reroute it. Omitted for a
   * fresh draft: the server uses the title's category calendar.
   */
  calendar_id_explicit?: boolean;
  summary: string;
  description?: string;
  /** RFC 3339 dateTime. */
  start: string;
  /** RFC 3339 dateTime. */
  end: string;
  /** When true, start/end are civil dates written as Google `date`. */
  is_all_day?: boolean;
  /** IANA zone stamped on timed start/end `timeZone`; ignored for all-day. */
  start_time_zone?: string;
}

// Envelope for POST /api/calendar/events and PATCH /api/calendar/events/:id
export interface CreateEventResponse {
  event: CalendarEvent;
  source: string;
}

// Request body for PATCH /api/calendar/events/:id — at least one field required.
// `calendar_id` is exclusive (local dest id → Google events.move); cannot
// combine with start/end/summary/description/is_all_day/start_time_zone.
export interface PatchCalendarEventInput {
  start?: string;
  end?: string;
  summary?: string;
  /** Event notes; empty string clears Google description. */
  description?: string;
  /** All-day flag; true requires start/end as civil dates (or RFC3339 prefixes). */
  is_all_day?: boolean;
  /** IANA zone on timed start/end; requires start and end. */
  start_time_zone?: string;
  /** Local destination calendar id — exclusive move field. */
  calendar_id?: string;
}

// Envelope for DELETE /api/calendar/events/:id
export interface DeleteCalendarEventResponse {
  success: boolean;
}

// A calendar from GET /api/calendar/calendars (picker-safe view).
export interface GoogleCalendar {
  id: string;
  google_calendar_id: string;
  summary: string;
  time_zone: string;
  is_primary: boolean;
  access_role: string;
  sync_enabled: boolean;
}

// The envelope returned by GET /api/calendar/calendars
export interface CalendarsResponse {
  calendars: GoogleCalendar[];
}

// A task list as stored in the backend (`task_lists` row shape, snake_case).
// The UI `List` type above is a view of this used by the mock timeline.
export interface TaskList {
  id: string;
  user_id: string;
  name: string;
  color: string;
  sort_order: number;
  created_at: string;
  updated_at: string;
}

// The envelope returned by GET /api/lists
export interface TaskListsResponse {
  lists: TaskList[];
}

// Request body for POST /api/lists
export interface NewListInput {
  name: string;
  color: string;
}

// Request body for PATCH /api/lists/:id — every field optional
export interface UpdateListInput {
  name?: string;
  color?: string;
}

// The envelope returned by POST /api/lists and PATCH /api/lists/:id
export interface TaskListResponse {
  list: TaskList;
}

// The envelope returned by DELETE /api/lists/:id
export interface DeleteListResponse {
  success: boolean;
}

// A title-matching regex pattern attached to a category
// (`task_category_patterns` row shape, snake_case).
export interface TaskCategoryPattern {
  id: string;
  category_id: string;
  regex: string;
  google_calendar_id: string | null;
  sort_order: number;
  created_at: string;
  updated_at: string;
}

// A category in the one-level taxonomy, as returned by the API
// (`task_categories` row shape + patterns + inherited_list_id).
// - Roots have `list_id` set; children store `list_id: null` and inherit
//   the parent root's list via `inherited_list_id`.
// - `untracked` is a system-seeded, undeletable root with `list_id: null`
//   and `is_untracked: true` — never shown under a list.
export interface Category {
  id: string;
  user_id: string;
  list_id: string | null;
  parent_id: string | null;
  title: string;
  slug: string;
  color: string;
  is_productive: boolean;
  google_calendar_id: string | null;
  sort_order: number;
  is_untracked: boolean;
  created_at: string;
  updated_at: string;
  patterns: TaskCategoryPattern[];
  inherited_list_id: string | null;
}

// The envelope returned by GET /api/categories
export interface CategoriesResponse {
  categories: Category[];
}

// The envelope returned by POST /api/categories and PATCH /api/categories/:id
export interface CategoryResponse {
  category: Category;
}

// The envelope returned by DELETE /api/categories/:id
export interface DeleteCategoryResponse {
  success: boolean;
}

// One pattern row of a create/update body
export interface NewCategoryPatternInput {
  regex: string;
  google_calendar_id?: string | null;
}

// Request body for POST /api/categories. `list_id` is required for roots,
// `parent_id` for children (never both).
export interface NewCategoryInput {
  title: string;
  slug?: string;
  color: string;
  is_productive?: boolean;
  google_calendar_id?: string | null;
  list_id?: string | null;
  parent_id?: string | null;
  sort_order?: number;
  is_untracked?: boolean;
  patterns: NewCategoryPatternInput[];
}

// Request body for PATCH /api/categories/:id — every field optional;
// `patterns` replaces the whole set when present.
export interface UpdateCategoryInput {
  title?: string;
  color?: string;
  is_productive?: boolean;
  google_calendar_id?: string | null;
  sort_order?: number;
  patterns?: NewCategoryPatternInput[];
}

export type TaskPriority = 'high' | 'medium' | 'low';
export type TaskDifficulty = 'easy' | 'medium' | 'hard';

export const TASK_PRIORITIES: TaskPriority[] = ['high', 'medium', 'low'];

export const TASK_PRIORITY_LABELS: Record<TaskPriority, string> = {
  high: 'P0',
  medium: 'P1',
  low: 'P2',
};

// The computed category attached to a task (`tasks` have no category_id
// column — the server classifies the title and returns this summary). The
// frontend groups tasks under `category.id`.
export interface TaskCategorySummary {
  id: string;
  title: string;
  slug: string;
  list_id: string | null;
  inherited_list_id: string | null;
  is_untracked: boolean;
  color: string;
}

// Response of GET /api/tasks/classify?title=…&category_id=… — the title→
// category match the create/update endpoints enforce, as a preview (never
// writes). Externally-tagged serde enum:
//   {"Matched":{"category":{...},"prefix":..,"suffix":..,"persist_title":..,"display_title":..}}
//   {"Untracked":{"conflict":bool,"categories":[...],"prefix":..,"suffix":..,"persist_title":..,"display_title":..}}
// Every variant carries the title chrome and the two views the modal needs:
// `prefix`/`suffix` are the fixed text around the input slot (empty when
// there is none), `persist_title` is what a save would store (filled, and
// guaranteed to file to the matched category), and `display_title` is the
// hole the input should show.
export type ClassifyResponse =
  | {
      Matched: {
        category: TaskCategorySummary;
        prefix: string;
        suffix: string;
        persist_title: string;
        display_title: string;
      };
    }
  | {
      Untracked: {
        conflict: boolean;
        categories: TaskCategorySummary[];
        prefix: string;
        suffix: string;
        persist_title: string;
        display_title: string;
      };
    };

// A task as returned by the API: the `tasks` row shape (snake_case) plus the
// computed `category`. `status` is driven by the timer endpoints: start →
// "IN_PROGRESS", stop → "OPEN", pause → "PLANNED" (since ADR 0002),
// complete/discard → their terminal states. A hand-off (ADR 0011) is the
// `move` endpoint's "WAITING" — a living status with no calendar time of its
// own, reachable from (and leaving for) any status.
export type TaskStatus =
  | 'OPEN'
  | 'PLANNED'
  | 'IN_PROGRESS'
  | 'WAITING'
  | 'COMPLETED'
  | 'DISCARDED';

export interface TaskAgenda {
  item_id: string;
  local_date: string;
  undated: boolean;
}

export interface TaskRecord {
  id: string;
  user_id: string;
  // The stored full string — always the authority.
  title: string;
  // Computed by the API: the hole split off `title` under the category's
  // first matching pattern ("Review Q3 | Work" → "Review Q3"). Never null; a
  // patternless match (e.g. "Work"), untracked, or conflict keep `title`.
  display_title: string;
  description: string;
  duration_minutes: number;
  priority: TaskPriority;
  difficulty: TaskDifficulty;
  // Per-user, per-status board rank; 0 = front of the column (Backlog
  // prepends). Part of the row since migration 0005.
  sort_order: number;
  status: TaskStatus;
  created_at: string;
  updated_at: string;
  // Computed by the API: `true` only for the user's focused task (its id
  // equals the user's `focused_task_id` pointer AND it is a living
  // IN_PROGRESS row). Never stored on the task; reads paint `false`
  // everywhere when the pointer is missing or dangling.
  focused: boolean;
  category: TaskCategorySummary;
  // Present on GET /api/tasks, create and /move (null = task has no agenda
  // row); omitted from other task responses and for terminal tasks. Merges
  // must preserve the previous value when an incoming record has `agenda`
  // undefined.
  agenda?: TaskAgenda | null;
}

// The envelope returned by GET /api/tasks
export interface TasksResponse {
  tasks: TaskRecord[];
}

// The envelope returned by POST /api/tasks and PATCH /api/tasks/:id
export interface TaskResponse {
  task: TaskRecord;
}

// The envelope returned by DELETE /api/tasks/:id
export interface DeleteTaskResponse {
  success: boolean;
}

// Request body for POST /api/tasks. The title must uniquely match a
// non-untracked category (the server decides and explains 400s); duration
// defaults to 15 minutes, priority to 'medium', difficulty to 'easy'.
export interface NewTaskInput {
  title: string;
  description?: string;
  duration_minutes?: number;
  priority?: TaskPriority;
  difficulty?: TaskDifficulty;
}

// Request body for PATCH /api/tasks/:id — every field optional. A present
// `title` must uniquely match a non-untracked category. Status is never
// updatable through PATCH: use the timer endpoints (start/stop/pause/
// complete/discard) or the move endpoint instead.
export interface UpdateTaskInput {
  title?: string;
  description?: string;
  duration_minutes?: number;
  priority?: TaskPriority;
  difficulty?: TaskDifficulty;
}

// Request body for POST /api/tasks/:id/move — the board drop. The server
// dispatches the ADR 0002 transition matrix (start/stop/pause/complete/
// discard/plan/unplan/reopen), then places the task at `sort_order` in the
// target status. ADR 0011 adds the free edges: any status reaches WAITING and
// WAITING leaves for any status (one `handed_off` log, no calendar event).
// Same-status moves are reorders (including IN_PROGRESS → IN_PROGRESS and
// WAITING → WAITING with a rank — both are real piles). `sort_order` is
// optional: drops send an absolute rank; no-drop callers (modal status pills,
// column+ create-then-move) omit it and the server applies the column
// default.
// Optional `date` (`YYYY-MM-DD`, ADR 0013 § `/move` with a date) is accepted
// only for a `PLANNED` or `WAITING` target: the status transition runs first,
// then the task's single agenda row lands on `date`. With `date`,
// `sort_order` is the position within that day (`agenda_items.sort_order`)
// and the Board column rank takes the transition's default; omitted, the row
// appends. Without `date`, `sort_order` ranks the target Board column.
export interface MoveTaskInput {
  status: TaskStatus;
  sort_order?: number;
  date?: string;
}

// The envelope returned by POST /api/tasks/:id/move: the moved task and the
// Google event the dispatched action touched. The move event carries extra
// internal cache fields; the board only distinguishes null/event, so it is
// typed loosely.
export interface MoveTaskResponse {
  task: TaskRecord;
  event: CalendarEvent | null;
}

// The envelope returned by POST /api/tasks/:id/focus and DELETE /api/focus
// (task-focus). `task` is the task that now holds (POST) or has just lost
// (DELETE) focus — the frontend also uses it to gauge whether focus is on.
// `previous` is the task that lost focus on a switch (null otherwise), and
// `events` are the new calendar segments created by the request.
export interface FocusTaskResponse {
  task: TaskRecord | null;
  previous: TaskRecord | null;
  events: CalendarEvent[];
}

// A routine (ADR 0004 amendment): a standing definition of repeated work —
// never completable, never on the Board. The `routines` row shape
// (snake_case) plus the computed `category`.
export interface RoutineRecord {
  id: string;
  user_id: string;
  title: string;
  estimated_minutes: number;
  // The whole recurrence in one TEXT blob — exactly two `\n`-separated lines
  // (ADR 0004 amendment): `DTSTART:YYYYMMDDTHHMMSS` (floating local, no
  // Z/TZID) + `RRULE:<body>`. No EXDATE/RDATE/EXRULE/TZID anywhere.
  rrule: string;
  sort_order: number;
  // Civil days after today the fill materializes this routine's occurrences
  // (`0` = today only, `0..=MAX_LEAD_DAYS`); a creation rule — the fill never
  // deletes, and a save carrying `lead_days` prunes.
  lead_days: number;
  created_at: string;
  updated_at: string;
  // Computed per title with the same matcher as tasks (never fails — an
  // unmatched title keeps the `untracked` summary).
  category: TaskCategorySummary;
}

// The envelope returned by GET /api/routines
export interface RoutinesResponse {
  routines: RoutineRecord[];
}

// The envelope returned by POST /api/routines and PATCH /api/routines/:id
export interface RoutineResponse {
  routine: RoutineRecord;
}

// The envelope returned by POST /api/routines/reorder.
export interface ReorderRoutinesResponse {
  success: boolean;
}

// Request body for POST /api/routines. `estimated_minutes` defaults to 15
// server-side (min 1). The title must uniquely match a non-untracked category
// (the server decides and explains 400s); `rrule` is the two-line recurrence
// blob (`DTSTART:` line + `RRULE:` line), validated on create.
export interface NewRoutineInput {
  title: string;
  estimated_minutes?: number;
  rrule: string;
  // Defaults to 0 server-side; `0..=MAX_LEAD_DAYS`, anything else is a 400.
  lead_days?: number;
}

// Request body for PATCH /api/routines/:id — every field optional. A present
// `title` must uniquely match a non-untracked category; a present `rrule`
// blob is validated on its own (it carries its own DTSTART).
export interface UpdateRoutineInput {
  title?: string;
  estimated_minutes?: number;
  rrule?: string;
  sort_order?: number;
  // A present value (`0..=MAX_LEAD_DAYS`) prunes untouched rows beyond the new
  // window.
  lead_days?: number;
}

// ──────────────────────────────────────────
// Agenda (ADR 0004 § Agenda rules) — shapes mirror
// `packages/api-core/src/agenda.rs` view structs.
// ──────────────────────────────────────────

// Occurrence states (lowercase on purpose — these are NOT task statuses).
export type OccurrenceStatus = 'pending' | 'in_progress' | 'done' | 'skipped';

// One local-date instance of a routine (ADR 0004 § Nouns): every
// `routine_occurrences` column plus the routine's display fields
// (`estimated_minutes`, the `rrule` recurrence blob), the **resolved** title
// and its computed category.
export interface OccurrenceRecord {
  id: string;
  routine_id: string;
  user_id: string;
  // Local civil date `YYYY-MM-DD`.
  local_date: string;
  // Stored override; `null` = inherit the routine title.
  title: string | null;
  // `title ?? routine.title` — the display title and the classify input.
  resolved_title: string;
  // `pending | in_progress | done | skipped`.
  status: OccurrenceStatus;
  // From the routine (the estimate lives on the standing definition).
  estimated_minutes: number;
  // The routine's two-line recurrence blob (`DTSTART:` + `RRULE:`), for
  // display.
  rrule: string;
  // Local calendar id once started; `null` until then.
  calendar_id: string | null;
  // Google event id of the one-shot log; `null` until then.
  google_event_id: string | null;
  created_at: string;
  updated_at: string;
  // Computed by the API: `true` when the backing routine is soft-deleted (or
  // gone). Such a row is read-only history — no verbs, no reschedule, no
  // drag; pending/in-progress rows of a deleted routine are never returned.
  routine_deleted: boolean;
  // Computed from the **resolved** title with the same matcher as tasks.
  category: TaskCategorySummary;
}

// Agenda item kinds (v1: occurrences are auto-seeded; POST is tasks-only).
export type AgendaItemKind = 'task' | 'occurrence';

// One agenda membership row with its embed: the task (kind `task`) or the
// occurrence (kind `occurrence`) — exactly one is non-null.
export interface AgendaItemRecord {
  id: string;
  user_id: string;
  // Local civil date `YYYY-MM-DD`.
  local_date: string;
  kind: AgendaItemKind;
  ref_id: string;
  sort_order: number;
  // Non-null for kind=task (full `TaskRecord`, `focused` included).
  task: TaskRecord | null;
  // Non-null for kind=occurrence.
  occurrence: OccurrenceRecord | null;
}

// The envelope returned by GET /api/agenda — one window of the infinite day
// stream (both bounds omitted → the server's default read, `anchor_date …
// today + MAX_LEAD_DAYS` plus `backlog`; both set → that inclusive history
// window, max 31 days, and `backlog` is empty). `today` + `time_zone` are the
// server's civil today (ADR 0004 amendment): the civil date of now in the
// user's primary Google calendar's IANA `time_zone` — the browser must never
// compute "today" itself.
export interface AgendaResponse {
  items: AgendaItemRecord[];
  // Rows past the day stream — THREE stretches (ADR 0007, ADR 0010): the dated
  // stretch `today + MAX_LEAD_DAYS < local_date < today+10y` in the range
  // query's order (never re-sorted), then `PLANNED` tasks whose row date is
  // `≥ today+10y` in Planned-column Board order (`tasks.sort_order`, ties by
  // task id), then `OPEN` tasks at/after that line in Open-column Board order.
  // `IN_PROGRESS` / `WAITING` tasks (ADR 0011 self-heals a waiting row onto a
  // real date) and occurrences at the horizon are absent. Empty on a history
  // read.
  backlog: AgendaItemRecord[];
  // `YYYY-MM-DD` — the resolved inclusive window start (never the raw query).
  from: string;
  // `YYYY-MM-DD` — the resolved inclusive window end.
  to: string;
  // `YYYY-MM-DD` — civil today in `time_zone`; Home's "Today" anchor.
  today: string;
  // IANA name of the zone that produced `today` (the primary calendar's
  // `time_zone`, or "UTC" when the user has no primary calendar).
  time_zone: string;
  // `YYYY-MM-DD` — the oldest past date that still holds a **pending** item,
  // else `today`. The default window starts here; Home lands here.
  anchor_date: string;
  // `YYYY-MM-DD` — `MIN(local_date)` over all agenda rows, else `today`.
  // Independent of the window: the browser's back-scroll floor.
  earliest_date: string;
}

// The envelope returned by POST /api/agenda/items/:id/move and
// POST /api/agenda/items/:id/reschedule.
export interface AgendaItemResponse {
  item: AgendaItemRecord;
}

// The envelope returned by POST /api/agenda/days/:date/move-to-today: only the
// rows the sweep actually moved, in the order they were appended to today's
// pile.
export interface MoveDayToTodayResponse {
  items: AgendaItemRecord[];
}

// Request body for POST /api/agenda/items/:id/move — the absolute rank the
// item lands on (peers at/after it shift up one, within that date's pile).
export interface MoveAgendaItemInput {
  sort_order: number;
}

// Request body for POST /api/agenda/items/:id/reschedule (ADR 0007, ADR 0010)
// — one of three bodies: the local civil date (`YYYY-MM-DD`) the slot
// relocates to, `{ backlog: true }` to drop it into the backlog, or
// `{ unschedule: true }` to park a dated `PLANNED` row in the Planned
// warehouse. They are mutually exclusive (a non-blank `date` and either flag →
// 400). `sort_order` is optional on the date path: a named rank shifts the
// target date's peers at/after it up one, an omitted one appends at `max + 1`.
// Occurrences move only while `pending | skipped` (skipped → pending;
// in_progress/done → 400); a task reschedule is a status transition — `OPEN`
// becomes `PLANNED`, an `IN_PROGRESS` task 400s (pause first), a `WAITING`
// task keeps waiting and only its row travels (ADR 0011). Same date → 200
// no-op; a past date 400s. A backlog drop never carries `date`: occurrences,
// `IN_PROGRESS` and `WAITING` tasks 400 (a waiting task reaches the backlog by
// moving to Open or Planned), a `PLANNED` task becomes `OPEN`, an already-
// `OPEN` row on the backlog date is a no-op. `unschedule` never carries a
// date either: it keeps the task `PLANNED`, writes no log and does not re-rank
// the Planned column, and moves only the row to the backlog sentinel — a row
// already at/after the 10-year horizon is a 200 no-op. `OPEN`, `IN_PROGRESS`,
// `WAITING`, terminal tasks and occurrences 400.
export interface RescheduleAgendaItemInput {
  date?: string;
  sort_order?: number;
  backlog?: boolean;
  unschedule?: boolean;
}

// The envelope returned by PATCH /api/occurrences/:id,
// POST /api/occurrences/:id/complete, /skip, /pause, and /reopen.
export interface OccurrenceResponse {
  occurrence: OccurrenceRecord;
}

// Request body for PATCH /api/occurrences/:id — the day-level title override;
// empty clears back to inheriting the routine title.
export interface UpdateOccurrenceInput {
  title: string;
}

// The envelope returned by POST /api/occurrences/:id/start: the fresh
// occurrence plus the one-shot Google log this start created (`event` is null
// on the idempotent in_progress no-op — no second event was opened).
export interface OccurrenceActionResponse {
  occurrence: OccurrenceRecord;
  event: CalendarEvent | null;
}

// ──────────────────────────────────────────
// Planned Board (ADR 0014) — the date-grouped Planned column, mirroring
// `packages/api-core/src/board.rs`.
//
// `GET /api/board/planned` returns one row per **living `PLANNED` task only**
// (never another status, never a terminal or soft-deleted row). A task is
// either dated (it holds an agenda row before the planning horizon) or
// undated. `undated` is **server-computed** with the 10-year horizon: `true`
// when the task has no agenda row, or its row's `local_date` is at/after
// `today + 120 months`. The browser never recomputes it from its own clock.
//
// `rows` is ordered dated-first (by `local_date`, `agenda_sort_order`,
// `task_id`), then undated (by `board_sort_order`, `task_id`). The client still
// groups by `local_date` because the display's own ordering is view-relative.
// ──────────────────────────────────────────

export interface PlannedBoardRow {
  /** `tasks.id`. */
  task_id: string;
  /** The agenda item's id, or `null` when the task has no row. */
  item_id: string | null;
  /** The agenda row's local civil date (`YYYY-MM-DD`), or `null` when rowless. */
  local_date: string | null;
  /** The agenda row's rank inside its date pile, or `null` when rowless. */
  agenda_sort_order: number | null;
  /** The task's own `tasks.sort_order` — always present; orders Undated. */
  board_sort_order: number;
  /** Server-computed 10-year-horizon flag (see above). */
  undated: boolean;
}

// The envelope returned by GET /api/board/planned.
export interface PlannedBoardResponse {
  /** `YYYY-MM-DD` — civil today in `time_zone` (the server's, never ours). */
  today: string;
  /** IANA zone that produced `today` (primary calendar's zone, else "UTC"). */
  time_zone: string;
  /** One row per living `PLANNED` task, dated first then undated. */
  rows: PlannedBoardRow[];
}

// ──────────────────────────────────────────
// Consistency rules (reports slice 4) — shapes mirror
// `packages/api-core/src/rules/{score,params,service}.rs`.
// ──────────────────────────────────────────

// `rules.kind` — the scoring family, immutable after create.
export type RuleKind =
  | 'category_total'
  | 'category_days'
  | 'category_daily_avg'
  | 'sleep_duration'
  | 'sleep_timing';

// The derived phase (never stored). `finished` = a challenge whose `ends_on`
// is behind the user's civil today; its last strip day is a real verdict.
export type RulePhase = 'active' | 'paused' | 'finished' | 'archived';

// One strip cell of the 14-day history.
export type StripState =
  | 'pass'
  | 'fail'
  | 'pending'
  | 'paused'
  | 'excluded'
  | 'off';

export type RuleComparator = 'gte' | 'lte';

export type SleepMetric =
  | 'bedtime_median'
  | 'bedtime_stdev'
  | 'wake_median'
  | 'wake_stdev';

// The literal `"all_productive"`, or an explicit id list with optional
// one-level children.
export type CategorySelector =
  | 'all_productive'
  | { ids: string[]; include_children: boolean };

export interface CategoryTotalParams {
  categories: CategorySelector;
  window_days: number;
  comparator: RuleComparator;
  target_hours: number;
}

export interface CategoryDaysParams {
  categories: CategorySelector;
  window_days: number;
  min_minutes: number;
  min_days: number;
}

// The daily-average travel escape hatch — omitted entirely when unused (the
// server denies unknown fields and `null` is not the same as absent).
export interface ExcludeIf {
  categories: CategorySelector;
  percent_of_waking: number;
}

export interface CategoryDailyAvgParams {
  categories: CategorySelector;
  window_days: number;
  /** `0 = Monday … 6 = Sunday`. */
  weekdays: number[];
  target_hours: number;
  exclude_if?: ExcludeIf;
}

export interface SleepDurationParams {
  window_days: number;
  min_nights: number;
  target_hours: number;
}

export interface SleepTimingParams {
  window_days: number;
  min_nights: number;
  metric: SleepMetric;
  comparator: RuleComparator;
  target_minutes: number;
}

// The params object of one kind (the `kind` is on the rule, never inside the
// params — the canonical JSON this client sends carries no tag).
export type RuleParams =
  | CategoryTotalParams
  | CategoryDaysParams
  | CategoryDailyAvgParams
  | SleepDurationParams
  | SleepTimingParams;

export interface StripCell {
  date: string;
  state: StripState;
}

// `category_total` evidence: the rolling window sum ending on each strip day.
export interface EvidencePoint {
  date: string;
  /** `null` when the endpoint itself is paused (the strip cell is `paused`). */
  hours: number | null;
}

export interface EvidenceDay {
  date: string;
  hit: boolean;
}

export interface EvidenceWeekday {
  date: string;
  hours: number;
  excluded: boolean;
}

export interface EvidenceNight {
  wake_date: string;
  bed_min_past_noon: number;
  wake_min_past_midnight: number;
  hours: number;
  source: string;
}

// Internally tagged evidence, `type` = the rule kind.
export type RuleEvidence =
  | { type: 'category_total'; points: EvidencePoint[] }
  | { type: 'category_days'; days: EvidenceDay[] }
  | { type: 'category_daily_avg'; weekdays: EvidenceWeekday[] }
  | { type: 'sleep_duration'; nights: EvidenceNight[] }
  | { type: 'sleep_timing'; nights: EvidenceNight[] };

// One rule's rendered score (`RuleScore` in Rust). `params` is the revision
// active on the scoreboard's `as_of`; it is `unknown` on purpose — the edit
// form validates the shape before hydrating (a legacy or hand-edited row must
// never crash the page).
export interface RuleScore {
  id: string;
  name: string;
  icon: string;
  kind: RuleKind;
  phase: RulePhase;
  starts_on: string;
  ends_on: string | null;
  paused_on: string | null;
  sort_order: number;
  condition: string;
  on_track: boolean;
  /**
   * Whether the window ending `as_of` has an aggregate row on every non-paused
   * day in it. `false` means the backfill has not reached the whole window:
   * `on_track` is `false`, `owed` says why, and the strip's in-play cells are
   * `pending`.
   */
  window_full: boolean;
  actual_label: string;
  target_label: string;
  owed: string;
  streak: number;
  best_streak: number;
  compliance: number | null;
  params: unknown;
  strip: StripCell[];
  evidence: RuleEvidence;
}

// The envelope returned by GET /api/rules/scoreboard.
export interface ScoreboardResponse {
  /** `YYYY-MM-DD` — the civil date every card is scored at. */
  as_of: string;
  time_zone: string;
  /** Headline numerator: passing rules. */
  on_track: number;
  /** Rules on the board whose phase is `paused` (they are not in the headline). */
  paused_rules: number;
  /** Headline denominator: `active` rules only (paused rules excluded). */
  active_rules: number;
  all_pass_streak: number;
  best_all_pass_streak: number;
  reclassifying: boolean;
  backfilling: boolean;
  dirty_days: number;
  /** Phase `active` or `paused` only, by `sort_order` then name. */
  rules: RuleScore[];
}

// The envelope returned by GET /api/rules/archive (finished and archived).
export interface ArchiveRulesResponse {
  rules: RuleScore[];
}

// One `pause_periods` row (`rule_id` null = every rule).
export interface PauseRecord {
  id: string;
  rule_id: string | null;
  from: string;
  to: string;
  reason: string;
  created_at: string;
}

// The envelope returned by GET /api/pauses.
export interface PausesResponse {
  pauses: PauseRecord[];
}

// The envelope returned by POST /api/pauses.
export interface PauseResponse {
  pause: PauseRecord;
}

// The envelope returned by DELETE /api/pauses/:id.
export interface DeletePauseResponse {
  success: boolean;
}

// The envelope returned by POST /api/rules/reorder.
export interface ReorderRulesResponse {
  success: boolean;
}

// Request body for POST /api/rules. Omit `starts_on` to default to today.
export interface NewRuleInput {
  name: string;
  icon?: string;
  kind: RuleKind;
  starts_on?: string;
  ends_on?: string;
  params: RuleParams;
}

// Request body for PATCH /api/rules/:id — every field optional. A present
// `params` opens a new revision from today; `ends_on: null` (key present)
// clears the challenge end.
export interface UpdateRuleInput {
  name?: string;
  icon?: string;
  starts_on?: string;
  ends_on?: string | null;
  params?: RuleParams;
}

// Request body for POST /api/pauses — a global (every rule) period.
export interface NewPauseInput {
  from: string;
  to: string;
  reason?: string;
}

// ──────────────────────────────────────────
// The Record (reports slice 5) — shapes mirror
// `packages/api-core/src/record/{assemble,mod}.rs`.
//
// Descriptive only: every duration is an integer number of seconds (the client
// divides by 3600 for hours), and nothing here carries a target or a verdict.
// ──────────────────────────────────────────

// The `range` query values, exactly as the server accepts and echoes them.
export type RecordRangeKey = '7d' | '30d' | '90d' | 'ytd';

// One root category's seconds on one day (leaves have already rolled up).
export interface RecordSegment {
  category_id: string;
  title: string;
  color: string;
  seconds: number;
}

export interface RecordDay {
  date: string;
  /** `false` when no `daily_meta` row exists: the date is unbuilt, not a zero. */
  aggregated: boolean;
  segments: RecordSegment[];
  /**
   * `null` while the day is still being written (it is today in its zone) and
   * for a day with no aggregate at all.
   */
  untracked_seconds: number | null;
}

export interface RecordRankingRow {
  category_id: string;
  title: string;
  color: string;
  seconds: number;
  previous_seconds: number;
  /** `seconds` over the range's total (`0` when nothing was tracked). */
  share: number;
}

export interface RecordTrendPoint {
  date: string;
  hours: number;
  /** `null` until the user's history reaches 30 / 60 days. */
  ma30: number | null;
  ma60: number | null;
}

export interface RecordHeatmapRow {
  /** `0 = Monday … 6 = Sunday`. */
  weekday: number;
  /** 24 mean productive seconds, one per clock hour. */
  seconds: number[];
}

export interface RecordEstimatedNight {
  wake_date: string;
  /** `est_no_wake | est_no_asleep | est_none`. */
  source: string;
  seconds: number;
}

export interface RecordUnclassifiedTitle {
  title: string;
  count: number;
}

export interface RecordQuality {
  /** The newest estimated nights first, capped at 60. */
  estimated_nights: RecordEstimatedNight[];
  /** Whether the range held more estimated nights than the cap lists. */
  estimated_nights_truncated: boolean;
  unclassified_titles: RecordUnclassifiedTitle[];
}

export interface RecordYearRow {
  year: number;
  productive_hours_per_day: number;
  weekday_hours: number;
  weekend_hours: number;
  /** `null` until the year has a paired night. */
  sleep_median_hours: number | null;
  paired_nights: number;
  /** January 1 through December 31, clipped to `as_of`. */
  days: number;
}

// ──────────────────────────────────────────
// API keys (settings) — shapes mirror the `api_keys` row view the worker
// returns. The secret exists exactly once, in the create response; neither
// it nor the stored `key_hash` is ever part of the list row.
// ──────────────────────────────────────────

// One key from GET /api/keys (cookie-session read only).
export interface ApiKey {
  id: string;
  name: string;
  // The stored prefix ("sk_AbCd1234": `sk_` plus 8 base64url chars), shown
  // with an ellipsis — never the secret itself.
  key_prefix: string;
  // `YYYY-MM-DD` civil expiry date; `null` = never expires.
  expires_on: string | null;
  // RFC 3339 instant the server compares against; `null` = never expires.
  expires_at: string | null;
  // RFC 3339 instant of the last successful use; `null` = never used.
  last_used_at: string | null;
  created_at: string;
}

// The envelope returned by GET /api/keys
export interface ApiKeysResponse {
  keys: ApiKey[];
}

// Request body for POST /api/keys. `expires_on` omitted / null = no expiry.
export interface NewApiKeyInput {
  name: string;
  expires_on?: string | null;
}

// The envelope returned by POST /api/keys. `secret` is the one-time
// plaintext — never cached, never re-readable from the server.
export interface CreateApiKeyResponse {
  key: ApiKey;
  secret: string;
}

// The envelope returned by DELETE /api/keys/:id
export interface DeleteApiKeyResponse {
  success: boolean;
}

// The envelope returned by GET /api/reports/record.
export interface RecordReport {
  as_of: string;
  time_zone: string;
  range: RecordRangeKey;
  from: string;
  to: string;
  previous_from: string;
  previous_to: string;
  days: RecordDay[];
  ranking: RecordRankingRow[];
  trend: RecordTrendPoint[];
  heatmap: RecordHeatmapRow[];
  quality: RecordQuality;
  years: RecordYearRow[];
}

// ──────────────────────────────────────────
// Consumption (reports slice 3) — shapes mirror
// `packages/api-core/src/consumption/assemble.rs`.
//
// The fixed 14-day window, descriptive only: integer seconds and event counts,
// with no target and no verdict. There is no `share` and no `avg` — both are
// the client's own formatting of `seconds`.
// ──────────────────────────────────────────

// One group's overlap-shared seconds across the window.
export interface ConsumptionGroupTotal {
  group: string;
  seconds: number;
}

// One platform's overlap-shared seconds across the window.
export interface ConsumptionRow {
  platform: string;
  /** `"series" | "social" | "messaging" | "gaming"`. */
  group: string;
  seconds: number;
  /** Event count — adjacent blocks are never merged. */
  sessions: number;
  /** The single largest distributed duration. */
  longest_seconds: number;
}

// The envelope returned by GET /api/reports/consumption.
export interface ConsumptionReport {
  as_of: string;
  time_zone: string;
  from: string;
  to: string;
  /** `sum(row.seconds)`. */
  total_seconds: number;
  /** Only non-empty groups, seconds descending, then group ascending. */
  groups: ConsumptionGroupTotal[];
  /** Only non-empty platforms, seconds descending, then platform ascending. */
  rows: ConsumptionRow[];
}

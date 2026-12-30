//! Task service: CRUD for `tasks` (classified by title regex) plus the timer:
//! start/stop/pause/complete/discard backed by Google Calendar events.
//!
//! Pure Rust and unit-testable: persistence goes through [`TaskRepo`]/
//! [`TaskCategoryRepo`]/[`TaskListRepo`]/[`TaskLogRepo`]/[`CalendarRepo`]/
//! [`CalendarEventRepo`] (faked with in-memory impls in tests), Google HTTP
//! through [`HttpClient`], and "now" comes from the caller — never
//! `SystemTime`. The Worker layers session checks and token refresh on top
//! (`apps/worker/src/tasks.rs`).
//!
//! Domain rules (locked):
//! - Tasks carry NO `category_id`/`list_id`. The category is **computed** per
//!   title via [`crate::categories::classify`] with [`CalendarScope::Ignore`]:
//!   a pattern's `google_calendar_id` is a write destination, never an inbound
//!   filter, so calendar-scoped patterns match task titles on regex alone.
//! - Create/update reject a title that does not uniquely match a non-untracked
//!   category (400). `Untracked { conflict: false }` (0 matches),
//!   `Untracked { conflict: true }` (cross-tree conflict), and a match on the
//!   `untracked` sink itself are all invalid. A title matching only a root
//!   whose children do not match is **allowed** (parent remainder).
//! - Titles are not unique. Create always stores `status = "OPEN"` and
//!   **appends Backlog**: the new task lands at `max(sort_order)+1` (0 when
//!   the pile is empty). Living OPEN rows keep their ranks — create is
//!   unranked capture, never a peer shift.
//! - `duration_minutes` defaults to 15 and must be >= 1; `priority` must be
//!   `high|medium|low` (default `medium`); `difficulty` must be
//!   `easy|medium|hard` (default `easy`).
//! - Delete is SOFT; a missing/soft-deleted/other-user task is always
//!   [`TasksError::NotFound`].
//! - List returns each living task with its **computed** category
//!   ([`TaskCategorySummary`]) so the client never reimplements the regex
//!   matching. A task whose title no longer matches anything (e.g. the user
//!   deleted the pattern) is still returned with the `untracked` summary —
//!   listing is a read, not a validation.
//!
//! Timer rules (locked):
//! - `start_task` opens a Google Calendar event on the **minute grid**
//!   (`T … T + START_EVENT_MINUTES` — 15, independent of
//!   `task.duration_minutes` — where `T = nearest_minute_unix(now)`) with
//!   `extendedProperties.shared.sanctuary_task_id` = task UUID (never
//!   `private`, never a description footer). Summary is the task **title**
//!   exactly — no `| Category` suffix. The event description is the task's
//!   **notes** (trimmed); blank notes omit the `description` key from the
//!   insert payload entirely.
//! - Calendar pick: `wanted` is the first non-empty of the matched
//!   category's first regex-matching pattern's `google_calendar_id` (patterns
//!   walked in stored `sort_order`), the matched category's
//!   `google_calendar_id`, and the parent root's `google_calendar_id` (a
//!   child's match only — one-level tree). The started event lands on `wanted`
//!   **when that calendar exists for this user, is not soft-deleted, and is
//!   writable** (`access_role` `owner` or `writer`); a missing or read-only
//!   named calendar never falls through to the next inheritance slot — it
//!   goes to the user's **primary** calendar. No writable calendar → 400.
//! - **IN_PROGRESS is a column, not a singleton lock**: any number of living
//!   tasks may be IN_PROGRESS at once. Starting a task that is already
//!   IN_PROGRESS is a 200 no-op (no new event, no log, no re-rank); starting
//!   any other task proceeds and opens its own event. `tasks.status ==
//!   "IN_PROGRESS"` never gates a start — the event window is never
//!   consulted either.
//! - Every timer Google write snaps to the nearest minute: `start_task`
//!   creates at `T … T + START_EVENT_MINUTES` (15, independent of
//!   `duration_minutes`), and every exit that closes a **living** timer
//!   (`stop_task`/`pause_task`, and `complete_task`/`discard_task` only while
//!   the task is still `IN_PROGRESS`) PATCHes the event's end to snapped `T`
//!   (`start + 60s` when `T <= start`, keeping the event valid).
//!   Complete/discard on any other status writes the terminal status and log
//!   only — a run already closed by stop/pause keeps its end.
//! - Exit verbs resolve the event to PATCH through the task's **latest
//!   `started` log** (`calendar_id` + `google_event_id`) — never through the
//!   running-event window — so an IN_PROGRESS run whose event end already
//!   passed still closes. Missing log / empty ids / Google 404 → today's
//!   idempotent status-only flip: OPEN (stop) or PLANNED (pause), terminal
//!   status for complete/discard.
//! - Raw timer verbs rank on a **real status transition only** (ADR 0002 §
//!   Timer verb landings): `/stop` appends OPEN (`max + 1` over the
//!   mover-excluded living OPEN pile), `/pause` prepends PLANNED, and
//!   `/complete`/`/discard` prepend their terminal pile. Already in the
//!   landing status → no re-rank (stop/pause still log; complete/discard
//!   are the idempotent 200 no-op). `start_task` never ranks.
//! - `complete_task`/`discard_task` PATCH the latest started event only while
//!   the task is still `IN_PROGRESS` (the `stopped` log then precedes the
//!   terminal log), then set the terminal status. Any other pre-status —
//!   `OPEN`, `PLANNED`, `WAITING`, or terminal → terminal — is status +
//!   terminal log only: no Google write, no `stopped` log, and no focus
//!   clear. **Status is the lock**: a living timer exists only while the task
//!   is IN_PROGRESS, so a leftover event window in the cache never triggers a
//!   write.
//!   `complete_or_discard` is the one implementation — `/complete`,
//!   `/discard`, and `/move` into a terminal status all run it. Repeating the
//!   same terminal action is an idempotent 200 no-op.
//! - **Nothing is terminal** (ADR 0002): start on COMPLETED/DISCARDED is
//!   allowed — a NEW calendar event opens and history stays. Stop/pause on a
//!   COMPLETED/DISCARDED task stay invalid as verbs; reopen is the path back.
//!   Missing/other-user/soft-deleted tasks are 404.
//! - Every transition appends to `task_logs` (an audit trail, not a
//!   timesheet): `started|stopped|paused|completed|discarded` plus the move
//!   verbs `planned|unplanned|reopened|handed_off`.
//! - The `*/2` elongate cron ([`run_elongate_cron`]) grows every living
//!   IN_PROGRESS task's event end to `max(current, ceil-5min(now + 5min)` in
//!   the event calendar's TZ) so the live calendar block never looks
//!   finished. Never shrink (the exit verbs snap the end back to actuals on
//!   close — that may shrink and is correct), never recreate a missing
//!   event, never touch status: IN_PROGRESS is a pile the cron grows one
//!   event per row.
//!
//! Move ([`move_task`], ADR 0002 § Move API): the board drop dispatches the
//! transition matrix (start/stop/pause/complete/discard/plan/unplan/reopen/
//! reorder — the exit legs run the INNER unplaced helpers, so a pause via
//! `/move` is never double-placed), then places the task at `sort_order` in
//! the target status (peer shifts never touch `updated_at`, and the source
//! column is never compacted).
//! Omitted `sort_order` = no drop position: the server applies the column
//! default ([`default_move_rank`]) — OPEN/PLANNED append except a pause
//! prepends, Done/Discarded/In Progress prepend; same-status omit is a no-op.
//! A same-status cross-card drag (including IN_PROGRESS → IN_PROGRESS with a
//! rank) is a pure reorder — In Progress is a real pile, not a singleton.
//!
//! Agenda (ADR 0007, amended by ADR 0010; status and date are decoupled): a
//! task owns **one** agenda row. Its `local_date` is scheduling intent; the
//! task's **status** is workflow. A row is **dated** when `local_date <
//! planning_horizon_date(today)` (today + 10 years) and **undated/warehoused**
//! when it is at/after that line.
//!
//! Status-only transitions **never move a dated row**: start, stop, pause,
//! complete, discard, plan, unplan, reopen, hand-off, terminal → terminal, and
//! raw timer verbs all leave an existing dated row's `local_date` and
//! `sort_order` untouched. A transition that finds **no row at all** inserts
//! its target status default: `OPEN`/`PLANNED` the backlog sentinel (civil
//! today + 50 years via [`crate::agenda::backlog_local_date`]),
//! `IN_PROGRESS`/`WAITING`/`COMPLETED`/`DISCARDED` civil today (a
//! terminal → `PLANNED` reopen dates a rowless or undated task today too).
//! An **undated** row is dated today only when the target is
//! `IN_PROGRESS`, `WAITING`, `COMPLETED`, or `DISCARDED`; targets `OPEN` and
//! `PLANNED` leave it undated. Terminal → terminal never inserts or moves a
//! row (ADR 0006: a terminal task needs no agenda row until reopened). This is
//! "dating an undated task", not moving a date — see
//! [`date_undated_task_on_today`] and
//! [`ensure_task_row_on_backlog_if_missing`].
//!
//! Explicit date actions keep their own semantics: `reschedule {date}`,
//! `reschedule {backlog: true}`, `reschedule {unschedule: true}`,
//! `move-day-to-today`, create, and delete may still place or remove the row
//! (reschedule may flip `OPEN` → `PLANNED`; that is a date action, not a
//! status-only move). Placement is **best-effort** and runs after the
//! status/log writes: the `*/15` fill inserts a missing row and dates a
//! warehoused `IN_PROGRESS`/`WAITING` row, but it never moves a dated row —
//! including a dated `OPEN` row that `move-day-to-today` deliberately placed.
//! A 500 on an already-committed transition would make the client retry a
//! write that landed (and can never repair a half-written Google log).

use std::collections::HashMap;

use thiserror::Error;

use crate::agenda::{
    backlog_local_date, place_task_row_on_date, planning_horizon_date, user_today,
    validate_move_date, AgendaError, AGENDA_KIND_TASK,
};
use crate::calendar::{create_event, patch_event, CalendarError};
use crate::categories::{
    classify, classify_detailed, ensure_taxonomy, first_matching_index, first_matching_pattern,
    CalendarScope,
    CategoryWithPatterns, ClassifyOutcome,
};
use crate::config::OAuthConfig;
use crate::models::{
    AgendaItem, CalendarEvent, NewAgendaItem, NewEventInput, NewTask, NewTaskInput, NewTaskLog,
    Task, TaskCategory, TaskCategoryPattern, UpdateTask,
};
use crate::oauth::HttpClient;
use crate::pattern_gen::{emit_affixes, fill_regex, split_hole};
use crate::repo::{
    AgendaItemRepo, CalendarEventOperationRepo, CalendarEventRepo, CalendarRepo, RepoError,
    TaskCategoryRepo, TaskListRepo, TaskLogRepo, TaskRepo, TokenRepo, UserRepo,
};
use crate::time::{
    ceil_5min_unix_in_zone, nearest_minute_unix, rfc3339_to_unix_secs, unix_secs_to_rfc3339,
};
use crate::token::{refresh_if_needed, GoogleAccess};

/// Default planned duration for a new task, in minutes.
pub const DEFAULT_DURATION_MINUTES: i64 = 15;
/// Fixed initial Google event window on start, in minutes. Independent of
/// `task.duration_minutes`, which is only a planned estimate on the card.
pub const START_EVENT_MINUTES: i64 = 15;
/// Minimum planned duration, in minutes.
pub const MIN_DURATION_MINUTES: i64 = 1;
/// The status every created task gets.
pub const TASK_STATUS_OPEN: &str = "OPEN";
/// A running task — **a column, not the one-running-task lock**: any number
/// of living tasks may carry this status at once, and a start never 409s on
/// it. The elongate cron grows one event per IN_PROGRESS row.
pub const TASK_STATUS_IN_PROGRESS: &str = "IN_PROGRESS";
/// A finished task.
pub const TASK_STATUS_COMPLETED: &str = "COMPLETED";
/// A discarded task.
pub const TASK_STATUS_DISCARDED: &str = "DISCARDED";
/// A paused task sitting in the Planned pile — `pause` lands here since the
/// board slice, not back in Backlog.
pub const TASK_STATUS_PLANNED: &str = "PLANNED";
/// A living task handed to someone else (an agent, ADR 0011). It holds no
/// calendar time: a hand-off from IN_PROGRESS closes the running event, focus
/// stays IN_PROGRESS-only, and the agenda row still sits on a real day.
pub const TASK_STATUS_WAITING: &str = "WAITING";

/// `task_logs.type` values (the audit trail is append-only).
pub const TASK_LOG_STARTED: &str = "started";
pub const TASK_LOG_STOPPED: &str = "stopped";
pub const TASK_LOG_PAUSED: &str = "paused";
pub const TASK_LOG_COMPLETED: &str = "completed";
pub const TASK_LOG_DISCARDED: &str = "discarded";
/// `planned`/`unplanned`/`reopened` arrive with the move endpoint (slice 2);
/// the constants exist now so the log vocabulary is complete.
pub const TASK_LOG_PLANNED: &str = "planned";
pub const TASK_LOG_UNPLANNED: &str = "unplanned";
pub const TASK_LOG_REOPENED: &str = "reopened";
/// Written on every real transition into [`TASK_STATUS_WAITING`] (ADR 0011).
/// When the hand-off started from IN_PROGRESS the row carries the closed
/// event's calendar/google ids; otherwise both are empty.
pub const TASK_LOG_HANDED_OFF: &str = "handed_off";
/// Task-focus (slice 3): opening a flagged focus segment logs `focused`;
/// closing/clearing focus logs `unfocused` (with the **continuation** event's
/// ids on a focus switch/clear, or the snapped event's ids on an exit).
pub const TASK_LOG_FOCUSED: &str = "focused";
pub const TASK_LOG_UNFOCUSED: &str = "unfocused";

/// The append rank for a new card: `max + 1`, or 0 when the pile is empty.
/// Slices 2–3 reuse this for the no-drop `/move` and timer-verb landings.
fn append_rank(max: Option<i64>) -> i64 {
    max.map(|m| m + 1).unwrap_or(0)
}

/// The column default for a no-drop `/move` (ADR 0002 § Move API): OPEN and
/// PLANNED append at `max + 1` — except a pause (`PLANNED` from
/// IN_PROGRESS), which prepends 0; every other target (IN_PROGRESS, WAITING,
/// COMPLETED, DISCARDED) prepends 0. `max` is the highest living rank of the
/// mover-excluded target pile; callers only query it when this default
/// appends (OPEN, or PLANNED not from IN_PROGRESS). The target status is
/// already validated by the caller.
fn default_move_rank(from: &str, to: &str, max: Option<i64>) -> i64 {
    match to {
        TASK_STATUS_OPEN => append_rank(max),
        TASK_STATUS_PLANNED if from == TASK_STATUS_IN_PROGRESS => 0,
        TASK_STATUS_PLANNED => append_rank(max),
        TASK_STATUS_COMPLETED
        | TASK_STATUS_DISCARDED
        | TASK_STATUS_IN_PROGRESS
        | TASK_STATUS_WAITING => 0,
        _ => 0, // status already validated
    }
}

/// Errors produced by the tasks service.
///
/// No `PartialEq`/`Eq`: the `Calendar` variant wraps
/// [`CalendarError`] (which carries non-`Eq` HTTP errors) — tests match with
/// `matches!`, never `==`.
#[derive(Debug, Clone, Error)]
pub enum TasksError {
    #[error("{0}")]
    Invalid(String),
    #[error("task not found")]
    NotFound,
    #[error("google api error: {0}")]
    GoogleApi(String),
    #[error("database error: {0}")]
    Repo(#[from] RepoError),
    #[error("calendar error: {0}")]
    Calendar(CalendarError),
}

impl From<CalendarError> for TasksError {
    fn from(err: CalendarError) -> Self {
        match err {
            CalendarError::GoogleApi(message) => TasksError::GoogleApi(message),
            // A category color that cannot snap/resolve to a cached label is
            // a caller-side 400, folded onto the tasks Invalid arm.
            CalendarError::Invalid(message) => TasksError::Invalid(message),
            // The timer only ever touches calendars it resolved itself, so a
            // NotFound/InvalidResponse/Http here is a 500-shaped surprise —
            // surface the message and let the worker pick the status.
            other => TasksError::Calendar(other),
        }
    }
}

/// `list_tasks`/`create_task` run `ensure_taxonomy`, whose errors fold into
/// [`TasksError`] (same HTTP mapping as the lists path: 400 / 404 / 500; a
/// taxonomy Conflict is a domain violation, so it surfaces as a 400 Invalid).
impl From<crate::categories::CategoriesError> for TasksError {
    fn from(err: crate::categories::CategoriesError) -> Self {
        match err {
            crate::categories::CategoriesError::Invalid(message) => TasksError::Invalid(message),
            crate::categories::CategoriesError::NotFound => TasksError::NotFound,
            crate::categories::CategoriesError::Conflict(message) => TasksError::Invalid(message),
            crate::categories::CategoriesError::Repo(err) => TasksError::Repo(err),
        }
    }
}

/// Response envelope for `GET /api/tasks`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TasksResponse {
    pub tasks: Vec<TaskView>,
}

/// Response envelope for `POST /api/tasks` and `PATCH /api/tasks/:id`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TaskResponse {
    pub task: TaskView,
}

/// Response envelope for `DELETE /api/tasks/:id`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeleteTaskResponse {
    pub success: bool,
}

/// Response envelope for the timer actions (start/stop/pause/complete/
/// discard): the fresh task view plus the Google event the action touched
/// (`None` when no event was involved, e.g. an idempotent complete or a stop
/// whose event had already been closed in Google).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TaskActionResponse {
    pub task: TaskView,
    pub event: Option<CalendarEvent>,
}

/// Request body for `POST /api/tasks/:id/move` (ADR 0002 § Move API).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct MoveTaskInput {
    /// One of `OPEN|PLANNED|IN_PROGRESS|WAITING|COMPLETED|DISCARDED` (the service
    /// validates; unknown values are 400).
    pub status: String,
    /// Absolute rank in the target status. Omitted / null = no drop
    /// position: the server applies the column default (see
    /// `default_move_rank`).
    /// With `date`, this is the position within that day instead.
    #[serde(default)]
    pub sort_order: Option<i64>,
    /// Optional agenda date (`YYYY-MM-DD`, `PLANNED`/`WAITING` targets only).
    #[serde(default)]
    pub date: Option<String>,
}

/// Response envelope for `POST /api/tasks/:id/move`: the moved task and the
/// Google event the dispatched action touched (the same
/// `TaskActionResponse` family).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MoveTaskResponse {
    pub task: TaskView,
    pub event: Option<CalendarEvent>,
}

/// Response envelope for the focus verbs (task-focus, slice 3):
/// `POST /api/tasks/:id/focus` and `DELETE /api/focus`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FocusTaskResponse {
    /// The task that now holds (POST) or has just lost (DELETE) focus. `None`
    /// on DELETE when the pointer is empty/invalid (a 200 no-op).
    pub task: Option<TaskView>,
    /// The task that lost focus to `task` on a switch; `None` on a first
    /// focus, a repair, and every DELETE.
    pub previous: Option<TaskView>,
    /// The new calendar segments created in this request (focus / unfocus /
    /// unfocused continuations, in creation order).
    pub events: Vec<CalendarEvent>,
}

/// HTTP shape of a task: every `tasks` column (minus `deleted_at`) plus the
/// **computed** category summary — the client groups tasks by `category.id`
/// without reimplementing the matcher.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TaskView {
    pub id: String,
    pub user_id: String,
    /// The stored full string — always the authority (what a PATCH round-trips).
    pub title: String,
    /// The **computed** display form: the hole split off `title` under the
    /// category's first matching pattern ("Review Q3 | Work" → "Review Q3").
    /// Never null: a patternless match (e.g. "Work"), untracked, or conflict
    /// all keep `title` verbatim.
    pub display_title: String,
    pub description: String,
    pub duration_minutes: i64,
    pub priority: String,
    pub difficulty: String,
    /// Per-user, per-status board rank (0 = front of the column). The frontend
    /// needs it to render columns in order and, later, to place drops.
    pub sort_order: i64,
    pub status: String,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
    /// **Computed** flag (never stored): `true` exactly when the task is the
    /// user's focused task — its id equals the user's `focused_task_id` pointer
    /// AND it is a living IN_PROGRESS row. Reads paint `false` everywhere when
    /// the pointer is missing or dangling; reads never write the users row.
    pub focused: bool,
    pub category: TaskCategorySummary,
    /// Set by `GET /api/tasks`, create and `/move` for non-terminal tasks;
    /// omitted for COMPLETED/DISCARDED and from every other response.
    #[serde(skip_serializing_if = "TaskAgenda::is_unloaded")]
    pub agenda: TaskAgenda,
}

fn is_terminal_status(status: &str) -> bool {
    status == TASK_STATUS_COMPLETED || status == TASK_STATUS_DISCARDED
}

/// The task's single agenda row as painted on `GET /api/tasks`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TaskAgendaView {
    pub item_id: String,
    pub local_date: String,
    /// `local_date >= planning_horizon_date(today)` (inclusive).
    pub undated: bool,
}

/// An optionally-loaded [`TaskAgendaView`]: `Unloaded` serializes the key as
/// absent, `Loaded(None)` as `null`, `Loaded(Some(_))` as the object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskAgenda {
    Unloaded,
    Loaded(Option<TaskAgendaView>),
}

impl TaskAgenda {
    fn is_unloaded(&self) -> bool {
        matches!(self, TaskAgenda::Unloaded)
    }

    pub fn loaded(agenda: Option<TaskAgendaView>) -> Self {
        TaskAgenda::Loaded(agenda)
    }
}

impl serde::Serialize for TaskAgenda {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            TaskAgenda::Unloaded => serializer.serialize_unit(),
            TaskAgenda::Loaded(value) => serde::Serialize::serialize(value, serializer),
        }
    }
}

fn agenda_view_for(row: &AgendaItem, horizon: &str) -> TaskAgendaView {
    TaskAgendaView {
        item_id: row.id.clone(),
        local_date: row.local_date.clone(),
        undated: row.local_date.as_str() >= horizon,
    }
}

/// Best-effort agenda field for write responses: terminal tasks and any
/// failed read degrade to `Unloaded` so the committed write never 500s.
async fn agenda_for_task(
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    user_id: &str,
    task: &Task,
    now_unix: i64,
) -> TaskAgenda {
    if is_terminal_status(&task.status) {
        return TaskAgenda::Unloaded;
    }
    let (today, row) = futures::join!(
        user_today(calendars, user_id, now_unix),
        agenda_repo.get_by_ref(user_id, AGENDA_KIND_TASK, &task.id),
    );
    let (Ok((today, _time_zone)), Ok(row)) = (today, row) else {
        return TaskAgenda::Unloaded;
    };
    let Ok(horizon) = planning_horizon_date(&today) else {
        return TaskAgenda::Unloaded;
    };
    TaskAgenda::loaded(row.as_ref().map(|row| agenda_view_for(row, &horizon)))
}

async fn with_agenda(
    view: TaskView,
    task: &Task,
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    user_id: &str,
    now_unix: i64,
) -> TaskView {
    let mut view = view;
    view.agenda = agenda_for_task(agenda_repo, calendars, user_id, task, now_unix).await;
    view
}

/// Slimmer category attached to a [`TaskView`]: the fields the Lists page
/// needs to show a task under its category (full `CategoryView` pulls in the
/// pattern rows, which a task list does not need).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TaskCategorySummary {
    pub id: String,
    pub title: String,
    pub slug: String,
    /// Stored column; `None` for children and `untracked`.
    pub list_id: Option<String>,
    /// Root's own `list_id`, or the parent root's `list_id` for children.
    pub inherited_list_id: Option<String>,
    pub is_untracked: bool,
    pub color: String,
}

/// All living categories plus the matcher set built from their patterns, in
/// one round-trip pair (list + bulk patterns) — the unit of work for every
/// classify here.
struct Taxonomy {
    categories: Vec<TaskCategory>,
    matchers: Vec<CategoryWithPatterns>,
}

/// Lists the user's living tasks with their computed category summaries.
///
/// Seeding: like `list_lists`, this runs `ensure_taxonomy` (when the user has
/// zero living lists OR zero living categories) so a tasks-only client still
/// has a matcher. The count-gate keeps the sequential first-visit order
/// (lists → categories → tasks) safe: by the time the frontend's third fetch
/// lands, taxonomy exists and this is a no-op.
///
/// A task whose title now classifies as `untracked` (e.g. the user deleted the
/// matching pattern) is still returned, with the `untracked` summary attached
/// — never a 400 from a read.
///
/// `focused_task_id` is the caller's pointer into this user's focus lock; it
/// only downgrades the painted `focused` flag — reads never write the users row.
pub async fn list_tasks(
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    user_id: &str,
    now_unix: i64,
    focused_task_id: Option<&str>,
) -> Result<TasksResponse, TasksError> {
    Ok(load_tasks_snapshot(
        list_repo,
        category_repo,
        task_repo,
        agenda_repo,
        calendars,
        user_id,
        now_unix,
    )
    .await?
    .into_response(focused_task_id))
}

/// Everything [`list_tasks`] reads, so a caller can run the independent
/// `users` read (for `focused_task_id`) concurrently and paint afterwards with
/// [`TasksSnapshot::into_response`].
pub struct TasksSnapshot {
    taxonomy: Taxonomy,
    tasks: Vec<Task>,
    agenda_by_task: HashMap<String, TaskAgendaView>,
}

impl TasksSnapshot {
    /// Paints every task (category summary, display title, focused flag,
    /// agenda row). Pure: the regexes were compiled once when the taxonomy
    /// loaded.
    pub fn into_response(self, focused_task_id: Option<&str>) -> TasksResponse {
        let views = self
            .tasks
            .iter()
            .map(|task| {
                let mut view = to_view(task, &self.taxonomy, focused_task_id);
                if !is_terminal_status(&task.status) {
                    view.agenda = TaskAgenda::loaded(self.agenda_by_task.get(&task.id).cloned());
                }
                view
            })
            .collect();
        TasksResponse { tasks: views }
    }
}

/// Loads the seeded taxonomy, the user's tasks, and civil today concurrently
/// (see [`list_tasks`] for the seeding rules), then batches every task's
/// agenda row. The tasks read does not depend on the taxonomy; a first-visit
/// seed only ever coexists with zero tasks.
pub async fn load_tasks_snapshot(
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    user_id: &str,
    now_unix: i64,
) -> Result<TasksSnapshot, TasksError> {
    let (taxonomy, tasks, today) = futures::join!(
        load_taxonomy_seeded(list_repo, category_repo, user_id),
        task_repo.list_by_user_id(user_id),
        user_today(calendars, user_id, now_unix),
    );
    let taxonomy = taxonomy?;
    let tasks = tasks?;
    let (today, _time_zone) = today.map_err(placement_error)?;
    let horizon = planning_horizon_date(&today).map_err(placement_error)?;

    // Terminal tasks pile up forever; skipping them keeps this to a few chunks.
    let ref_ids: Vec<String> = tasks
        .iter()
        .filter(|task| !is_terminal_status(&task.status))
        .map(|task| task.id.clone())
        .collect();
    let mut row_by_ref = HashMap::new();
    for item in agenda_repo
        .list_by_refs(user_id, AGENDA_KIND_TASK, &ref_ids)
        .await?
    {
        if item.user_id != user_id || item.kind != AGENDA_KIND_TASK {
            continue;
        }
        row_by_ref.entry(item.ref_id.clone()).or_insert(item);
    }
    let agenda_by_task = row_by_ref
        .into_iter()
        .map(|(task_id, row)| (task_id, agenda_view_for(&row, &horizon)))
        .collect();

    Ok(TasksSnapshot {
        taxonomy,
        tasks,
        agenda_by_task,
    })
}

/// Response envelope for the classify endpoint. The status line states
/// drive the TaskModal: matched → "Files to ● X"; untracked(conflict=false)
/// → "No category matches — Save will fail"; untracked(conflict=true) →
/// "Matches A and B — be more specific" (categories names them).
///
/// Every variant carries the chrome and the two views the modal needs:
/// `prefix`/`suffix` are the fixed text around the title's slot (empty when
/// there is none), `persist_title` is what a save would store (a filled
/// string we guarantee files to the category), and `display_title` is what
/// the input shows (`""` when the hole is untouched, so the FE disables
/// Save on it).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum ClassifyResponse {
    Matched {
        category: TaskCategorySummary,
        prefix: String,
        suffix: String,
        persist_title: String,
        display_title: String,
    },
    /// `conflict: true` when several categories matched (names them in
    /// `categories`); `false` when nothing matched (including the no-hole
    /// locked categories). The untracked sink can never match (it has no
    /// patterns), so it never appears here.
    Untracked {
        conflict: bool,
        categories: Vec<TaskCategorySummary>,
        prefix: String,
        suffix: String,
        persist_title: String,
        display_title: String,
    },
}

/// Classifies a title against the user's taxonomy for the modal's blur
/// preview. A read — never writes task rows.
///
/// `title` is always passed (the caller may send `""`); it is trimmed.
/// `category_id` optionally locks the classification to one category:
///
/// - **No lock** (`None`): a blank title is 400 (same rule as create).
///   0 matches → `Untracked { conflict: false }`; 1 match → `Matched`,
///   unless the match is the `untracked` sink (impossible per the locked
///   rules; checked defensively like `to_view`) — then
///   `Untracked { conflict: false }`; 2+ matches →
///   `Untracked { conflict: true }` naming every match. A `Matched` carries
///   the affixes split from the first matching pattern's hole (no chrome and
///   the title as display when the pattern has no hole).
/// - **Locked** (`Some(id)`): `id` must resolve to a living, non-untracked
///   category of this user — a missing / other-user / untracked id is
///   `Invalid("category not found")`, deliberately NOT `NotFound` (the worker
///   maps that to "task not found"). A blank title is allowed and previews
///   the category's canonical chrome. A title that already uniquely files to
///   the category is kept as-is (identity); otherwise it is filled into the
///   category's first hole-bearing pattern. A category with no hole to fill
///   reports `Untracked { conflict: false }` for a title that does not file.
pub async fn classify_title(
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    user_id: &str,
    title: &str,
    category_id: Option<&str>,
) -> Result<ClassifyResponse, TasksError> {
    let title = title.trim().to_string();
    // Same count-gated load as create: seed on first visit, then read.
    let taxonomy = load_taxonomy_seeded(list_repo, category_repo, user_id).await?;

    let Some(lock) = category_id else {
        return classify_unlocked(&title, &taxonomy);
    };

    // Resolve the lock in the user's living taxonomy (`load_taxonomy` already
    // filtered `list_by_user_id`, so another user's id is simply absent). The
    // untracked sink is not a valid lock target.
    let category = taxonomy
        .categories
        .iter()
        .find(|category| category.id == lock && !category.is_untracked)
        .ok_or_else(|| TasksError::Invalid("category not found".to_string()))?;
    let matcher = taxonomy
        .matchers
        .iter()
        .find(|matcher| matcher.category_id == category.id)
        .expect("load_taxonomy builds a matcher for every category");
    classify_locked(&title, category, matcher, &taxonomy)
}

/// The no-lock classify rules (rule 1): the pre-slice behavior plus the
/// affix/persist/display fields. `title` is trimmed and must be non-blank.
fn classify_unlocked(title: &str, taxonomy: &Taxonomy) -> Result<ClassifyResponse, TasksError> {
    if title.is_empty() {
        return Err(TasksError::Invalid("title must not be empty".to_string()));
    }
    let detail = classify_detailed(title, CalendarScope::Ignore, &taxonomy.matchers);
    let response = match detail.matched.len() {
        0 => untracked(title, false, Vec::new()),
        1 => {
            let id = &detail.matched[0];
            let category = taxonomy
                .categories
                .iter()
                .find(|category| &category.id == id);
            match category {
                Some(category) if !category.is_untracked => {
                    let matcher = taxonomy
                        .matchers
                        .iter()
                        .find(|matcher| &matcher.category_id == id)
                        .expect("load_taxonomy builds a matcher for every category");
                    let (prefix, suffix, display) = split_affixes(title, matcher);
                    ClassifyResponse::Matched {
                        category: summary_for(category, &taxonomy.categories),
                        prefix,
                        suffix,
                        persist_title: title.to_string(),
                        display_title: display,
                    }
                }
                // The sink (or a vanished category — impossible in one run,
                // but never panic on a read): report no match.
                _ => untracked(title, false, Vec::new()),
            }
        }
        _ => untracked(
            title,
            true,
            detail
                .matched
                .iter()
                .filter_map(|id| {
                    taxonomy
                        .categories
                        .iter()
                        .find(|category| &category.id == id)
                        // The sink cannot match (no patterns); skip it
                        // defensively so a conflict never names it.
                        .filter(|category| !category.is_untracked)
                        .map(|category| summary_for(category, &taxonomy.categories))
                })
                .collect(),
        ),
    };
    Ok(response)
}

/// The locked classify rules (rule 2): the title (possibly blank) is filed
/// into the locked category — identity when it already files, otherwise the
/// first hole of the category's first hole-bearing pattern.
fn classify_locked(
    title: &str,
    category: &TaskCategory,
    matcher: &CategoryWithPatterns,
    taxonomy: &Taxonomy,
) -> Result<ClassifyResponse, TasksError> {
    let summary = summary_for(category, &taxonomy.categories);

    // Identity path: a non-blank title that already uniquely files to C keeps
    // its exact spelling — persist = title — with the affixes as ACTUALLY
    // spelled under C's first matching pattern ("… | SpicyHome" stays compact,
    // never re-emitted as " | Spicy Home").
    let unique_to_c = !title.is_empty()
        && matches!(
            classify(title, CalendarScope::Ignore, &taxonomy.matchers),
            ClassifyOutcome::Matched { category_id } if category_id == category.id
        );
    if unique_to_c {
        let (prefix, suffix, display) = split_affixes(title, matcher);
        return Ok(ClassifyResponse::Matched {
            category: summary,
            prefix,
            suffix,
            persist_title: title.to_string(),
            display_title: display,
        });
    }

    // C's FIRST hole-bearing pattern, walked in stored vec order (= the repo's
    // `sort_order`); a pattern is hole-bearing iff `emit_affixes` returns
    // `Some`. An invalid stored regex is skipped, exactly like matching.
    let hole_pattern = matcher.patterns.iter().find(|pattern| {
        matches!(emit_affixes(&pattern.regex), Ok(Some(_)))
    });
    let Some(pattern) = hole_pattern else {
        // A no-hole category outside the identity case has nothing to file the
        // title into: report untracked with the title as-is.
        return Ok(untracked(title, false, Vec::new()));
    };

    // The guaranteed chrome — the `find` above only kept hole-bearing
    // patterns whose affixes emit cleanly.
    let (prefix, suffix) = emit_affixes(&pattern.regex)
        .ok()
        .flatten()
        .expect("hole-bearing patterns always emit affixes");

    if title.is_empty() {
        // Blank + lock + hole: preview the canonical chrome. persist is the
        // chrome itself and display is "" so the FE disables Save until the
        // hole is filled.
        let preview = format!("{prefix}{suffix}");
        return Ok(if files_to(&preview, category, &taxonomy.matchers) {
            ClassifyResponse::Matched {
                category: summary,
                prefix,
                suffix,
                persist_title: preview,
                display_title: String::new(),
            }
        } else {
            untracked_with(&preview, false, Vec::new(), prefix, suffix)
        });
    }

    // Non-blank title outside the identity case: fill C's first hole with it.
    // A fill failure (e.g. a newline in a default `.` hole) is a 400 carrying
    // the fill engine's message.
    let persist_title = fill_regex(&pattern.regex, title)
        .map_err(|err| TasksError::Invalid(err.to_string()))?;

    // Actual chrome: the filled string always lies in L(P), so split it at the
    // hole for the real spelling — a title already in L(P) round-trips.
    let (split_prefix, split_suffix, hole) = match split_hole(&pattern.regex, &persist_title) {
        Ok(split) => (split.prefix, split.suffix, split.hole),
        // Defensive: the fill always matches its pattern, so NoMatch/NoHole
        // here is unreachable — degrade to identity chrome.
        Err(_) => (String::new(), String::new(), persist_title.clone()),
    };

    // Confirm the filled title files to C; a cross-tree overlap (a sibling or
    // other category that also matches) reports as an untracked conflict
    // naming the actual categories.
    if files_to(&persist_title, category, &taxonomy.matchers) {
        Ok(ClassifyResponse::Matched {
            category: summary,
            prefix: split_prefix,
            suffix: split_suffix,
            persist_title,
            display_title: hole,
        })
    } else {
        let detail = classify_detailed(&persist_title, CalendarScope::Ignore, &taxonomy.matchers);
        let conflicting: Vec<TaskCategorySummary> = detail
            .matched
            .iter()
            .filter_map(|id| {
                taxonomy
                    .categories
                    .iter()
                    .find(|entry| entry.id == *id)
                    .filter(|entry| !entry.is_untracked)
                    .map(|entry| summary_for(entry, &taxonomy.categories))
            })
            .collect();
        Ok(untracked_with(
            &persist_title,
            !detail.matched.is_empty(),
            conflicting,
            split_prefix,
            split_suffix,
        ))
    }
}

/// Whether `title` uniquely classifies to `category` (the reduced match set is
/// exactly this one category).
fn files_to(title: &str, category: &TaskCategory, matchers: &[CategoryWithPatterns]) -> bool {
    matches!(
        classify(title, CalendarScope::Ignore, matchers),
        ClassifyOutcome::Matched { category_id } if category_id == category.id
    )
}

/// The chrome around `title` as ACTUALLY spelled under the first matching
/// pattern of `matcher`, returned as `(prefix, suffix, display)` — `display`
/// is the text the hole absorbed. A missing pattern, a hole-less pattern
/// (`NoHole`), or a defensive non-match (`NoMatch`) all degrade to no chrome
/// with the title itself as the display value.
fn split_affixes(title: &str, matcher: &CategoryWithPatterns) -> (String, String, String) {
    let Some(index) = first_matching_index(title, CalendarScope::Ignore, matcher) else {
        return (String::new(), String::new(), title.to_string());
    };
    // Cached per pattern on the matcher: the HIR parse + anchored regexes are
    // built once per request, not once per task.
    match matcher.split_hole_at(index, title) {
        Ok(split) => (split.prefix, split.suffix, split.hole),
        Err(_) => (String::new(), String::new(), title.to_string()),
    }
}

/// An `Untracked` response with no chrome and the title as both views (the
/// no-lock untracked cases carry no pattern to split on).
fn untracked(title: &str, conflict: bool, categories: Vec<TaskCategorySummary>) -> ClassifyResponse {
    untracked_with(title, conflict, categories, String::new(), String::new())
}

/// An `Untracked` response with explicit chrome (used by the locked path
/// fallbacks, where a real preview might exist). `display` stays the title:
/// an untracked result has no hole to show.
fn untracked_with(
    title: &str,
    conflict: bool,
    categories: Vec<TaskCategorySummary>,
    prefix: String,
    suffix: String,
) -> ClassifyResponse {
    ClassifyResponse::Untracked {
        conflict,
        categories,
        prefix,
        suffix,
        persist_title: title.to_string(),
        display_title: title.to_string(),
    }
}

// ──────────────────────────────────────────
// Agenda placement: one row per task, dated or on the backlog sentinel (ADR 0007)
// ──────────────────────────────────────────

/// Places the task's single agenda row on `local_date`, appended at the pile's
/// `max + 1`.
///
/// - No row → insert one on `local_date` at the append rank (`max + 1`, else
///   0). `insert` is `INSERT OR IGNORE`: a racing duplicate returns the
///   stored row, whose rank stands. The partial unique index
///   (`idx_agenda_items_one_per_task`) can swallow the insert the same way,
///   handing back the row that already sits on **another** day — that row
///   then falls through to the relocate path below, so the result is still
///   one row, on `local_date`.
/// - A row already on `local_date` → `Ok(())` with `local_date` and
///   `sort_order` untouched (appending never reshuffles that pile's existing
///   ranks).
/// - A row on any other date → [`AgendaItemRepo::set_local_date`] to
///   `local_date` at `max + 1`: the row itself travels (one row per task,
///   migration 0018), no second row is inserted, and the destination's peers
///   keep their ranks.
async fn place_task_on(
    agenda_repo: &dyn AgendaItemRepo,
    user_id: &str,
    task_id: &str,
    local_date: &str,
) -> Result<(), TasksError> {
    let item = match agenda_repo
        .get_by_ref(user_id, AGENDA_KIND_TASK, task_id)
        .await?
    {
        Some(item) => item,
        None => {
            let sort_order = append_rank(agenda_repo.max_sort_order(user_id, local_date).await?);
            // The returned row is the stored one: an insert the index
            // swallowed gives back the row on its existing (other) day.
            agenda_repo
                .insert(NewAgendaItem {
                    user_id: user_id.to_string(),
                    local_date: local_date.to_string(),
                    kind: AGENDA_KIND_TASK.to_string(),
                    ref_id: task_id.to_string(),
                    sort_order,
                })
                .await?
        }
    };
    if item.local_date == local_date {
        return Ok(());
    }
    let sort_order = append_rank(agenda_repo.max_sort_order(user_id, local_date).await?);
    agenda_repo
        .set_local_date(&item.id, local_date, sort_order)
        .await?;
    Ok(())
}

/// Maps an agenda-layer surprise on a task lifecycle path: repository errors
/// stay [`TasksError::Repo`]; every other agenda error (a calendar read above
/// all) is a caller-side failure here — the agenda's own 400/404/502 mapping
/// belongs to its endpoints.
fn placement_error(err: AgendaError) -> TasksError {
    match err {
        AgendaError::Repo(err) => TasksError::Repo(err),
        other => TasksError::Invalid(other.to_string()),
    }
}

/// Puts the task's single agenda row on the **backlog date** — civil today +
/// 50 years ([`backlog_local_date`], ADR 0007).
///
/// `OPEN` is the Board's Backlog column and a rowless `OPEN`/`PLANNED` task
/// sits far in the future, out of the day stream. Called by create (which
/// always stores `OPEN`) and by
/// [`ensure_task_row_on_backlog_if_missing`] for a status transition that
/// finds no row; it is no longer a status-move retarget. Same mechanics as
/// [`place_task_on`]: one row, appended on arrival, a row already on the
/// backlog date is a no-op, and a failure is the caller's to swallow.
pub(crate) async fn place_task_on_backlog(
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
) -> Result<(), TasksError> {
    let (today, _time_zone) = user_today(calendars, user_id, now_unix)
        .await
        .map_err(placement_error)?;
    let backlog = backlog_local_date(&today).map_err(placement_error)?;
    place_task_on(agenda_repo, user_id, task_id, &backlog).await
}

/// Dates an **undated** task on civil today — the status/date decoupling rule.
/// Today is the user's ONE today: the civil date of `now_unix` in the primary
/// Google calendar's IANA `time_zone` ([`crate::agenda::user_today`]), never a
/// UTC computation here and never the browser.
///
/// A task's agenda row carries scheduling intent; its status is workflow. A
/// row below the 10-year planning horizon
/// ([`planning_horizon_date`]) is **dated** and this helper leaves it
/// byte-for-byte alone: no date change, no rank churn, no `updated_at` bump.
/// A row at/after the horizon is **undated** (warehoused) and is dated today,
/// appended; a missing row is inserted on today, appended. This is "dating an
/// undated task", never moving a real date. The writes are direct
/// (`set_local_date` / `INSERT OR IGNORE`) — this helper never re-reads and
/// relocates a row that another request changed in between.
///
/// Used by every status transition whose target is `IN_PROGRESS`, `WAITING`,
/// `COMPLETED`, or `DISCARDED`: start, a hand-off, complete/discard, reopen →
/// `PLANNED` (from a terminal status), and the move matrix. Idempotent.
pub(crate) async fn date_undated_task_on_today(
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
) -> Result<(), TasksError> {
    let (today, _time_zone) = user_today(calendars, user_id, now_unix)
        .await
        .map_err(placement_error)?;
    let horizon = planning_horizon_date(&today).map_err(placement_error)?;
    if let Some(row) = agenda_repo
        .get_by_ref(user_id, AGENDA_KIND_TASK, task_id)
        .await?
    {
        if row.local_date.as_str() < horizon.as_str() {
            // A real dated row is the user's scheduling intent: status moves
            // never touch it.
            return Ok(());
        }
        // Undated row: date it, but write the date directly instead of going
        // through `place_task_on` (which re-reads and could relocate a row a
        // racing request changed in between).
        let sort_order = append_rank(agenda_repo.max_sort_order(user_id, &today).await?);
        agenda_repo
            .set_local_date(&row.id, &today, sort_order)
            .await?;
        return Ok(());
    }
    // No row: insert one on today. `insert` is `INSERT OR IGNORE`, so a racing
    // duplicate returns the stored row and is never relocated.
    let sort_order = append_rank(agenda_repo.max_sort_order(user_id, &today).await?);
    agenda_repo
        .insert(NewAgendaItem {
            user_id: user_id.to_string(),
            local_date: today,
            kind: AGENDA_KIND_TASK.to_string(),
            ref_id: task_id.to_string(),
            sort_order,
        })
        .await?;
    Ok(())
}

/// Inserts the task's single agenda row on the **backlog date** when the task
/// has **no** row at all; an existing row is left byte-for-byte alone.
///
/// Status transitions never retarget an existing row (dated or undated) to
/// the sentinel — this only preserves the "one row per living task" invariant
/// for a rowless task landing in `OPEN` or `PLANNED`, whose status default is
/// the warehouse. Deliberately **not** [`place_task_on_backlog`] directly:
/// that primitive always retargets the sentinel and would move a dated row.
/// The no-row path writes a direct `INSERT OR IGNORE` at the append rank, so a
/// row that appeared concurrently is returned by the index and never moved.
pub(crate) async fn ensure_task_row_on_backlog_if_missing(
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
) -> Result<(), TasksError> {
    if agenda_repo
        .get_by_ref(user_id, AGENDA_KIND_TASK, task_id)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let (today, _time_zone) = user_today(calendars, user_id, now_unix)
        .await
        .map_err(placement_error)?;
    let backlog = backlog_local_date(&today).map_err(placement_error)?;
    // Direct `INSERT OR IGNORE`: a racing duplicate returns the stored row and
    // is never relocated. Never call `place_task_on` from this helper — it
    // re-reads and would retarget an existing row.
    let sort_order = append_rank(agenda_repo.max_sort_order(user_id, &backlog).await?);
    agenda_repo
        .insert(NewAgendaItem {
            user_id: user_id.to_string(),
            local_date: backlog,
            kind: AGENDA_KIND_TASK.to_string(),
            ref_id: task_id.to_string(),
            sort_order,
        })
        .await?;
    Ok(())
}

/// Plans a task onto the real day a reschedule targets (ADR 0007): the
/// task-status half of `POST /api/agenda/items/:id/reschedule`, kept here so
/// it shares the private `/move` machinery ([`local_transition`],
/// [`place_at`]) instead of re-implementing the transition.
///
/// | current status | effect |
/// | --- | --- |
/// | `OPEN` | [`local_transition`] to `PLANNED` with a `planned` log, then the Planned-column append (mover-excluded `max + 1` — no client rank) |
/// | `PLANNED` | `Ok(())`: already planned, no log and no board re-rank |
/// | `WAITING` | `Ok(())`: stays `WAITING` (ADR 0011 — the row moves, the status does not), no log and no board re-rank |
/// | `IN_PROGRESS` | 400 `cannot reschedule an in_progress task` (pause first). No write. |
/// | `COMPLETED` / `DISCARDED` | 400 `cannot reschedule a terminal task`. No write. |
///
/// Missing / other-user / soft-deleted → [`TasksError::NotFound`]. The agenda
/// row itself is the caller's to place: this helper never touches the
/// membership table.
pub(crate) async fn plan_task_for_reschedule(
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
) -> Result<(), TasksError> {
    let Some(task) = task_repo.get_by_id(task_id).await? else {
        return Err(TasksError::NotFound); // missing / soft-deleted
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    match task.status.as_str() {
        TASK_STATUS_PLANNED | TASK_STATUS_WAITING => Ok(()),
        TASK_STATUS_OPEN => {
            local_transition(
                task_repo,
                logs,
                user_id,
                task_id,
                TASK_STATUS_PLANNED,
                TASK_LOG_PLANNED,
                now_unix,
            )
            .await?;
            // The real status change also lands the card in the Planned
            // column the way an omitted-rank `/move` does: append over the
            // mover-excluded pile (the mover's leftover OPEN rank never
            // inflates its own target).
            let rank = append_rank(
                task_repo
                    .max_sort_order(user_id, TASK_STATUS_PLANNED, Some(task_id))
                    .await?,
            );
            place_at(task_repo, user_id, task_id, TASK_STATUS_PLANNED, rank).await?;
            Ok(())
        }
        TASK_STATUS_IN_PROGRESS => Err(TasksError::Invalid(
            "cannot reschedule an in_progress task".to_string(),
        )),
        TASK_STATUS_COMPLETED | TASK_STATUS_DISCARDED => Err(TasksError::Invalid(
            "cannot reschedule a terminal task".to_string(),
        )),
        other => Err(TasksError::Invalid(format!(
            "cannot reschedule a {other} task"
        ))),
    }
}

/// Returns a task to `OPEN` for a backlog drop (ADR 0007): the task-status
/// half of `POST /api/agenda/items/:id/reschedule { backlog: true }`. Same
/// shape as [`plan_task_for_reschedule`].
///
/// | current status | effect |
/// | --- | --- |
/// | `PLANNED` | [`local_transition`] to `OPEN` with an `unplanned` log, then the Open-column append (mover-excluded `max + 1`) |
/// | `OPEN` | `Ok(())`: already Backlog, no log and no board re-rank |
/// | `WAITING` | 400 `cannot move a waiting task to the backlog` (ADR 0011: reaching the backlog requires a status change — shelve it on the Board). No write. |
/// | `IN_PROGRESS` | 400 `cannot move an in_progress task to the backlog`. No write. |
/// | `COMPLETED` / `DISCARDED` | 400 `cannot move a terminal task to the backlog`. No write. |
///
/// Missing / other-user / soft-deleted → [`TasksError::NotFound`].
pub(crate) async fn open_task_for_backlog(
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
) -> Result<(), TasksError> {
    let Some(task) = task_repo.get_by_id(task_id).await? else {
        return Err(TasksError::NotFound); // missing / soft-deleted
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    match task.status.as_str() {
        TASK_STATUS_OPEN => Ok(()),
        TASK_STATUS_PLANNED => {
            local_transition(
                task_repo,
                logs,
                user_id,
                task_id,
                TASK_STATUS_OPEN,
                TASK_LOG_UNPLANNED,
                now_unix,
            )
            .await?;
            // A real unplan appends Backlog: `max + 1` over the
            // mover-excluded Open pile (0 when it is empty).
            let rank = append_rank(
                task_repo
                    .max_sort_order(user_id, TASK_STATUS_OPEN, Some(task_id))
                    .await?,
            );
            place_at(task_repo, user_id, task_id, TASK_STATUS_OPEN, rank).await?;
            Ok(())
        }
        TASK_STATUS_IN_PROGRESS => Err(TasksError::Invalid(
            "cannot move an in_progress task to the backlog".to_string(),
        )),
        TASK_STATUS_WAITING => Err(TasksError::Invalid(
            "cannot move a waiting task to the backlog; move it to Open or Planned instead"
                .to_string(),
        )),
        TASK_STATUS_COMPLETED | TASK_STATUS_DISCARDED => Err(TasksError::Invalid(
            "cannot move a terminal task to the backlog".to_string(),
        )),
        other => Err(TasksError::Invalid(format!(
            "cannot move a {other} task to the backlog"
        ))),
    }
}

/// Creates a task (always `status = "OPEN"`).
///
/// Validation (all 400):
/// - `title` must not be blank, and must classify to a single non-untracked
///   category: 0 matches → `title does not match a category`, several matches
///   → `title matches multiple categories`, a match on the `untracked` sink →
///   `title matches untracked`.
/// - `duration_minutes` defaults to [`DEFAULT_DURATION_MINUTES`] and must be
///   at least [`MIN_DURATION_MINUTES`].
/// - `priority` defaults to `medium` and must be `high|medium|low`.
/// - `difficulty` defaults to `easy` and must be `easy|medium|hard`.
///
/// `ensure_taxonomy` runs first so the very first task of a fresh user finds
/// a seeded matcher.
///
/// Ordering: the new task **appends Backlog** — it lands at
/// `max(sort_order)+1` for the user's living OPEN rows (0 when the pile is
/// empty). Peers are left in place: create is unranked capture, so rank 0
/// stays the task that has waited longest (migration 0005 backfill).
///
/// The task's single agenda row is placed on the **backlog date** — civil
/// today + 50 years, appended — right after the insert
/// ([`place_task_on_backlog`], ADR 0007): create always stores `OPEN`, and
/// `OPEN` work lives in the backlog, not the day stream. A validation 400
/// returns before the insert and therefore never writes an agenda row.
/// Placement itself is **best-effort**: the task row is already committed, so
/// a placement failure must not 500 the create — the client would retry and
/// insert a **second** task. The `*/15` fill's
/// [`crate::agenda_fill::ensure_task_items`] inserts a missing row on the next
/// tick.
pub async fn create_task(
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    user_id: &str,
    input: &NewTaskInput,
    agenda_repo: &dyn AgendaItemRepo,
    calendars: &dyn CalendarRepo,
    now_unix: i64,
) -> Result<TaskResponse, TasksError> {
    let title = input.title.trim().to_string();
    if title.is_empty() {
        return Err(TasksError::Invalid("title must not be empty".to_string()));
    }
    let duration_minutes = input.duration_minutes.unwrap_or(DEFAULT_DURATION_MINUTES);
    if duration_minutes < MIN_DURATION_MINUTES {
        return Err(TasksError::Invalid("duration must be at least 1 minute".to_string()));
    }
    let priority = input
        .priority
        .as_deref()
        .unwrap_or("medium")
        .to_string();
    if !is_valid_priority(&priority) {
        return Err(TasksError::Invalid(
            "priority must be one of high, medium, low".to_string(),
        ));
    }
    let difficulty = input
        .difficulty
        .as_deref()
        .unwrap_or("easy")
        .to_string();
    if !is_valid_difficulty(&difficulty) {
        return Err(TasksError::Invalid(
            "difficulty must be one of easy, medium, hard".to_string(),
        ));
    }

    let lists = list_repo.list_by_user_id(user_id).await?;
    let categories = category_repo.list_by_user_id(user_id).await?;
    ensure_taxonomy(list_repo, category_repo, &lists, &categories, user_id).await?;
    let taxonomy = load_taxonomy(category_repo, user_id).await?;
    // Validates the rules; the response view re-classifies the stored title.
    resolve_category(&title, &taxonomy)?;

    // Append Backlog: the new task lands at max(sort_order)+1 (0 on an empty
    // pile). Living OPEN peers keep their ranks and `updated_at` — create is
    // unranked capture, never a peer shift. No row is excluded: the task
    // does not exist yet.
    let max = task_repo
        .max_sort_order(user_id, TASK_STATUS_OPEN, None)
        .await?;
    let task = task_repo
        .insert(NewTask {
            user_id: user_id.to_string(),
            title,
            description: input.description.as_deref().unwrap_or("").trim().to_string(),
            duration_minutes,
            priority,
            difficulty,
            sort_order: append_rank(max),
        })
        .await?;
    // Create always stores OPEN, so the task's one agenda row lands on the
    // backlog date (appended). The validation 400s above returned before the
    // insert — no task, no row.
    if let Err(_) =
        place_task_on_backlog(agenda_repo, calendars, user_id, &task.id, now_unix).await
    {
        // Best-effort: the task is committed, so a 500 would make the client
        // retry and insert a second task. The cron's `ensure_task_items`
        // inserts a MISSING row; it does not repair a half-written Google log
        // — a stale row is the lesser evil.
    }
    Ok(TaskResponse {
        task: with_agenda(
            to_view(&task, &taxonomy, None),
            &task,
            agenda_repo,
            calendars,
            user_id,
            now_unix,
        )
        .await,
    })
}

/// Updates a task's `title`/`description`/`duration_minutes`/`priority`/
/// `difficulty` (`None` = unchanged; status is never updated this slice).
///
/// - A body with nothing to update is 400.
/// - When `title` is present it must be non-blank AND uniquely match a
///   non-untracked category (same rules as create, same messages).
/// - `duration_minutes` must be >= 1 when present; `priority` must be
///   `high|medium|low` when present; `difficulty` must be
///   `easy|medium|hard` when present.
/// - A missing, soft-deleted, or another user's task is 404.
pub async fn update_task(
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    user_id: &str,
    id: &str,
    updates: &UpdateTask,
) -> Result<TaskResponse, TasksError> {
    if updates.title.is_none()
        && updates.description.is_none()
        && updates.duration_minutes.is_none()
        && updates.priority.is_none()
        && updates.difficulty.is_none()
    {
        return Err(TasksError::Invalid("nothing to update".to_string()));
    }
    if let Some(duration_minutes) = updates.duration_minutes {
        if duration_minutes < MIN_DURATION_MINUTES {
            return Err(TasksError::Invalid("duration must be at least 1 minute".to_string()));
        }
    }
    if let Some(priority) = updates.priority.as_deref() {
        if !is_valid_priority(priority) {
            return Err(TasksError::Invalid(
                "priority must be one of high, medium, low".to_string(),
            ));
        }
    }
    if let Some(difficulty) = updates.difficulty.as_deref() {
        if !is_valid_difficulty(difficulty) {
            return Err(TasksError::Invalid(
                "difficulty must be one of easy, medium, hard".to_string(),
            ));
        }
    }

    let Some(task) = task_repo.get_by_id(id).await? else {
        return Err(TasksError::NotFound);
    };
    // `get_by_id` is intentionally not user-scoped; ownership is checked here
    // so another user's task is a plain 404, never a leak.
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }

    // A new title must classify to a single non-untracked category, exactly
    // like create. The old title needs no re-validation.
    if let Some(title) = updates.title.as_deref() {
        let title = title.trim();
        if title.is_empty() {
            return Err(TasksError::Invalid("title must not be empty".to_string()));
        }
        let taxonomy = load_taxonomy(category_repo, user_id).await?;
        resolve_category(title, &taxonomy)?;
    }

    let Some(updated) = task_repo.update(id, updates).await? else {
        // Deleted between the read and the write.
        return Err(TasksError::NotFound);
    };
    let taxonomy = load_taxonomy(category_repo, user_id).await?;
    Ok(TaskResponse {
        task: to_view(&updated, &taxonomy, None),
    })
}

/// SOFT deletes a task (task-focus, slice 3).
///
/// - Missing, soft-deleted, or another user's task → [`TasksError::NotFound`]
///   (404) — ownership is never leaked.
/// - Otherwise the row is stamped with `deleted_at = now_rfc3339` and
///   `{"success": true}` is returned.
///
/// `delete_task` was session-only; it still is for a task the user's focus
/// pointer does not point at. When the deleted row **is** the focused task
/// (`users.focused_task_id == id`):
/// 1. Snap the living event (end only, no continuation, no `unfocused`
///    log — the row is gone, only the calendar chip carries the trace) via
///    `stop_running_event`, which resolves the newest focus segment through
///    the event-bearing log.
/// 2. Clear the pointer.
/// 3. Then `deleted_at`.
///
/// The worker decides the Google gate from the pointer (focused → timer gate,
/// 401 without a token); here `http`/`access` are `Option` so session-only
/// deletes keep working. The pointer is cleared **even without Google**
/// (`http`/`access` `None`) — we never want to point at a ghost — but the
/// snap itself needs the refreshable token.
///
/// Agenda (ADR 0004 amendment): only after `soft_delete` succeeds is the
/// task's agenda row removed — **every** matching row, not `LIMIT 1`
/// ([`AgendaItemRepo::delete_by_ref`]). A missing row is fine. The 404 paths
/// and a focused delete whose Google snap failed return before the delete and
/// never drop the row.
pub async fn delete_task(
    http: Option<&dyn HttpClient>,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: Option<&GoogleAccess>,
    task_repo: &dyn TaskRepo,
    user_id: &str,
    id: &str,
    now_rfc3339: &str,
    now_unix: i64,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<DeleteTaskResponse, TasksError> {
    let Some(task) = task_repo.get_by_id(id).await? else {
        return Err(TasksError::NotFound);
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    // `users.focused_task_id` is the lock — never scan events for focus.
    let user = users.get_by_id(user_id).await?;
    let is_focused = user.as_ref().and_then(|u| u.focused_task_id.as_deref()) == Some(id);

    if is_focused {
        // Snap the living event when Google is available (the worker gates
        // focused deletes on a refreshable token); the pointer is cleared even
        // without Google so a soft delete never leaves a ghost pointer.
        if let (Some(http), Some(access)) = (http, access) {
            stop_running_event(
                http,
                calendars,
                events,
                operations,
                logs,
                access,
                id,
                now_unix,
                category_repo,
                notify,
            )
            .await?;
        }
        users.set_focused_task_id(user_id, None, now_rfc3339).await?;
    }
    task_repo.soft_delete(id, now_rfc3339).await?;
    // The row is gone only after the soft delete succeeded: a focused delete
    // whose Google snap failed above returned early with the row intact.
    agenda_repo
        .delete_by_ref(user_id, AGENDA_KIND_TASK, id)
        .await?;
    Ok(DeleteTaskResponse { success: true })
}

// ──────────────────────────────────────────
// Timer (slice 4): start / stop / pause / complete / discard
// ──────────────────────────────────────────

/// The Google insert input for one task timer segment — the single mapping
/// point for task→event creates (start, focus, switch).
///
/// The event description is the task's notes, trimmed; blank notes omit the
/// `description` key from the insert payload entirely.
fn task_segment_input(
    task: &Task,
    calendar_id: String,
    color_hex: Option<String>,
    focused: bool,
    start: String,
    end: String,
) -> NewEventInput {
    let notes = task.description.trim();
    NewEventInput {
        calendar_id,
        calendar_id_explicit: true,
        summary: task.title.clone(),
        description: if notes.is_empty() {
            None
        } else {
            Some(notes.to_string())
        },
        start,
        end,
        task_id: Some(task.id.clone()),
        routine_id: None,
        occurrence_id: None,
        color_hex,
        sanctuary_focus: focused,
        // Create-time snapshot of the task's P/D — never patched later.
        priority: Some(task.priority.clone()),
        difficulty: Some(task.difficulty.clone()),
        is_all_day: None,
        start_time_zone: None,
    }
}

/// Starts a task: opens a timed Google Calendar event and marks the task
/// IN_PROGRESS. The event's summary is the task **title** exactly and carries
/// `extendedProperties.shared.sanctuary_task_id` = task UUID.
///
/// **Nothing is terminal** (ADR 0002): starting a COMPLETED/DISCARDED task is
/// allowed — a NEW event opens for the new chapter and the old logs/events
/// stay. Start on PLANNED was always allowed, so a paused task restarts.
///
/// **IN_PROGRESS is a column, not a singleton lock**: any number of living
/// tasks may be IN_PROGRESS. Starting a task that is already IN_PROGRESS is
/// a 200 no-op (`{ task, event: None }` — no new event, no log, no re-rank);
/// otherwise a NEW event opens regardless of what else is running.
///
/// Order of operations:
/// 1. Load the task — missing, soft-deleted, or another user's task → 404.
/// 2. Already IN_PROGRESS → 200 no-op (**this task only**; other running
///    tasks never gate a start).
/// 3. Classify the title (seeding the taxonomy like every other read) to pick
///    the category.
/// 4. Resolve the target calendar: `wanted` is the first non-empty of the
///    first regex-matching pattern's `google_calendar_id` (in stored
///    `sort_order`), the matched category's `google_calendar_id`, the parent
///    root's `google_calendar_id`. Use `wanted` when that calendar exists for
///    this user and is writable (`access_role` owner/writer); a missing or
///    read-only named calendar goes to the user's primary calendar, never to
///    the next inheritance slot. No writable calendar → 400.
/// 5. `create_event` on the minute grid (`T … T + START_EVENT_MINUTES` — 15,
///    independent of `task.duration_minutes` — `T = nearest_minute_unix(now)`,
///    task carrier attached).
/// 6. `tasks.status` → IN_PROGRESS and a `started` log row, both in this
///    request.
/// 7. Last, best-effort: an **undated** agenda row is dated civil today
///    ([`date_undated_task_on_today`]) — after the log, so a placement failure
///    can never skip it.
///
/// Agenda (status/date decoupling): a real start **dates an undated task on
/// civil today**; a row already below the 10-year horizon keeps its date and
/// rank. The already-IN_PROGRESS 200 no-op returns above and never moves the
/// row. A placement failure is swallowed: the status and the `started` log
/// are already committed, so the request succeeded even if the row is stale.
pub async fn start_task(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    access: &GoogleAccess,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<TaskActionResponse, TasksError> {
    let Some(task) = task_repo.get_by_id(task_id).await? else {
        return Err(TasksError::NotFound);
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    // Idempotent 200 no-op on this task: already IN_PROGRESS → no new event,
    // no log, no re-rank. Other living IN_PROGRESS tasks never block a start.
    if task.status == TASK_STATUS_IN_PROGRESS {
        let taxonomy = load_taxonomy(category_repo, user_id).await?;
        return Ok(TaskActionResponse {
            task: to_view(&task, &taxonomy, None),
            event: None,
        });
    }
    // No status gate: start on COMPLETED/DISCARDED opens a NEW event (the
    // board's reopen-by-start, ADR 0002) — history stays in the logs.

    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);
    let taxonomy = load_taxonomy_seeded(list_repo, category_repo, user_id).await?;
    let target = resolve_target_calendar(calendars, &taxonomy, &task.title, user_id).await?;

    // Timer Google writes snap to the nearest minute. The event is a fixed
    // live marker the elongate cron grows — `duration_minutes` is only a
    // planned estimate on the card and never sizes this window.
    let t_unix = nearest_minute_unix(now_unix);
    let start_rfc3339 = unix_secs_to_rfc3339(t_unix);
    let end_rfc3339 = unix_secs_to_rfc3339(t_unix + START_EVENT_MINUTES * 60);
    let output = create_event(
        http,
        calendars,
        events,
        operations,
        access,
        user_id,
        &task_segment_input(
            &task,
            target.calendar_id.clone(),
            target.color_hex,
            // Start never takes focus: the started chip is unfocused.
            false,
            start_rfc3339,
            end_rfc3339,
        ),
        now_unix,
        category_repo,
        notify,
    )
    .await?;
    let event = output.event;

    let Some(updated) = task_repo
        .set_status(&task.id, TASK_STATUS_IN_PROGRESS, &now_rfc3339)
        .await?
    else {
        return Err(TasksError::NotFound);
    };
    logs.insert(
        NewTaskLog {
            task_id: task.id.clone(),
            user_id: user_id.to_string(),
            r#type: TASK_LOG_STARTED.to_string(),
            at: now_rfc3339.clone(),
            calendar_id: Some(target.calendar_id),
            google_event_id: Some(event.google_event_id.clone()),
        },
        &now_rfc3339,
    )
    .await?;
    // Real transition only (the IN_PROGRESS no-op returned above): an
    // undated agenda row is dated civil today, appended — but only AFTER the
    // status and the `started` log are written. A dated row keeps its date.
    if let Err(_) = date_undated_task_on_today(agenda_repo, calendars, user_id, &task.id, now_unix).await {
        // Best-effort: the status and the `started` log are committed, so a
        // 500 would only make the client retry a start that landed (and the
        // retry is an already-IN_PROGRESS no-op). The cron dates a MISSING OR
        // UNDATED row; it cannot repair a half-written Google log.
    }

    Ok(TaskActionResponse {
        task: to_view(&updated, &taxonomy, None),
        event: Some(event),
    })
}

/// Stops a task: PATCHes its open event's end to now (`start + 60s` when
/// `now <= start`) and flips status back to OPEN. The status flip is
/// idempotent — when the user already closed the event in Google, stop only
/// rewrites the status and appends a `stopped` log.
///
/// Ranking (ADR 0002 § Timer verb landings): on a real transition
/// (IN_PROGRESS → OPEN) the task **appends Backlog** — `max(sort_order)+1`
/// of the living OPEN pile excluding itself, so its leftover IN_PROGRESS
/// rank never inflates the append target. Already OPEN → no re-rank.
///
/// Agenda (status/date decoupling): a **real** stop (`pre-status != OPEN` →
/// `OPEN`) keeps the task's dated agenda row exactly where it is; only a
/// rowless task gets the backlog sentinel row
/// ([`ensure_task_row_on_backlog_if_missing`]). An already-OPEN stop still
/// rewrites the status and appends a `stopped` log, but changes nothing on the
/// agenda.
pub async fn stop_task(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: &GoogleAccess,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<TaskActionResponse, TasksError> {
    stop_or_pause(
        http, calendars, events, operations, category_repo, task_repo, logs, users, access,
        user_id, task_id, now_unix, TASK_LOG_STOPPED, TASK_STATUS_OPEN, true, agenda_repo, notify,
    )
    .await
}

/// Pauses a task: identical to [`stop_task`] (the event's end is patched to
/// now) except the log row says `paused` and the status lands **PLANNED**,
/// not OPEN (ADR 0002: pause parks the task in the Planned pile). Reopening
/// later is simply Start again — start already allows PLANNED (logged
/// `started`).
///
/// Ranking (ADR 0002 § Timer verb landings): on a real transition
/// (IN_PROGRESS → PLANNED) the task **prepends Planned** (rank 0 — peers
/// shift up). Already PLANNED → no re-rank.
///
/// Agenda (status/date decoupling): pause never moves an existing agenda row —
/// a dated row keeps its date and rank, and an undated row stays undated
/// (`PLANNED` is a warehouse target). Only a rowless task gets its status
/// default row on the backlog sentinel.
pub async fn pause_task(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: &GoogleAccess,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<TaskActionResponse, TasksError> {
    stop_or_pause(
        http, calendars, events, operations, category_repo, task_repo, logs, users, access,
        user_id, task_id, now_unix, TASK_LOG_PAUSED, TASK_STATUS_PLANNED, true, agenda_repo, notify,
    )
    .await
}

/// Completes a task: while the task is still IN_PROGRESS its latest started
/// event is PATCHed shut first (a `stopped` log precedes the `completed`
/// log), then the status lands COMPLETED. From any other status this is the
/// terminal status + log only — an already-closed run keeps its end. Already
/// COMPLETED is an idempotent 200 no-op.
///
/// Ranking (ADR 0002 § Timer verb landings): on a real transition the task
/// **prepends Done** (rank 0 — peers shift up). Already COMPLETED → no re-rank.
///
/// Agenda (status/date decoupling): a real complete **dates an undated task**
/// on civil today ([`date_undated_task_on_today`]); a dated row keeps its date
/// and rank. The idempotent no-op does not place.
pub async fn complete_task(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: &GoogleAccess,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<TaskActionResponse, TasksError> {
    complete_or_discard(
        Some(http), calendars, events, operations, category_repo, task_repo, logs, users,
        Some(access), user_id, task_id, now_unix, TASK_STATUS_COMPLETED, TASK_LOG_COMPLETED,
        true, agenda_repo, notify,
    )
    .await
}

/// Discards a task: while the task is still IN_PROGRESS its latest started
/// event is PATCHed shut first (a `stopped` log precedes the `discarded`
/// log), then the status lands DISCARDED. From any other status this is the
/// terminal status + log only — an already-closed run keeps its end. Already
/// DISCARDED is an idempotent 200 no-op.
///
/// Ranking (ADR 0002 § Timer verb landings): on a real transition the task
/// **prepends Discarded** (rank 0 — peers shift up). Already DISCARDED → no
/// re-rank.
///
/// Agenda (status/date decoupling): a real discard **dates an undated task**
/// on civil today ([`date_undated_task_on_today`]); a dated row keeps its date
/// and rank. The idempotent no-op does not place.
pub async fn discard_task(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: &GoogleAccess,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<TaskActionResponse, TasksError> {
    complete_or_discard(
        Some(http), calendars, events, operations, category_repo, task_repo, logs, users,
        Some(access), user_id, task_id, now_unix, TASK_STATUS_DISCARDED, TASK_LOG_DISCARDED,
        true, agenda_repo, notify,
    )
    .await
}

/// Shared stop/pause machinery (see [`stop_task`]).
///
/// `target_status` is the landing status: OPEN for stop, PLANNED for pause,
/// WAITING for the board's hand-off (ADR 0011 — the same Google exit as
/// pause, with a `handed_off` log and the row on today). Mirrors
/// `complete_or_discard`, where the caller picks the terminal state.
///
/// `place` gates the verb landing (ADR 0002 § Timer verb landings): `true`
/// from the raw endpoints — on a real transition stop appends OPEN
/// (`max + 1` over the mover-excluded pile) and pause prepends PLANNED;
/// already in the landing status → the row is returned as set, no re-rank
/// (and the log behavior is unchanged). `false` from [`dispatch_matrix_action`]
/// — `/move` places exactly once afterwards.
///
/// Agenda (status/date decoupling): the board rank and the agenda row are
/// independent. A real transition into `OPEN` or `PLANNED` never moves an
/// existing row — only a rowless task gets the backlog sentinel
/// ([`ensure_task_row_on_backlog_if_missing`]). A real hand-off into `WAITING`
/// dates an **undated** task on civil today
/// ([`date_undated_task_on_today`]); a dated row stays put. An already-in-the-
/// landing-status action (including an already-OPEN stop) changes nothing on
/// the agenda. Placement is best-effort and runs after the board rank.
async fn stop_or_pause(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: &GoogleAccess,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    log_type: &str,
    target_status: &str,
    place: bool,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<TaskActionResponse, TasksError> {
    let Some(task) = task_repo.get_by_id(task_id).await? else {
        return Err(TasksError::NotFound);
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    // Terminal tasks are never reopened — not even by stop/pause.
    if task.status == TASK_STATUS_COMPLETED || task.status == TASK_STATUS_DISCARDED {
        return Err(TasksError::Invalid(format!(
            "cannot {log_type} a {status} task",
            status = task.status
        )));
    }

    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);
    let (patched, at, calendar_id, google_event_id) = stop_running_event(
        http,
        calendars,
        events,
        operations,
        logs,
        access,
        task_id,
        now_unix,
        category_repo,
        notify,
    )
    .await?;

    // Exiting the focused task is a focus exit (task-focus, slice 3): snap
    // (already done above — `stop_running_event` resolves the newest focus
    // segment through the event-bearing log), log `unfocused` with the same
    // calendar/event ids as the snap, clear the pointer, THEN do the status/
    // rank work. No new event is opened — exits snap, only focus verbs open
    // continuations.
    let user = users.get_by_id(user_id).await?;
    let is_focused = user.as_ref().and_then(|u| u.focused_task_id.as_deref()) == Some(task_id);
    if is_focused {
        logs.insert(
            NewTaskLog {
                task_id: task_id.to_string(),
                user_id: user_id.to_string(),
                r#type: TASK_LOG_UNFOCUSED.to_string(),
                at: at.clone(),
                calendar_id: calendar_id.clone(),
                google_event_id: google_event_id.clone(),
            },
            &now_rfc3339,
        )
        .await?;
        users
            .set_focused_task_id(user_id, None, &now_rfc3339)
            .await?;
    }

    // A real status transition's agenda effect (status/date decoupling):
    // capture it BEFORE the status write. An already-in-the-target action
    // (already-OPEN stop, already-PLANNED pause) rewrites status/logs but does
    // nothing on the agenda. OPEN/PLANNED only supply the status default to a
    // rowless task; WAITING dates an undated task on today. A dated row is
    // never moved by either leg.
    let is_transition = task.status != target_status;
    let lands_warehouse =
        is_transition && matches!(target_status, TASK_STATUS_OPEN | TASK_STATUS_PLANNED);
    let enters_waiting = is_transition && target_status == TASK_STATUS_WAITING;

    let Some(updated) = task_repo
        .set_status(task_id, target_status, &now_rfc3339)
        .await?
    else {
        return Err(TasksError::NotFound);
    };
    logs.insert(
        NewTaskLog {
            task_id: task_id.to_string(),
            user_id: user_id.to_string(),
            r#type: log_type.to_string(),
            at,
            calendar_id,
            google_event_id,
        },
        &now_rfc3339,
    )
    .await?;

    // Verb landing on a real transition only: stop appends OPEN
    // (mover-excluded max + 1 — the row already sits in OPEN holding its
    // leftover IN_PROGRESS rank, which must not inflate its own target),
    // pause prepends PLANNED, and a hand-off into WAITING prepends its pile
    // too (no raw endpoint lands WAITING today, and the board's default for
    // it is already 0). Already in the landing status → the row as set, no
    // re-rank.
    let placed = if place && task.status != target_status {
        let rank = if target_status == TASK_STATUS_OPEN {
            let max = task_repo
                .max_sort_order(user_id, TASK_STATUS_OPEN, Some(task_id))
                .await?;
            append_rank(max)
        } else {
            // Pause (PLANNED) and hand-off (WAITING) both prepend.
            0
        };
        place_at(task_repo, user_id, task_id, target_status, rank).await?
    } else {
        updated
    };

    // Status/date decoupling, after the board rank. A real transition into
    // OPEN/PLANNED leaves every existing row alone and inserts the backlog
    // sentinel only when the task has no row. A real hand-off into WAITING
    // dates an undated row on civil today; a dated row stays. An
    // already-in-the-target action never reaches either branch. Best-effort:
    // the status, the log, and the board rank are already committed.
    if lands_warehouse {
        if let Err(_) =
            ensure_task_row_on_backlog_if_missing(agenda_repo, calendars, user_id, task_id, now_unix)
                .await
        {
            // A stale row is the least-bad outcome: a 500 would report a
            // write that already landed. The cron inserts a MISSING row; it
            // does not repair a half-written Google log.
        }
    } else if enters_waiting {
        if let Err(_) =
            date_undated_task_on_today(agenda_repo, calendars, user_id, task_id, now_unix).await
        {
            // Same policy as the warehouse leg: the hand-off stands, the cron
            // dates an undated row that a failed placement left behind.
        }
    }

    let taxonomy = load_taxonomy(category_repo, user_id).await?;
    Ok(TaskActionResponse {
        task: to_view(&placed, &taxonomy, None),
        event: patched,
    })
}

/// The only complete/discard implementation (see [`complete_task`]) — the raw
/// `/complete` and `/discard` endpoints and `/move` into a terminal status
/// all run through here.
///
/// **Status is the lock.** The auto-stop — PATCH the event the task's latest
/// `started` log names to snapped now, then the focus exit, then a `stopped`
/// log — runs only while `task.status == IN_PROGRESS`, the one state that
/// owns a living timer. Every other pre-status (OPEN/PLANNED/WAITING, and
/// terminal → terminal) writes the terminal status + log only: no Google
/// write, no `stopped` log, and no focus clear (focus is IN_PROGRESS-only, and
/// `/move`'s idle path never cleared the pointer either). `http`/`access` are
/// `Option` for that reason: [`require_google`] fires on the IN_PROGRESS
/// branch alone, so an idle `/move` can pass `None`/`None`.
///
/// `place` gates the verb landing (ADR 0002 § Timer verb landings): `true`
/// from the raw endpoints — on a real transition the task prepends its
/// terminal pile (rank 0, peers shift up); already in the target status the
/// idempotent no-op above returns the row unchanged. `false` from
/// [`dispatch_matrix_action`] — `/move` places exactly once afterwards.
///
/// Agenda (status/date decoupling): the idempotent no-op returns above, so a
/// status write here is always a **real** transition. A **dated** agenda row
/// is never touched. A **living** source (`OPEN`/`PLANNED`/`IN_PROGRESS`/
/// `WAITING`) dates an undated row — or inserts a missing one — on civil
/// today; this is "dating an undated task", not moving a date. Terminal →
/// terminal **never places**: ADR 0006 gives a terminal task no agenda row
/// until it is reopened, so a missing or undated history row stays exactly as
/// it is. Placement runs **last**, after the terminal log and the board rank.
/// A placement failure is swallowed — the status, the log, and the rank are
/// already committed.
async fn complete_or_discard(
    http: Option<&dyn HttpClient>,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: Option<&GoogleAccess>,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    target_status: &str,
    log_type: &str,
    place: bool,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<TaskActionResponse, TasksError> {
    let Some(task) = task_repo.get_by_id(task_id).await? else {
        return Err(TasksError::NotFound);
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    // Idempotent 200: the terminal action already happened — no Google call,
    // no log row, just the current state.
    if task.status == target_status {
        let taxonomy = load_taxonomy(category_repo, user_id).await?;
        return Ok(TaskActionResponse {
            task: to_view(&task, &taxonomy, None),
            event: None,
        });
    }

    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);
    // Status is the lock: only an IN_PROGRESS task owns a living timer, so
    // only that branch touches Google — PATCH the latest started event (even
    // when its cached end already lapsed), log the focus exit, then the
    // `stopped` row. Anything else (OPEN/PLANNED, terminal → terminal) writes
    // the status + terminal log only: yesterday's closed event keeps its end.
    let patched = if task.status == TASK_STATUS_IN_PROGRESS {
        let (http, access) = require_google(http, access)?;
        // Exiting the focused task is a focus exit (task-focus, slice 3): the
        // auto-stop snap below already closes the newest focus segment — log
        // `unfocused` with the snap's ids before the `stopped` log, and clear
        // the pointer. No new event opens (only the focus verbs open
        // continuations).
        let user = users.get_by_id(user_id).await?;
        let is_focused =
            user.as_ref().and_then(|u| u.focused_task_id.as_deref()) == Some(task_id);

        let (patched, at, calendar_id, google_event_id) = stop_running_event(
            http,
            calendars,
            events,
            operations,
            logs,
            access,
            task_id,
            now_unix,
            category_repo,
            notify,
        )
        .await?;
        if is_focused {
            if let Some(_event) = &patched {
                logs.insert(
                    NewTaskLog {
                        task_id: task_id.to_string(),
                        user_id: user_id.to_string(),
                        r#type: TASK_LOG_UNFOCUSED.to_string(),
                        at: at.clone(),
                        calendar_id: calendar_id.clone(),
                        google_event_id: google_event_id.clone(),
                    },
                    &now_rfc3339,
                )
                .await?;
            }
            users
                .set_focused_task_id(user_id, None, &now_rfc3339)
                .await?;
        }
        if let Some(_event) = &patched {
            logs.insert(
                NewTaskLog {
                    task_id: task_id.to_string(),
                    user_id: user_id.to_string(),
                    r#type: TASK_LOG_STOPPED.to_string(),
                    at,
                    calendar_id,
                    google_event_id,
                },
                &now_rfc3339,
            )
            .await?;
        }
        patched
    } else {
        None
    };

    let Some(updated) = task_repo
        .set_status(task_id, target_status, &now_rfc3339)
        .await?
    else {
        return Err(TasksError::NotFound);
    };
    logs.insert(
        NewTaskLog {
            task_id: task_id.to_string(),
            user_id: user_id.to_string(),
            r#type: log_type.to_string(),
            at: now_rfc3339.clone(),
            calendar_id: None,
            google_event_id: None,
        },
        &now_rfc3339,
    )
    .await?;

    // Verb landing (ADR 0002 § Timer verb landings): on a real transition the
    // task prepends its terminal pile. The already-in-target no-op above
    // returned early, so a `place: true` here is always a real transition.
    let placed = if place {
        place_at(task_repo, user_id, task_id, target_status, 0).await?
    } else {
        updated
    };

    // Placement is last and best-effort: the status, the terminal log, and the
    // board rank are already committed. A dated row is never touched; a living
    // source dates an undated/missing row today; terminal → terminal never
    // places (ADR 0006: a terminal task needs no agenda row until reopened).
    // The cron dates a MISSING OR UNDATED row; it never repairs a half-written
    // Google log.
    if matches!(
        task.status.as_str(),
        TASK_STATUS_OPEN | TASK_STATUS_PLANNED | TASK_STATUS_IN_PROGRESS | TASK_STATUS_WAITING
    ) {
        if let Err(_) =
            date_undated_task_on_today(agenda_repo, calendars, user_id, task_id, now_unix).await
        {
            // A stale row is the least-bad outcome: a 500 would report a
            // write that already landed — status, terminal log, board rank,
            // and the Google exit all committed.
        }
    }

    let taxonomy = load_taxonomy(category_repo, user_id).await?;
    Ok(TaskActionResponse {
        task: to_view(&placed, &taxonomy, None),
        event: patched,
    })
}

/// Resolves the cached event a task's latest `started` log points at, for the
/// exit verbs: `None` when the task never started, the log carries no ids, or
/// the cached row is gone (the user closed the event in Google).
async fn latest_started_event(
    logs: &dyn TaskLogRepo,
    events: &dyn CalendarEventRepo,
    task_id: &str,
) -> Result<Option<CalendarEvent>, RepoError> {
    let Some(log) = logs.latest_started_by_task_id(task_id).await? else {
        return Ok(None);
    };
    if log.calendar_id.is_empty() || log.google_event_id.is_empty() {
        return Ok(None);
    }
    events
        .get_by_calendar_and_google_id(&log.calendar_id, &log.google_event_id)
        .await
}

/// Closes the task's run: PATCHes the end of the event its latest `started`
/// log points at to snapped `T` (or `start + 60s` when `T <= start`, keeping
/// the Google event valid — the invert guard, on the minute grid). Returns
/// the patched event (None on the idempotent no-event path), the closing
/// instant, and the calendar/google ids for the log row.
///
/// The event is resolved through the **log**, never through
/// `list_running_by_user_id`, so a run whose event window already lapsed
/// still closes. A missing log / empty ids / missing cached row / Google 404
/// all land on the no-event path: the status flip still happens.
#[allow(clippy::too_many_arguments)]
async fn stop_running_event(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    logs: &dyn TaskLogRepo,
    access: &GoogleAccess,
    task_id: &str,
    now_unix: i64,
    category_repo: &dyn TaskCategoryRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<(Option<CalendarEvent>, String, Option<String>, Option<String>), TasksError> {
    let snapped_rfc3339 = unix_secs_to_rfc3339(nearest_minute_unix(now_unix));
    let Some(found) = latest_started_event(logs, events, task_id).await? else {
        return Ok((None, snapped_rfc3339, None, None));
    };
    let start_unix = rfc3339_to_unix_secs(&found.start_time).unwrap_or(now_unix);
    let snapped = nearest_minute_unix(now_unix);
    let end_unix = if snapped <= start_unix {
        start_unix + 60
    } else {
        snapped
    };
    let end_rfc3339 = unix_secs_to_rfc3339(end_unix);
    let output = match patch_event(
        http,
        calendars,
        events,
        operations,
        access,
        &found.calendar_id,
        &found.google_event_id,
        &end_rfc3339,
        now_unix,
        category_repo,
        notify,
    )
    .await
    {
        Ok(output) => output,
        // The event is gone on Google's side (404): fall through to the
        // idempotent status-only flip — never fail a stop/complete on a
        // ghost event.
        Err(CalendarError::GoogleApi(message)) if message.contains("404") => {
            return Ok((None, snapped_rfc3339, None, None));
        }
        Err(err) => return Err(TasksError::from(err)),
    };
    Ok((
        Some(output.event),
        end_rfc3339,
        Some(found.calendar_id),
        Some(found.google_event_id),
    ))
}

// ──────────────────────────────────────────
// Elongate cron (slice 2): grow IN_PROGRESS events every 2 minutes
// ──────────────────────────────────────────

/// Outcome of one elongate cron run: counters plus human-readable failures —
/// a failure for one task never fails the whole job.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ElongateReport {
    /// Tasks whose Google event end was extended in this run.
    pub elongated: usize,
    /// Occurrences whose one-shot Google event end was extended in this run
    /// (slice 6 — [`crate::agenda::run_elongate_occurrences`] folds into the
    /// same report; `skipped`/`errors` are shared between both kinds).
    pub occurrences_elongated: usize,
    /// Tasks/occurrences skipped: no started log / empty ids / missing cache
    /// row, an unparseable stored end, Google 404 (the event is gone), or a
    /// current end already at/after the target (never shrink).
    pub skipped: usize,
    /// Human-readable failures; empty when everything worked.
    pub errors: Vec<String>,
}

/// The elongate cron (triggered by the `*/2 * * * *` schedule): while a task
/// stays IN_PROGRESS, grow its Google event so the live calendar block does
/// not look finished.
///
/// Target: `end = max(current_end, ceil_5min(now + 5min)` in the event
/// calendar's IANA time zone), persisted as a UTC `…Z` string via
/// `unix_secs_to_rfc3339` — the same persistence as every other timer write.
///
/// Per task, in order:
/// 1. `refresh_if_needed` for the task's owner. On failure the task is
///    skipped entirely (one error) — other users still elongate.
/// 2. Resolve the cached event through the task's latest `started` log
///    (`latest_started_event`, the same path as the exit verbs). No log /
///    empty ids / missing cache row → skipped: the event is gone, never
///    recreate it, never flip status.
/// 3. Parse `event.end_time` (handles `+05:30` cache rows). Unparseable →
///    skipped.
/// 4. Load the event's calendar for `time_zone`; a missing calendar or an
///    empty/unknown zone falls back to UTC.
/// 5. PATCH only when `target > current_end` (never shrink). A Google 404 →
///    skipped (the event vanished; never recreate). Other errors are
///    collected and the loop continues.
///
/// Status is deliberately never touched here: IN_PROGRESS rows are the only
/// work list, and only the exit verbs own the status flip.
#[allow(clippy::too_many_arguments)]
pub async fn run_elongate_cron(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    logs: &dyn TaskLogRepo,
    tasks: &dyn TaskRepo,
    tokens: &dyn TokenRepo,
    oauth: &OAuthConfig,
    now_unix: i64,
    category_repo: &dyn TaskCategoryRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> ElongateReport {
    let mut report = ElongateReport::default();
    let running = match tasks.list_in_progress().await {
        Ok(running) => running,
        Err(err) => {
            report
                .errors
                .push(format!("list_in_progress failed: {err}"));
            return report;
        }
    };

    for task in &running {
        let access = match refresh_if_needed(http, tokens, oauth, &task.user_id, now_unix).await {
            Ok(access) => access,
            Err(err) => {
                report.errors.push(format!(
                    "token refresh failed for user {} (task {}): {err}",
                    task.user_id, task.id
                ));
                continue;
            }
        };
        // The event a run is attached to, resolved through the started log —
        // a missing log/ids/cache row means there is nothing to grow: skip
        // (do not recreate the event, do not flip status).
        let event = match latest_started_event(logs, events, &task.id).await {
            Ok(Some(event)) => event,
            Ok(None) => {
                report.skipped += 1;
                continue;
            }
            Err(err) => {
                report.errors.push(format!(
                    "started-log lookup failed for task {}: {err}",
                    task.id
                ));
                continue;
            }
        };
        let Some(current_end_unix) = rfc3339_to_unix_secs(&event.end_time) else {
            report.skipped += 1;
            continue;
        };
        // The calendar's IANA time_zone decides the 5-minute grid (the offset
        // resolver falls back to UTC for empty/missing/unknown zones).
        let time_zone = match calendars.get_by_id(&event.calendar_id).await {
            Ok(Some(cal)) => cal.time_zone,
            Ok(None) => "UTC".to_string(),
            Err(err) => {
                report.errors.push(format!(
                    "calendar lookup failed for task {} (calendar {}): {err}",
                    task.id, event.calendar_id
                ));
                "UTC".to_string()
            }
        };
        let target_unix = ceil_5min_unix_in_zone(now_unix, &time_zone);
        if current_end_unix >= target_unix {
            // Never shrink: the event already covers the target instant.
            report.skipped += 1;
            continue;
        }
        match patch_event(
            http,
            calendars,
            events,
            operations,
            &access,
            &event.calendar_id,
            &event.google_event_id,
            &unix_secs_to_rfc3339(target_unix),
            now_unix,
            category_repo,
            notify,
        )
        .await
        {
            Ok(_) => report.elongated += 1,
            // The event is gone on Google's side (404): skip — never
            // recreate it, never touch the status.
            Err(CalendarError::GoogleApi(message)) if message.contains("404") => {
                report.skipped += 1;
            }
            Err(err) => report.errors.push(format!(
                "elongate failed for task {} (event {}): {err}",
                task.id, event.google_event_id
            )),
        }
    }
    report
}

// ──────────────────────────────────────────
// Move (ADR 0002 § Move API): POST /api/tasks/:id/move
// ──────────────────────────────────────────

/// Validates an incoming `MoveTaskInput` target status (unknown → 400).
fn is_valid_task_status(status: &str) -> bool {
    matches!(
        status,
        TASK_STATUS_OPEN
            | TASK_STATUS_PLANNED
            | TASK_STATUS_IN_PROGRESS
            | TASK_STATUS_WAITING
            | TASK_STATUS_COMPLETED
            | TASK_STATUS_DISCARDED
    )
}

/// The move endpoint's Google gate (mirrors the worker's `needs_google`):
/// start and any exit from IN_PROGRESS PATCH/create Google events and require
/// a refreshable token — a hand-off (`IN_PROGRESS` → `WAITING`) is an exit and
/// needs it too. The session-only transitions (plan/unplan/reopen, a hand-off
/// from any non-running status, reorder, idle complete/discard) must be able
/// to run with both `None`.
fn require_google<'a>(
    http: Option<&'a dyn HttpClient>,
    access: Option<&'a GoogleAccess>,
) -> Result<(&'a dyn HttpClient, &'a GoogleAccess), TasksError> {
    match (http, access) {
        (Some(http), Some(access)) => Ok((http, access)),
        // The worker gate decides `needs_google` from the same matrix; this
        // is a "should not happen" backstop, not a user-facing path.
        _ => Err(TasksError::Invalid(
            "google access required for this move".to_string(),
        )),
    }
}

/// Applies the ADR 0002 transition matrix for `from → to` on `task_id` and
/// returns the Google event the action touched (`None` for the status-only
/// transitions). Reuses the existing timer machinery — start, and the exit
/// verbs as the INNER unplaced helpers (see [`stop_or_pause`] /
/// [`complete_or_discard`], `place: false`) — so the Google writes stay in
/// one place while `/move` still places exactly once. Plan/unplan/reopen are
/// pure local transitions + audit logs; complete/discard go through
/// [`complete_or_discard`] as well, which PATCHes only while the task is
/// still IN_PROGRESS — an idle move therefore passes `None`/`None`.
///
/// WAITING (ADR 0011) is a living status that holds no calendar time. The one
/// Google leg into it is `IN_PROGRESS` → `WAITING`, an exit through
/// [`stop_or_pause`] (one `handed_off` log carrying the closed event's ids,
/// focus cleared). A hand-off from any other status is a local flip +
/// `handed_off` log — including from a terminal status, which is one log, not
/// `reopened` + `handed_off`. Moves **out** of WAITING reuse the existing
/// arms (`start_task` for IN_PROGRESS, [`complete_or_discard`] for a terminal
/// status); `WAITING` → `OPEN`/`PLANNED` flip locally.
///
/// Agenda (status/date decoupling): every arm preserves an existing **dated**
/// row. `OPEN`/`PLANNED` targets insert the backlog sentinel only when the
/// task has no row; `IN_PROGRESS`/`WAITING` targets date an **undated** row on
/// today, and a terminal target does the same only when the source is living
/// (terminal → terminal never places). No status-only leg retargets a real
/// date.
///
/// `http`/`access` are only consumed by the Google-touching arms; the
/// session-only arms work with both `None` (see [`require_google`]).
async fn dispatch_matrix_action(
    http: Option<&dyn HttpClient>,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: Option<&GoogleAccess>,
    user_id: &str,
    task_id: &str,
    from: &str,
    to: &str,
    now_unix: i64,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<Option<CalendarEvent>, TasksError> {
    // `to == IN_PROGRESS` is always start. Same-status cells never dispatch
    // here — the caller runs them as no-ops/reorders — so `from` is never
    // IN_PROGRESS on this arm.
    match (from, to) {
        (_, TASK_STATUS_IN_PROGRESS) => {
            let (http, access) = require_google(http, access)?;
            start_task(
                http, calendars, events, operations, list_repo, category_repo, task_repo, logs,
                access, user_id, task_id, now_unix, agenda_repo, notify,
            )
            .await
            .map(|response| response.event)
        }
        (TASK_STATUS_IN_PROGRESS, TASK_STATUS_OPEN) => {
            let (http, access) = require_google(http, access)?;
            // The INNER unplaced helper: the verb landing belongs to the raw
            // /stop endpoint only — `/move` places exactly once afterwards,
            // so a stop via the board is never double-placed. The agenda row
            // follows the same status/date rule inside (`place` gates the
            // Board rank only): a dated row stays put, a rowless task gets
            // the backlog sentinel.
            stop_or_pause(
                http, calendars, events, operations, category_repo, task_repo, logs, users, access,
                user_id, task_id, now_unix, TASK_LOG_STOPPED, TASK_STATUS_OPEN, false,
                agenda_repo, notify,
            )
            .await
            .map(|response| response.event)
        }
        (TASK_STATUS_IN_PROGRESS, TASK_STATUS_PLANNED) => {
            let (http, access) = require_google(http, access)?;
            stop_or_pause(
                http, calendars, events, operations, category_repo, task_repo, logs, users, access,
                user_id, task_id, now_unix, TASK_LOG_PAUSED, TASK_STATUS_PLANNED, false,
                agenda_repo, notify,
            )
            .await
            .map(|response| response.event)
        }
        // Hand-off (ADR 0011): the same Google exit as pause — the running
        // event closes through `stop_running_event`, the `handed_off` log
        // carries the closed event's ids, focus is cleared (the helper logs
        // `unfocused` and drops the pointer), and an undated agenda row is
        // dated civil today. Never `paused`/`stopped`: WAITING owns no
        // calendar time.
        (TASK_STATUS_IN_PROGRESS, TASK_STATUS_WAITING) => {
            let (http, access) = require_google(http, access)?;
            stop_or_pause(
                http, calendars, events, operations, category_repo, task_repo, logs, users, access,
                user_id, task_id, now_unix, TASK_LOG_HANDED_OFF, TASK_STATUS_WAITING, false,
                agenda_repo, notify,
            )
            .await
            .map(|response| response.event)
        }
        // plan / unplan / reopen: status-only flips + audit logs, no Google.
        (TASK_STATUS_OPEN, TASK_STATUS_PLANNED) => {
            local_transition(
                task_repo, logs, user_id, task_id, TASK_STATUS_PLANNED, TASK_LOG_PLANNED,
                now_unix,
            )
            .await?;
            // Plan is a real OPEN → PLANNED transition (ADR 0010), but the
            // status move itself never moves the row: a dated row keeps its
            // date, and only a rowless task gets the backlog sentinel.
            // Best-effort — the status and the `planned` log are already
            // committed.
            if let Err(_) =
                ensure_task_row_on_backlog_if_missing(agenda_repo, calendars, user_id, task_id, now_unix)
                    .await
            {
                // The cron inserts a MISSING row (a rowless PLANNED task lands
                // on the sentinel), but it leaves every existing PLANNED row
                // alone — a failed placement onto a dated row therefore stays
                // there as a dated plan. The accepted window.
            }
            Ok(None)
        }
        (TASK_STATUS_PLANNED, TASK_STATUS_OPEN) => {
            local_transition(
                task_repo, logs, user_id, task_id, TASK_STATUS_OPEN, TASK_LOG_UNPLANNED,
                now_unix,
            )
            .await?;
            // Unplan is a real PLANNED → OPEN transition, but the status move
            // itself never moves the row: a dated PLANNED row keeps its date,
            // and only a rowless task gets the backlog sentinel. Best-effort —
            // the status and the `unplanned` log are already committed.
            if let Err(_) =
                ensure_task_row_on_backlog_if_missing(agenda_repo, calendars, user_id, task_id, now_unix)
                    .await
            {
                // Same policy as plan: the transition stands, the cron inserts
                // a missing row on its next tick.
            }
            Ok(None)
        }
        (TASK_STATUS_COMPLETED | TASK_STATUS_DISCARDED, TASK_STATUS_OPEN | TASK_STATUS_PLANNED) => {
            local_transition(task_repo, logs, user_id, task_id, to, TASK_LOG_REOPENED, now_unix)
                .await?;
            // Reopen is a real lifecycle transition, but the status move only
            // supplies a default: reopening to OPEN inserts the backlog
            // sentinel for a rowless task; reopening to PLANNED dates an
            // undated row today. A dated history row (past, today, or future)
            // keeps its date and rank in both legs. Best-effort: the status
            // and the `reopened` log are already committed.
            let placement = if to == TASK_STATUS_OPEN {
                ensure_task_row_on_backlog_if_missing(
                    agenda_repo, calendars, user_id, task_id, now_unix,
                )
                .await
            } else {
                date_undated_task_on_today(agenda_repo, calendars, user_id, task_id, now_unix).await
            };
            if let Err(_) = placement {
                // Best-effort: the status and the `reopened` log are already
                // committed, so a 500 would only make the client retry a
                // reopen that landed. The cron inserts a missing row; a failed
                // reopen → PLANNED dating stays undated because the fill leaves
                // existing PLANNED rows alone.
            }
            Ok(None)
        }
        // Hand-off from any non-running status (ADR 0011): a local status flip
        // plus one `handed_off` log — from a terminal status too, never
        // `reopened` + `handed_off`. No Google call (WAITING holds no
        // calendar time) and no focus work (focus is IN_PROGRESS-only, so
        // these pre-statuses cannot be focused).
        (
            TASK_STATUS_OPEN | TASK_STATUS_PLANNED | TASK_STATUS_COMPLETED | TASK_STATUS_DISCARDED,
            TASK_STATUS_WAITING,
        ) => {
            local_transition(
                task_repo, logs, user_id, task_id, TASK_STATUS_WAITING, TASK_LOG_HANDED_OFF,
                now_unix,
            )
            .await?;
            // Status/date decoupling: a transition into WAITING dates an
            // **undated** row on civil today; a dated row keeps its date.
            // Best-effort — the status and the `handed_off` log are already
            // committed.
            if let Err(_) =
                date_undated_task_on_today(agenda_repo, calendars, user_id, task_id, now_unix).await
            {
                // The transition stands; the cron dates an undated row that a
                // failed placement left behind.
            }
            Ok(None)
        }
        // Moves out of WAITING into the warehouse statuses only supply the
        // status default to a rowless task. A dated WAITING row keeps its date
        // (the reported data-loss case); the log is named for the destination
        // (`unplanned` / `planned`), never `stopped`/`paused` — WAITING has no
        // event to close.
        (TASK_STATUS_WAITING, TASK_STATUS_OPEN) => {
            local_transition(
                task_repo, logs, user_id, task_id, TASK_STATUS_OPEN, TASK_LOG_UNPLANNED, now_unix,
            )
            .await?;
            if let Err(_) =
                ensure_task_row_on_backlog_if_missing(agenda_repo, calendars, user_id, task_id, now_unix)
                    .await
            {
                // Best-effort: the status and the `unplanned` log are already
                // committed; the cron inserts a missing row on its next tick.
            }
            Ok(None)
        }
        (TASK_STATUS_WAITING, TASK_STATUS_PLANNED) => {
            local_transition(
                task_repo, logs, user_id, task_id, TASK_STATUS_PLANNED, TASK_LOG_PLANNED,
                now_unix,
            )
            .await?;
            // Never retarget: a dated WAITING row stays on its day. Only a
            // rowless task gets the backlog sentinel.
            if let Err(_) =
                ensure_task_row_on_backlog_if_missing(agenda_repo, calendars, user_id, task_id, now_unix)
                    .await
            {
                // Same policy as the OPEN leg.
            }
            Ok(None)
        }
        // complete / discard from any non-target status: `complete_or_discard`
        // PATCHes only while the task is IN_PROGRESS (see its doc); idle and
        // terminal → terminal legs are status + terminal log only.
        (_, TASK_STATUS_COMPLETED) => {
            complete_or_discard(
                http, calendars, events, operations, category_repo, task_repo, logs, users, access,
                user_id, task_id, now_unix, TASK_STATUS_COMPLETED, TASK_LOG_COMPLETED, false,
                agenda_repo, notify,
            )
            .await
            .map(|response| response.event)
        }
        (_, TASK_STATUS_DISCARDED) => {
            complete_or_discard(
                http, calendars, events, operations, category_repo, task_repo, logs, users, access,
                user_id, task_id, now_unix, TASK_STATUS_DISCARDED, TASK_LOG_DISCARDED, false,
                agenda_repo, notify,
            )
            .await
            .map(|response| response.event)
        }
        // The matrix's same-status cells are no-ops/reorders, and reorders
        // are handled by the caller — this defensive fallback is unreachable
        // by construction.
        (from, to) if from == to => Ok(None),
        // Every other cell of the 6×6 matrix is dispatched above; this is
        // unreachable by construction.
        (from, to) => Err(TasksError::Invalid(format!(
            "unexpected move transition: {from} → {to}"
        ))),
    }
}

/// A pure local status flip + audit log (no Google writes) — the
/// plan/unplan/reopen legs of the matrix.
async fn local_transition(
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    user_id: &str,
    task_id: &str,
    to_status: &str,
    log_type: &str,
    now_unix: i64,
) -> Result<(), TasksError> {
    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);
    task_repo
        .set_status(task_id, to_status, &now_rfc3339)
        .await?
        .ok_or(TasksError::NotFound)?;
    logs.insert(
        NewTaskLog {
            task_id: task_id.to_string(),
            user_id: user_id.to_string(),
            r#type: log_type.to_string(),
            at: now_rfc3339.clone(),
            calendar_id: None,
            google_event_id: None,
        },
        &now_rfc3339,
    )
    .await?;
    Ok(())
}

/// Cross-column (or first-insert-into-a-column) placement: shift the target
/// status's living peers with `sort_order >=` the insert up by one, then set
/// the task's rank. The source column is deliberately NOT compacted (gaps
/// are fine). Returns the freshly placed row.
async fn place_at(
    task_repo: &dyn TaskRepo,
    user_id: &str,
    task_id: &str,
    target_status: &str,
    sort_order: i64,
) -> Result<Task, TasksError> {
    task_repo
        .shift_sort_order(user_id, target_status, sort_order)
        .await?;
    task_repo
        .set_sort_order(task_id, sort_order)
        .await?
        .ok_or(TasksError::NotFound)
}

/// Same-column reorder: the card already occupies `task.sort_order`; move it
/// to `new_sort_order`.
/// - `new == old` → no-op, the row is returned unchanged.
/// - `new < old` (toward the front): peers with `new <= rank < old` shift up.
/// - `new > old` (toward the back): peers with `old < rank <= new` shift down.
///
/// The moving card is outside its own shift range in both directions, so the
/// two statements never touch it.
async fn reorder_in_place(
    task_repo: &dyn TaskRepo,
    user_id: &str,
    task: &Task,
    new_sort_order: i64,
) -> Result<Task, TasksError> {
    let old = task.sort_order;
    if new_sort_order == old {
        return Ok(task.clone());
    }
    let status = &task.status;
    if new_sort_order < old {
        task_repo
            .shift_sort_order_by(user_id, status, new_sort_order, old - 1, 1)
            .await?;
    } else {
        task_repo
            .shift_sort_order_by(user_id, status, old + 1, new_sort_order, -1)
            .await?;
    }
    task_repo
        .set_sort_order(&task.id, new_sort_order)
        .await?
        .ok_or(TasksError::NotFound)
}

/// `POST /api/tasks/:id/move` — the board drop (ADR 0002 § Move API).
///
/// Dispatches the transition matrix for `task.status → input.status`
/// (reusing `start_task` and the INNER unplaced stop/pause/complete/discard
/// helpers for the Google-touching legs, with plan/unplan/reopen/hand-off as
/// local flips), then places the task at `input.sort_order` in the target
/// status — exactly once, which is why the dispatched exits never place
/// themselves. Same-status moves are pure reorders — including IN_PROGRESS →
/// IN_PROGRESS with a sent rank: In Progress is a real pile, not a singleton,
/// and WAITING → WAITING with a rank is the same reorder (ADR 0011 § Board).
///
/// Omitted `sort_order` (null or absent) means "no drop position": the server
/// applies the column default from [`default_move_rank`] — OPEN and PLANNED
/// append (`max + 1` over the mover-excluded pile, so the mover's leftover
/// rank never inflates its own target), except a pause (PLANNED from
/// IN_PROGRESS) which prepends 0; WAITING/COMPLETED/DISCARDED/IN_PROGRESS
/// prepend 0. A same-status move with omitted `sort_order` is a no-op (the
/// row is returned unchanged, never sent to the tail).
///
/// `/move` to IN_PROGRESS is just `start` ([`dispatch_matrix_action`] →
/// [`start_task`]) — a NEW event opens regardless of what else is running,
/// so moving the second task into In Progress while others already run never
/// conflicts. That arm also covers `WAITING` → `IN_PROGRESS` (taking a task
/// back from a hand-off): it is a start, so it opens a new event and needs
/// Google access even though the task was not IN_PROGRESS.
///
/// `http`/`access` are `Option` because status-only moves (plan/unplan/
/// reopen/hand-off from a non-running status/reorder and complete/discard of
/// an idle task) never touch Google; the worker passes both only when its
/// `needs_google` gate fires (target IN_PROGRESS, or leaving IN_PROGRESS —
/// which includes IN_PROGRESS → WAITING). An idle complete/discard or
/// non-running hand-off still runs without them.
///
/// Validation: unknown `status` → 400; a `date` on any target other than
/// `PLANNED`/`WAITING` → 400; with a `date`, the date (canonical
/// `YYYY-MM-DD`, `[today, today + 10y)`) and `sort_order` (non-negative) are
/// validated with reschedule's rules and messages **before** any write or
/// Google call; without a `date`, negative `sort_order` → 400 as before.
/// Missing/other-user/soft-deleted task → 404.
///
/// Agenda (status/date decoupling): without `date`, a status move **never
/// changes a dated agenda row's day or rank** — the row's `local_date` is
/// scheduling intent, not a function of the status.
///
/// - Living source (`OPEN`/`PLANNED`/`IN_PROGRESS`/`WAITING`): a missing row
///   inserts the target's status default — the backlog sentinel for
///   `OPEN`/`PLANNED`, civil today for the other four — and an undated row is
///   dated today only for those four real-day targets.
/// - Terminal source: reopen → `OPEN` inserts/keeps the warehouse sentinel;
///   reopen → `PLANNED` dates a rowless or undated row today; a start or a
///   hand-off to `WAITING` dates today. Terminal → terminal **never inserts or
///   moves a row** (ADR 0006: a terminal task needs no agenda row until
///   reopened).
///
/// Plan, unplan, reopen, pause, stop, and hand-off all preserve an existing
/// dated row. With `date`, the status dispatch runs first, then the task's
/// single agenda row is placed on that day: `sort_order` is the day rank and
/// the Board column takes its default rank. A same-status + date move writes
/// no log and never re-ranks the Board; a row already on that day takes the
/// named rank or, without one, is left untouched, and a rowless task's row
/// ends up on that day. A failed explicit date write is returned as an error
/// after the committed status (a retry is idempotent).
pub async fn move_task(
    http: Option<&dyn HttpClient>,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: Option<&GoogleAccess>,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    input: &MoveTaskInput,
    agenda_repo: &dyn AgendaItemRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<MoveTaskResponse, TasksError> {
    if !is_valid_task_status(&input.status) {
        return Err(TasksError::Invalid("unknown task status".to_string()));
    }
    let date = match input.date.as_deref() {
        Some(date) => {
            if !matches!(
                input.status.as_str(),
                TASK_STATUS_PLANNED | TASK_STATUS_WAITING
            ) {
                return Err(TasksError::Invalid(
                    "date is only allowed when moving to PLANNED or WAITING".to_string(),
                ));
            }
            Some(
                validate_move_date(calendars, user_id, date, input.sort_order, now_unix)
                    .await
                    .map_err(placement_error)?,
            )
        }
        None => {
            if let Some(sort_order) = input.sort_order {
                if sort_order < 0 {
                    return Err(TasksError::Invalid(
                        "sort_order must not be negative".to_string(),
                    ));
                }
            }
            None
        }
    };
    let Some(task) = task_repo.get_by_id(task_id).await? else {
        return Err(TasksError::NotFound);
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    // The pre-mutation pointer, read once and passed to every `to_view` — the
    // exit legs clear it (when it pointed at the mover), but a moved task is
    // never IN_PROGRESS after an exit, so the paint stays false regardless.
    let focused_task_id = users
        .get_by_id(user_id)
        .await?
        .and_then(|user| user.focused_task_id);

    // Same-status + no drop position and no date: nothing happens, the current
    // task is returned as-is — never secretly sent to the tail.
    if task.status == input.status && input.sort_order.is_none() && date.is_none() {
        let taxonomy = load_taxonomy(category_repo, user_id).await?;
        return Ok(MoveTaskResponse {
            task: with_agenda(
                to_view(&task, &taxonomy, focused_task_id.as_deref()),
                &task,
                agenda_repo,
                calendars,
                user_id,
                now_unix,
            )
            .await,
            event: None,
        });
    }

    if task.status == input.status {
        if let Some(date) = date.as_deref() {
            // Same status with an explicit date: schedule only — no status
            // log and no Board re-rank. `sort_order` is the day rank here.
            place_task_row_on_date(agenda_repo, user_id, task_id, date, input.sort_order)
                .await
                .map_err(placement_error)?;
            let taxonomy = load_taxonomy(category_repo, user_id).await?;
            return Ok(MoveTaskResponse {
                task: with_agenda(
                    to_view(&task, &taxonomy, focused_task_id.as_deref()),
                    &task,
                    agenda_repo,
                    calendars,
                    user_id,
                    now_unix,
                )
                .await,
                event: None,
            });
        }
        // Same column: pure reorder (the moving card keeps its status; rank
        // shifts neighbors only when it actually changes position) — In
        // Progress is a real pile, so this covers IN_PROGRESS → IN_PROGRESS
        // with a rank too. Omitted `sort_order` already returned as a no-op
        // above, so a rank is guaranteed here. A same-status IP move of the
        // focused task stays focused — focus is untouched.
        let row = reorder_in_place(task_repo, user_id, &task, input.sort_order.unwrap_or(0))
            .await?;
        let taxonomy = load_taxonomy(category_repo, user_id).await?;
        Ok(MoveTaskResponse {
            task: with_agenda(
                to_view(&row, &taxonomy, focused_task_id.as_deref()),
                &row,
                agenda_repo,
                calendars,
                user_id,
                now_unix,
            )
            .await,
            event: None,
        })
    } else {
        // Cross-column: dispatch the matrix action, then place. With `date`,
        // `sort_order` is the day rank, so the Board rank takes the column
        // default. Omitted `sort_order` resolves to the column default
        // (append for OPEN / PLANNED except a pause, prepend 0 elsewhere) —
        // the max is queried only when the default appends, and the mover
        // excludes itself so its leftover rank from the source column never
        // inflates its own append target.
        let requested_rank = if date.is_some() {
            None
        } else {
            input.sort_order
        };
        let rank = match requested_rank {
            Some(sort_order) => sort_order,
            None => {
                let needs_max = input.status == TASK_STATUS_OPEN
                    || (input.status == TASK_STATUS_PLANNED
                        && task.status != TASK_STATUS_IN_PROGRESS);
                let max = if needs_max {
                    task_repo
                        .max_sort_order(user_id, &input.status, Some(task_id))
                        .await?
                } else {
                    None
                };
                default_move_rank(&task.status, &input.status, max)
            }
        };
        let event = dispatch_matrix_action(
            http, calendars, events, operations, list_repo, category_repo, task_repo, logs, users,
            access, user_id, task_id, &task.status, &input.status, now_unix, agenda_repo, notify,
        )
        .await?;
        let row = place_at(task_repo, user_id, task_id, &input.status, rank).await?;
        if let Some(date) = date.as_deref() {
            // Status first, then the date. The row is read after the dispatch
            // (which may itself have dated an undated row today), and an
            // explicitly requested date failure is returned, unlike the
            // best-effort defaults.
            place_task_row_on_date(agenda_repo, user_id, task_id, date, input.sort_order)
                .await
                .map_err(placement_error)?;
        }
        let taxonomy = load_taxonomy(category_repo, user_id).await?;
        Ok(MoveTaskResponse {
            task: with_agenda(
                to_view(&row, &taxonomy, focused_task_id.as_deref()),
                &row,
                agenda_repo,
                calendars,
                user_id,
                now_unix,
            )
            .await,
            event,
        })
    }
}

// ──────────────────────────────────────────
// Task-focus (slice 3): POST /api/tasks/:id/focus and DELETE /api/focus
// ──────────────────────────────────────────

/// The matched category's hex color, or `None` when the title is untracked
/// or the category has no (non-blank) color. Focus segments re-resolve their
/// color from the category here — the event cache has no color column, so
/// the replaced chip cannot supply it.
fn category_color_hex(taxonomy: &Taxonomy, title: &str) -> Option<String> {
    match classify(title, CalendarScope::Ignore, &taxonomy.matchers) {
        ClassifyOutcome::Matched { category_id } => taxonomy
            .categories
            .iter()
            .find(|category| category.id == category_id)
            .map(|category| category.color.trim().to_string())
            .filter(|color| !color.is_empty()),
        ClassifyOutcome::Untracked { .. } => None,
    }
}

/// Opens one focus segment (a `focused`/`unfocused` chapter) on the minute
/// grid — `[T, T + START_EVENT_MINUTES)` like `start_task`: the timeline's
/// next live marker, grown by the elongate cron.
///
/// The new event inherits its `calendar_id` from the chip it replaces (the
/// task's newest event-bearing log → cached row); with no living chip it falls
/// back to `resolve_target_calendar` exactly like `start_task`. `color_hex` is
/// re-resolved from the category (the cache has no color column). `focused`
/// controls the `sanctuary_focus = "1"` flag; the summary is the task title
/// exactly, never a `▶` prefix. The event description is the task's notes
/// (trimmed), omitted from the insert payload when blank — the same mapping as
/// `start_task` via [`task_segment_input`].
#[allow(clippy::too_many_arguments)]
async fn create_focus_segment(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    logs: &dyn TaskLogRepo,
    access: &GoogleAccess,
    taxonomy: &Taxonomy,
    category_repo: &dyn TaskCategoryRepo,
    user_id: &str,
    task: &Task,
    focused: bool,
    now_unix: i64,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<CalendarEvent, TasksError> {
    let t_unix = nearest_minute_unix(now_unix);
    let start_rfc3339 = unix_secs_to_rfc3339(t_unix);
    let end_rfc3339 = unix_secs_to_rfc3339(t_unix + START_EVENT_MINUTES * 60);

    let calendar_id = match latest_started_event(logs, events, &task.id).await? {
        // Inherit from the chip this segment replaces — but verify the
        // calendar itself is still living (a soft-deleted inherited calendar
        // falls through to resolve like any other missing chip).
        Some(chip) => match calendars.get_by_id(&chip.calendar_id).await? {
            Some(_) => chip.calendar_id,
            None => resolve_target_calendar(calendars, taxonomy, &task.title, user_id)
                .await?
                .calendar_id,
        },
        None => resolve_target_calendar(calendars, taxonomy, &task.title, user_id)
            .await?
            .calendar_id,
    };
    let color_hex = category_color_hex(taxonomy, &task.title);

    let output = create_event(
        http,
        calendars,
        events,
        operations,
        access,
        user_id,
        &task_segment_input(
            task,
            calendar_id,
            color_hex,
            focused,
            start_rfc3339,
            end_rfc3339,
        ),
        now_unix,
        category_repo,
        notify,
    )
    .await?;
    Ok(output.event)
}

/// `POST /api/tasks/:id/focus` — focus the task's live calendar segment
/// (task-focus, slice 3). The Google write order of a switch (A focused → B):
///
/// 1. Snap **A**'s living event (PATCH end only — the closed chip keeps its
///    `sanctuary_focus=1`). Fail → abort, pointer still A.
/// 2. Create **B′** flagged (`sanctuary_task_id` + `sanctuary_focus=1`),
///    summary = B.title. Fail → abort, pointer still A (A may now have no
///    living event — a repaired later).
/// 3. `set_focused_task_id(B)` — the lock. Fail → abort, pointer still A.
/// 4. Create **A′** unfocused (`sanctuary_task_id` only). Fail → 502, pointer
///    is already B (A is IN_PROGRESS with no living event; acceptable).
/// 5. Snap **B**'s old living event if it existed (end only; it never had the
///    flag).
/// 6. Logs: `unfocused` on A (new A′ ids), `focused` on B (B′ ids).
///
/// Locked rules: focus is IP-only (400 "task is not in progress"); missing/
/// other-user/soft-deleted → 404; empty focus is valid. Start never takes
/// focus. Already-focused with a living chip → 200 no-op (no Google write).
/// Already-focused with no living chip → **repair**: open a new flagged
/// segment and keep the pointer.
pub async fn focus_task(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: &GoogleAccess,
    user_id: &str,
    task_id: &str,
    now_unix: i64,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<FocusTaskResponse, TasksError> {
    let Some(task) = task_repo.get_by_id(task_id).await? else {
        return Err(TasksError::NotFound);
    };
    if task.user_id != user_id {
        return Err(TasksError::NotFound);
    }
    // Focus is IP-only.
    if task.status != TASK_STATUS_IN_PROGRESS {
        return Err(TasksError::Invalid("task is not in progress".to_string()));
    }
    let Some(user) = users.get_by_id(user_id).await? else {
        return Err(TasksError::NotFound);
    };
    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);
    let taxonomy = load_taxonomy_seeded(list_repo, category_repo, user_id).await?;

    // `users.focused_task_id` is the lock — never scan events for focus.
    let prev_pointer = user.focused_task_id;
    let already_focused = prev_pointer.as_deref() == Some(task_id);

    // Already-focused + a living chip → 200 no-op, no Google write.
    if already_focused && latest_started_event(logs, events, task_id).await?.is_some() {
        return Ok(FocusTaskResponse {
            task: Some(to_view(&task, &taxonomy, Some(task.id.as_str()))),
            previous: None,
            events: Vec::new(),
        });
    }

    let mut created: Vec<CalendarEvent> = Vec::new();

    // The previous focused task (A). A pointer that no longer names a living
    // IN_PROGRESS row of this user is ignored — a first focus, and the stale
    // pointer is simply overwritten by step 3.
    let previous = match prev_pointer.as_deref() {
        Some(id) if id != task_id => task_repo.get_by_id(id).await?,
        _ => None,
    };
    let previous = previous.filter(|a| {
        a.user_id == user_id && a.status == TASK_STATUS_IN_PROGRESS
    });

    // 1. Snap A's living event (end only — the closed chip keeps its flag).
    if let Some(a) = &previous {
        stop_running_event(
            http,
            calendars,
            events,
            operations,
            logs,
            access,
            &a.id,
            now_unix,
            category_repo,
            notify,
        )
        .await?;
    }

    // 2. Create B′ flagged (or the repaired flagged segment on the
    //    already-focused/no-chip path, which falls through here).
    let b_prime = create_focus_segment(
        http, calendars, events, operations, logs, access, &taxonomy, category_repo, user_id,
        &task, true, now_unix, notify,
    )
    .await?;
    created.push(b_prime.clone());

    // 3. Commit the switch: the pointer is the lock.
    users
        .set_focused_task_id(user_id, Some(task.id.as_str()), &now_rfc3339)
        .await?;

    // 4. On a switch, create A′ (the unfocused continuation) and log
    //    `unfocused` on A with the A′ ids (the newest event-bearing log on A
    //    now names the still-running continuation).
    if let Some(a) = &previous {
        let a_prime = create_focus_segment(
            http, calendars, events, operations, logs, access, &taxonomy, category_repo, user_id,
            a, false, now_unix, notify,
        )
        .await?;
        created.push(a_prime.clone());
        logs.insert(
            NewTaskLog {
                task_id: a.id.clone(),
                user_id: user_id.to_string(),
                r#type: TASK_LOG_UNFOCUSED.to_string(),
                at: now_rfc3339.clone(),
                calendar_id: Some(a_prime.calendar_id.clone()),
                google_event_id: Some(a_prime.google_event_id.clone()),
            },
            &now_rfc3339,
        )
        .await?;
    }

    // 5. Snap B's old living event if it existed (end only; it never had the
    //    flag). The newest event-bearing log still names B_old here — the
    //    `focused` log below is what moves the pointer forward.
    if !already_focused {
        stop_running_event(
            http,
            calendars,
            events,
            operations,
            logs,
            access,
            task_id,
            now_unix,
            category_repo,
            notify,
        )
        .await?;
    }

    // 6. Log `focused` on B with the B′ ids — the newest event-bearing log on
    //    B now names the live focused segment (the exit verbs / elongate cron
    //    follow it automatically).
    logs.insert(
        NewTaskLog {
            task_id: task.id.clone(),
            user_id: user_id.to_string(),
            r#type: TASK_LOG_FOCUSED.to_string(),
            at: now_rfc3339.clone(),
            calendar_id: Some(b_prime.calendar_id.clone()),
            google_event_id: Some(b_prime.google_event_id.clone()),
        },
        &now_rfc3339,
    )
    .await?;

    Ok(FocusTaskResponse {
        // `to_view` gets the post-mutation pointer so the flags are right:
        // B focused, A (when switched) unfocused.
        task: Some(to_view(&task, &taxonomy, Some(task.id.as_str()))),
        previous: previous.map(|a| to_view(&a, &taxonomy, Some(task.id.as_str()))),
        events: created,
    })
}

/// `DELETE /api/focus` — drop the focus pointer and un-flag the focused
/// segment, opening an unprefixed continuation (task-focus, slice 3).
///
/// When a task is focused: snap the focused chip (end only — the closed chip
/// keeps `sanctuary_focus=1`), create the unfocused continuation B′ (carrier
/// only), clear the pointer, log `unfocused` with the B′ ids. Response:
/// `task` = the continuation view (`focused: false`), `previous` = null,
/// `events` = the new segment.
///
/// Empty / invalid pointer (missing, other-user, not IN_PROGRESS): a 200
/// `{ task: null, previous: null, events: [] }` with no Google write. The
/// token is still required (the worker gate) even then.
pub async fn delete_focus(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    category_repo: &dyn TaskCategoryRepo,
    task_repo: &dyn TaskRepo,
    logs: &dyn TaskLogRepo,
    users: &dyn UserRepo,
    access: &GoogleAccess,
    user_id: &str,
    now_unix: i64,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<FocusTaskResponse, TasksError> {
    let Some(user) = users.get_by_id(user_id).await? else {
        return Ok(FocusTaskResponse {
            task: None,
            previous: None,
            events: Vec::new(),
        });
    };
    let Some(b_id) = user.focused_task_id else {
        // Empty pointer: 200 no-op.
        return Ok(FocusTaskResponse {
            task: None,
            previous: None,
            events: Vec::new(),
        });
    };
    let Some(task) = task_repo.get_by_id(&b_id).await? else {
        // Dangling pointer: 200 no-op.
        return Ok(FocusTaskResponse {
            task: None,
            previous: None,
            events: Vec::new(),
        });
    };
    if task.user_id != user_id || task.status != TASK_STATUS_IN_PROGRESS {
        return Ok(FocusTaskResponse {
            task: None,
            previous: None,
            events: Vec::new(),
        });
    }
    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);
    let taxonomy = load_taxonomy(category_repo, user_id).await?;

    // Snap B (end only — the closed chip keeps its flag), open the unprefixed
    // continuation, clear the pointer, log `unfocused`.
    stop_running_event(
        http,
        calendars,
        events,
        operations,
        logs,
        access,
        &task.id,
        now_unix,
        category_repo,
        notify,
    )
    .await?;
    let b_prime = create_focus_segment(
        http, calendars, events, operations, logs, access, &taxonomy, category_repo, user_id,
        &task, false, now_unix, notify,
    )
    .await?;
    users
        .set_focused_task_id(user_id, None, &now_rfc3339)
        .await?;
    logs.insert(
        NewTaskLog {
            task_id: task.id.clone(),
            user_id: user_id.to_string(),
            r#type: TASK_LOG_UNFOCUSED.to_string(),
            at: now_rfc3339.clone(),
            calendar_id: Some(b_prime.calendar_id.clone()),
            google_event_id: Some(b_prime.google_event_id.clone()),
        },
        &now_rfc3339,
    )
    .await?;

    Ok(FocusTaskResponse {
        task: Some(to_view(&task, &taxonomy, None)),
        previous: None,
        events: vec![b_prime],
    })
}

/// Loads the taxonomy, seeding it first (same count-gated path as
/// `list_tasks`/`create_task`; the gate keeps the first Lists visit order).
async fn load_taxonomy_seeded(
    list_repo: &dyn TaskListRepo,
    category_repo: &dyn TaskCategoryRepo,
    user_id: &str,
) -> Result<Taxonomy, TasksError> {
    // Lists, categories and patterns are independent reads: one round trip
    // deep. `ensure_taxonomy` only writes when lists or categories are empty
    // (first visit); only then is the taxonomy re-read.
    let (lists, categories, patterns) = futures::join!(
        list_repo.list_by_user_id(user_id),
        category_repo.list_by_user_id(user_id),
        category_repo.list_patterns_by_user_id(user_id),
    );
    let (lists, categories, patterns) = (lists?, categories?, patterns?);
    if lists.is_empty() || categories.is_empty() {
        ensure_taxonomy(list_repo, category_repo, &lists, &categories, user_id).await?;
        return load_taxonomy(category_repo, user_id).await.map_err(TasksError::from);
    }
    Ok(taxonomy_from(categories, patterns))
}

/// Resolves the Google calendar a started event lands on (locked rule):
/// `wanted` is the first non-empty of the matched category's first
/// regex-matching pattern's `google_calendar_id` (patterns walked in stored
/// `sort_order` — a first match WITHOUT a calendar does not skip ahead to a
/// later matching pattern that has one), the matched category's
/// `google_calendar_id`, and the parent root's `google_calendar_id` (a
/// child's match only; a root match has no parent slot). The started event
/// lands on `wanted` when that calendar exists for the user, is not
/// soft-deleted (`list_by_user_id` already filters), and is writable
/// (`access_role` owner/writer); a missing or read-only named calendar falls
/// back to the user's **primary** calendar (also writable), never to the
/// next inheritance slot. No writable calendar → 400.
async fn resolve_target_calendar(
    calendars: &dyn CalendarRepo,
    taxonomy: &Taxonomy,
    title: &str,
    user_id: &str,
) -> Result<TargetCalendar, TasksError> {
    let user_cals = calendars.list_by_user_id(user_id).await?;
    let category = match classify(title, CalendarScope::Ignore, &taxonomy.matchers) {
        ClassifyOutcome::Matched { category_id } => taxonomy
            .categories
            .iter()
            .find(|category| category.id == category_id),
        // A title that matches nothing (or conflicts) has no inheritance
        // chain — `wanted` stays None and the primary fallback below runs:
        // starting is a read, never a validation.
        ClassifyOutcome::Untracked { .. } => None,
    };
    let matcher = category.and_then(|category| {
        taxonomy
            .matchers
            .iter()
            .find(|matcher| matcher.category_id == category.id)
    });
    // One-level tree: `parent_id` is at most a root.
    let parent = category
        .and_then(|category| category.parent_id.as_deref())
        .and_then(|parent_id| taxonomy.categories.iter().find(|entry| entry.id == parent_id));
    let wanted = matcher
        .and_then(|matcher| first_matching_pattern(title, CalendarScope::Ignore, matcher))
        .and_then(|pattern| pattern.google_calendar_id.as_deref())
        .or_else(|| category.and_then(|category| category.google_calendar_id.as_deref()))
        .or_else(|| parent.and_then(|parent| parent.google_calendar_id.as_deref()));
    let target = wanted
        // A named-but-missing or read-only calendar never falls through to
        // the next inheritance slot: straight to the user's primary.
        .and_then(|wanted| {
            user_cals
                .iter()
                .find(|cal| cal.google_calendar_id == wanted && is_writable(cal))
        })
        .or_else(|| {
            user_cals
                .iter()
                .find(|cal| cal.is_primary && is_writable(cal))
        })
        .ok_or_else(|| TasksError::Invalid("no writable calendar".to_string()))?;
    Ok(TargetCalendar {
        calendar_id: target.id.clone(),
        // The matched category's hex color, or `None` for untracked /
        // categories without one (or a blank one) — the event insert omits
        // the label then. Never inherited from the pattern or the parent.
        color_hex: category
            .map(|category| category.color.trim().to_string())
            .filter(|color| !color.is_empty()),
    })
}

/// A resolved target calendar for a started event (local `google_calendars.id`
/// — the Google id itself lives on the row the event insert re-reads).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetCalendar {
    calendar_id: String,
    /// Matched category's hex color; `None` when the title is untracked or
    /// the category has no (non-blank) color — the event insert omits the
    /// label then.
    color_hex: Option<String>,
}

/// Whether a calendar looks writable: Google `access_role` is `owner` or
/// `writer`.
fn is_writable(calendar: &crate::models::GoogleCalendar) -> bool {
    calendar.access_role == "owner" || calendar.access_role == "writer"
}

// ──────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────

fn is_valid_priority(priority: &str) -> bool {
    matches!(priority, "high" | "medium" | "low")
}

fn is_valid_difficulty(difficulty: &str) -> bool {
    matches!(difficulty, "easy" | "medium" | "hard")
}

fn to_view(task: &Task, taxonomy: &Taxonomy, focused_task_id: Option<&str>) -> TaskView {
    let outcome = classify(&task.title, CalendarScope::Ignore, &taxonomy.matchers);
    // Resolve the category AND the display_title together: a Matched,
    // non-untracked category splits its first matching pattern's hole off the
    // title ("Review Q3 | Work" → "Review Q3"); every other outcome — no
    // pattern, no hole, untracked, conflict — keeps the title verbatim.
    let (category, display_title) = match &outcome {
        ClassifyOutcome::Matched { category_id } => {
            let category = taxonomy
                .categories
                .iter()
                .find(|category| category.id == *category_id)
                // A task matched a category that vanished between the pattern
                // build and here (impossible in one run, but never panic on read):
                // fall back to the untracked sink.
                .map(|category| summary_for(category, &taxonomy.categories))
                .or_else(|| untracked_summary(&taxonomy.categories));
            match category {
                Some(category) if !category.is_untracked => {
                    // `load_taxonomy` builds a matcher for every living
                    // category, so the lookup cannot fail; `split_affixes`
                    // degrades to `title` when the pattern has no hole.
                    let display_title = taxonomy
                        .matchers
                        .iter()
                        .find(|matcher| matcher.category_id == category.id)
                        .map(|matcher| split_affixes(&task.title, matcher).2)
                        .unwrap_or_else(|| task.title.clone());
                    (Some(category), display_title)
                }
                _ => (category, task.title.clone()),
            }
        }
        ClassifyOutcome::Untracked { .. } => (
            untracked_summary(&taxonomy.categories),
            task.title.clone(),
        ),
    };
    let category = category.expect("ensure_taxonomy guarantees the untracked sink exists");
    let focused = task.status == TASK_STATUS_IN_PROGRESS
        && Some(task.id.as_str()) == focused_task_id;
    TaskView {
        id: task.id.clone(),
        user_id: task.user_id.clone(),
        title: task.title.clone(),
        display_title,
        description: task.description.clone(),
        duration_minutes: task.duration_minutes,
        priority: task.priority.clone(),
        difficulty: task.difficulty.clone(),
        sort_order: task.sort_order,
        status: task.status.clone(),
        created_at: task.created_at.clone(),
        updated_at: task.updated_at.clone(),
        focused,
        category,
        agenda: TaskAgenda::Unloaded,
    }
}

/// The `untracked` sink summary; `None` only before the first seed (callers
/// run `ensure_taxonomy` first, and the sink is undeletable).
fn untracked_summary(categories: &[TaskCategory]) -> Option<TaskCategorySummary> {
    categories
        .iter()
        .find(|category| category.is_untracked)
        .map(|category| summary_for(category, categories))
}

fn summary_for(category: &TaskCategory, categories: &[TaskCategory]) -> TaskCategorySummary {
    // Inherited list: a child takes the parent root's list_id; a root takes
    // its own (untracked has none).
    let inherited_list_id = match category.parent_id.as_deref() {
        Some(parent_id) => categories
            .iter()
            .find(|entry| entry.id == parent_id)
            .and_then(|parent| parent.list_id.clone()),
        None => category.list_id.clone(),
    };
    TaskCategorySummary {
        id: category.id.clone(),
        title: category.title.clone(),
        slug: category.slug.clone(),
        list_id: category.list_id.clone(),
        inherited_list_id,
        is_untracked: category.is_untracked,
        color: category.color.clone(),
    }
}

/// Resolves a title to a single non-untracked category id, enforcing the
/// locked create/update rules:
/// - 0 matches → `title does not match a category`
/// - several matches (cross-tree conflict) → `title matches multiple categories`
/// - the matched category is the `untracked` sink → `title matches untracked`
///
/// A title matching only a root whose children do not match (parent
/// remainder) resolves to the root — `classify` already drops parents beaten
/// by their own children, so a single leftover match is always OK here.
fn resolve_category(title: &str, taxonomy: &Taxonomy) -> Result<String, TasksError> {
    match classify(title, CalendarScope::Ignore, &taxonomy.matchers) {
        ClassifyOutcome::Matched { category_id } => {
            if taxonomy
                .categories
                .iter()
                .any(|category| category.id == category_id && category.is_untracked)
            {
                return Err(TasksError::Invalid("title matches untracked".to_string()));
            }
            Ok(category_id)
        }
        ClassifyOutcome::Untracked { conflict: false } => {
            Err(TasksError::Invalid("title does not match a category".to_string()))
        }
        ClassifyOutcome::Untracked { conflict: true } => {
            Err(TasksError::Invalid("title matches multiple categories".to_string()))
        }
    }
}

/// Loads living categories and their patterns in two concurrent queries
/// (list + bulk patterns), matching `list_categories`.
async fn load_taxonomy(
    category_repo: &dyn TaskCategoryRepo,
    user_id: &str,
) -> Result<Taxonomy, RepoError> {
    let (categories, patterns) = futures::join!(
        category_repo.list_by_user_id(user_id),
        category_repo.list_patterns_by_user_id(user_id),
    );
    Ok(taxonomy_from(categories?, patterns?))
}

/// Builds the [`Taxonomy`] from already-loaded rows: every living category's
/// patterns grouped by category (one bulk query, no per-category N+1), each
/// category's regexes compiled once into its matcher.
fn taxonomy_from(categories: Vec<TaskCategory>, patterns: Vec<TaskCategoryPattern>) -> Taxonomy {
    let mut patterns_by_category: HashMap<String, Vec<TaskCategoryPattern>> = HashMap::new();
    for pattern in patterns {
        patterns_by_category
            .entry(pattern.category_id.clone())
            .or_default()
            .push(pattern);
    }

    let mut matchers = Vec::with_capacity(categories.len());
    for category in &categories {
        let patterns = patterns_by_category.remove(&category.id).unwrap_or_default();
        matchers.push(CategoryWithPatterns::new(
            category.id.clone(),
            category.parent_id.clone(),
            patterns,
        ));
    }
    Taxonomy { categories, matchers }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::models::{
        GoogleCalendar, GoogleOAuthToken, NewCalendar, NewCalendarEvent, NewTask,
        NewTaskCategory, NewTaskCategoryInput, NewTaskCategoryPattern, NewTaskList, NewToken,
        TaskCategory, TaskCategoryPattern, TaskList, TaskLog, NewUser, UpdateTaskCategory,
        UpdateTaskList, User,
    };
    use crate::oauth::{HttpClient, HttpError};
    use crate::realtime::{noop_notify, RecordingNotify};
    use crate::repo::{
        CalendarEventRepo, CalendarRepo, TaskCategoryRepo, TaskLogRepo, TokenRepo, UserRepo,
    };

    // ──────────────────────────────────────────
    // Fakes
    // ──────────────────────────────────────────

    /// In-memory `TaskRepo` mirroring D1 semantics: soft-deleted rows are
    /// filtered from reads, updates are partial (COALESCE).
    struct FakeTaskRepo {
        stored: Mutex<Vec<Task>>,
        next_id: Mutex<u64>,
    }

    impl FakeTaskRepo {
        fn new() -> Self {
            Self {
                stored: Mutex::new(Vec::new()),
                next_id: Mutex::new(1),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl TaskRepo for FakeTaskRepo {
        async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<Task>, RepoError> {
            let mut rows: Vec<Task> = self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.deleted_at.is_none())
                .cloned()
                .collect();
            // Mirrors TASK_LIST_BY_USER_ID_SQL (stable sort ties by id).
            rows.sort_by(|a, b| {
                (
                    a.status.as_str(),
                    a.sort_order,
                    a.created_at.as_str(),
                    &a.id,
                )
                    .cmp(&(
                        b.status.as_str(),
                        b.sort_order,
                        b.created_at.as_str(),
                        &b.id,
                    ))
            });
            Ok(rows)
        }

        async fn list_in_progress(&self) -> Result<Vec<Task>, RepoError> {
            // Mirrors TASK_LIST_IN_PROGRESS_SQL: living rows with the
            // IN_PROGRESS status, across all users.
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.status == TASK_STATUS_IN_PROGRESS && row.deleted_at.is_none())
                .cloned()
                .collect())
        }

        async fn list_user_ids_with_open_tasks(&self) -> Result<Vec<String>, RepoError> {
            // Mirrors TASK_LIST_USER_IDS_WITH_OPEN_SQL: distinct living owners
            // of a still-actionable task.
            let rows = self.stored.lock().unwrap();
            let mut ids: Vec<String> = rows
                .iter()
                .filter(|row| {
                    row.deleted_at.is_none()
                        && matches!(
                            row.status.as_str(),
                            TASK_STATUS_OPEN
                                | TASK_STATUS_PLANNED
                                | TASK_STATUS_IN_PROGRESS
                                | TASK_STATUS_WAITING
                        )
                })
                .map(|row| row.user_id.clone())
                .collect();
            ids.sort();
            ids.dedup();
            Ok(ids)
        }

        async fn get_by_id(&self, id: &str) -> Result<Option<Task>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| row.id == id && row.deleted_at.is_none())
                .cloned())
        }

        async fn insert(&self, task: NewTask) -> Result<Task, RepoError> {
            let mut next = self.next_id.lock().unwrap();
            let row = Task {
                id: format!("task-{next}"),
                user_id: task.user_id.clone(),
                title: task.title.clone(),
                description: task.description.clone(),
                duration_minutes: task.duration_minutes,
                priority: task.priority.clone(),
                difficulty: task.difficulty.clone(),
                sort_order: task.sort_order,
                status: TASK_STATUS_OPEN.to_string(),
                created_at: "2026-08-18T00:00:00Z".to_string(),
                updated_at: "2026-08-18T00:00:00Z".to_string(),
                deleted_at: None,
            };
            *next += 1;
            self.stored.lock().unwrap().push(row.clone());
            Ok(row)
        }

        async fn shift_sort_order(
            &self,
            user_id: &str,
            status: &str,
            from_inclusive: i64,
        ) -> Result<(), RepoError> {
            // Same semantics as TASK_SHIFT_SORT_ORDER_SQL: `i64::MAX` opens
            // the range top for the +1 shift.
            self.shift_sort_order_by(user_id, status, from_inclusive, i64::MAX, 1)
                .await
        }

        async fn shift_sort_order_by(
            &self,
            user_id: &str,
            status: &str,
            from_inclusive: i64,
            to_inclusive: i64,
            delta: i64,
        ) -> Result<(), RepoError> {
            // Mirrors TASK_SHIFT_SORT_ORDER_RANGE_SQL.
            let mut stored = self.stored.lock().unwrap();
            for row in stored.iter_mut() {
                if row.user_id == user_id
                    && row.status == status
                    && row.deleted_at.is_none()
                    && row.sort_order >= from_inclusive
                    && row.sort_order <= to_inclusive
                {
                    row.sort_order += delta;
                }
            }
            Ok(())
        }

        async fn update(
            &self,
            id: &str,
            updates: &UpdateTask,
        ) -> Result<Option<Task>, RepoError> {
            let mut stored = self.stored.lock().unwrap();
            let Some(row) = stored
                .iter_mut()
                .find(|row| row.id == id && row.deleted_at.is_none())
            else {
                return Ok(None);
            };
            if let Some(title) = &updates.title {
                row.title = title.clone();
            }
            if let Some(description) = &updates.description {
                row.description = description.clone();
            }
            if let Some(duration_minutes) = updates.duration_minutes {
                row.duration_minutes = duration_minutes;
            }
            if let Some(priority) = &updates.priority {
                row.priority = priority.clone();
            }
            if let Some(difficulty) = &updates.difficulty {
                row.difficulty = difficulty.clone();
            }
            row.updated_at = "2026-08-18T01:00:00Z".to_string();
            Ok(Some(row.clone()))
        }

        async fn set_status(
            &self,
            id: &str,
            status: &str,
            now_rfc3339: &str,
        ) -> Result<Option<Task>, RepoError> {
            let mut stored = self.stored.lock().unwrap();
            let Some(row) = stored
                .iter_mut()
                .find(|row| row.id == id && row.deleted_at.is_none())
            else {
                return Ok(None);
            };
            row.status = status.to_string();
            row.updated_at = now_rfc3339.to_string();
            Ok(Some(row.clone()))
        }

        async fn set_sort_order(&self, id: &str, sort_order: i64) -> Result<Option<Task>, RepoError> {
            // Mirrors TASK_SET_SORT_ORDER_SQL: rank only — no status, no
            // `updated_at`.
            let mut stored = self.stored.lock().unwrap();
            let Some(row) = stored
                .iter_mut()
                .find(|row| row.id == id && row.deleted_at.is_none())
            else {
                return Ok(None);
            };
            row.sort_order = sort_order;
            Ok(Some(row.clone()))
        }

        async fn max_sort_order(
            &self,
            user_id: &str,
            status: &str,
            exclude_id: Option<&str>,
        ) -> Result<Option<i64>, RepoError> {
            // Mirrors TASK_MAX_SORT_ORDER_SQL: the highest living `sort_order`
            // of the user+status pile, or `None` when the pile is empty.
            // `exclude_id` keeps the mover's leftover rank out of its own
            // append target (the SQL's `AND id != ?`).
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| {
                    row.user_id == user_id
                        && row.status == status
                        && row.deleted_at.is_none()
                        && exclude_id.map_or(true, |excluded| row.id != excluded)
                })
                .map(|row| row.sort_order)
                .max())
        }

        async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
            if let Some(row) = self
                .stored
                .lock()
                .unwrap()
                .iter_mut()
                .find(|row| row.id == id && row.deleted_at.is_none())
            {
                row.deleted_at = Some(now_rfc3339.to_string());
                row.updated_at = now_rfc3339.to_string();
            }
            Ok(())
        }
    }

    /// In-memory `AgendaItemRepo` with the membership semantics the placement
    /// verbs rely on: `insert` is `INSERT OR IGNORE` on the per-date unique
    /// key, `set_local_date` moves the row itself, and `delete_by_ref` drops
    /// **every** matching row. The remaining reads are honest in-memory
    /// filters (the tasks service only uses the placement verbs).
    struct FakeAgendaItemRepo {
        stored: Mutex<Vec<crate::models::AgendaItem>>,
        next_id: Mutex<u64>,
        fail_date_writes: Mutex<bool>,
        race_next_insert: Mutex<Option<crate::models::AgendaItem>>,
    }

    impl FakeAgendaItemRepo {
        fn new() -> Self {
            Self {
                stored: Mutex::new(Vec::new()),
                next_id: Mutex::new(1),
                fail_date_writes: Mutex::new(false),
                race_next_insert: Mutex::new(None),
            }
        }

        fn fail_date_writes(&self, fail: bool) {
            *self.fail_date_writes.lock().unwrap() = fail;
        }

        fn race_insert_with(&self, row: crate::models::AgendaItem) {
            *self.race_next_insert.lock().unwrap() = Some(row);
        }

        /// Every row of `user_id` in insertion order — the tests' direct
        /// window into the membership table.
        fn rows(&self, user_id: &str) -> Vec<crate::models::AgendaItem> {
            self.stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id)
                .cloned()
                .collect()
        }

        /// Directly relocates a stored row (the "the row sits on another day"
        /// setup — the service verbs only ever move onto today).
        fn move_row(&self, id: &str, local_date: &str, sort_order: i64) {
            let mut stored = self.stored.lock().unwrap();
            let row = stored.iter_mut().find(|row| row.id == id).expect("agenda row");
            row.local_date = local_date.to_string();
            row.sort_order = sort_order;
        }
    }

    #[async_trait::async_trait(?Send)]
    impl AgendaItemRepo for FakeAgendaItemRepo {
        async fn list_by_user_and_date(
            &self,
            user_id: &str,
            local_date: &str,
        ) -> Result<Vec<crate::models::AgendaItem>, RepoError> {
            let mut rows: Vec<crate::models::AgendaItem> = self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.local_date == local_date)
                .cloned()
                .collect();
            rows.sort_by(|a, b| (a.sort_order, &a.created_at).cmp(&(b.sort_order, &b.created_at)));
            Ok(rows)
        }

        async fn list_by_user_and_date_range(
            &self,
            user_id: &str,
            from: &str,
            to: &str,
        ) -> Result<Vec<crate::models::AgendaItem>, RepoError> {
            let mut rows: Vec<crate::models::AgendaItem> = self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| {
                    row.user_id == user_id
                        && row.local_date.as_str() >= from
                        && row.local_date.as_str() <= to
                })
                .cloned()
                .collect();
            rows.sort_by(|a, b| {
                (&a.local_date, a.sort_order, &a.created_at)
                    .cmp(&(&b.local_date, b.sort_order, &b.created_at))
            });
            Ok(rows)
        }

        async fn min_local_date(&self, user_id: &str) -> Result<Option<String>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id)
                .map(|row| row.local_date.as_str())
                .min()
                .map(str::to_string))
        }

        async fn oldest_pending_local_date_before(
            &self,
            _user_id: &str,
            _before: &str,
        ) -> Result<Option<String>, RepoError> {
            // Not on any path the tasks service takes (the range read owns it).
            Ok(None)
        }

        async fn get_by_id(
            &self,
            id: &str,
        ) -> Result<Option<crate::models::AgendaItem>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| row.id == id)
                .cloned())
        }

        async fn get_by_key(
            &self,
            user_id: &str,
            local_date: &str,
            kind: &str,
            ref_id: &str,
        ) -> Result<Option<crate::models::AgendaItem>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| {
                    row.user_id == user_id
                        && row.local_date == local_date
                        && row.kind == kind
                        && row.ref_id == ref_id
                })
                .cloned())
        }

        async fn get_by_ref(
            &self,
            user_id: &str,
            kind: &str,
            ref_id: &str,
        ) -> Result<Option<crate::models::AgendaItem>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| {
                    row.user_id == user_id && row.kind == kind && row.ref_id == ref_id
                })
                .cloned())
        }

        async fn insert(
            &self,
            item: NewAgendaItem,
        ) -> Result<crate::models::AgendaItem, RepoError> {
            let race = self.race_next_insert.lock().unwrap().take();
            let mut stored = self.stored.lock().unwrap();
            if let Some(row) = race {
                stored.push(row);
            }
            // idx_agenda_items_one_per_task is `(user_id, ref_id) WHERE kind =
            // 'task'`: a task holds ONE row on ANY date, so a second insert for
            // the same task is ignored too — the stored date and rank win.
            if item.kind == AGENDA_KIND_TASK {
                if let Some(existing) = stored.iter().find(|row| {
                    row.user_id == item.user_id
                        && row.kind == item.kind
                        && row.ref_id == item.ref_id
                }) {
                    return Ok(existing.clone());
                }
            }
            // INSERT OR IGNORE: the UNIQUE key already holds a row → return it
            // unchanged (an append never reshuffles an existing item).
            if let Some(existing) = stored.iter().find(|row| {
                row.user_id == item.user_id
                    && row.local_date == item.local_date
                    && row.kind == item.kind
                    && row.ref_id == item.ref_id
            }) {
                return Ok(existing.clone());
            }
            let mut next = self.next_id.lock().unwrap();
            let row = crate::models::AgendaItem {
                id: format!("ai-{next}"),
                user_id: item.user_id,
                local_date: item.local_date,
                kind: item.kind,
                ref_id: item.ref_id,
                sort_order: item.sort_order,
                created_at: "2026-08-23T00:00:00Z".to_string(),
                updated_at: "2026-08-23T00:00:00Z".to_string(),
            };
            *next += 1;
            stored.push(row.clone());
            Ok(row)
        }

        async fn list_by_refs(
            &self,
            user_id: &str,
            kind: &str,
            ref_ids: &[String],
        ) -> Result<Vec<crate::models::AgendaItem>, RepoError> {
            if ref_ids.is_empty() {
                return Ok(Vec::new());
            }
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| {
                    row.user_id == user_id
                        && row.kind == kind
                        && ref_ids.iter().any(|id| id == &row.ref_id)
                })
                .cloned()
                .collect())
        }

        async fn insert_many(&self, rows: Vec<NewAgendaItem>) -> Result<(), RepoError> {
            for row in rows {
                self.insert(row).await?;
            }
            Ok(())
        }

        async fn hard_delete(&self, id: &str) -> Result<(), RepoError> {
            self.stored.lock().unwrap().retain(|row| row.id != id);
            Ok(())
        }

        async fn delete_by_ref(
            &self,
            user_id: &str,
            kind: &str,
            ref_id: &str,
        ) -> Result<(), RepoError> {
            // Mirrors AGENDA_ITEM_DELETE_BY_REF_SQL: EVERY matching row.
            self.stored.lock().unwrap().retain(|row| {
                !(row.user_id == user_id && row.kind == kind && row.ref_id == ref_id)
            });
            Ok(())
        }

        async fn delete_by_refs(
            &self,
            user_id: &str,
            kind: &str,
            ref_ids: &[String],
        ) -> Result<(), RepoError> {
            // Mirrors build_agenda_item_delete_by_refs_sql: every matching row
            // of the user's `kind`; empty input touches nothing.
            if ref_ids.is_empty() {
                return Ok(());
            }
            self.stored.lock().unwrap().retain(|row| {
                !(row.user_id == user_id
                    && row.kind == kind
                    && ref_ids.iter().any(|id| id == &row.ref_id))
            });
            Ok(())
        }

        async fn max_sort_order(
            &self,
            user_id: &str,
            local_date: &str,
        ) -> Result<Option<i64>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.local_date == local_date)
                .map(|row| row.sort_order)
                .max())
        }

        async fn set_sort_order(&self, id: &str, sort_order: i64) -> Result<(), RepoError> {
            if let Some(row) = self.stored.lock().unwrap().iter_mut().find(|row| row.id == id) {
                row.sort_order = sort_order;
            }
            Ok(())
        }

        async fn set_local_date(
            &self,
            id: &str,
            local_date: &str,
            sort_order: i64,
        ) -> Result<(), RepoError> {
            if *self.fail_date_writes.lock().unwrap() {
                return Err(RepoError::Backend("agenda date write failed".to_string()));
            }
            // Mirrors AGENDA_ITEM_SET_LOCAL_DATE_SQL: the row travels, ranks
            // are not shifted.
            if let Some(row) = self.stored.lock().unwrap().iter_mut().find(|row| row.id == id) {
                row.local_date = local_date.to_string();
                row.sort_order = sort_order;
            }
            Ok(())
        }

        async fn shift_sort_order(
            &self,
            user_id: &str,
            local_date: &str,
            from_rank: i64,
            delta: i64,
        ) -> Result<(), RepoError> {
            for row in self.stored.lock().unwrap().iter_mut() {
                if row.user_id == user_id
                    && row.local_date == local_date
                    && row.sort_order >= from_rank
                {
                    row.sort_order += delta;
                }
            }
            Ok(())
        }
    }

    /// In-memory `UserRepo` mirroring the focus pointer (task-focus, slice 3):
    /// the `focused_task_id` lock lives here, exactly like the D1 row.
    #[derive(Default)]
    struct FakeUserRepo {
        focused_task_id: Mutex<Option<String>>,
    }

    impl FakeUserRepo {
        fn focused(task_id: &str) -> Self {
            Self {
                focused_task_id: Mutex::new(Some(task_id.to_string())),
            }
        }

        fn pointer(&self) -> Option<String> {
            self.focused_task_id.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl UserRepo for FakeUserRepo {
        async fn get_by_id(&self, _id: &str) -> Result<Option<User>, RepoError> {
            Ok(Some(User {
                id: "u-1".to_string(),
                google_id: "google-1".to_string(),
                email: "u-1@example.com".to_string(),
                name: "U1".to_string(),
                picture: None,
                created_at: "2026-08-18T00:00:00Z".to_string(),
                updated_at: "2026-08-18T00:00:00Z".to_string(),
                deleted_at: None,
                focused_task_id: self.pointer(),
                integration_type: crate::models::IntegrationType::Google,
            }))
        }

        async fn get_by_google_id(&self, _google_id: &str) -> Result<Option<User>, RepoError> {
            Ok(None)
        }

        async fn upsert_by_google_id(&self, _user: NewUser) -> Result<User, RepoError> {
            Err(RepoError::NotFound)
        }

        async fn set_focused_task_id(
            &self,
            _user_id: &str,
            task_id: Option<&str>,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            *self.focused_task_id.lock().unwrap() = task_id.map(str::to_string);
            Ok(())
        }
    }

    /// In-memory `TaskListRepo` for seeding via `list_lists`.
    struct FakeTaskListRepo {
        stored: Mutex<Vec<TaskList>>,
        next_id: Mutex<u64>,
    }

    impl FakeTaskListRepo {
        fn new() -> Self {
            Self {
                stored: Mutex::new(Vec::new()),
                next_id: Mutex::new(1),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl TaskListRepo for FakeTaskListRepo {
        async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<TaskList>, RepoError> {
            let mut rows: Vec<TaskList> = self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.deleted_at.is_none())
                .cloned()
                .collect();
            rows.sort_by(|a, b| (a.sort_order, &a.name).cmp(&(b.sort_order, &b.name)));
            Ok(rows)
        }

        async fn get_by_id(&self, id: &str) -> Result<Option<TaskList>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| row.id == id && row.deleted_at.is_none())
                .cloned())
        }

        async fn insert(&self, list: NewTaskList) -> Result<TaskList, RepoError> {
            let mut next = self.next_id.lock().unwrap();
            let row = TaskList {
                id: format!("list-{next}"),
                user_id: list.user_id,
                name: list.name,
                color: list.color,
                sort_order: list.sort_order,
                created_at: "2026-08-18T00:00:00Z".to_string(),
                updated_at: "2026-08-18T00:00:00Z".to_string(),
                deleted_at: None,
            };
            *next += 1;
            self.stored.lock().unwrap().push(row.clone());
            Ok(row)
        }

        async fn update(
            &self,
            _id: &str,
            _updates: &UpdateTaskList,
        ) -> Result<Option<TaskList>, RepoError> {
            Ok(None)
        }

        async fn soft_delete(&self, _id: &str, _now_rfc3339: &str) -> Result<(), RepoError> {
            Ok(())
        }

        async fn count_by_user_id(&self, user_id: &str) -> Result<i64, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.deleted_at.is_none())
                .count() as i64)
        }

        async fn count_root_categories_for_list(&self, _list_id: &str) -> Result<i64, RepoError> {
            Ok(0)
        }
    }

    /// In-memory `TaskCategoryRepo` with real insert/pattern replacement so
    /// `ensure_taxonomy` and child creation work end to end.
    struct FakeTaskCategoryRepo {
        stored: Mutex<Vec<TaskCategory>>,
        patterns: Mutex<HashMap<String, Vec<TaskCategoryPattern>>>,
        next_id: Mutex<u64>,
        // Call counters locking the N+1 regression: `load_taxonomy` must
        // never fall back to per-category pattern queries.
        list_by_user_id_calls: Mutex<usize>,
        list_patterns_by_user_id_calls: Mutex<usize>,
        list_patterns_by_category_id_calls: Mutex<usize>,
    }

    impl FakeTaskCategoryRepo {
        fn new() -> Self {
            Self {
                stored: Mutex::new(Vec::new()),
                patterns: Mutex::new(HashMap::new()),
                next_id: Mutex::new(1),
                list_by_user_id_calls: Mutex::new(0),
                list_patterns_by_user_id_calls: Mutex::new(0),
                list_patterns_by_category_id_calls: Mutex::new(0),
            }
        }

        /// Ids of the user's living categories matching a predicate.
        fn ids(&self, user_id: &str, is_untracked: bool) -> Vec<String> {
            self.stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.is_untracked == is_untracked)
                .map(|row| row.id.clone())
                .collect()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl TaskCategoryRepo for FakeTaskCategoryRepo {
        async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<TaskCategory>, RepoError> {
            *self.list_by_user_id_calls.lock().unwrap() += 1;
            let mut rows: Vec<TaskCategory> = self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.deleted_at.is_none())
                .cloned()
                .collect();
            rows.sort_by(|a, b| (a.sort_order, &a.title).cmp(&(b.sort_order, &b.title)));
            Ok(rows)
        }

        async fn get_by_id(&self, id: &str) -> Result<Option<TaskCategory>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| row.id == id && row.deleted_at.is_none())
                .cloned())
        }

        async fn insert(&self, category: NewTaskCategory) -> Result<TaskCategory, RepoError> {
            let mut next = self.next_id.lock().unwrap();
            let row = TaskCategory {
                id: format!("cat-{next}"),
                user_id: category.user_id,
                list_id: category.list_id,
                parent_id: category.parent_id,
                title: category.title,
                slug: category.slug,
                color: category.color,
                is_productive: category.is_productive,
                google_calendar_id: category.google_calendar_id,
                sort_order: category.sort_order,
                is_untracked: category.is_untracked,
                created_at: "2026-08-18T00:00:00Z".to_string(),
                updated_at: "2026-08-18T00:00:00Z".to_string(),
                deleted_at: None,
            };
            *next += 1;
            self.stored.lock().unwrap().push(row.clone());
            Ok(row)
        }

        async fn update(
            &self,
            _id: &str,
            _updates: &UpdateTaskCategory,
        ) -> Result<Option<TaskCategory>, RepoError> {
            Ok(None)
        }

        async fn soft_delete(&self, _id: &str, _now_rfc3339: &str) -> Result<(), RepoError> {
            Ok(())
        }

        async fn count_by_user_id(&self, user_id: &str) -> Result<i64, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.deleted_at.is_none())
                .count() as i64)
        }

        async fn count_children(&self, _category_id: &str) -> Result<i64, RepoError> {
            Ok(0)
        }

        async fn get_untracked(&self, user_id: &str) -> Result<Option<TaskCategory>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| row.user_id == user_id && row.is_untracked && row.deleted_at.is_none())
                .cloned())
        }

        async fn list_patterns_by_category_id(
            &self,
            category_id: &str,
        ) -> Result<Vec<TaskCategoryPattern>, RepoError> {
            *self.list_patterns_by_category_id_calls.lock().unwrap() += 1;
            let mut rows = self
                .patterns
                .lock()
                .unwrap()
                .get(category_id)
                .cloned()
                .unwrap_or_default();
            rows.sort_by_key(|row| row.sort_order);
            Ok(rows)
        }

        async fn list_patterns_by_user_id(
            &self,
            user_id: &str,
        ) -> Result<Vec<TaskCategoryPattern>, RepoError> {
            *self.list_patterns_by_user_id_calls.lock().unwrap() += 1;
            // Mirrors TASK_CATEGORY_PATTERNS_LIST_BY_USER_ID_SQL: only living
            // categories' patterns, ordered by category then sort_order.
            let living: Vec<String> = self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|row| row.user_id == user_id && row.deleted_at.is_none())
                .map(|row| row.id.clone())
                .collect();
            let patterns = self.patterns.lock().unwrap();
            let mut rows: Vec<TaskCategoryPattern> = living
                .iter()
                .filter_map(|category_id| patterns.get(category_id))
                .flatten()
                .cloned()
                .collect();
            rows.sort_by(|a, b| {
                a.category_id
                    .cmp(&b.category_id)
                    .then_with(|| a.sort_order.cmp(&b.sort_order))
            });
            Ok(rows)
        }

        async fn replace_patterns(
            &self,
            category_id: &str,
            patterns: Vec<NewTaskCategoryPattern>,
        ) -> Result<(), RepoError> {
            let mut stored = self.patterns.lock().unwrap();
            stored.remove(category_id);
            let rows: Vec<TaskCategoryPattern> = patterns
                .into_iter()
                .enumerate()
                .map(|(sort_order, input)| TaskCategoryPattern {
                    id: format!("pat-{category_id}-{sort_order}"),
                    category_id: category_id.to_string(),
                    regex: input.regex,
                    google_calendar_id: input.google_calendar_id,
                    sort_order: sort_order as i64,
                    created_at: "2026-08-18T00:00:00Z".to_string(),
                    updated_at: "2026-08-18T00:00:00Z".to_string(),
                })
                .collect();
            stored.insert(category_id.to_string(), rows);
            Ok(())
        }

        async fn delete_patterns_by_category_id(&self, category_id: &str) -> Result<(), RepoError> {
            self.patterns.lock().unwrap().remove(category_id);
            Ok(())
        }
    }

    // ──────────────────────────────────────────
    // Helpers
    // ──────────────────────────────────────────

    fn pattern(regex: &str) -> NewTaskCategoryPattern {
        NewTaskCategoryPattern {
            regex: regex.to_string(),
            google_calendar_id: None,
        }
    }

    fn input(title: &str) -> NewTaskInput {
        NewTaskInput {
            title: title.to_string(),
            description: None,
            duration_minutes: None,
            priority: None,
            difficulty: None,
        }
    }

    /// Seeds a fresh user's taxonomy (4 lists, 4 roots + untracked, 8
    /// patterns) through the exact path the app uses, returning the repos.
    /// Seeds a fresh user's taxonomy (4 lists, 4 roots + untracked, 8
    /// patterns) through the exact path the app uses, returning the repos, the
    /// agenda membership fake, and a calendar fake with **no primary** (so
    /// civil today is UTC in these tests).
    #[allow(clippy::type_complexity)]
    fn seeded() -> (
        FakeTaskListRepo,
        FakeTaskCategoryRepo,
        FakeTaskRepo,
        FakeAgendaItemRepo,
        FakeCalendarRepo,
    ) {
        let lists = FakeTaskListRepo::new();
        let categories = FakeTaskCategoryRepo::new();
        let tasks = FakeTaskRepo::new();
        let agenda = FakeAgendaItemRepo::new();
        let calendars = FakeCalendarRepo::with(Vec::new());
        pollster::block_on(crate::list_lists(&lists, &categories, "u-1")).unwrap();
        (lists, categories, tasks, agenda, calendars)
    }

    fn category_ids_by_slug(repo: &FakeTaskCategoryRepo) -> HashMap<String, String> {
        repo.stored
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.user_id == "u-1" && row.deleted_at.is_none())
            .filter_map(|row| Some((row.slug.clone(), row.id.clone())))
            .collect()
    }

    // ──────────────────────────────────────────
    // Create
    // ──────────────────────────────────────────

    #[test]
    fn create_matches_root_exact_title_and_pipe_suffix() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let work = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(work.task.status, "OPEN");
        assert_eq!(work.task.duration_minutes, 15, "duration defaults to 15");
        assert_eq!(work.task.priority, "medium", "priority defaults to medium");
        assert_eq!(work.task.difficulty, "easy", "difficulty defaults to easy");
        assert_eq!(work.task.category.title, "Work");
        assert!(!work.task.category.is_untracked);
        assert!(work.task.category.inherited_list_id.is_some(), "root owns a list");
        // display_title mirrors the stored title: the exact `^Work$` pattern
        // has no hole to split off.
        assert_eq!(work.task.title, "Work");
        assert_eq!(work.task.display_title, "Work");

        let review = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Review Q3 | Work"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(review.task.category.title, "Work");
        assert_ne!(work.task.id, review.task.id, "titles are not unique");
        assert_eq!(work.task.category.id, review.task.category.id);
        // The stored title stays the full string; display_title is the hole
        // split off by the `^.* [|] Work$` pattern.
        assert_eq!(review.task.title, "Review Q3 | Work");
        assert_eq!(review.task.display_title, "Review Q3");
    }

    #[test]
    fn create_carries_display_title() {
        let (lists, categories, tasks, agenda, calendars) = seeded();

        // Exact root match: no hole, so display == title.
        let work = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(work.task.title, "Work");
        assert_eq!(work.task.display_title, "Work");

        // Pipe suffix on a root: the `.*` hole absorbs the prefix.
        let test = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Test | Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(test.task.title, "Test | Work", "title stays the stored full string");
        assert_eq!(test.task.display_title, "Test");

        // A child-filed title splits its own pattern's hole ("Hello! | SpicyHome"
        // files to the SpicyHome child's `^.* [|] SpicyHome$`, never to Work).
        spicyhome_child(&lists, &categories, None, None);
        let child = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Hello! | SpicyHome"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(child.task.category.title, "SpicyHome");
        assert_eq!(child.task.title, "Hello! | SpicyHome");
        assert_eq!(child.task.display_title, "Hello!");
    }

    #[test]
    fn create_task_appends_backlog_sort_order() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let second = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let third = work_task(&lists, &categories, &tasks, &agenda, &calendars);

        // The first task lands at the front of the Backlog pile (0); every
        // later create appends at max(sort_order)+1 without touching peers.
        // TaskView is a snapshot, so the persisted rows are asserted too.
        assert_eq!(first.sort_order, 0, "first task ranks 0 on an empty pile");
        assert_eq!(second.sort_order, 1, "second task appends at max+1");
        assert_eq!(third.sort_order, 2, "third task appends at max+1");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&first.id), 0, "first task stays at the front");
        assert_eq!(rank(&second.id), 1, "second task stays at rank 1");
        assert_eq!(rank(&third.id), 2, "third task stays at rank 2");
    }

    #[test]
    fn create_append_rank_ignores_other_users_open_tasks() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        // Another user's living OPEN pile must not inflate this user's
        // append rank (max_sort_order is user-scoped).
        pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-2", &input("Work"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        assert_eq!(first.sort_order, 0, "u-1's first task still ranks 0");
    }

    #[test]
    fn create_append_rank_ignores_non_open_living_rows() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let planned = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // A living non-OPEN row must not inflate the OPEN max.
        pollster::block_on(tasks.set_status(&planned.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        assert_eq!(first.sort_order, 0, "OPEN pile was empty, new task ranks 0");
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(
            stored.iter().find(|row| row.id == planned.id).unwrap().sort_order,
            0,
            "PLANNED row keeps its own rank"
        );
    }

    #[test]
    fn create_append_rank_ignores_soft_deleted_open_rows() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.soft_delete(&first.id, "2026-08-18T02:00:00Z")).unwrap();
        let second = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        assert_eq!(second.sort_order, 0, "soft-deleted OPEN row does not inflate the max");
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(stored.iter().find(|row| row.id == second.id).unwrap().sort_order, 0);
    }

    #[test]
    fn create_unmatched_title_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let err = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("asdf"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "title does not match a category"));
        assert_eq!(tasks.stored.lock().unwrap().len(), 0, "nothing persisted");
    }

    #[test]
    fn create_title_matching_two_roots_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        // Give Fitness the same pattern as Work so "Work" matches two roots.
        let ids = category_ids_by_slug(&categories);
        pollster::block_on(categories.replace_patterns(
            &ids["fitness"],
            vec![pattern("^Work$")],
        ))
        .unwrap();
        let err = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "title matches multiple categories"));
    }

    #[test]
    fn create_title_matching_untracked_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        // The sink normally has no patterns; give it one to prove the guard.
        let untracked_id = categories.ids("u-1", true).pop().unwrap();
        pollster::block_on(categories.replace_patterns(
            &untracked_id,
            vec![pattern("^Untracked$")],
        ))
        .unwrap();
        let err = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Untracked"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "title matches untracked"));
    }

    #[test]
    fn create_parent_remainder_is_allowed() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        // A child whose own pattern does not match the parent's title.
        let ids = category_ids_by_slug(&categories);
        let child = pollster::block_on(crate::categories::create_category(
            &categories,
            &lists,
            "u-1",
            &NewTaskCategoryInput {
                title: "Coding".to_string(),
                slug: None,
                color: "#4285f4".to_string(),
                is_productive: None,
                google_calendar_id: None,
                list_id: None,
                parent_id: Some(ids["work"].clone()),
                sort_order: None,
                is_untracked: None,
                patterns: vec![pattern("^Code$")],
            },
        ))
        .unwrap()
        .category;

        // "Work" matches only the root (parent remainder) → allowed, root.
        let work = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(work.task.category.id, ids["work"]);
        assert_eq!(work.task.category.inherited_list_id, categories.stored.lock().unwrap().iter().find(|c| c.id == ids["work"]).unwrap().list_id);

        // "Code" matches only the child → allowed, child (inherits the root's
        // list).
        let code = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Code"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(code.task.category.id, child.id);
        assert_eq!(code.task.category.inherited_list_id, work.task.category.inherited_list_id);
    }

    #[test]
    fn create_validates_duration_and_priority() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let zero_duration = NewTaskInput {
            title: "Work".to_string(),
            description: None,
            duration_minutes: Some(0),
            priority: None,
            difficulty: None,
        };
        let err = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &zero_duration, &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "duration must be at least 1 minute"));

        let bad_priority = NewTaskInput {
            title: "Work".to_string(),
            description: None,
            duration_minutes: None,
            priority: Some("urgent".to_string()),
            difficulty: None,
        };
        let err = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &bad_priority, &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "priority must be one of high, medium, low"));

        // No case-coercion: uppercase and non-enum values are 400 too.
        for difficulty in ["HARD", "urgent"] {
            let bad_difficulty = NewTaskInput {
                title: "Work".to_string(),
                description: None,
                duration_minutes: None,
                priority: None,
                difficulty: Some(difficulty.to_string()),
            };
            let err = pollster::block_on(create_task(
                &lists, &categories, &tasks, "u-1", &bad_difficulty, &agenda, &calendars, NOW_UNIX,
            ))
            .unwrap_err();
            assert!(
                matches!(err, TasksError::Invalid(m) if m == "difficulty must be one of easy, medium, hard"),
                "{difficulty} is invalid"
            );
        }
        assert_eq!(tasks.stored.lock().unwrap().len(), 0, "nothing persisted");
    }

    #[test]
    fn create_stores_explicit_difficulty() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let input = NewTaskInput {
            title: "Work".to_string(),
            description: None,
            duration_minutes: None,
            priority: None,
            difficulty: Some("medium".to_string()),
        };
        let response = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input, &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(
            response.task.difficulty, "medium",
            "explicit difficulty is stored, not overwritten by the default"
        );
    }

    #[test]
    fn create_blank_title_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let err = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("   "), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "title must not be empty"));
    }

    #[test]
    fn first_create_seeds_taxonomy_so_fresh_user_can_file_tasks() {
        let lists = FakeTaskListRepo::new();
        let categories = FakeTaskCategoryRepo::new();
        let tasks = FakeTaskRepo::new();
        let agenda = FakeAgendaItemRepo::new();
        let calendars = FakeCalendarRepo::with(Vec::new());
        // No prior visit to /api/lists — create must seed internally.
        let response = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        assert_eq!(response.task.category.title, "Work");
        assert_eq!(
            pollster::block_on(categories.count_by_user_id("u-1")).unwrap(),
            5,
            "four roots + untracked seeded"
        );
    }

    // ──────────────────────────────────────────
    // Classify (blur preview)
    // ──────────────────────────────────────────

    #[test]
    fn classify_title_blank_title_is_invalid_without_a_lock() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        for title in ["", "   "] {
            let err = pollster::block_on(classify_title(&lists, &categories, "u-1", title, None))
                .unwrap_err();
            assert!(
                matches!(err, TasksError::Invalid(m) if m == "title must not be empty"),
                "{title:?}"
            );
        }
    }

    #[test]
    fn classify_title_unique_match_returns_the_category_summary() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        let response =
            pollster::block_on(classify_title(&lists, &categories, "u-1", "Work", None)).unwrap();
        match response {
            ClassifyResponse::Matched {
                category,
                prefix,
                suffix,
                persist_title,
                display_title,
            } => {
                assert_eq!(category.title, "Work");
                assert!(!category.is_untracked);
                assert!(category.inherited_list_id.is_some(), "root owns a list");
                // `^Work$` has no hole: no chrome, identity views.
                assert_eq!(prefix, "");
                assert_eq!(suffix, "");
                assert_eq!(persist_title, "Work");
                assert_eq!(display_title, "Work");
            }
            other => panic!("expected Matched, got {other:?}"),
        }
    }

    #[test]
    fn classify_title_no_match_reports_untracked_without_conflict() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        let response =
            pollster::block_on(classify_title(&lists, &categories, "u-1", "asdf", None)).unwrap();
        assert_eq!(
            response,
            ClassifyResponse::Untracked {
                conflict: false,
                categories: Vec::new(),
                prefix: String::new(),
                suffix: String::new(),
                persist_title: "asdf".to_string(),
                display_title: "asdf".to_string(),
            }
        );
    }

    #[test]
    fn classify_title_two_roots_conflict_names_both_categories() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        // Give Fitness the same pattern as Work so "Work" matches two roots
        // (mirrors create_title_matching_two_roots_is_invalid).
        let ids = category_ids_by_slug(&categories);
        pollster::block_on(categories.replace_patterns(&ids["fitness"], vec![pattern("^Work$")]))
            .unwrap();
        let response =
            pollster::block_on(classify_title(&lists, &categories, "u-1", "Work", None)).unwrap();
        match response {
            ClassifyResponse::Untracked {
                conflict: true,
                categories,
                prefix,
                suffix,
                persist_title,
                display_title,
            } => {
                assert_eq!(categories.len(), 2);
                let mut titles: Vec<&str> = categories.iter().map(|c| c.title.as_str()).collect();
                titles.sort();
                assert_eq!(titles, vec!["Fitness", "Work"]);
                // Untracked conflicts carry no chrome and identity views.
                assert_eq!(prefix, "");
                assert_eq!(suffix, "");
                assert_eq!(persist_title, "Work");
                assert_eq!(display_title, "Work");
            }
            other => panic!("expected untracked conflict, got {other:?}"),
        }
    }

    #[test]
    fn classify_title_unlocked_pipe_suffix_reports_chrome_and_hole() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        let response =
            pollster::block_on(classify_title(&lists, &categories, "u-1", "Test | Work", None))
                .unwrap();
        match response {
            ClassifyResponse::Matched {
                category,
                prefix,
                suffix,
                persist_title,
                display_title,
            } => {
                assert_eq!(category.title, "Work");
                // `^.* [|] Work$` splits at the leading hole.
                assert_eq!(prefix, "");
                assert_eq!(suffix, " | Work");
                assert_eq!(display_title, "Test");
                assert_eq!(persist_title, "Test | Work");
            }
            other => panic!("expected Matched, got {other:?}"),
        }
    }

    #[test]
    fn classify_title_unlocked_keeps_the_children_actual_suffix() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        let child = spicyhome_child(&lists, &categories, None, None);
        let response = pollster::block_on(classify_title(
            &lists,
            &categories,
            "u-1",
            "Hello! | SpicyHome",
            None,
        ))
        .unwrap();
        match response {
            ClassifyResponse::Matched {
                category,
                prefix,
                suffix,
                display_title,
                ..
            } => {
                assert_eq!(category.id, child.id);
                // The actual spelling from the split — not the canonical
                // " | Spicy Home" the first alternative would emit.
                assert_eq!(prefix, "");
                assert_eq!(suffix, " | SpicyHome");
                assert_eq!(display_title, "Hello!");
            }
            other => panic!("expected Matched, got {other:?}"),
        }
    }

    #[test]
    fn classify_title_locked_other_title_fills_the_hole() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        let child = spicyhome_child(&lists, &categories, None, None);
        // "Work" files to Work, not to the locked SpicyHome: it is filled into
        // the child's hole — and it must NOT snap back to Work.
        let response = pollster::block_on(classify_title(
            &lists,
            &categories,
            "u-1",
            "Work",
            Some(child.id.as_str()),
        ))
        .unwrap();
        match response {
            ClassifyResponse::Matched {
                category,
                prefix,
                suffix,
                persist_title,
                display_title,
            } => {
                assert_eq!(category.id, child.id);
                assert_eq!(category.title, "SpicyHome");
                // The child's single `^.* [|] SpicyHome$` pattern (no
                // alternation) fills to the compact spelling.
                assert_eq!(persist_title, "Work | SpicyHome");
                assert_eq!(prefix, "");
                assert_eq!(suffix, " | SpicyHome");
                assert_eq!(display_title, "Work");
            }
            other => panic!("expected Matched, got {other:?}"),
        }
    }

    #[test]
    fn classify_title_locked_blank_previews_the_chrome() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        let child = spicyhome_child(&lists, &categories, None, None);
        let response = pollster::block_on(classify_title(
            &lists,
            &categories,
            "u-1",
            "",
            Some(child.id.as_str()),
        ))
        .unwrap();
        match response {
            ClassifyResponse::Matched {
                category,
                prefix,
                suffix,
                persist_title,
                display_title,
            } => {
                assert_eq!(category.id, child.id);
                // emit_affixes(`^.* [|] SpicyHome$`) → ("", " | SpicyHome").
                assert_eq!(prefix, "");
                assert_eq!(suffix, " | SpicyHome");
                assert_eq!(persist_title, " | SpicyHome", "persist = prefix + suffix");
                assert_eq!(display_title, "", "blank hole shows nothing to save");
            }
            other => panic!("expected Matched, got {other:?}"),
        }
    }

    #[test]
    fn classify_title_locked_identity_keeps_compact_suffix() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        let child = spicyhome_child(&lists, &categories, None, None);
        let response = pollster::block_on(classify_title(
            &lists,
            &categories,
            "u-1",
            "Hello! | SpicyHome",
            Some(child.id.as_str()),
        ))
        .unwrap();
        match response {
            ClassifyResponse::Matched {
                category,
                prefix,
                suffix,
                persist_title,
                display_title,
            } => {
                assert_eq!(category.id, child.id);
                assert_eq!(persist_title, "Hello! | SpicyHome", "identity persist");
                assert_eq!(prefix, "");
                assert_eq!(suffix, " | SpicyHome", "actual spelling preserved");
                assert_eq!(display_title, "Hello!");
            }
            other => panic!("expected Matched, got {other:?}"),
        }
    }

    #[test]
    fn classify_title_locked_unknown_category_is_invalid() {
        let (lists, categories, _tasks, _agenda, _calendars) = seeded();
        for id in ["missing-category", ""] {
            let err = pollster::block_on(classify_title(
                &lists,
                &categories,
                "u-1",
                "Work",
                Some(id),
            ))
            .unwrap_err();
            assert!(
                matches!(err, TasksError::Invalid(m) if m == "category not found"),
                "{id:?}"
            );
        }
    }

    // ──────────────────────────────────────────
    // Update
    // ──────────────────────────────────────────

    #[test]
    fn update_title_to_unmatched_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let updates = UpdateTask {
            title: Some("asdf".to_string()),
            ..UpdateTask::default()
        };
        let err = pollster::block_on(update_task(
            &categories, &tasks, "u-1", &created.id, &updates,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "title does not match a category"));
        // The row is untouched.
        let stored = pollster::block_on(tasks.get_by_id(&created.id)).unwrap().unwrap();
        assert_eq!(stored.title, "Work");
    }

    #[test]
    fn update_title_to_another_category_recomputes_category() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Review | Work"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        assert_eq!(created.category.title, "Work");
        let updates = UpdateTask {
            title: Some("Fitness".to_string()),
            ..UpdateTask::default()
        };
        let response = pollster::block_on(update_task(
            &categories, &tasks, "u-1", &created.id, &updates,
        ))
        .unwrap();
        assert_eq!(response.task.category.title, "Fitness");
        assert_eq!(response.task.status, "OPEN", "status untouched");
    }

    #[test]
    fn update_without_title_preserves_category_and_applies_fields() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let updates = UpdateTask {
            title: None,
            description: Some("Deep focus session".to_string()),
            duration_minutes: Some(25),
            priority: Some("high".to_string()),
            difficulty: Some("hard".to_string()),
        };
        let response = pollster::block_on(update_task(
            &categories, &tasks, "u-1", &created.id, &updates,
        ))
        .unwrap();
        assert_eq!(response.task.description, "Deep focus session");
        assert_eq!(response.task.duration_minutes, 25);
        assert_eq!(response.task.priority, "high");
        assert_eq!(response.task.difficulty, "hard");
        assert_eq!(response.task.category.id, created.category.id, "category preserved");
    }

    #[test]
    fn update_rejects_empty_body_bad_duration_and_bad_priority() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        assert!(matches!(
            pollster::block_on(update_task(&categories, &tasks, "u-1", &created.id, &UpdateTask::default())),
            Err(TasksError::Invalid(m)) if m == "nothing to update"
        ));
        let bad_duration = UpdateTask {
            duration_minutes: Some(0),
            ..UpdateTask::default()
        };
        assert!(matches!(
            pollster::block_on(update_task(&categories, &tasks, "u-1", &created.id, &bad_duration)),
            Err(TasksError::Invalid(m)) if m == "duration must be at least 1 minute"
        ));
        let bad_priority = UpdateTask {
            priority: Some("urgent".to_string()),
            ..UpdateTask::default()
        };
        assert!(matches!(
            pollster::block_on(update_task(&categories, &tasks, "u-1", &created.id, &bad_priority)),
            Err(TasksError::Invalid(m)) if m == "priority must be one of high, medium, low"
        ));
        // Difficulty alone in the body is still a valid update; only the value
        // is rejected (no case-coercion for HARD).
        let bad_difficulty = UpdateTask {
            difficulty: Some("HARD".to_string()),
            ..UpdateTask::default()
        };
        assert!(matches!(
            pollster::block_on(update_task(&categories, &tasks, "u-1", &created.id, &bad_difficulty)),
            Err(TasksError::Invalid(m)) if m == "difficulty must be one of easy, medium, hard"
        ));
    }

    #[test]
    fn update_is_not_found_for_missing_and_other_users_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let updates = UpdateTask {
            description: Some("x".to_string()),
            ..UpdateTask::default()
        };
        assert!(matches!(
            pollster::block_on(update_task(&categories, &tasks, "u-2", &created.id, &updates)),
            Err(TasksError::NotFound)
        ));
        assert!(matches!(
            pollster::block_on(update_task(&categories, &tasks, "u-1", "nope", &updates)),
            Err(TasksError::NotFound)
        ));
    }

    // ──────────────────────────────────────────
    // Delete
    // ──────────────────────────────────────────

    #[test]
    fn delete_soft_deletes_and_404s_on_second_try() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let calendars = FakeCalendarRepo::with(vec![]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let response = pollster::block_on(delete_task(
            None, &calendars, &events, &ops(), &FakeTaskCategoryRepo::new(), &logs, &users, None,
            &tasks, "u-1", &created.id, "2026-08-18T02:00:00Z", NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert!(response.success);
        assert_eq!(
            pollster::block_on(tasks.list_by_user_id("u-1")).unwrap().len(),
            0,
            "no living tasks remain"
        );
        assert!(matches!(
            pollster::block_on(delete_task(
                None, &calendars, &events, &ops(), &FakeTaskCategoryRepo::new(), &logs, &users,
                None, &tasks, "u-1", &created.id, "2026-08-18T02:00:00Z", NOW_UNIX, &agenda,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
    }

    #[test]
    fn delete_is_not_found_for_missing_and_other_users_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let calendars = FakeCalendarRepo::with(vec![]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        assert!(matches!(
            pollster::block_on(delete_task(
                None, &calendars, &events, &ops(), &FakeTaskCategoryRepo::new(), &logs, &users,
                None, &tasks, "u-2", &created.id, "2026-08-18T02:00:00Z", NOW_UNIX, &agenda,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
        assert!(matches!(
            pollster::block_on(delete_task(
                None, &calendars, &events, &ops(), &FakeTaskCategoryRepo::new(), &logs, &users,
                None, &tasks, "u-1", "nope", "2026-08-18T02:00:00Z", NOW_UNIX, &agenda,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
    }

    // ──────────────────────────────────────────
    // List
    // ──────────────────────────────────────────

    #[test]
    fn list_includes_computed_category_per_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Dinner | Family"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();

        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(response.tasks.len(), 2);
        let by_title = |title: &str| response.tasks.iter().find(|t| t.title == title).unwrap();
        assert_eq!(by_title("Work").category.title, "Work");
        assert_eq!(by_title("Dinner | Family").category.title, "Family");
        assert!(response.tasks.iter().all(|t| t.status == "OPEN"));
    }

    #[test]
    fn list_keeps_tasks_that_no_longer_match_under_untracked() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        // The user deletes Work's patterns: the task still lists, as untracked.
        let ids = category_ids_by_slug(&categories);
        pollster::block_on(categories.replace_patterns(&ids["work"], vec![])).unwrap();

        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(response.tasks.len(), 1, "read never drops tasks");
        assert!(response.tasks[0].category.is_untracked);
        assert_eq!(response.tasks[0].category.title, "Untracked");
    }

    #[test]
    fn list_seeds_taxonomy_for_tasks_only_client() {
        let lists = FakeTaskListRepo::new();
        let categories = FakeTaskCategoryRepo::new();
        let tasks = FakeTaskRepo::new();
        let agenda = FakeAgendaItemRepo::new();
        let calendars = FakeCalendarRepo::with(Vec::new());
        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();
        assert!(response.tasks.is_empty());
        assert_eq!(
            pollster::block_on(categories.count_by_user_id("u-1")).unwrap(),
            5,
            "tasks-only client still gets a matcher"
        );
    }

    #[test]
    fn list_is_scoped_to_the_user() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-2", NOW_UNIX, None,
        ))
        .unwrap();
        assert!(response.tasks.is_empty());
    }

    #[test]
    fn list_focus_is_false_without_a_pointer() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(response.tasks.len(), 1);
        assert!(
            response.tasks.iter().all(|t| !t.focused),
            "no pointer → nothing is focused"
        );
    }

    #[test]
    fn list_focus_paints_the_pointed_in_progress_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let second = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // Make `first` the running (IN_PROGRESS) task via the repo directly —
        // the focus rule needs a living IN_PROGRESS row, not a Google event.
        pollster::block_on(tasks.set_status(&first.id, TASK_STATUS_IN_PROGRESS, NOW)).unwrap();

        let response = pollster::block_on(list_tasks(
            &lists,
            &categories,
            &tasks,
            &agenda,
            &calendars,
            "u-1",
            NOW_UNIX,
            Some(first.id.as_str()),
        ))
        .unwrap();
        assert_eq!(response.tasks.len(), 2);
        let by_id = |id: &str| response.tasks.iter().find(|t| t.id == id).unwrap();
        assert!(by_id(&first.id).focused, "pointed IN_PROGRESS task is focused");
        assert!(!by_id(&second.id).focused, "siblings stay unfocused");
    }

    #[test]
    fn list_focus_ignores_a_pointer_at_a_non_running_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // The pointer names an OPEN task (never IN_PROGRESS): the pointer is
        // dangling, so every row paints false — and the read must not write.
        let response = pollster::block_on(list_tasks(
            &lists,
            &categories,
            &tasks,
            &agenda,
            &calendars,
            "u-1",
            NOW_UNIX,
            Some(first.id.as_str()),
        ))
        .unwrap();
        assert_eq!(response.tasks.len(), 2);
        assert!(
            response.tasks.iter().all(|t| !t.focused),
            "pointer at a non-running task focuses nothing"
        );
    }

    #[test]
    fn list_tasks_loads_taxonomy_patterns_in_one_query() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        // Seed path already queried; isolate the list_tasks call.
        *categories.list_by_user_id_calls.lock().unwrap() = 0;
        *categories.list_patterns_by_user_id_calls.lock().unwrap() = 0;
        *categories.list_patterns_by_category_id_calls.lock().unwrap() = 0;

        pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();

        assert_eq!(*categories.list_patterns_by_user_id_calls.lock().unwrap(), 1);
        assert_eq!(
            *categories.list_patterns_by_category_id_calls.lock().unwrap(),
            0,
            "load_taxonomy must never fall back to per-category pattern queries"
        );
    }

    #[test]
    fn list_tasks_reads_taxonomy_once_when_already_seeded() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        *categories.list_by_user_id_calls.lock().unwrap() = 0;
        *categories.list_patterns_by_user_id_calls.lock().unwrap() = 0;

        pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();

        // `ensure_taxonomy` inserted nothing, so there is no re-read.
        assert_eq!(*categories.list_by_user_id_calls.lock().unwrap(), 1);
        assert_eq!(*categories.list_patterns_by_user_id_calls.lock().unwrap(), 1);
    }

    #[test]
    fn list_tasks_rereads_taxonomy_only_after_a_first_visit_seed() {
        let lists = FakeTaskListRepo::new();
        let categories = FakeTaskCategoryRepo::new();
        let tasks = FakeTaskRepo::new();
        let agenda = FakeAgendaItemRepo::new();
        let calendars = FakeCalendarRepo::with(Vec::new());

        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();

        assert!(response.tasks.is_empty());
        assert_eq!(
            *categories.list_by_user_id_calls.lock().unwrap(),
            2,
            "initial read + one re-read after the seed inserted rows"
        );
        // The seed really happened: a second list needs no re-read.
        *categories.list_by_user_id_calls.lock().unwrap() = 0;
        pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(*categories.list_by_user_id_calls.lock().unwrap(), 1);
    }

    #[test]
    fn list_tasks_splits_display_titles_for_many_tasks_with_shared_splitters() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        for n in 0..60 {
            let title = match n % 3 {
                0 => format!("Review {n} | Work"),
                1 => "Work".to_string(),
                _ => format!("Run {n} | Fitness"),
            };
            pollster::block_on(create_task(
                &lists, &categories, &tasks, "u-1", &input(&title),
                &agenda, &calendars, NOW_UNIX,
            ))
                .unwrap();
        }
        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(response.tasks.len(), 60);
        for view in &response.tasks {
            let expected = match view.title.split_once(" | ") {
                Some((hole, _)) => hole.to_string(),
                None => view.title.clone(),
            };
            assert_eq!(view.display_title, expected, "{}", view.title);
        }
    }

    fn rowless_task(tasks: &FakeTaskRepo) -> Task {
        pollster::block_on(tasks.insert(NewTask {
            user_id: "u-1".to_string(),
            title: "Work".to_string(),
            description: String::new(),
            duration_minutes: 15,
            priority: "medium".to_string(),
            difficulty: "easy".to_string(),
            sort_order: 0,
        }))
        .unwrap()
    }

    #[test]
    fn list_serializes_agenda_as_null_when_task_has_no_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        rowless_task(&tasks);

        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", AGENDA_NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(response.tasks[0].agenda, TaskAgenda::Loaded(None));
        let json = serde_json::to_value(&response).unwrap();
        let task = json["tasks"][0].as_object().unwrap();
        assert!(task.contains_key("agenda"), "list key is always present");
        assert!(task["agenda"].is_null());
    }

    #[test]
    fn list_paints_dated_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = rowless_task(&tasks);
        let row = pollster::block_on(agenda.insert(NewAgendaItem {
            user_id: "u-1".to_string(),
            local_date: AGENDA_FUTURE.to_string(),
            kind: AGENDA_KIND_TASK.to_string(),
            ref_id: task.id.clone(),
            sort_order: 0,
        }))
        .unwrap();

        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", AGENDA_NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(
            response.tasks[0].agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: row.id.clone(),
                local_date: AGENDA_FUTURE.to_string(),
                undated: false,
            }))
        );
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(
            json["tasks"][0]["agenda"],
            serde_json::json!({
                "item_id": row.id,
                "local_date": AGENDA_FUTURE,
                "undated": false,
            })
        );
    }

    #[test]
    fn list_marks_row_at_exact_horizon_undated() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = rowless_task(&tasks);
        let horizon = "2036-08-23"; // AGENDA_TODAY + 10 years
        assert_eq!(
            horizon,
            planning_horizon_date(AGENDA_TODAY).unwrap(),
            "horizon fixture must match the service rule"
        );
        let row = pollster::block_on(agenda.insert(NewAgendaItem {
            user_id: "u-1".to_string(),
            local_date: horizon.to_string(),
            kind: AGENDA_KIND_TASK.to_string(),
            ref_id: task.id.clone(),
            sort_order: 0,
        }))
        .unwrap();

        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", AGENDA_NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(
            response.tasks[0].agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: row.id,
                local_date: horizon.to_string(),
                undated: true,
            }))
        );
    }

    #[test]
    fn non_list_task_response_omits_agenda_key() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap();
        let updated = pollster::block_on(update_task(
            &categories,
            &tasks,
            "u-1",
            &created.task.id,
            &UpdateTask {
                description: Some("note".to_string()),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(updated.task.agenda, TaskAgenda::Unloaded);
        let json = serde_json::to_value(&updated).unwrap();
        assert!(
            !json["task"].as_object().unwrap().contains_key("agenda"),
            "non-list TaskView must omit the agenda key entirely"
        );
    }

    #[test]
    fn list_attaches_agenda_for_open_and_omits_it_for_terminal_tasks() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let open = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars,
            AGENDA_NOW_UNIX,
        ))
        .unwrap()
        .task;
        let terminal = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Fitness"), &agenda, &calendars,
            AGENDA_NOW_UNIX,
        ))
        .unwrap()
        .task;
        pollster::block_on(tasks.set_status(
            &terminal.id,
            TASK_STATUS_COMPLETED,
            "2026-08-23T10:05:00Z",
        ))
        .unwrap();
        let rows = agenda.rows("u-1");

        let response = pollster::block_on(list_tasks(
            &lists, &categories, &tasks, &agenda, &calendars, "u-1", AGENDA_NOW_UNIX, None,
        ))
        .unwrap();
        assert_eq!(response.tasks.len(), 2);
        let open_view = response.tasks.iter().find(|view| view.id == open.id).unwrap();
        let open_row = rows.iter().find(|row| row.ref_id == open.id).unwrap();
        assert_eq!(
            open_view.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: open_row.id.clone(),
                local_date: AGENDA_BACKLOG.to_string(),
                undated: true,
            }))
        );
        let terminal_view = response.tasks.iter().find(|view| view.id == terminal.id).unwrap();
        assert_eq!(terminal_view.agenda, TaskAgenda::Unloaded);
        let json = serde_json::to_value(&response).unwrap();
        let terminal_json = json["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["id"] == terminal.id.as_str())
            .unwrap();
        assert!(!terminal_json.as_object().unwrap().contains_key("agenda"));
    }

    #[test]
    fn create_response_includes_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let response = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars,
            AGENDA_NOW_UNIX,
        ))
        .unwrap();
        let row = agenda.rows("u-1")[0].clone();
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: row.id.clone(),
                local_date: AGENDA_BACKLOG.to_string(),
                undated: true,
            }))
        );
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(
            json["task"]["agenda"],
            serde_json::json!({
                "item_id": row.id,
                "local_date": AGENDA_BACKLOG,
                "undated": true,
            })
        );
    }

    #[test]
    fn move_open_to_planned_response_includes_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars,
            AGENDA_NOW_UNIX,
        ))
        .unwrap()
        .task;
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &created.id, TASK_STATUS_PLANNED, None,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        let row = agenda.rows("u-1")[0].clone();
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: row.id.clone(),
                local_date: AGENDA_BACKLOG.to_string(),
                undated: true,
            }))
        );
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(
            json["task"]["agenda"],
            serde_json::json!({
                "item_id": row.id,
                "local_date": AGENDA_BACKLOG,
                "undated": true,
            })
        );
    }

    #[test]
    fn move_to_completed_response_omits_agenda_key() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let created = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Work"), &agenda, &calendars,
            AGENDA_NOW_UNIX,
        ))
        .unwrap()
        .task;
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &created.id, TASK_STATUS_COMPLETED, None,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert_eq!(response.task.agenda, TaskAgenda::Unloaded);
        let json = serde_json::to_value(&response).unwrap();
        assert!(
            !json["task"].as_object().unwrap().contains_key("agenda"),
            "terminal move response must omit the agenda key"
        );
    }

    // ──────────────────────────────────────────
    // Timer fakes
    // ──────────────────────────────────────────

    /// Scripted HTTP fake with POST/PATCH routes — enough for the timer's
    /// `events.insert` and `events.patch` calls.
    struct FakeHttp {
        routes: Vec<(String, u16, String)>,
        posts: Mutex<Vec<(String, String)>>,
        patches: Mutex<Vec<(String, String)>>,
    }

    impl FakeHttp {
        fn new(routes: Vec<(&str, u16, &str)>) -> Self {
            Self {
                routes: routes
                    .into_iter()
                    .map(|(substr, status, body)| {
                        (substr.to_string(), status, body.to_string())
                    })
                    .collect(),
                posts: Mutex::new(Vec::new()),
                patches: Mutex::new(Vec::new()),
            }
        }

        fn route(&self, url: &str) -> (u16, Vec<u8>) {
            for (substr, status, body) in &self.routes {
                if url.contains(substr) {
                    return (*status, body.clone().into_bytes());
                }
            }
            panic!("no route for {url}");
        }
    }

    #[async_trait::async_trait(?Send)]
    impl HttpClient for FakeHttp {
        async fn post_form(&self, _url: &str, _form: &[(&str, &str)]) -> Result<Vec<u8>, HttpError> {
            Ok(Vec::new())
        }

        async fn get_bearer(&self, _url: &str, _token: &str) -> Result<Vec<u8>, HttpError> {
            Ok(Vec::new())
        }

        async fn get_bearer_raw(
            &self,
            url: &str,
            _token: &str,
        ) -> Result<(u16, Vec<u8>), HttpError> {
            // Prefer scripted routes (same as PATCH); default a minimal event
            // with etag so journaled If-Match bootstrap stays green when tests
            // only scripted the patch response.
            for (substr, status, body) in &self.routes {
                if url.contains(substr.as_str()) {
                    return Ok((*status, body.clone().into_bytes()));
                }
            }
            Ok((200, br#"{"id":"unknown","etag":"e1"}"#.to_vec()))
        }

        async fn post_json(
            &self,
            url: &str,
            _token: &str,
            body: &[u8],
        ) -> Result<(u16, Vec<u8>), HttpError> {
            self.posts
                .lock()
                .unwrap()
                .push((url.to_string(), String::from_utf8_lossy(body).to_string()));
            Ok(self.route(url))
        }

        async fn patch_json(
            &self,
            url: &str,
            _token: &str,
            body: &[u8],
        ) -> Result<(u16, Vec<u8>), HttpError> {
            self.patches
                .lock()
                .unwrap()
                .push((url.to_string(), String::from_utf8_lossy(body).to_string()));
            Ok(self.route(url))
        }
    }

    const NOW_UNIX: i64 = 1_700_000_000; // 2023-11-14T22:13:20Z (the raw clock)
    const NOW: &str = "2023-11-14T22:13:20Z";
    /// The agenda-placement tests' fixed clock: `2026-08-23T10:00:00Z`. The
    /// seeded calendar fake has no primary calendar, so civil today is UTC —
    /// `AGENDA_TODAY` — exactly as `user_today` computes it.
    const AGENDA_NOW_UNIX: i64 = 1_787_479_200;
    const AGENDA_TODAY: &str = "2026-08-23";
    /// Civil dates strictly before / after [`AGENDA_TODAY`].
    const AGENDA_PAST: &str = "2026-08-20";
    const AGENDA_FUTURE: &str = "2026-08-26";
    /// The backlog date under the same clock: civil today + 50 years
    /// ([`backlog_local_date`], ADR 0007).
    const AGENDA_BACKLOG: &str = "2076-08-23";
    /// `NOW_UNIX` snapped to the nearest minute — every timer Google write
    /// lands here (22:13:20 → 22:13:00).
    const NOW_SNAPPED: &str = "2023-11-14T22:13:00Z";
    /// Snapped 15-minute end (`T + START_EVENT_MINUTES * 60`).
    const NOW_END: &str = "2023-11-14T22:28:00Z";

    fn access() -> GoogleAccess {
        GoogleAccess {
            access_token: "at-1".to_string(),
            token_type: "Bearer".to_string(),
        }
    }


    fn ops() -> crate::calendar::FakeOperationRepo {
        crate::calendar::FakeOperationRepo::new()
    }


    /// All 24 event-label hexes as a cached `event_labels` JSON array with
    /// stable fake ids (`label-0` … `label-23`) — the fixture's default
    /// cache, so colored starts resolve their label id locally (create_event
    /// never fetches).
    fn event_labels_json() -> String {
        let labels: Vec<serde_json::Value> = crate::GOOGLE_EVENT_LABEL_COLORS
            .iter()
            .enumerate()
            .map(|(index, hex)| {
                serde_json::json!({
                    "id": format!("label-{index}"),
                    "backgroundColor": hex,
                })
            })
            .collect();
        serde_json::to_string(&labels).expect("event labels serialize")
    }

    /// A writable primary calendar for `u-1` — the default target.
    fn calendar(google_cal_id: &str, is_primary: bool) -> GoogleCalendar {
        GoogleCalendar {
            id: format!("cal-{google_cal_id}"),
            user_id: "u-1".to_string(),
            google_calendar_id: google_cal_id.to_string(),
            summary: "Work".to_string(),
            time_zone: "UTC".to_string(),
            is_primary,
            access_role: "owner".to_string(),
            sync_enabled: true,
            sync_token: String::new(),
            last_synced_at: None,
            // The 24 seeded labels with stable fake ids — tasks never syncs,
            // so this is the cache `create_event` resolves colors against.
            event_labels: event_labels_json(),
            event_labels_updated_at: Some("2026-08-17T00:00:00Z".to_string()),
            sync_query_fingerprint: String::new(),
            sync_status: String::new(),
            initial_sync_complete: false,
            last_attempt_at: None,
            last_success_at: None,
            last_error_code: String::new(),
            failure_streak: 0,
            next_retry_at: None,
            dirty_requested_generation: 0,
            dirty_applied_generation: 0,
            full_sync_requested: false,
            lease_owner: String::new(),
            lease_expires_at: None,
            cache_revision: 0,
            projection: "timed_masters_and_exceptions".to_string(),
            watch_coverage: String::new(),
            event_coverage: String::new(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            deleted_at: None,
        }
    }

    /// A single local calendar shaped like `ensure_standalone_calendar`'s seed
    /// (ADR 0012): `sync_enabled = 1` (range/running SQL require it),
    /// `sync_status = 'disabled'` (never synced, never repaired).
    fn standalone_calendar() -> GoogleCalendar {
        GoogleCalendar {
            id: "standalone-cal-u-1".to_string(),
            google_calendar_id: "standalone:u-1".to_string(),
            summary: "Personal".to_string(),
            sync_status: "disabled".to_string(),
            initial_sync_complete: true,
            ..calendar("standalone:u-1", true)
        }
    }

    struct FakeCalendarRepo {
        stored: Mutex<Vec<GoogleCalendar>>,
    }

    impl FakeCalendarRepo {
        fn with(calendars: Vec<GoogleCalendar>) -> Self {
            Self {
                stored: Mutex::new(calendars),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl CalendarRepo for FakeCalendarRepo {
        async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<GoogleCalendar>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|cal| cal.user_id == user_id && cal.deleted_at.is_none())
                .cloned()
                .collect())
        }

        async fn list_sync_enabled(&self) -> Result<Vec<GoogleCalendar>, RepoError> {
            Ok(self.stored.lock().unwrap().clone())
        }

        async fn get_by_id(&self, id: &str) -> Result<Option<GoogleCalendar>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|cal| cal.id == id && cal.deleted_at.is_none())
                .cloned())
        }

        async fn get_by_id_unfiltered(
            &self,
            _id: &str,
        ) -> Result<Option<GoogleCalendar>, RepoError> {
            Ok(None)
        }

        async fn get_by_google_cal_id(
            &self,
            _user_id: &str,
            google_cal_id: &str,
        ) -> Result<Option<GoogleCalendar>, RepoError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|cal| cal.google_calendar_id == google_cal_id)
                .cloned())
        }

        async fn upsert(&self, _calendar: NewCalendar) -> Result<(), RepoError> {
            Ok(())
        }

        async fn upsert_batch(&self, _calendars: Vec<NewCalendar>) -> Result<(), RepoError> {
            Ok(())
        }

        async fn update_sync_state(
            &self,
            _id: &str,
            _sync_token: &str,
            _last_synced_at_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn record_sync_attempt(
            &self,
            _id: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn record_sync_success(
            &self,
            _id: &str,
            _sync_token: &str,
            _query_fingerprint: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn record_sync_success_if_owner(
            &self,
            _id: &str,
            _sync_token: &str,
            _query_fingerprint: &str,
            _lease_owner: &str,
            _now_rfc3339: &str,
        ) -> Result<bool, RepoError> {
            Ok(true)
        }

        async fn record_sync_failure(
            &self,
            _id: &str,
            _error_code: &str,
            _sync_status: &str,
            _next_retry_rfc3339: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn record_sync_contention(
            &self,
            _id: &str,
            _error_code: &str,
            _sync_status: &str,
            _next_retry_rfc3339: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn begin_replica_reseed(
            &self,
            _id: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn try_acquire_lease(
            &self,
            _id: &str,
            _owner: &str,
            _now_rfc3339: &str,
            _expires_rfc3339: &str,
        ) -> Result<bool, RepoError> {
            Ok(true)
        }

        async fn release_lease(
            &self,
            _id: &str,
            _owner: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn renew_lease(
            &self,
            _id: &str,
            _owner: &str,
            _expires_rfc3339: &str,
            _now_rfc3339: &str,
        ) -> Result<bool, RepoError> {
            Ok(true)
        }

        async fn bump_dirty_requested(
            &self,
            _id: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn mark_dirty_applied(
            &self,
            _id: &str,
            _generation: i64,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn set_sync_enabled(
            &self,
            _id: &str,
            _enabled: bool,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn set_event_labels(
            &self,
            id: &str,
            event_labels_json: &str,
            now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            // Persist into the in-memory rows (tasks never reads it back, but
            // the fake must mirror the D1 write).
            let mut stored = self.stored.lock().unwrap();
            if let Some(cal) = stored.iter_mut().find(|cal| cal.id == id) {
                cal.event_labels = event_labels_json.to_string();
                cal.event_labels_updated_at = Some(now_rfc3339.to_string());
            }
            Ok(())
        }

        async fn set_watch_coverage(
            &self,
            _id: &str,
            _coverage: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn set_event_coverage(
            &self,
            _id: &str,
            _coverage: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn delete(&self, _id: &str, _now_rfc3339: &str) -> Result<(), RepoError> {
            Ok(())
        }

        async fn get_calendar_list_sync_token(
            &self,
            _user_id: &str,
        ) -> Result<Option<String>, RepoError> {
            Ok(None)
        }

        async fn set_calendar_list_sync_token(
            &self,
            _user_id: &str,
            _token: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn list_user_ids_with_calendars(&self) -> Result<Vec<String>, RepoError> {
            Ok(Vec::new())
        }

        async fn clear_authorization_required_for_user(
            &self,
            _user_id: &str,
            _next_retry_rfc3339: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }
    }

    /// In-memory event repo: upserts materialize `CalendarEvent` rows (so the
    /// running query sees them) and every write is recorded.
    struct FakeEventRepo {
        stored: Mutex<Vec<CalendarEvent>>,
        upserted: Mutex<Vec<NewCalendarEvent>>,
        next_id: Mutex<u64>,
    }

    impl FakeEventRepo {
        fn new() -> Self {
            Self {
                stored: Mutex::new(Vec::new()),
                upserted: Mutex::new(Vec::new()),
                next_id: Mutex::new(1),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl CalendarEventRepo for FakeEventRepo {
        async fn upsert(
            &self,
            event: NewCalendarEvent,
            now_rfc3339: &str,
        ) -> Result<String, RepoError> {
            let mut next = self.next_id.lock().unwrap();
            let id = format!("evt-{next}");
            *next += 1;
            *self.upserted.lock().unwrap() = vec![event.clone()];
            let mut stored = self.stored.lock().unwrap();
            // Mirrors the ON CONFLICT(calendar_id, google_event_id) replace:
            // the patched echo must supersede the row it came from.
            stored.retain(|row| {
                !(row.calendar_id == event.calendar_id && row.google_event_id == event.google_event_id)
            });
            stored.push(CalendarEvent {
                id: id.clone(),
                calendar_id: event.calendar_id.clone(),
                google_event_id: event.google_event_id.clone(),
                google_etag: event.google_etag.clone(),
                google_updated_at: event.google_updated_at.clone(),
                last_synced_at: event.last_synced_at.clone(),
                title: event.title.clone(),
                description: event.description.clone(),
                start_time: event.start_time.clone(),
                end_time: event.end_time.clone(),
                recurrence: event.recurrence.clone(),
                task_id: event.task_id.clone(),
                ical_uid: event.ical_uid.clone(),
                sequence: event.sequence,
                status: event.status.clone(),
                recurring_event_id: event.recurring_event_id.clone(),
                original_start: event.original_start.clone(),
                start_time_zone: event.start_time_zone.clone(),
                end_time_zone: event.end_time_zone.clone(),
                is_all_day: event.is_all_day,
                raw_json: event.raw_json.clone(),
                category_id: event.category_id.clone(),
                is_self_organized: event.is_self_organized,
                event_type: event.event_type.clone(),
                distributed_duration_seconds: None,
                created_at: now_rfc3339.to_string(),
                updated_at: now_rfc3339.to_string(),
                deleted_at: None,
            });
            Ok(id)
        }

        async fn upsert_batch(
            &self,
            _events: Vec<NewCalendarEvent>,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn upsert_batch_if_owner(
            &self,
            _events: Vec<NewCalendarEvent>,
            _lease_owner: &str,
            _now_rfc3339: &str,
        ) -> Result<bool, RepoError> {
            Ok(true)
        }

        async fn get_by_id(&self, _id: &str) -> Result<Option<CalendarEvent>, RepoError> {
            Ok(None)
        }

        async fn get_by_calendar_and_google_id(
            &self,
            calendar_id: &str,
            google_event_id: &str,
        ) -> Result<Option<CalendarEvent>, RepoError> {
            // Same semantics as EVENT_GET_BY_CALENDAR_AND_GOOGLE_ID_SQL.
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|event| {
                    event.deleted_at.is_none()
                        && event.calendar_id == calendar_id
                        && event.google_event_id == google_event_id
                })
                .cloned())
        }

        async fn list_by_user_id_and_time_range(
            &self,
            _user_id: &str,
            _start_rfc3339: &str,
            _end_rfc3339: &str,
        ) -> Result<Vec<CalendarEvent>, RepoError> {
            Ok(self.stored.lock().unwrap().clone())
        }

        async fn list_running_by_user_id(
            &self,
            _user_id: &str,
            now_rfc3339: &str,
        ) -> Result<Vec<CalendarEvent>, RepoError> {
            // Same semantics as EVENT_LIST_RUNNING_BY_USER_ID_SQL.
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|event| {
                    event.deleted_at.is_none()
                        && !event.task_id.is_empty()
                        && event.start_time.as_str() <= now_rfc3339
                        && event.end_time.as_str() > now_rfc3339
                })
                .cloned()
                .collect())
        }

        async fn delete(&self, _id: &str, _now_rfc3339: &str) -> Result<(), RepoError> {
            Ok(())
        }

        async fn reassign_calendar(
            &self,
            id: &str,
            new_calendar_id: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            let mut stored = self.stored.lock().unwrap();
            if let Some(event) = stored
                .iter_mut()
                .find(|event| event.deleted_at.is_none() && event.id == id)
            {
                event.calendar_id = new_calendar_id.to_string();
            }
            Ok(())
        }

        async fn delete_by_google_event_id(
            &self,
            _calendar_id: &str,
            _google_event_id: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn delete_by_google_event_id_if_owner(
            &self,
            _calendar_id: &str,
            _google_event_id: &str,
            _lease_owner: &str,
            _now_rfc3339: &str,
        ) -> Result<bool, RepoError> {
            Ok(true)
        }

        async fn delete_stale(
            &self,
            _calendar_id: &str,
            _older_than_rfc3339: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn record_replica_seen(
            &self,
            _calendar_id: &str,
            _run_id: &str,
            _google_event_ids: Vec<String>,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn clear_replica_seen_for_calendar(
            &self,
            _calendar_id: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn sweep_absent_if_owner(
            &self,
            _calendar_id: &str,
            _run_id: &str,
            _lease_owner: &str,
            _now_rfc3339: &str,
        ) -> Result<bool, RepoError> {
            Ok(true)
        }

        async fn upsert_quarantine(
            &self,
            _calendar_id: &str,
            _google_event_id: &str,
            _phase: &str,
            _error_class: &str,
            _replay_payload: &str,
            _now_rfc3339: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }

        async fn clear_quarantine_for_calendar(
            &self,
            _calendar_id: &str,
        ) -> Result<(), RepoError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeTaskLogRepo {
        inserted: Mutex<Vec<NewTaskLog>>,
    }

    #[async_trait::async_trait(?Send)]
    impl TaskLogRepo for FakeTaskLogRepo {
        async fn insert(&self, log: NewTaskLog, _now_rfc3339: &str) -> Result<String, RepoError> {
            self.inserted.lock().unwrap().push(log);
            Ok("log-1".to_string())
        }

        async fn latest_started_by_task_id(
            &self,
            task_id: &str,
        ) -> Result<Option<TaskLog>, RepoError> {
            // Mirrors TASK_LOG_LATEST_STARTED_BY_TASK_ID_SQL (slice 3): scan
            // the inserted rows in reverse for the task's newest **event-
            // bearing** log — `started|focused|unfocused` with a non-empty
            // `google_event_id` — and synthesize a `TaskLog` from the insert
            // input.
            let inserted = self.inserted.lock().unwrap();
            Ok(inserted
                .iter()
                .rev()
                .find(|log| {
                    log.task_id == task_id
                        && matches!(
                            log.r#type.as_str(),
                            TASK_LOG_STARTED | TASK_LOG_FOCUSED | TASK_LOG_UNFOCUSED
                        )
                        && log
                            .google_event_id
                            .as_deref()
                            .is_some_and(|id| !id.is_empty())
                })
                .map(|log| TaskLog {
                    id: "log-1".to_string(),
                    task_id: log.task_id.clone(),
                    user_id: log.user_id.clone(),
                    r#type: log.r#type.clone(),
                    at: log.at.clone(),
                    calendar_id: log.calendar_id.clone().unwrap_or_default(),
                    google_event_id: log.google_event_id.clone().unwrap_or_default(),
                    created_at: log.at.clone(),
                }))
        }
    }

    /// Token repo for the elongate cron tests: returns a stored token per
    /// user (expiring far in the future, so `refresh_if_needed` never POSTs)
    /// — or `None` for users without one, which fails that user's refresh
    /// without touching anyone else.
    struct FakeTokenRepo {
        stored: Mutex<HashMap<String, GoogleOAuthToken>>,
    }

    impl FakeTokenRepo {
        fn with(tokens: Vec<GoogleOAuthToken>) -> Self {
            let stored = tokens
                .into_iter()
                .map(|token| (token.user_id.clone(), token))
                .collect();
            Self {
                stored: Mutex::new(stored),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl TokenRepo for FakeTokenRepo {
        async fn get_by_user_id(
            &self,
            user_id: &str,
        ) -> Result<Option<GoogleOAuthToken>, RepoError> {
            Ok(self.stored.lock().unwrap().get(user_id).cloned())
        }

        async fn upsert(&self, _token: NewToken) -> Result<(), RepoError> {
            Ok(())
        }

        async fn delete(&self, _user_id: &str, _now_rfc3339: &str) -> Result<(), RepoError> {
            Ok(())
        }
    }

    /// A stored OAuth token for `user_id` whose expiry is centuries out, so
    /// `refresh_if_needed` returns it as-is (no refresh POST).
    fn fresh_token(user_id: &str, access_token: &str) -> GoogleOAuthToken {
        GoogleOAuthToken {
            id: format!("tok-{user_id}"),
            user_id: user_id.to_string(),
            access_token: access_token.to_string(),
            refresh_token: Some("rt-1".to_string()),
            expiry: "2099-01-01T00:00:00Z".to_string(),
            token_type: "Bearer".to_string(),
            scope: Some("calendar".to_string()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            deleted_at: None,
        }
    }

    /// OAuth client credentials for `run_elongate_cron` tests; the fresh
    /// tokens above mean `refresh_if_needed` never uses them.
    fn oauth_config() -> OAuthConfig {
        OAuthConfig {
            client_id: "client-id.apps.googleusercontent.com".to_string(),
            client_secret: "client-secret".to_string(),
            redirect_url: "http://localhost:5173/auth/google/callback".to_string(),
        }
    }

    /// Creates a "Work" task for `u-1` on the seeded taxonomy and returns its
    /// view (the persisted row is reachable through `tasks`).
    fn work_task(
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        tasks: &FakeTaskRepo,
        agenda: &FakeAgendaItemRepo,
        calendars: &FakeCalendarRepo,
    ) -> TaskView {
        pollster::block_on(create_task(
            lists, categories, tasks, "u-1", &input("Work"), agenda, calendars, NOW_UNIX,
        ))
        .unwrap()
        .task
    }

    /// Creates the SpicyHome child under the seeded Work root for `u-1` with
    /// the single `^.* [|] SpicyHome$` pattern, returning its category view.
    /// `pattern_calendar`/`category_calendar` set the child's pattern /
    /// category calendar ids (`None` for absent) — the inheritance-chain
    /// fixture shared by the calendar-pick tests.
    fn spicyhome_child(
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        pattern_calendar: Option<&str>,
        category_calendar: Option<&str>,
    ) -> crate::categories::CategoryView {
        let ids = category_ids_by_slug(categories);
        pollster::block_on(crate::categories::create_category(
            categories,
            lists,
            "u-1",
            &NewTaskCategoryInput {
                title: "SpicyHome".to_string(),
                slug: None,
                color: "#4285f4".to_string(),
                is_productive: None,
                google_calendar_id: category_calendar.map(str::to_string),
                list_id: None,
                parent_id: Some(ids["work"].clone()),
                sort_order: None,
                is_untracked: None,
                patterns: vec![NewTaskCategoryPattern {
                    regex: "^.* [|] SpicyHome$".to_string(),
                    google_calendar_id: pattern_calendar.map(str::to_string),
                }],
            },
        ))
        .unwrap()
        .category
    }

    /// The Google `events.insert` echo for `task_id`, `start` and `end` — the
    /// exact shape Google returns (including the shared carrier).
    fn created_event_json(task_id: &str, start: &str, end: &str) -> String {
        format!(
            r#"{{"id":"g-1","summary":"Work","start":{{"dateTime":"{start}"}},"end":{{"dateTime":"{end}"}},"extendedProperties":{{"shared":{{"sanctuary_task_id":"{task_id}"}}}}}}"#
        )
    }

    /// The `events.patch` echo: same event with a new end.
    fn patched_event_json(task_id: &str, start: &str, end: &str) -> String {
        format!(
            r#"{{"id":"g-1","summary":"Work","start":{{"dateTime":"{start}"}},"end":{{"dateTime":"{end}"}},"extendedProperties":{{"shared":{{"sanctuary_task_id":"{task_id}"}}}}}}"#
        )
    }

    /// `patched_event_json` for a specific Google event id (the multi-user
    /// elongate tests need more than the fixed `g-1`).
    fn patched_event_json_for(google_id: &str, task_id: &str, start: &str, end: &str) -> String {
        format!(
            r#"{{"id":"{google_id}","etag":"e1","summary":"Work","start":{{"dateTime":"{start}"}},"end":{{"dateTime":"{end}"}},"extendedProperties":{{"shared":{{"sanctuary_task_id":"{task_id}"}}}}}}"#
        )
    }

    /// An `events.insert` echo for a specific Google event id (the task-focus
    /// tests start several tasks and need distinct ids so the cache never
    /// collapses them).
    fn event_json_with_id(google_id: &str, task_id: &str, start: &str, end: &str) -> String {
        format!(
            r#"{{"id":"{google_id}","etag":"e1","summary":"Work","start":{{"dateTime":"{start}"}},"end":{{"dateTime":"{end}"}},"extendedProperties":{{"shared":{{"sanctuary_task_id":"{task_id}"}}}}}}"#
        )
    }

    /// An `events.insert` echo carrying the focus flag — what Google echoes
    /// back for a focused segment.
    fn focused_event_json(google_id: &str, task_id: &str, start: &str, end: &str) -> String {
        format!(
            r#"{{"id":"{google_id}","etag":"e1","summary":"Work","start":{{"dateTime":"{start}"}},"end":{{"dateTime":"{end}"}},"extendedProperties":{{"shared":{{"sanctuary_task_id":"{task_id}","sanctuary_focus":"1"}}}}}}"#
        )
    }

    /// A cached `calendar_events` row the elongate cron resolves through a
    /// task's `started` log.
    fn cached_event(
        calendar_id: &str,
        google_id: &str,
        task_id: &str,
        start: &str,
        end: &str,
    ) -> CalendarEvent {
        CalendarEvent {
            id: "evt-1".to_string(),
            calendar_id: calendar_id.to_string(),
            google_event_id: google_id.to_string(),
            google_etag: "e1".to_string(),
            google_updated_at: String::new(),
            last_synced_at: "2026-08-18T00:00:00Z".to_string(),
            title: "Work".to_string(),
            description: String::new(),
            start_time: start.to_string(),
            end_time: end.to_string(),
            recurrence: String::new(),
            task_id: task_id.to_string(),
            ical_uid: String::new(),
            sequence: 0,
            status: String::new(),
            recurring_event_id: String::new(),
            original_start: String::new(),
            start_time_zone: String::new(),
            end_time_zone: String::new(),
            is_all_day: false,
            raw_json: String::new(),
            category_id: None,
            is_self_organized: true,
            event_type: String::new(),
            distributed_duration_seconds: None,
            created_at: "2026-08-18T00:00:00Z".to_string(),
            updated_at: "2026-08-18T00:00:00Z".to_string(),
            deleted_at: None,
        }
    }

    /// Inserts the `started` log row that ties `task_id` to a cached event —
    /// the event identity the exit verbs and the elongate cron resolve.
    fn log_started(
        logs: &FakeTaskLogRepo,
        task_id: &str,
        user_id: &str,
        at: &str,
        calendar_id: &str,
        google_id: &str,
    ) {
        pollster::block_on(logs.insert(
            NewTaskLog {
                task_id: task_id.to_string(),
                user_id: user_id.to_string(),
                r#type: TASK_LOG_STARTED.to_string(),
                at: at.to_string(),
                calendar_id: Some(calendar_id.to_string()),
                google_event_id: Some(google_id.to_string()),
            },
            at,
        ))
        .unwrap();
    }

    // ──────────────────────────────────────────
    // start_task
    // ──────────────────────────────────────────

    #[test]
    fn start_opens_event_with_carrier_and_marks_in_progress() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Status flipped and the response carries the created event.
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        let event = response.event.expect("start always returns the event");
        assert_eq!(event.google_event_id, "g-1");
        assert_eq!(event.task_id, task.id, "carrier mapped onto the cache row");
        // Timer Google writes snap to the nearest minute: 22:13:20 → 22:13:00.
        assert_eq!(event.start_time, NOW_SNAPPED);
        assert_eq!(event.end_time, NOW_END, "snapped now + 15 min");

        // The POST body carries the same snapped window.
        let (_, body) = http.posts.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["start"]["dateTime"], NOW_SNAPPED);
        assert_eq!(body["end"]["dateTime"], NOW_END);
        // Summary is the title EXACTLY — no `| Category` suffix.
        assert_eq!(body["summary"], "Work");
        assert_eq!(
            body["extendedProperties"]["shared"]["sanctuary_task_id"],
            task.id
        );
        // The create-time snapshot stamps the task's defaults (medium/easy).
        assert_eq!(
            body["extendedProperties"]["shared"]["sanctuary_priority"],
            "medium"
        );
        assert_eq!(
            body["extendedProperties"]["shared"]["sanctuary_difficulty"],
            "easy"
        );
        assert!(
            body["extendedProperties"]["shared"]
                .get("sanctuary_focus")
                .is_none(),
            "start never takes focus: {body}"
        );
        assert!(body.get("private").is_none(), "carrier is shared, not private");
        // The matched Work category's hex (#4285f4, cobalt) resolves to its
        // cached label id — never a `colorId`, and the POST carries
        // `eventLabelVersion=1`.
        let cobalt_index = crate::GOOGLE_EVENT_LABEL_COLORS
            .iter()
            .position(|hex| *hex == "#4285f4")
            .expect("cobalt is one of the 24 labels");
        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("eventLabelVersion=1"), "{url}");
        assert_eq!(body["eventLabelId"], format!("label-{cobalt_index}"));
        assert!(
            body.get("colorId").is_none(),
            "the event insert never sends colorId: {body}"
        );

        // `started` log with the event's calendar + google ids.
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.len(), 1);
        assert_eq!(inserted[0].r#type, TASK_LOG_STARTED);
        assert_eq!(inserted[0].task_id, task.id);
        assert_eq!(inserted[0].at, NOW);
        assert_eq!(inserted[0].calendar_id.as_deref(), Some("cal-primary@example.com"));
        assert_eq!(inserted[0].google_event_id.as_deref(), Some("g-1"));
    }

    /// The whole timer flow over the standalone stand-in: the only
    /// `HttpClient` the service sees is `StandaloneCalendarHttp`, so any
    /// Google call would fail the test instead of silently succeeding.
    #[test]
    fn standalone_stand_in_covers_task_start_and_stop() {
        let (lists, categories, tasks, agenda, _) = seeded();
        // `work_task` only needs a repo to read the primary zone; the timer
        // calls below use the standalone repos.
        let seed_calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let task = work_task(&lists, &categories, &tasks, &agenda, &seed_calendars);

        // The stand-in and the service share the SAME repos (Arc), so the
        // journal's cache upsert is visible to the stand-in's reads.
        let calendars = Arc::new(FakeCalendarRepo::with(vec![standalone_calendar()]));
        let events = Arc::new(FakeEventRepo::new());
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo {
            focused_task_id: Mutex::new(None),
        };
        let http = crate::calendar::StandaloneCalendarHttp::new(
            calendars.clone(),
            events.clone(),
            "u-1".to_string(),
            NOW_UNIX,
        );
        let access = access();

        let started = pollster::block_on(start_task(
            &http,
            calendars.as_ref(),
            events.as_ref(),
            &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &access,
            "u-1",
            &task.id,
            NOW_UNIX,
            &agenda,
            noop_notify(),
        ))
        .expect("standalone start");

        assert_eq!(started.task.status, TASK_STATUS_IN_PROGRESS);
        let event = started.event.expect("start returns the event");
        assert_eq!(event.task_id, task.id);
        assert_eq!(event.start_time, NOW_SNAPPED);
        assert_eq!(event.end_time, NOW_END, "start's fixed 15-minute marker");
        assert!(
            !event.google_event_id.is_empty(),
            "the stand-in echoed the journal's insert id"
        );

        // The running list is the cache query: exactly the one live chip.
        let running =
            pollster::block_on(events.list_running_by_user_id("u-1", NOW)).expect("running list");
        assert_eq!(running.len(), 1, "one running chip through the stand-in");
        assert_eq!(running[0].task_id, task.id);
        assert_eq!(running[0].calendar_id, "standalone-cal-u-1");

        // The cached row was written by the journal's upsert of the
        // stand-in's echoed insert (the stand-in itself never writes).
        let stored = events.stored.lock().unwrap().clone();
        assert_eq!(stored.len(), 1);
        let raw: serde_json::Value = serde_json::from_str(&stored[0].raw_json).expect("raw JSON");
        assert_eq!(
            raw["extendedProperties"]["shared"]["sanctuary_task_id"],
            task.id
        );
        assert_eq!(raw["etag"], stored[0].google_etag);

        // Stop patches the end through the same stand-in (no Google client),
        // snapping to the minute grid like every timer write.
        let stop_unix = NOW_UNIX + 120;
        let expected_end = unix_secs_to_rfc3339(nearest_minute_unix(stop_unix));
        let stopped = pollster::block_on(stop_task(
            &http,
            calendars.as_ref(),
            events.as_ref(),
            &ops(),
            &categories,
            &tasks,
            &logs,
            &users,
            &access,
            "u-1",
            &task.id,
            stop_unix,
            &agenda,
            noop_notify(),
        ))
        .expect("standalone stop");

        assert_eq!(stopped.task.status, TASK_STATUS_OPEN);
        let stored = events.stored.lock().unwrap().clone();
        assert_eq!(stored.len(), 1, "the patch updates the row in place");
        assert_eq!(stored[0].end_time, expected_end, "end == snapped stop now");
        assert!(
            stored[0].sequence > 0,
            "the stand-in bumped the sequence on patch"
        );
        let raw: serde_json::Value = serde_json::from_str(&stored[0].raw_json).expect("raw JSON");
        assert_eq!(raw["end"]["dateTime"], expected_end);
        assert_eq!(
            raw["extendedProperties"]["shared"]["sanctuary_task_id"], task.id,
            "a patch keeps the task carrier"
        );

        assert!(
            pollster::block_on(events.list_running_by_user_id("u-1", &expected_end))
                .expect("running list after stop")
                .is_empty(),
            "a stopped chip is no longer running"
        );
    }

    #[test]
    fn start_snapshots_custom_priority_and_difficulty_onto_the_insert_body() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let mut high_input = input("Work");
        high_input.priority = Some("high".to_string());
        high_input.difficulty = Some("hard".to_string());
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &high_input, &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // The insert body carries the task's P/D verbatim as snapshots.
        let (_, body) = http.posts.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body["extendedProperties"]["shared"]["sanctuary_priority"],
            "high"
        );
        assert_eq!(
            body["extendedProperties"]["shared"]["sanctuary_difficulty"],
            "hard"
        );
    }

    #[test]
    fn start_carries_task_notes_onto_the_insert_body() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let mut notes_input = input("Work");
        notes_input.description = Some("Deep focus session".to_string());
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &notes_input, &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // The task's notes ride onto the Google `description` at create time.
        let (_, body) = http.posts.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["description"], "Deep focus session");
    }

    #[test]
    fn start_omits_description_when_task_has_no_notes() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Blank notes omit the key entirely — never `"description": null`.
        let (_, body) = http.posts.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(body.get("description").is_none(), "{body}");
    }

    #[test]
    fn start_opens_fixed_15min_window_regardless_of_duration() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // A 45-minute plan must NOT size the event: the live block is a fixed
        // marker the elongate cron grows, not a reservation of the estimate.
        pollster::block_on(update_task(
            &categories,
            &tasks,
            "u-1",
            &task.id,
            &UpdateTask {
                duration_minutes: Some(45),
                ..UpdateTask::default()
            },
        ))
        .unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // The estimate is untouched by start; the event window ignores it.
        assert_eq!(response.task.duration_minutes, 45, "plan estimate untouched");
        let event = response.event.expect("start always returns the event");
        assert_eq!(event.start_time, NOW_SNAPPED);
        assert_eq!(event.end_time, NOW_END, "fixed 15 min window, not duration");

        // The POST body carries the same fixed snapped window.
        let (_, body) = http.posts.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["start"]["dateTime"], NOW_SNAPPED);
        assert_eq!(body["end"]["dateTime"], NOW_END);
    }

    #[test]
    fn start_uses_category_calendar_when_writable() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // Point the Work category at a non-primary calendar (direct store
        // mutation — the fake's `update` is a stub).
        {
            let mut stored = categories.stored.lock().unwrap();
            let work = stored
                .iter_mut()
                .find(|row| row.slug == "work" && row.user_id == "u-1")
                .unwrap();
            work.google_calendar_id = Some("work@example.com".to_string());
        }
        let calendars = FakeCalendarRepo::with(vec![
            calendar("primary@example.com", true),
            calendar("work@example.com", false),
        ]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("work%40example.com/events"), "{url}");
        assert_eq!(
            logs.inserted.lock().unwrap()[0].calendar_id.as_deref(),
            Some("cal-work@example.com")
        );
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn start_uses_first_matching_pattern_calendar_over_category_and_parent() {
        // The SpicyHome case: the child has no category calendar, the parent
        // root names one, and the matching pattern carries the destination.
        // The pattern slot wins the inheritance chain.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        {
            let mut stored = categories.stored.lock().unwrap();
            stored
                .iter_mut()
                .find(|row| row.slug == "work" && row.user_id == "u-1")
                .unwrap()
                .google_calendar_id = Some("work@example.com".to_string());
        }
        spicyhome_child(&lists, &categories, Some("spicy@example.com"), None);
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Test | SpicyHome"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;

        // All three named calendars exist and are writable, so the pattern
        // win is unambiguous.
        let calendars = FakeCalendarRepo::with(vec![
            calendar("primary@example.com", true),
            calendar("work@example.com", false),
            calendar("spicy@example.com", false),
        ]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("spicy%40example.com/events"), "{url}");
        assert_eq!(
            logs.inserted.lock().unwrap()[0].calendar_id.as_deref(),
            Some("cal-spicy@example.com")
        );
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn start_uses_category_calendar_when_matching_pattern_has_none() {
        // The matching pattern names no calendar (its None is taken as-is),
        // so the chain falls to the child category.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        {
            let mut stored = categories.stored.lock().unwrap();
            stored
                .iter_mut()
                .find(|row| row.slug == "work" && row.user_id == "u-1")
                .unwrap()
                .google_calendar_id = Some("work@example.com".to_string());
        }
        spicyhome_child(&lists, &categories, None, Some("child@example.com"));
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Test | SpicyHome"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;

        let calendars = FakeCalendarRepo::with(vec![
            calendar("primary@example.com", true),
            calendar("work@example.com", false),
            calendar("child@example.com", false),
        ]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("child%40example.com/events"), "{url}");
        assert_eq!(
            logs.inserted.lock().unwrap()[0].calendar_id.as_deref(),
            Some("cal-child@example.com")
        );
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn start_uses_parent_calendar_when_child_and_pattern_have_none() {
        // Neither the matching pattern nor the child category names a
        // calendar, so the chain falls to the parent root.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        {
            let mut stored = categories.stored.lock().unwrap();
            stored
                .iter_mut()
                .find(|row| row.slug == "work" && row.user_id == "u-1")
                .unwrap()
                .google_calendar_id = Some("work@example.com".to_string());
        }
        spicyhome_child(&lists, &categories, None, None);
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Test | SpicyHome"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;

        let calendars = FakeCalendarRepo::with(vec![
            calendar("primary@example.com", true),
            calendar("work@example.com", false),
        ]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("work%40example.com/events"), "{url}");
        assert_eq!(
            logs.inserted.lock().unwrap()[0].calendar_id.as_deref(),
            Some("cal-work@example.com")
        );
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn start_takes_first_matching_pattern_even_when_it_has_no_calendar() {
        // Two patterns both match "Work": sort 0 names no calendar, sort 1
        // names one. The first MATCH wins — its None falls through to the
        // category, never ahead to sort 1.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let ids = category_ids_by_slug(&categories);
        pollster::block_on(categories.replace_patterns(
            &ids["work"],
            vec![
                NewTaskCategoryPattern {
                    regex: "^Work$".to_string(),
                    google_calendar_id: None,
                },
                NewTaskCategoryPattern {
                    regex: "^.*Work.*$".to_string(),
                    google_calendar_id: Some("later@example.com".to_string()),
                },
            ],
        ))
        .unwrap();
        {
            let mut stored = categories.stored.lock().unwrap();
            stored
                .iter_mut()
                .find(|row| row.slug == "work" && row.user_id == "u-1")
                .unwrap()
                .google_calendar_id = Some("cat@example.com".to_string());
        }
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);

        let calendars = FakeCalendarRepo::with(vec![
            calendar("primary@example.com", true),
            calendar("cat@example.com", false),
            calendar("later@example.com", false),
        ]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("cat%40example.com/events"), "{url}");
        assert_eq!(
            logs.inserted.lock().unwrap()[0].calendar_id.as_deref(),
            Some("cal-cat@example.com")
        );
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn start_unwritable_pattern_calendar_jumps_to_primary_not_next_slot() {
        // The pattern names a reader-only calendar; the child category names
        // a writable one. The named destination is used as-is or NOT AT ALL:
        // a read-only pattern calendar goes to primary, never walking on to
        // the category slot.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        spicyhome_child(&lists, &categories, Some("spicy@example.com"), Some("child@example.com"));
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Test | SpicyHome"),
            &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;

        let calendars = FakeCalendarRepo::with(vec![
            calendar("primary@example.com", true),
            GoogleCalendar {
                access_role: "reader".to_string(),
                ..calendar("spicy@example.com", false)
            },
            calendar("child@example.com", false),
        ]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("primary%40example.com/events"), "{url}");
        assert_eq!(
            logs.inserted.lock().unwrap()[0].calendar_id.as_deref(),
            Some("cal-primary@example.com")
        );
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn start_omits_event_label_when_category_has_no_color() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // Erase the stored color (direct store mutation — the fake's update
        // is a stub), same pattern as the writable-calendar test.
        {
            let mut stored = categories.stored.lock().unwrap();
            let work = stored
                .iter_mut()
                .find(|row| row.slug == "work" && row.user_id == "u-1")
                .unwrap();
            work.color = String::new();
        }
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        let (url, body) = http.posts.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            body.get("eventLabelId").is_none(),
            "no category color → the event insert omits eventLabelId"
        );
        assert!(
            body.get("colorId").is_none(),
            "no category color → the event insert omits colorId"
        );
        assert!(
            !url.contains("eventLabelVersion"),
            "no category color → no eventLabelVersion: {url}"
        );
    }

    #[test]
    fn start_falls_back_to_primary_when_category_calendar_missing_or_readonly() {
        // Missing: the category names a calendar we never imported.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        {
            let mut stored = categories.stored.lock().unwrap();
            stored
                .iter_mut()
                .find(|row| row.slug == "work" && row.user_id == "u-1")
                .unwrap()
                .google_calendar_id = Some("never-imported@example.com".to_string());
        }
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("primary%40example.com/events"), "{url}");
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);

        // Readonly: the category calendar exists but the user only reads it.
        let calendars = FakeCalendarRepo::with(vec![
            calendar("primary@example.com", true),
            GoogleCalendar {
                access_role: "reader".to_string(),
                ..calendar("work@example.com", false)
            },
        ]);
        // Fresh event/log fakes: the previous scenario left an event running.
        // Status is the lock now, so the row's IN_PROGRESS from scenario 1 is
        // reset first (the equivalent of the old cache-freshness reset).
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_OPEN, NOW)).unwrap();
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let (url, _) = http.posts.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("primary%40example.com/events"), "{url}");
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn start_without_any_writable_calendar_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![GoogleCalendar {
            access_role: "reader".to_string(),
            ..calendar("primary@example.com", true)
        }]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![]);
        let err = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(m) if m == "no writable calendar"));
        assert!(http.posts.lock().unwrap().is_empty(), "no Google call");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_OPEN,
            "status untouched"
        );
    }

    #[test]
    fn start_while_another_task_runs_opens_a_second_event() {
        // IN_PROGRESS is a column, not a singleton lock: a second start while
        // `first` runs opens its own event and both tasks stay IN_PROGRESS.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let second = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Fitness"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        // First start succeeds (event g-1 opens).
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&first.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &first.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Second start also succeeds: a second event opens, both run.
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&second.id, NOW_SNAPPED, NOW_END),
        )]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &second.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.id, second.id);
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(http.posts.lock().unwrap().len(), 1, "the second insert");
        assert!(response.event.is_some(), "the second start returns its event");
        assert_eq!(logs.inserted.lock().unwrap().len(), 2, "both starts logged");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&first.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS,
            "first stays IN_PROGRESS"
        );
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&second.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn start_while_same_task_runs_is_a_200_noop() {
        // Starting a task that is already IN_PROGRESS is an idempotent 200:
        // no new event, no log, no re-rank — even with other tasks running.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let http = FakeHttp::new(vec![]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.id, task.id);
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(response.task.sort_order, 0, "no re-rank");
        assert!(response.event.is_none(), "no new event");
        assert!(http.posts.lock().unwrap().is_empty(), "no insert attempted");
        assert!(http.patches.lock().unwrap().is_empty());
        assert_eq!(events.upserted.lock().unwrap().len(), 1, "only the first event");
        assert_eq!(logs.inserted.lock().unwrap().len(), 1, "still one started log");
    }

    #[test]
    fn start_second_while_other_row_in_progress_succeeds() {
        // IN_PROGRESS is a status column, never a gate: a task whose status
        // says IN_PROGRESS but that has no living timed event (stale/missing
        // cache) does NOT block a second start — it simply starts too.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let second = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Fitness"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        // Mark IN_PROGRESS directly — no event cache, no started log.
        pollster::block_on(tasks.set_status(&first.id, TASK_STATUS_IN_PROGRESS, NOW)).unwrap();

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&second.id, NOW_SNAPPED, NOW_END),
        )]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &second.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(http.posts.lock().unwrap().len(), 1, "second insert happens");
        assert_eq!(events.upserted.lock().unwrap().len(), 1, "second cached");
        assert_eq!(logs.inserted.lock().unwrap().len(), 1, "second logged");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&second.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn start_completed_task_opens_a_new_event() {
        // ADR 0002: nothing is terminal — starting a COMPLETED task opens a
        // NEW event (the reopen-by-start chapter); history stays.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        // Mark COMPLETED directly (complete_task needs Google fakes; the repo
        // fake's `set_status` is the same statement the service uses).
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        let event = response.event.expect("start on a completed task opens a NEW event");
        assert_eq!(event.google_event_id, "g-1");
        assert_eq!(event.task_id, task.id);
        assert_eq!(logs.inserted.lock().unwrap().last().unwrap().r#type, TASK_LOG_STARTED);
        assert!(http.posts.lock().unwrap().len() == 1, "exactly the new insert");
    }

    #[test]
    fn start_discarded_task_opens_a_new_event() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_DISCARDED, NOW)).unwrap();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        let event = response.event.expect("start on a discarded task opens a NEW event");
        assert_eq!(event.google_event_id, "g-1");
        assert_eq!(event.task_id, task.id);
        assert_eq!(logs.inserted.lock().unwrap().last().unwrap().r#type, TASK_LOG_STARTED);
    }

    #[test]
    fn start_missing_or_other_users_task_is_not_found() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![]);

        assert!(matches!(
            pollster::block_on(start_task(
                &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
                &access(), "u-2", &task.id, NOW_UNIX, &agenda,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
        assert!(matches!(
            pollster::block_on(start_task(
                &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
                &access(), "u-1", "nope", NOW_UNIX, &agenda,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
    }

    #[test]
    fn start_google_error_surfaces_as_google_api_error() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![("/events", 400, r#"{"error":"invalid"}"#)]);
        let err = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::GoogleApi(_)), "got {err:?}");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_OPEN,
            "status untouched on google failure"
        );
        assert!(logs.inserted.lock().unwrap().is_empty());
    }

    // ──────────────────────────────────────────
    // stop / pause
    // ──────────────────────────────────────────

    #[test]
    fn stop_patches_end_and_returns_open() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Stop 5 minutes later (22:18:20 → snapped 22:18:00).
        let stop_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, stop_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        let event = response.event.expect("stop returns the patched event");
        assert_eq!(event.end_time, "2023-11-14T22:18:00Z", "PATCH end snaps");

        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 1);
        let (url, body) = patches.first().unwrap().clone();
        assert!(url.contains("primary%40example.com/events/g-1"), "{url}");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["end"]["dateTime"], "2023-11-14T22:18:00Z");

        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.len(), 2, "started then stopped");
        assert_eq!(inserted[1].r#type, TASK_LOG_STOPPED);
        assert_eq!(inserted[1].at, "2023-11-14T22:18:00Z", "log at the patched end");
    }

    #[test]
    fn stop_when_now_equals_start_clamps_end_to_start_plus_60s() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Stop at 22:13:20 (20s after the snapped 22:13:00 start): snapped
        // T = 22:13:00 <= start → end = start + 60s = 22:14:00 (the invert
        // guard, on the minute grid).
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:14:00Z"),
        )]);
        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let event = response.event.expect("patched event returned");
        assert_eq!(event.end_time, "2023-11-14T22:14:00Z", "start + 60s");
        let (_, body) = http.patches.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["end"]["dateTime"], "2023-11-14T22:14:00Z");
        assert_eq!(
            logs.inserted.lock().unwrap()[1].at,
            "2023-11-14T22:14:00Z"
        );
    }

    #[test]
    fn stop_without_open_event_still_flips_status_to_open() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        // No event was ever opened for this task.
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_OPEN, "idempotent flip");
        assert!(response.event.is_none());
        assert!(http.patches.lock().unwrap().is_empty(), "no Google call");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.len(), 1);
        assert_eq!(inserted[0].r#type, TASK_LOG_STOPPED);
        assert!(inserted[0].calendar_id.is_none());
    }

    #[test]
    fn stop_after_event_window_elapsed_still_patches_via_started_log() {
        // The old exit path scanned `list_running` (`start <= now < end`), so
        // a stop after the duration elapsed found no event and skipped the
        // PATCH. The exit now resolves the event through the task's latest
        // `started` log — the run closes even when the cached end is in the
        // past.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Expire the cached window: the event ended 10 minutes ago.
        {
            let mut stored = events.stored.lock().unwrap();
            let event = stored.iter_mut().find(|row| row.task_id == task.id).unwrap();
            event.end_time = "2023-11-14T22:03:00Z".to_string();
        }

        // Stop at 22:13:20: snapped T = 22:13:00 == start → end = start + 60
        // = 22:14:00 — the PATCH happens regardless of the stale end.
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:14:00Z"),
        )]);
        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 1, "exit PATCHes via the started log");
        let (_, body) = patches.first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["end"]["dateTime"], "2023-11-14T22:14:00Z");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted[1].r#type, TASK_LOG_STOPPED);
        assert_eq!(inserted[1].calendar_id.as_deref(), Some("cal-primary@example.com"));
        assert_eq!(inserted[1].google_event_id.as_deref(), Some("g-1"));
    }

    #[test]
    fn pause_patches_end_and_logs_paused() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Pause 10 minutes later (22:23:20 → snapped 22:23:00).
        let pause_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:23:00Z"),
        )]);
        let response = pollster::block_on(pause_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, pause_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // ADR 0002: pause parks the task in the Planned pile, not Backlog.
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.event.unwrap().end_time, "2023-11-14T22:23:00Z", "PATCH end snaps");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted[1].r#type, TASK_LOG_PAUSED, "{inserted:?}");
        // Pausing this task ends its run; a new start works (start is allowed
        // from any status since the board slice).
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, "2023-11-14T22:23:00Z", "2023-11-14T22:38:00Z"),
        )]);
        let restarted = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, pause_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(restarted.task.status, TASK_STATUS_IN_PROGRESS);
    }

    #[test]
    fn stop_on_terminal_task_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();

        let http = FakeHttp::new(vec![]);
        let err = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::Invalid(_)), "got {err:?}");
    }

    #[test]
    fn stop_appends_open_on_transition() {
        // A real stop (IN_PROGRESS → OPEN) appends Backlog: the leftover
        // IN_PROGRESS rank 0 must not win, and the living OPEN peer keeps
        // its rank — the stopped task lands at max+1 = 2.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 0
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 1
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &a.id);
        drop(_start_http);

        let stop_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&a.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &a.id, stop_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(response.task.sort_order, 2, "stop appends after the OPEN peer");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&a.id), 2);
        assert_eq!(rank(&b.id), 1, "the untouched OPEN peer keeps its rank");
        drop(stored);
    }

    #[test]
    fn stop_already_open_does_not_rerank() {
        // Stop on an already-OPEN task keeps its rank (the log behavior on
        // this path is unchanged — only placement is skipped).
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 0
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 1
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &b.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(response.task.sort_order, 1, "already-OPEN stop does not re-rank");
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(stored.iter().find(|row| row.id == a.id).unwrap().sort_order, 0);
        assert_eq!(stored.iter().find(|row| row.id == b.id).unwrap().sort_order, 1);
        drop(stored);
    }

    #[test]
    fn pause_prepends_planned_on_transition() {
        // A real pause (IN_PROGRESS → PLANNED) prepends: rank 0, and the
        // old PLANNED peer shifts to 1.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // Seed a PLANNED peer at 0 (dummy row: set_status + rank).
        pollster::block_on(tasks.set_status(&peer.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        pollster::block_on(tasks.set_sort_order(&peer.id, 0)).unwrap();

        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        let pause_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:23:00Z"),
        )]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(pause_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, pause_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 0, "pause prepends Planned");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&task.id), 0);
        assert_eq!(rank(&peer.id), 1, "the PLANNED peer shifts down one");
        drop(stored);
    }

    #[test]
    fn pause_already_planned_does_not_rerank() {
        // Pause on an already-PLANNED task keeps its rank (no prepend, the
        // peer stays put — only placement is skipped).
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&peer.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        pollster::block_on(tasks.set_sort_order(&peer.id, 0)).unwrap();
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        pollster::block_on(tasks.set_sort_order(&task.id, 1)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(pause_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 1, "already-PLANNED pause does not re-rank");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&peer.id), 0);
        assert_eq!(rank(&task.id), 1);
        drop(stored);
    }

    // ──────────────────────────────────────────
    // complete / discard
    // ──────────────────────────────────────────

    #[test]
    fn complete_while_running_patches_then_completes_with_both_logs() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let complete_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, complete_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert_eq!(response.event.unwrap().end_time, "2023-11-14T22:18:00Z", "PATCH end snaps");
        assert_eq!(http.patches.lock().unwrap().len(), 1, "auto-stop patched");

        // Log order: started, stopped, completed.
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "stopped", "completed"], "{inserted:?}");
        assert_eq!(inserted[1].calendar_id.as_deref(), Some("cal-primary@example.com"));
        assert_eq!(inserted[1].google_event_id.as_deref(), Some("g-1"));
    }

    /// The cached `end_time` of the event Google named `google_event_id`
    /// (`g-1` for every timer start) — the regression checks below read it to
    /// prove a closed run was not rewritten.
    fn stored_end(events: &FakeEventRepo, google_event_id: &str) -> String {
        events
            .stored
            .lock()
            .unwrap()
            .iter()
            .find(|event| event.google_event_id == google_event_id)
            .map(|event| event.end_time.clone())
            .expect("event cached")
    }

    #[test]
    fn complete_after_closed_run_does_not_rewrite_event() {
        // Status is the lock: work yesterday, stop it (the event's end is
        // correct), then complete today — the closed event keeps yesterday's
        // end instead of being PATCHed to today's now.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        // Stop 10 minutes later (22:23:20 → snapped 22:23:00).
        let stop_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:23:00Z"),
        )]);
        let users = FakeUserRepo::default();
        pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, stop_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(
            stored_end(&events, "g-1"),
            "2023-11-14T22:23:00Z",
            "the stop closed yesterday's event"
        );

        // Complete a day later. The scripted patch route turns a regression
        // into an assertion failure rather than only an unscripted-URL panic.
        let complete_unix = NOW_UNIX + 86_400;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T23:13:00Z"),
        )]);
        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, complete_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert!(response.event.is_none(), "no Google write for a closed run");
        assert!(
            http.patches.lock().unwrap().is_empty(),
            "complete must not PATCH a stopped run"
        );
        assert_eq!(
            stored_end(&events, "g-1"),
            "2023-11-14T22:23:00Z",
            "the closed event keeps its stop end"
        );
        // Log order: started, stopped (the yesterday stop), completed — no
        // second `stopped` from the complete.
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "stopped", "completed"], "{inserted:?}");
    }

    #[test]
    fn complete_lapsed_in_progress_window_still_patches() {
        // An IN_PROGRESS task owns a living timer even when its cached event
        // window already lapsed: complete PATCHes via the latest `started`
        // log exactly like stop does.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        // Expire the cached window: the event ended 10 minutes ago.
        {
            let mut stored = events.stored.lock().unwrap();
            let event = stored.iter_mut().find(|row| row.task_id == task.id).unwrap();
            event.end_time = "2023-11-14T22:03:00Z".to_string();
        }

        // Complete at 22:13:20: snapped T = 22:13:00 == start → end =
        // start + 60 = 22:14:00 — the PATCH happens regardless of the stale
        // end.
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:14:00Z"),
        )]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert_eq!(response.event.unwrap().end_time, "2023-11-14T22:14:00Z");
        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 1, "lapsed IN_PROGRESS window still closes");
        let (_, body) = patches.first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["end"]["dateTime"], "2023-11-14T22:14:00Z");
        drop(patches);
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "stopped", "completed"], "{inserted:?}");
    }

    #[test]
    fn complete_while_not_running_completes_without_google_call() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        // Task never started — complete has nothing to stop.
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert!(response.event.is_none());
        assert!(http.patches.lock().unwrap().is_empty(), "no Google call");
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["completed"], "{inserted:?}");
    }

    #[test]
    fn complete_already_completed_is_idempotent_200() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        let http = FakeHttp::new(vec![]);
        pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        // Second complete: no-op, still 200.
        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert_eq!(logs.inserted.lock().unwrap().len(), 1, "no extra log");
    }

    #[test]
    fn complete_prepends_on_transition() {
        // A real complete (OPEN → COMPLETED) prepends Done: rank 0, and the
        // old COMPLETED peer shifts to 1.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // Seed a COMPLETED peer at 0 (dummy row: set_status + rank).
        pollster::block_on(tasks.set_status(&peer.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_sort_order(&peer.id, 0)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert_eq!(response.task.sort_order, 0, "complete prepends Done");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&task.id), 0);
        assert_eq!(rank(&peer.id), 1, "the COMPLETED peer shifts down one");
        drop(stored);
    }

    #[test]
    fn complete_already_completed_is_still_noop() {
        // The idempotent no-op never re-ranks: a COMPLETED row sitting at
        // rank 3 stays at 3 through a second complete.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_sort_order(&task.id, 3)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert_eq!(
            response.task.sort_order, 3,
            "idempotent complete keeps the rank"
        );
        assert_eq!(logs.inserted.lock().unwrap().len(), 0, "no log row");
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(stored.iter().find(|row| row.id == task.id).unwrap().sort_order, 3);
        drop(stored);
    }

    #[test]
    fn discard_while_running_patches_then_discards_with_both_logs() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let discard_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        let response = pollster::block_on(discard_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, discard_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_DISCARDED);
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "stopped", "discarded"]);
        assert_eq!(http.patches.lock().unwrap().len(), 1);
    }

    #[test]
    fn discard_after_closed_run_does_not_rewrite_event() {
        // Same lock as complete: a paused run is already closed, so a discard
        // the next day writes the terminal status + log only.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        // Pause 10 minutes later (22:23:20 → snapped 22:23:00).
        let pause_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:23:00Z"),
        )]);
        let users = FakeUserRepo::default();
        pollster::block_on(pause_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, pause_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(
            stored_end(&events, "g-1"),
            "2023-11-14T22:23:00Z",
            "the pause closed yesterday's event"
        );

        let discard_unix = NOW_UNIX + 86_400;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T23:13:00Z"),
        )]);
        let response = pollster::block_on(discard_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, discard_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_DISCARDED);
        assert!(response.event.is_none(), "no Google write for a closed run");
        assert!(
            http.patches.lock().unwrap().is_empty(),
            "discard must not PATCH a paused run"
        );
        assert_eq!(
            stored_end(&events, "g-1"),
            "2023-11-14T22:23:00Z",
            "the closed event keeps its pause end"
        );
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "paused", "discarded"], "{inserted:?}");
    }

    #[test]
    fn discard_while_not_running_discards_without_google_call() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(discard_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_DISCARDED);
        assert!(http.patches.lock().unwrap().is_empty());
        assert_eq!(logs.inserted.lock().unwrap()[0].r#type, TASK_LOG_DISCARDED);
    }

    #[test]
    fn complete_and_discard_are_not_found_for_other_users() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);
        let access = access();

        let ops = ops();
        let complete_other = complete_task(
            &http, &calendars, &events, &ops, &categories, &tasks, &logs, &users, &access, "u-2",
            &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        );
        assert!(matches!(pollster::block_on(complete_other), Err(TasksError::NotFound)));
        let discard_other = discard_task(
            &http, &calendars, &events, &ops, &categories, &tasks, &logs, &users, &access, "u-2",
            &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        );
        assert!(matches!(pollster::block_on(discard_other), Err(TasksError::NotFound)));
        let complete_missing = complete_task(
            &http, &calendars, &events, &ops, &categories, &tasks, &logs, &users, &access, "u-1",
            "nope", NOW_UNIX, &agenda,
            noop_notify(),
        );
        assert!(matches!(pollster::block_on(complete_missing), Err(TasksError::NotFound)));
    }

    // ──────────────────────────────────────────
    // focus_task / delete_focus (task-focus, slice 3)
    // ──────────────────────────────────────────

    /// Starts `task_id` (`g-1`) then focuses it at `NOW_UNIX + 300` — the old
    /// chip `g-1` snaps to 22:18:00, the flagged segment `g-focus` opens, and
    /// the pointer is set. Returns the fresh fakes.
    fn focus_first(
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        tasks: &FakeTaskRepo,
        agenda: &FakeAgendaItemRepo,
        task_id: &str,
    ) -> (FakeHttp, FakeCalendarRepo, FakeEventRepo, FakeTaskLogRepo, FakeUserRepo) {
        let (_start_http, calendars, events, logs) =
            start_running(lists, categories, tasks, agenda, task_id);
        let focus_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![
            (
                "/events/g-1",
                200,
                &patched_event_json_for("g-1", task_id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
            ),
            (
                "/events",
                200,
                &focused_event_json(
                    "g-focus",
                    task_id,
                    "2023-11-14T22:18:00Z",
                    "2023-11-14T22:33:00Z",
                ),
            ),
        ]);
        let users = FakeUserRepo::default();
        pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), lists, categories, tasks, &logs, &users,
            &access(), "u-1", task_id, focus_unix,
            noop_notify(),
        ))
        .unwrap();
        (http, calendars, events, logs, users)
    }

    #[test]
    fn focus_open_task_is_invalid() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let err = pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX,
            noop_notify(),
        ))
        .unwrap_err();
        assert!(
            matches!(&err, TasksError::Invalid(m) if m == "task is not in progress"),
            "got {err:?}"
        );
        assert!(http.posts.lock().unwrap().is_empty(), "no Google writes");
    }

    #[test]
    fn focus_missing_or_other_users_task_is_not_found() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        assert!(matches!(
            pollster::block_on(focus_task(
                &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
                &access(), "u-2", &task.id, NOW_UNIX,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
        assert!(matches!(
            pollster::block_on(focus_task(
                &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
                &access(), "u-1", "nope", NOW_UNIX,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
    }

    #[test]
    fn focus_first_time_snaps_the_old_chip_and_opens_a_flagged_segment() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http_start = FakeHttp::new(vec![(
            "/events",
            200,
            &event_json_with_id("g-1", &task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http_start, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Focus 5 minutes later (22:18:20 → snapped 22:18:00).
        let focus_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![
            (
                "/events/g-1",
                200,
                &patched_event_json_for("g-1", &task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
            ),
            (
                "/events",
                200,
                &focused_event_json(
                    "g-focus",
                    &task.id,
                    "2023-11-14T22:18:00Z",
                    "2023-11-14T22:33:00Z",
                ),
            ),
        ]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, focus_unix,
            noop_notify(),
        ))
        .unwrap();

        assert!(response.previous.is_none(), "first focus has no previous");
        let task_view = response.task.as_ref().unwrap();
        assert_eq!(task_view.id, task.id);
        assert!(task_view.focused);
        assert_eq!(response.events.len(), 1);
        assert_eq!(response.events[0].google_event_id, "g-focus");
        assert_eq!(
            users.pointer().as_deref(),
            Some(task.id.as_str()),
            "first focus commits the pointer"
        );

        // Snap: the old chip closes with an end-only patch.
        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 1);
        let (url, body) = patches.first().unwrap().clone();
        assert!(url.contains("/events/g-1"), "{url}");
        let patch: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(patch["end"]["dateTime"], "2023-11-14T22:18:00Z");
        assert!(
            patch.get("extendedProperties").is_none(),
            "snap sends end only: {body}"
        );

        // Create: one flagged segment — summary equals the title exactly
        // (never ▶), carrying both shared keys plus the P/D snapshots.
        let posts = http.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        let (_, body) = posts.first().unwrap().clone();
        let create: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(create["summary"], "Work", "no ▶ prefix");
        assert_eq!(
            create["extendedProperties"]["shared"]["sanctuary_task_id"],
            task.id
        );
        assert_eq!(create["extendedProperties"]["shared"]["sanctuary_focus"], "1");
        // Focus segments snapshot the task's P/D at create time too.
        assert_eq!(
            create["extendedProperties"]["shared"]["sanctuary_priority"],
            "medium"
        );
        assert_eq!(
            create["extendedProperties"]["shared"]["sanctuary_difficulty"],
            "easy"
        );
        // Blank notes omit the key entirely — never `"description": null`.
        assert!(create.get("description").is_none(), "{body}");

        // Logs: started then focused (the focused log names the new segment).
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|l| l.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "focused"]);
        assert_eq!(
            inserted[1].calendar_id.as_deref(),
            Some("cal-primary@example.com")
        );
        assert_eq!(inserted[1].google_event_id.as_deref(), Some("g-focus"));
    }

    #[test]
    fn focus_segment_carries_task_notes_onto_the_insert_body() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let mut notes_input = input("Work");
        notes_input.description = Some("Deep focus session".to_string());
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &notes_input, &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http_start = FakeHttp::new(vec![(
            "/events",
            200,
            &event_json_with_id("g-1", &task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http_start, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Focus 5 minutes later (22:18:20 → snapped 22:18:00): the old chip
        // snaps and the flagged segment opens.
        let focus_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![
            (
                "/events/g-1",
                200,
                &patched_event_json_for("g-1", &task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
            ),
            (
                "/events",
                200,
                &focused_event_json(
                    "g-focus",
                    &task.id,
                    "2023-11-14T22:18:00Z",
                    "2023-11-14T22:33:00Z",
                ),
            ),
        ]);
        let users = FakeUserRepo::default();
        pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, focus_unix,
            noop_notify(),
        ))
        .unwrap();

        // The flagged segment carries the task's notes as the Google
        // `description`, exactly like the started chip.
        let posts = http.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        let (_, body) = posts.first().unwrap().clone();
        let create: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(create["description"], "Deep focus session");
    }

    #[test]
    fn focus_already_focused_with_living_chip_is_a_noop() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_focus_http, calendars, events, logs, users) =
            focus_first(&lists, &categories, &tasks, &agenda, &task.id);
        assert_eq!(users.pointer().as_deref(), Some(task.id.as_str()));

        // Focus again while the flagged chip is alive: 200 no-op, no Google.
        let http = FakeHttp::new(vec![]);
        let response = pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, NOW_UNIX + 600,
            noop_notify(),
        ))
        .unwrap();

        assert!(response.previous.is_none());
        assert!(response.task.as_ref().unwrap().focused);
        assert!(response.events.is_empty(), "no segment opened");
        assert_eq!(users.pointer().as_deref(), Some(task.id.as_str()));
        assert!(http.posts.lock().unwrap().is_empty(), "no create on a no-op");
        assert!(http.patches.lock().unwrap().is_empty(), "no patch on a no-op");
    }

    #[test]
    fn focus_already_focused_without_a_living_chip_repairs() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_focus_http, calendars, events, logs, users) =
            focus_first(&lists, &categories, &tasks, &agenda, &task.id);

        // The flagged chip vanishes from the store (synced away): the newest
        // event-bearing log still names it, but the cached row is gone.
        {
            let mut stored = events.stored.lock().unwrap();
            let chip = stored
                .iter_mut()
                .find(|event| event.google_event_id == "g-focus")
                .expect("focused chip is cached");
            chip.deleted_at = Some("2023-11-14T22:20:00Z".to_string());
        }

        let repair_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &focused_event_json(
                "g-repair",
                &task.id,
                "2023-11-14T22:23:00Z",
                "2023-11-14T22:38:00Z",
            ),
        )]);
        let response = pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, repair_unix,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.events.len(), 1, "a repaired flagged segment opens");
        assert_eq!(response.events[0].google_event_id, "g-repair");
        assert!(response.task.as_ref().unwrap().focused);
        assert!(response.previous.is_none(), "a repair is not a switch");
        assert_eq!(
            users.pointer().as_deref(),
            Some(task.id.as_str()),
            "repair keeps the pointer"
        );
        // Calendar falls back to resolve like start (no living chip).
        assert_eq!(response.events[0].calendar_id, "cal-primary@example.com");

        let posts = http.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        let (_, body) = posts.first().unwrap().clone();
        let create: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(create["extendedProperties"]["shared"]["sanctuary_focus"], "1");

        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_FOCUSED);
        assert_eq!(inserted.last().unwrap().google_event_id.as_deref(), Some("g-repair"));
    }

    #[test]
    fn focus_switch_a_to_b_snaps_a_and_opens_both_continuations() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http_a = FakeHttp::new(vec![(
            "/events",
            200,
            &event_json_with_id("g-a", &a.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http_a, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &a.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let http_b = FakeHttp::new(vec![(
            "/events",
            200,
            &event_json_with_id("g-b", &b.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http_b, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &b.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // A → B at 22:18.
        let switch_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![
            (
                "/events/g-a",
                200,
                &patched_event_json_for("g-a", &a.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
            ),
            (
                "/events/g-b",
                200,
                &patched_event_json_for("g-b", &b.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
            ),
            (
                "/events",
                200,
                &event_json_with_id(
                    "g-new",
                    &b.id,
                    "2023-11-14T22:18:00Z",
                    "2023-11-14T22:33:00Z",
                ),
            ),
        ]);
        let users = FakeUserRepo::focused(&a.id);
        let response = pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &b.id, switch_unix,
            noop_notify(),
        ))
        .unwrap();

        // Pointer moved to B; B is focused, A is the unfocused previous.
        assert_eq!(users.pointer().as_deref(), Some(b.id.as_str()));
        let task_view = response.task.unwrap();
        assert_eq!(task_view.id, b.id);
        assert!(task_view.focused);
        let previous = response.previous.unwrap();
        assert_eq!(previous.id, a.id);
        assert!(!previous.focused);
        assert_eq!(response.events.len(), 2, "B′ then A′");

        // Two snaps, both end-only (A's old chip, then B's old chip).
        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 2);
        for (url, body) in patches.iter() {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            assert!(v.get("extendedProperties").is_none(), "snap is end only: {body}");
            assert_eq!(v["end"]["dateTime"], "2023-11-14T22:18:00Z");
            assert!(url.contains("/events/g-a") || url.contains("/events/g-b"), "{url}");
        }

        // Creates: B′ flagged first, A′ unprefixed second. Both snapshot the
        // task's default P/D (medium/easy) at create time.
        let posts = http.posts.lock().unwrap();
        assert_eq!(posts.len(), 2);
        let (_, body_bp) = posts.first().unwrap().clone();
        let bbp: serde_json::Value = serde_json::from_str(&body_bp).unwrap();
        assert_eq!(bbp["summary"], "Work", "B's summary is its title, no ▶");
        assert_eq!(bbp["extendedProperties"]["shared"]["sanctuary_task_id"], b.id);
        assert_eq!(bbp["extendedProperties"]["shared"]["sanctuary_focus"], "1");
        assert_eq!(
            bbp["extendedProperties"]["shared"]["sanctuary_priority"],
            "medium"
        );
        assert_eq!(
            bbp["extendedProperties"]["shared"]["sanctuary_difficulty"],
            "easy"
        );
        let (_, body_ap) = &posts[1];
        let abp: serde_json::Value = serde_json::from_str(body_ap).unwrap();
        assert_eq!(abp["extendedProperties"]["shared"]["sanctuary_task_id"], a.id);
        assert!(
            abp["extendedProperties"]["shared"].get("sanctuary_focus").is_none(),
            "A′ is unprefixed: {body_ap}"
        );
        assert_eq!(
            abp["extendedProperties"]["shared"]["sanctuary_priority"],
            "medium"
        );
        assert_eq!(
            abp["extendedProperties"]["shared"]["sanctuary_difficulty"],
            "easy"
        );

        // Logs: A started, B started, A unfocused, B focused.
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|l| l.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "started", "unfocused", "focused"]);
        assert_eq!(inserted[2].task_id, a.id);
        assert_eq!(inserted[3].task_id, b.id);
        assert_eq!(inserted[3].google_event_id.as_deref(), Some("g-new"));
    }

    #[test]
    fn focus_switch_google_failure_leaves_the_pointer_unchanged() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http_a = FakeHttp::new(vec![(
            "/events",
            200,
            &event_json_with_id("g-a", &a.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http_a, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &a.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let http_b = FakeHttp::new(vec![(
            "/events",
            200,
            &event_json_with_id("g-b", &b.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http_b, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &b.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let users = FakeUserRepo::focused(&a.id);

        // Step 1 of the switch (snap A) fails with a Google 500: abort with
        // the pointer still on A, no rollback.
        let switch_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![
            ("/events/g-a", 500, r#"{"error":"boom"}"#),
            ("/events/g-b", 200, &patched_event_json_for("g-b", &b.id, NOW_SNAPPED, "2023-11-14T22:18:00Z")),
            ("/events", 200, &event_json_with_id("g-new", &b.id, "2023-11-14T22:18:00Z", "2023-11-14T22:33:00Z")),
        ]);
        let err = pollster::block_on(focus_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &b.id, switch_unix,
            noop_notify(),
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::GoogleApi(_)), "got {err:?}");
        assert_eq!(
            users.pointer().as_deref(),
            Some(a.id.as_str()),
            "a mid-switch failure leaves the pointer unchanged"
        );
        assert!(http.posts.lock().unwrap().is_empty(), "no create before the snap");
    }

    #[test]
    fn delete_focus_when_focused_snaps_and_opens_an_unprefixed_continuation() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_focus_http, calendars, events, logs, users) =
            focus_first(&lists, &categories, &tasks, &agenda, &task.id);
        assert_eq!(users.pointer().as_deref(), Some(task.id.as_str()));

        let delete_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![
            (
                "/events/g-focus",
                200,
                &patched_event_json_for("g-focus", &task.id, "2023-11-14T22:18:00Z", "2023-11-14T22:23:00Z"),
            ),
            (
                "/events",
                200,
                &event_json_with_id("g-after", &task.id, "2023-11-14T22:23:00Z", "2023-11-14T22:38:00Z"),
            ),
        ]);
        let response = pollster::block_on(delete_focus(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", delete_unix,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(users.pointer(), None, "pointer cleared");
        let task_view = response.task.unwrap();
        assert_eq!(task_view.id, task.id);
        assert!(!task_view.focused, "the continuation is unfocused");
        assert!(response.previous.is_none());
        assert_eq!(response.events.len(), 1);
        assert_eq!(response.events[0].google_event_id, "g-after");

        // Snap the focused chip (end only, keeps the flag), then the unprefixed
        // continuation.
        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 1);
        let (url, body) = patches.first().unwrap().clone();
        assert!(url.contains("/events/g-focus"), "{url}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v.get("extendedProperties").is_none(), "snap is end only: {body}");

        let posts = http.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        let (_, body) = posts.first().unwrap().clone();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["extendedProperties"]["shared"]["sanctuary_task_id"], task.id);
        assert!(
            v["extendedProperties"]["shared"].get("sanctuary_focus").is_none(),
            "the continuation never carries the flag: {body}"
        );

        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_UNFOCUSED);
        assert_eq!(inserted.last().unwrap().google_event_id.as_deref(), Some("g-after"));
    }

    #[test]
    fn delete_focus_continuation_carries_task_notes_onto_the_insert_body() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let mut notes_input = input("Work");
        notes_input.description = Some("Deep focus session".to_string());
        let task = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &notes_input, &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let (_focus_http, calendars, events, logs, users) =
            focus_first(&lists, &categories, &tasks, &agenda, &task.id);
        assert_eq!(users.pointer().as_deref(), Some(task.id.as_str()));

        let delete_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![
            (
                "/events/g-focus",
                200,
                &patched_event_json_for("g-focus", &task.id, "2023-11-14T22:18:00Z", "2023-11-14T22:23:00Z"),
            ),
            (
                "/events",
                200,
                &event_json_with_id("g-after", &task.id, "2023-11-14T22:23:00Z", "2023-11-14T22:38:00Z"),
            ),
        ]);
        let response = pollster::block_on(delete_focus(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", delete_unix,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(users.pointer(), None, "pointer cleared");
        assert_eq!(response.events.len(), 1);
        assert_eq!(response.events[0].google_event_id, "g-after");

        // The unprefixed continuation carries the task's notes as the Google
        // `description`, exactly like the started chip.
        let posts = http.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        let (_, body) = posts.first().unwrap().clone();
        let create: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(create["description"], "Deep focus session");
        assert!(
            create["extendedProperties"]["shared"].get("sanctuary_focus").is_none(),
            "the continuation never carries the flag: {body}"
        );
    }

    #[test]
    fn delete_focus_with_empty_pointer_is_a_200_noop() {
        let (_lists, categories, tasks, _agenda, _calendars) = seeded();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(delete_focus(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", NOW_UNIX,
            noop_notify(),
        ))
        .unwrap();

        assert!(response.task.is_none());
        assert!(response.previous.is_none());
        assert!(response.events.is_empty());
        assert_eq!(users.pointer(), None);
        assert!(http.posts.lock().unwrap().is_empty(), "no Google write");
        assert!(http.patches.lock().unwrap().is_empty(), "no Google write");
    }

    #[test]
    fn stop_of_the_focused_task_clears_focus_without_a_continuation() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_focus_http, calendars, events, logs, users) =
            focus_first(&lists, &categories, &tasks, &agenda, &task.id);
        assert_eq!(users.pointer().as_deref(), Some(task.id.as_str()));

        let stop_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-focus",
            200,
            &patched_event_json_for("g-focus", &task.id, "2023-11-14T22:18:00Z", "2023-11-14T22:23:00Z"),
        )]);
        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, stop_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(users.pointer(), None, "exiting the focused task clears the pointer");
        assert!(http.posts.lock().unwrap().is_empty(), "exits snap, no continuation insert");
        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 1, "the focused segment closes through the focused log");

        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|l| l.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "focused", "unfocused", "stopped"]);
        assert_eq!(inserted[2].google_event_id.as_deref(), Some("g-focus"), "unfocused carries the snap ids");
        assert_eq!(inserted[3].google_event_id.as_deref(), Some("g-focus"), "stopped carries the snap ids");
    }

    #[test]
    fn stop_of_an_unfocused_task_keeps_the_focus_pointer() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars);

        // Focus A (shared stores), then start B against the same cache/logs.
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &a.id);
        let focus_unix = NOW_UNIX + 300;
        let focus_http = FakeHttp::new(vec![
            (
                "/events/g-1",
                200,
                &patched_event_json_for("g-1", &a.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
            ),
            (
                "/events",
                200,
                &focused_event_json("g-af", &a.id, "2023-11-14T22:18:00Z", "2023-11-14T22:33:00Z"),
            ),
        ]);
        let users = FakeUserRepo::default();
        pollster::block_on(focus_task(
            &focus_http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            &access(), "u-1", &a.id, focus_unix,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(users.pointer().as_deref(), Some(a.id.as_str()));

        let http_b = FakeHttp::new(vec![(
            "/events",
            200,
            &event_json_with_id("g-b", &b.id, "2023-11-14T22:18:00Z", "2023-11-14T22:33:00Z"),
        )]);
        pollster::block_on(start_task(
            &http_b, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &b.id, focus_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // Stop the unfocused peer: focus is untouched.
        let stop_unix = NOW_UNIX + 600;
        let stop_http = FakeHttp::new(vec![(
            "/events/g-b",
            200,
            &patched_event_json_for("g-b", &b.id, "2023-11-14T22:18:00Z", "2023-11-14T22:23:00Z"),
        )]);
        let response = pollster::block_on(stop_task(
            &stop_http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &b.id, stop_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(
            users.pointer().as_deref(),
            Some(a.id.as_str()),
            "stopping the unfocused peer leaves focus untouched"
        );
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|l| l.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "focused", "started", "stopped"]);
    }

    #[test]
    fn delete_of_the_focused_task_snaps_clears_pointer_and_soft_deletes() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_focus_http, calendars, events, logs, users) =
            focus_first(&lists, &categories, &tasks, &agenda, &task.id);
        assert_eq!(users.pointer().as_deref(), Some(task.id.as_str()));

        let delete_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-focus",
            200,
            &patched_event_json_for("g-focus", &task.id, "2023-11-14T22:18:00Z", "2023-11-14T22:23:00Z"),
        )]);
        let response = pollster::block_on(delete_task(
            Some(&http),
            &calendars,
            &events,
            &ops(), &FakeTaskCategoryRepo::new(), &logs,
            &users,
            Some(&access()),
            &tasks,
            "u-1",
            &task.id,
            "2023-11-14T22:23:20Z",
            delete_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert!(response.success);
        assert_eq!(users.pointer(), None, "delete clears a pointer at the row");
        assert!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().is_none(),
            "row soft-deleted"
        );
        assert_eq!(http.patches.lock().unwrap().len(), 1, "living focused chip snapped");
        assert!(http.posts.lock().unwrap().is_empty(), "no continuation on delete");
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|l| l.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "focused"], "delete opens no continuation log");
    }

    // ──────────────────────────────────────────
    // run_elongate_cron
    // ──────────────────────────────────────────

    /// Marks `task_id` IN_PROGRESS and attaches the started log + cached
    /// event (calendar `cal-primary@example.com`, google event `g-1`) — the
    /// elongate cron's work item. `tz` is the calendar's `time_zone` column,
    /// `end` the stored event end.
    fn elongate_setup(
        tasks: &FakeTaskRepo,
        task_id: &str,
        tz: &str,
        end: &str,
    ) -> (FakeCalendarRepo, FakeEventRepo, FakeTaskLogRepo) {
        pollster::block_on(tasks.set_status(task_id, TASK_STATUS_IN_PROGRESS, NOW)).unwrap();
        let mut cal = calendar("primary@example.com", true);
        cal.time_zone = tz.to_string();
        let calendars = FakeCalendarRepo::with(vec![cal]);
        let events = FakeEventRepo::new();
        events.stored.lock().unwrap().push(cached_event(
            "cal-primary@example.com",
            "g-1",
            task_id,
            NOW_SNAPPED,
            end,
        ));
        let logs = FakeTaskLogRepo::default();
        log_started(&logs, task_id, "u-1", NOW, "cal-primary@example.com", "g-1");
        (calendars, events, logs)
    }

    /// Runs `run_elongate_cron` with the standard fresh token for `u-1` and
    /// one in-progress task; returns the report.
    fn elongate(
        http: &FakeHttp,
        calendars: &FakeCalendarRepo,
        events: &FakeEventRepo,
        logs: &FakeTaskLogRepo,
        tasks: &FakeTaskRepo,
        tokens: &FakeTokenRepo,
        now_unix: i64,
        notify: &dyn crate::realtime::RealtimeNotify,
    ) -> ElongateReport {
        pollster::block_on(run_elongate_cron(
            http, calendars, events, &ops(), logs, tasks, tokens, &oauth_config(), now_unix,
            &FakeTaskCategoryRepo::new(), notify,
        ))
    }

    #[test]
    fn elongate_patches_end_when_event_fell_behind_the_target() {
        // A 15-minute event started 20 minutes ago (end 22:08:00 is past)
        // while the task stayed IN_PROGRESS: the cron extends it.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (calendars, events, logs) =
            elongate_setup(&tasks, &task.id, "UTC", "2023-11-14T22:08:00Z");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:20:00Z"),
        )]);

        let notify = RecordingNotify::new();
        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, &notify,
        );

        assert_eq!(report.elongated, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        // The journaled PATCH's success tail notifies open clients exactly
        // once — proof the port is threaded through the */2 cron rather than
        // dropped as a no-op inside `run_elongate_cron`.
        assert_eq!(
            *notify.calls.lock().unwrap(),
            vec![(
                "u-1".to_string(),
                Some("cal-primary@example.com".to_string())
            )]
        );
        // now 22:13:20 + 5 min = 22:18:20 → ceil 22:20:00Z, persisted UTC Z.
        let (url, body) = http.patches.lock().unwrap().first().unwrap().clone();
        assert!(url.contains("primary%40example.com/events/g-1"), "{url}");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["end"]["dateTime"], "2023-11-14T22:20:00Z");
        // The Google echo landed in the cache with the new end.
        assert_eq!(events.stored.lock().unwrap()[0].end_time, "2023-11-14T22:20:00Z");
        // Status untouched — the exit verbs own the flip.
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn elongate_skips_when_event_end_still_covers_target() {
        // First minutes of a 15-minute task: the planned end (22:28:00) is
        // still ahead of the target (22:20:00) — nothing to extend.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (calendars, events, logs) =
            elongate_setup(&tasks, &task.id, "UTC", "2023-11-14T22:28:00Z");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        // No routes: any HTTP call would panic "no route for …".
        let http = FakeHttp::new(vec![]);

        let notify = RecordingNotify::new();
        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, &notify,
        );

        assert_eq!(report.elongated, 0);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(http.patches.lock().unwrap().is_empty(), "no PATCH");
        assert!(
            notify.calls.lock().unwrap().is_empty(),
            "a skipped elongate (never-shrink) writes nothing, so it hints nothing"
        );
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn elongate_never_shrinks_a_previously_elongated_end() {
        // A previous elongation pushed the end to 23:30:00 (far beyond the
        // current target) — the cron must not pull it back.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (calendars, events, logs) =
            elongate_setup(&tasks, &task.id, "UTC", "2023-11-14T23:30:00Z");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 0);
        assert_eq!(report.skipped, 1, "never shrink");
        assert!(http.patches.lock().unwrap().is_empty(), "no PATCH");
        assert_eq!(
            events.stored.lock().unwrap()[0].end_time,
            "2023-11-14T23:30:00Z",
            "cached end untouched"
        );
    }

    #[test]
    fn elongate_skips_task_without_started_log() {
        // The task never started (no `started` log, no event): skip — do not
        // recreate the event, do not flip status.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_IN_PROGRESS, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 0);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(http.patches.lock().unwrap().is_empty(), "no HTTP");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS,
            "status untouched"
        );
    }

    #[test]
    fn elongate_skips_when_cached_event_is_missing() {
        // The `started` log names an event that is gone from the cache (the
        // user deleted it in Google): skip, never recreate.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_IN_PROGRESS, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![]);
        let events = FakeEventRepo::new(); // no cached row
        let logs = FakeTaskLogRepo::default();
        log_started(&logs, &task.id, "u-1", NOW, "cal-primary@example.com", "g-1");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 0);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(http.patches.lock().unwrap().is_empty(), "no HTTP");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn elongate_skips_unparseable_end_time() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (calendars, events, logs) =
            elongate_setup(&tasks, &task.id, "UTC", "not-a-date");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 0);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(http.patches.lock().unwrap().is_empty(), "no HTTP");
    }

    #[test]
    fn elongate_skips_on_google_404_and_keeps_status() {
        // The event vanished on Google's side: 404 → skip (never recreate,
        // never flip status).
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (calendars, events, logs) =
            elongate_setup(&tasks, &task.id, "UTC", "2023-11-14T22:08:00Z");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![("/events/g-1", 404, r#"{"error":"not found"}"#)]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 0);
        assert_eq!(report.skipped, 1, "404 is a skip, not an error");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn elongate_uses_calendar_time_zone() {
        // Asia/Kolkata's +05:30 (19_800s = 66 * 300) is a multiple of 5
        // minutes, so the IST 5-minute grid is numerically the same set of
        // instants as UTC's — the zone path (offset → local ceil → convert
        // back) must not shift the target.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (calendars, events, logs) =
            elongate_setup(&tasks, &task.id, "Asia/Kolkata", "2023-11-14T22:08:00Z");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:20:00Z"),
        )]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 1);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let (_, body) = http.patches.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 22:18:20Z + 05:30 = 03:48:20 IST (next day) → ceil 03:50:00 IST =
        // 22:20:00Z — the same instant as the UTC ceil (the offset is a
        // multiple of 5 minutes, so both grids share the same instants).
        assert_eq!(body["end"]["dateTime"], "2023-11-14T22:20:00Z");
    }

    #[test]
    fn elongate_target_with_empty_calendar_tz_falls_back_to_utc() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (calendars, events, logs) =
            elongate_setup(&tasks, &task.id, "", "2023-11-14T22:08:00Z");
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:20:00Z"),
        )]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 1, "empty TZ behaves as UTC");
        let (_, body) = http.patches.lock().unwrap().first().unwrap().clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["end"]["dateTime"], "2023-11-14T22:20:00Z");
    }

    #[test]
    fn elongate_token_failure_for_one_user_does_not_abort_the_rest() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task_a = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        // u-2's task inserts straight into the repo (no taxonomy needed).
        let task_b = pollster::block_on(tasks.insert(NewTask {
            user_id: "u-2".to_string(),
            title: "Fitness".to_string(),
            description: String::new(),
            duration_minutes: DEFAULT_DURATION_MINUTES,
            priority: "medium".to_string(),
            difficulty: "easy".to_string(),
            sort_order: 0,
        }))
        .unwrap();
        for task_id in [&task_a.id, &task_b.id] {
            pollster::block_on(tasks.set_status(task_id, TASK_STATUS_IN_PROGRESS, NOW)).unwrap();
        }
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        events.stored.lock().unwrap().push(cached_event(
            "cal-primary@example.com",
            "g-1",
            &task_a.id,
            NOW_SNAPPED,
            "2023-11-14T22:08:00Z",
        ));
        events.stored.lock().unwrap().push(cached_event(
            "cal-primary@example.com",
            "g-2",
            &task_b.id,
            NOW_SNAPPED,
            "2023-11-14T22:08:00Z",
        ));
        let logs = FakeTaskLogRepo::default();
        log_started(&logs, &task_a.id, "u-1", NOW, "cal-primary@example.com", "g-1");
        log_started(&logs, &task_b.id, "u-2", NOW, "cal-primary@example.com", "g-2");
        // u-1 has NO token → its refresh fails; u-2 proceeds.
        let tokens = FakeTokenRepo::with(vec![fresh_token("u-2", "at-b")]);
        let http = FakeHttp::new(vec![(
            "/events/g-2",
            200,
            &patched_event_json_for("g-2", &task_b.id, NOW_SNAPPED, "2023-11-14T22:20:00Z"),
        )]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 1, "u-2's event extended despite u-1's failure");
        assert_eq!(report.skipped, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("u-1"), "{}", report.errors[0]);
        let patches = http.patches.lock().unwrap();
        assert_eq!(patches.len(), 1, "only u-2's event patched");
        assert!(patches[0].0.contains("g-2"), "{}", patches[0].0);
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task_a.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task_b.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn elongate_extends_both_dirty_in_progress_tasks() {
        // Two IN_PROGRESS rows at once is normal now (IN_PROGRESS is a
        // column): both elongate.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task_a = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task_b = pollster::block_on(tasks.insert(NewTask {
            user_id: "u-2".to_string(),
            title: "Fitness".to_string(),
            description: String::new(),
            duration_minutes: DEFAULT_DURATION_MINUTES,
            priority: "medium".to_string(),
            difficulty: "easy".to_string(),
            sort_order: 0,
        }))
        .unwrap();
        for task_id in [&task_a.id, &task_b.id] {
            pollster::block_on(tasks.set_status(task_id, TASK_STATUS_IN_PROGRESS, NOW)).unwrap();
        }
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        events.stored.lock().unwrap().push(cached_event(
            "cal-primary@example.com",
            "g-1",
            &task_a.id,
            NOW_SNAPPED,
            "2023-11-14T22:08:00Z",
        ));
        events.stored.lock().unwrap().push(cached_event(
            "cal-primary@example.com",
            "g-2",
            &task_b.id,
            NOW_SNAPPED,
            "2023-11-14T22:08:00Z",
        ));
        let logs = FakeTaskLogRepo::default();
        log_started(&logs, &task_a.id, "u-1", NOW, "cal-primary@example.com", "g-1");
        log_started(&logs, &task_b.id, "u-2", NOW, "cal-primary@example.com", "g-2");
        let tokens = FakeTokenRepo::with(vec![
            fresh_token("u-1", "at-a"),
            fresh_token("u-2", "at-b"),
        ]);
        let http = FakeHttp::new(vec![
            (
                "/events/g-1",
                200,
                &patched_event_json(&task_a.id, NOW_SNAPPED, "2023-11-14T22:20:00Z"),
            ),
            (
                "/events/g-2",
                200,
                &patched_event_json_for("g-2", &task_b.id, NOW_SNAPPED, "2023-11-14T22:20:00Z"),
            ),
        ]);

        let report = elongate(
            &http, &calendars, &events, &logs, &tasks, &tokens, NOW_UNIX, noop_notify(),
        );

        assert_eq!(report.elongated, 2, "both IN_PROGRESS rows grow");
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(http.patches.lock().unwrap().len(), 2);
    }

    // ──────────────────────────────────────────
    // move_task (ADR 0002 § Move API)
    // ──────────────────────────────────────────

    /// Calls `move_task` for `u-1` at `NOW_UNIX`.
    fn move_to(
        http: &FakeHttp,
        calendars: &FakeCalendarRepo,
        events: &FakeEventRepo,
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        tasks: &FakeTaskRepo,
        logs: &FakeTaskLogRepo,
        users: &FakeUserRepo,
        agenda: &FakeAgendaItemRepo,
        access: Option<&GoogleAccess>,
        task_id: &str,
        status: &str,
        sort_order: Option<i64>,
    ) -> Result<MoveTaskResponse, TasksError> {
        pollster::block_on(move_task(
            Some(http),
            calendars,
            events,
            &ops(),
            lists,
            categories,
            tasks,
            logs,
            users,
            access,
            "u-1",
            task_id,
            NOW_UNIX,
            &MoveTaskInput {
                status: status.to_string(),
                sort_order,
                date: None,
            },
            agenda,
            noop_notify(),
        ))
    }

    /// Calls `move_task` for `u-1` on the agenda clock (`AGENDA_NOW_UNIX`):
    /// the hand-off tests assert civil dates, so their moves must run on that
    /// fixed today.
    fn agenda_move_to(
        http: &FakeHttp,
        calendars: &FakeCalendarRepo,
        events: &FakeEventRepo,
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        tasks: &FakeTaskRepo,
        logs: &FakeTaskLogRepo,
        users: &FakeUserRepo,
        agenda: &FakeAgendaItemRepo,
        access: Option<&GoogleAccess>,
        task_id: &str,
        status: &str,
        sort_order: Option<i64>,
    ) -> Result<MoveTaskResponse, TasksError> {
        pollster::block_on(move_task(
            Some(http),
            calendars,
            events,
            &ops(),
            lists,
            categories,
            tasks,
            logs,
            users,
            access,
            "u-1",
            task_id,
            AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: status.to_string(),
                sort_order,
                date: None,
            },
            agenda,
            noop_notify(),
        ))
    }

    /// Starts `task_id` against the default Google stack (writable primary
    /// calendar, one `/events` route) and returns the fresh fakes — the
    /// running-task setup behind the exit tests.
    fn start_running(
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        tasks: &FakeTaskRepo,
        agenda: &FakeAgendaItemRepo,
        task_id: &str,
    ) -> (FakeHttp, FakeCalendarRepo, FakeEventRepo, FakeTaskLogRepo) {
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(task_id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), lists, categories, tasks, &logs,
            &access(), "u-1", task_id, NOW_UNIX, agenda,
            noop_notify(),
        ))
        .unwrap();
        (http, calendars, events, logs)
    }

    #[test]
    fn move_open_to_planned_is_plan() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Park the peer in PLANNED first (session-only, no Google).
        let parked = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &peer.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();
        assert_eq!(parked.task.status, TASK_STATUS_PLANNED);

        // Plan `task` at the front: the PLANNED peer shifts up to 1.
        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 0);
        assert!(response.event.is_none());

        let stored = tasks.stored.lock().unwrap();
        assert_eq!(stored.iter().find(|row| row.id == task.id).unwrap().sort_order, 0);
        assert_eq!(
            stored.iter().find(|row| row.id == peer.id).unwrap().sort_order,
            1,
            "PLANNED peer shifted up by the insertion"
        );
        drop(stored);

        assert!(http.posts.lock().unwrap().is_empty(), "plan touches no Google");
        assert!(http.patches.lock().unwrap().is_empty(), "plan touches no Google");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_PLANNED, "{inserted:?}");
    }

    #[test]
    fn move_planned_to_open_is_unplan() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let planned = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();
        assert_eq!(planned.task.status, TASK_STATUS_PLANNED);

        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_OPEN, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(response.task.sort_order, 0);
        assert!(response.event.is_none());
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_UNPLANNED, "{inserted:?}");
        assert!(http.posts.lock().unwrap().is_empty(), "unplan touches no Google");
    }

    #[test]
    fn move_completed_to_planned_is_reopen() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        let http = FakeHttp::new(vec![]);

        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_REOPENED, "{inserted:?}");
        assert!(http.posts.lock().unwrap().is_empty(), "reopen touches no Google");
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_open_to_in_progress_is_start() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            Some(&access()), &task.id, TASK_STATUS_IN_PROGRESS, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        let event = response.event.expect("start leg returns the created event");
        assert_eq!(event.task_id, task.id);
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_STARTED, "{inserted:?}");
    }

    #[test]
    fn move_to_in_progress_opens_fixed_15min_window() {
        // Board start leg (`to == IN_PROGRESS` → `start_task`) sizes the event
        // from `START_EVENT_MINUTES`, never from the card's estimate.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(update_task(
            &categories,
            &tasks,
            "u-1",
            &task.id,
            &UpdateTask {
                duration_minutes: Some(45),
                ..UpdateTask::default()
            },
        ))
        .unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            Some(&access()), &task.id, TASK_STATUS_IN_PROGRESS, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(response.task.duration_minutes, 45, "plan estimate untouched");
        let event = response.event.expect("start leg returns the created event");
        assert_eq!(event.start_time, NOW_SNAPPED);
        assert_eq!(event.end_time, NOW_END, "fixed 15 min window, not duration");
    }

    #[test]
    fn move_in_progress_to_planned_is_pause() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        let pause_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:23:00Z"),
        )]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &task.id,
            pause_unix,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        let event = response.event.expect("pause leg patches and returns the event");
        assert_eq!(event.end_time, "2023-11-14T22:23:00Z", "PATCH end snaps");
        assert_eq!(http.patches.lock().unwrap().len(), 1, "exit from IN_PROGRESS patches");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_PAUSED, "{inserted:?}");
    }

    #[test]
    fn move_in_progress_to_open_is_stop() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        let stop_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &task.id,
            stop_unix,
            &MoveTaskInput {
                status: TASK_STATUS_OPEN.to_string(),
                sort_order: Some(4),
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(response.task.sort_order, 4, "stop then place at the request rank");
        assert!(response.event.is_some(), "stop leg returns the patched event");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_STOPPED, "{inserted:?}");
    }

    // ──────────────────────────────────────────
    // Hand-off (ADR 0011): any status → WAITING and back
    // ──────────────────────────────────────────

    #[test]
    fn move_in_progress_to_waiting_is_a_hand_off() {
        // The hand-off closes the running event through the pause path, writes
        // exactly one `handed_off` carrying the closed event's ids, clears
        // focus (`unfocused` + pointer), and leaves the dated agenda row the
        // start created exactly where it is.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);
        let users = FakeUserRepo::focused(&task.id);

        // 2026-08-23T10:00:00Z is the agenda clock, already on the minute.
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2026-08-23T10:00:00Z"),
        )]);
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events,
            &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_WAITING.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        let event = response.event.expect("the hand-off returns the closed event");
        assert_eq!(event.end_time, "2026-08-23T10:00:00Z", "the exit snaps the end");
        assert_eq!(http.patches.lock().unwrap().len(), 1, "the running event closes");
        assert_eq!(users.pointer(), None, "a hand-off clears focus");

        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "unfocused", "handed_off"], "{inserted:?}");
        let handed_off = inserted.last().unwrap();
        assert_eq!(
            handed_off.calendar_id.as_deref(),
            Some("cal-primary@example.com"),
            "the log carries the closed event's calendar"
        );
        assert_eq!(handed_off.google_event_id.as_deref(), Some("g-1"));

        let rows = agenda.rows("u-1");
        let row = rows.iter().find(|row| row.ref_id == task.id).unwrap();
        assert_eq!(
            row.local_date, "2023-11-14",
            "the hand-off preserves the dated row the start created"
        );
        assert_eq!(row.sort_order, 0, "and never reshuffles it");
    }

    #[test]
    fn move_open_to_waiting_is_a_local_hand_off() {
        // Hand-off from a non-running status touches no Google at all: the
        // unscripted FakeHttp panics on any call.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == peer.id)
            .unwrap();
        agenda.move_row(&peer_row.id, AGENDA_TODAY, 0);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        assert!(response.event.is_none(), "WAITING holds no calendar time");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.len(), 1, "exactly one hand-off log: {inserted:?}");
        assert_eq!(inserted[0].r#type, TASK_LOG_HANDED_OFF);
        assert!(
            inserted[0].calendar_id.is_none() && inserted[0].google_event_id.is_none(),
            "a hand-off with no running event carries no ids"
        );
        assert!(http.posts.lock().unwrap().is_empty(), "hand-off touches no Google");
        assert!(http.patches.lock().unwrap().is_empty(), "hand-off touches no Google");

        let rows = agenda.rows("u-1");
        let row = rows.iter().find(|row| row.ref_id == task.id).unwrap();
        assert_eq!(
            row.local_date, AGENDA_TODAY,
            "an undated row is dated today by the hand-off"
        );
        assert_eq!(row.sort_order, 1, "appended after today's peer");
    }

    #[test]
    fn move_planned_to_waiting_leaves_an_already_today_row_alone() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let planned = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_PLANNED, None,
        )
        .unwrap();
        assert_eq!(planned.task.status, TASK_STATUS_PLANNED);
        // Park the row on today by hand: the hand-off must not re-rank it.
        let row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == task.id)
            .unwrap();
        agenda.move_row(&row.id, AGENDA_TODAY, 3);

        let response = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, None,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        assert!(response.event.is_none());

        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["planned", "handed_off"], "{inserted:?}");
        assert!(http.patches.lock().unwrap().is_empty());

        let rows = agenda.rows("u-1");
        let row = rows.iter().find(|row| row.ref_id == task.id).unwrap();
        assert_eq!(row.local_date, AGENDA_TODAY);
        assert_eq!(row.sort_order, 3, "an already-on-today row keeps its rank");
    }

    #[test]
    fn move_terminal_to_waiting_writes_only_handed_off() {
        // Terminal → WAITING is ONE move and one log — never `reopened` then
        // `handed_off`. A dated row stays; an undated row is dated today.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let done = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let dropped = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&done.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_status(&dropped.id, TASK_STATUS_DISCARDED, NOW)).unwrap();
        // `done` keeps a real dated history row; `dropped` stays on the
        // backlog sentinel (undated) from create.
        let rows = agenda.rows("u-1");
        let done_row = rows.iter().find(|row| row.ref_id == done.id).unwrap();
        agenda.move_row(&done_row.id, AGENDA_PAST, 2);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        for id in [&done.id, &dropped.id] {
            let response = agenda_move_to(
                &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
                None, id, TASK_STATUS_WAITING, Some(0),
            )
            .unwrap();
            assert_eq!(response.task.status, TASK_STATUS_WAITING);
            assert!(response.event.is_none());
        }

        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.len(), 2, "one log per hand-off: {inserted:?}");
        assert!(
            inserted.iter().all(|log| log.r#type == TASK_LOG_HANDED_OFF),
            "{inserted:?}"
        );
        assert!(http.patches.lock().unwrap().is_empty(), "terminal hand-off touches no Google");

        let rows = agenda.rows("u-1");
        let done_row = rows.iter().find(|row| row.ref_id == done.id).unwrap();
        assert_eq!(
            done_row.local_date, AGENDA_PAST,
            "a dated terminal row keeps its day on hand-off"
        );
        assert_eq!(done_row.sort_order, 2);
        let dropped_row = rows.iter().find(|row| row.ref_id == dropped.id).unwrap();
        assert_eq!(
            dropped_row.local_date, AGENDA_TODAY,
            "an undated row is dated today on hand-off"
        );
    }

    #[test]
    fn rowless_open_and_terminal_tasks_hand_off_insert_today() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let open = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let terminal = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&terminal.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        agenda.stored.lock().unwrap().retain(|stored| {
            stored.ref_id != open.id && stored.ref_id != terminal.id
        });
        assert!(agenda.rows("u-1").is_empty(), "rowless fixture");

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        for id in [&open.id, &terminal.id] {
            let response = agenda_move_to(
                &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
                None, id, TASK_STATUS_WAITING, Some(0),
            )
            .unwrap();
            assert_eq!(response.task.status, TASK_STATUS_WAITING);
            assert!(response.event.is_none());
        }

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one inserted row per hand-off");
        let open_row = rows.iter().find(|row| row.ref_id == open.id).unwrap();
        assert_eq!(
            open_row.local_date, AGENDA_TODAY,
            "a rowless OPEN task handed off inserts today"
        );
        assert_eq!(open_row.sort_order, 0);
        let terminal_row = rows.iter().find(|row| row.ref_id == terminal.id).unwrap();
        assert_eq!(
            terminal_row.local_date, AGENDA_TODAY,
            "a rowless terminal task handed off inserts today"
        );
        assert_eq!(terminal_row.sort_order, 1);
    }

    #[test]
    fn move_waiting_to_open_preserves_a_dated_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let handed = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();
        assert_eq!(handed.task.status, TASK_STATUS_WAITING);
        // A real dated WAITING row: the WAITING -> OPEN status move must leave
        // it exactly there.
        let row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == task.id)
            .unwrap();
        agenda.move_row(&row.id, AGENDA_FUTURE, 4);

        // No drop position: OPEN still appends over the mover-excluded
        // backlog pile (the board rank is independent of the agenda date).
        let shelved = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_OPEN, None,
        )
        .unwrap();
        assert_eq!(shelved.task.status, TASK_STATUS_OPEN);
        assert_eq!(shelved.task.sort_order, 2, "OPEN appends behind the backlog peer");

        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["handed_off", "unplanned"], "{inserted:?}");
        assert!(http.patches.lock().unwrap().is_empty(), "shelving touches no Google");

        let rows = agenda.rows("u-1");
        let row = rows.iter().find(|row| row.ref_id == task.id).unwrap();
        assert_eq!(
            row.local_date, AGENDA_FUTURE,
            "WAITING → OPEN preserves the dated row"
        );
        assert_eq!(row.sort_order, 4, "and never reshuffles it");
        let peer_row = rows.iter().find(|row| row.ref_id == peer.id).unwrap();
        assert_eq!(peer_row.local_date, AGENDA_BACKLOG, "the peer never moves");
    }

    #[test]
    fn move_waiting_to_planned_preserves_a_dated_row() {
        // The reported data-loss case: a dated WAITING row must survive the
        // status-only move to PLANNED.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();
        // A real dated WAITING row, e.g. a hand-off the user had scheduled.
        let row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == task.id)
            .unwrap();
        agenda.move_row(&row.id, AGENDA_FUTURE, 4);

        let shelved = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_PLANNED, None,
        )
        .unwrap();
        assert_eq!(shelved.task.status, TASK_STATUS_PLANNED);
        assert_eq!(
            shelved.task.sort_order, 0,
            "PLANNED from WAITING appends (an empty Planned pile takes 0)"
        );

        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["handed_off", "planned"], "{inserted:?}");

        let rows = agenda.rows("u-1");
        let row = rows.iter().find(|row| row.ref_id == task.id).unwrap();
        assert_eq!(
            row.local_date, AGENDA_FUTURE,
            "WAITING → PLANNED preserves the dated row"
        );
        assert_eq!(row.sort_order, 4, "and never reshuffles it");
        let peer_row = rows.iter().find(|row| row.ref_id == peer.id).unwrap();
        assert_eq!(peer_row.local_date, AGENDA_BACKLOG);
    }

    #[test]
    fn move_waiting_to_planned_from_a_missing_row_inserts_the_backlog_sentinel() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();
        let row = agenda.rows("u-1").pop().unwrap();
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|stored| stored.id != row.id);
        assert!(agenda.rows("u-1").is_empty(), "rowless fixture");

        let shelved = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_PLANNED, None,
        )
        .unwrap();
        assert_eq!(shelved.task.status, TASK_STATUS_PLANNED);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "one row per living task");
        assert_eq!(rows[0].ref_id, task.id);
        assert_eq!(
            rows[0].local_date, AGENDA_BACKLOG,
            "PLANNED's default for a rowless task is the backlog sentinel"
        );
    }

    #[test]
    fn move_waiting_to_terminal_writes_no_stopped_log() {
        // WAITING owns no event: neither terminal verb PATCHes, logs `stopped`,
        // or touches focus — and both preserve a dated WAITING row.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let done = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let dropped = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        for id in [&done.id, &dropped.id] {
            agenda_move_to(
                &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
                None, id, TASK_STATUS_WAITING, Some(0),
            )
            .unwrap();
        }
        // Park both rows off today so the terminal placement is real.
        let rows = agenda.rows("u-1");
        for (id, date, rank) in [(&done.id, AGENDA_PAST, 5), (&dropped.id, AGENDA_FUTURE, 6)] {
            let row = rows.iter().find(|row| &row.ref_id == id).unwrap();
            agenda.move_row(&row.id, date, rank);
        }

        let completed = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &done.id, TASK_STATUS_COMPLETED, Some(0),
        )
        .unwrap();
        assert_eq!(completed.task.status, TASK_STATUS_COMPLETED);
        assert!(completed.event.is_none(), "no event to close");
        let discarded = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &dropped.id, TASK_STATUS_DISCARDED, Some(0),
        )
        .unwrap();
        assert_eq!(discarded.task.status, TASK_STATUS_DISCARDED);
        assert!(discarded.event.is_none(), "no event to close");

        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(
            types,
            vec!["handed_off", "handed_off", "completed", "discarded"],
            "{inserted:?}"
        );
        assert!(!types.contains(&TASK_LOG_STOPPED), "WAITING has no run to stop");
        assert!(http.patches.lock().unwrap().is_empty());

        let rows = agenda.rows("u-1");
        let done_row = rows.iter().find(|row| row.ref_id == done.id).unwrap();
        assert_eq!(
            done_row.local_date, AGENDA_PAST,
            "complete preserves a dated WAITING row"
        );
        assert_eq!(done_row.sort_order, 5);
        let dropped_row = rows.iter().find(|row| row.ref_id == dropped.id).unwrap();
        assert_eq!(
            dropped_row.local_date, AGENDA_FUTURE,
            "discard preserves a dated WAITING row"
        );
        assert_eq!(dropped_row.sort_order, 6);
    }

    #[test]
    fn move_waiting_to_in_progress_takes_the_task_back() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();
        // Park the row on a real dated day so the start's preservation is
        // visible.
        let row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == task.id)
            .unwrap();
        agenda.move_row(&row.id, AGENDA_PAST, 4);

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(
                &task.id,
                "2026-08-23T10:00:00Z",
                "2026-08-23T10:15:00Z",
            ),
        )]);
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events,
            &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_IN_PROGRESS.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        let event = response.event.expect("taking a task back opens an event");
        assert_eq!(event.start_time, "2026-08-23T10:00:00Z");
        assert_eq!(event.end_time, "2026-08-23T10:15:00Z");
        assert_eq!(http.posts.lock().unwrap().len(), 1, "one insert");
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["handed_off", "started"], "{inserted:?}");

        let rows = agenda.rows("u-1");
        let row = rows.iter().find(|row| row.ref_id == task.id).unwrap();
        assert_eq!(
            row.local_date, AGENDA_PAST,
            "starting a WAITING task preserves its dated row"
        );
        assert_eq!(row.sort_order, 4, "and never reshuffles it");
    }

    #[test]
    fn move_waiting_to_waiting_reorders_and_never_logs() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let b = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let c = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Three omitted-rank hand-offs prepend in order: c=0, b=1, a=2.
        for id in [&a.id, &b.id, &c.id] {
            move_to(
                &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
                None, id, TASK_STATUS_WAITING, None,
            )
            .unwrap();
        }
        let rank = |id: &str| {
            tasks
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .sort_order
        };
        assert_eq!((rank(&c.id), rank(&b.id), rank(&a.id)), (0, 1, 2));
        let before = logs.inserted.lock().unwrap().len();

        // Same-status drag with a rank: a pure reorder, no log.
        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &a.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        assert_eq!(response.task.sort_order, 0);
        assert!(response.event.is_none());
        assert_eq!(
            (rank(&c.id), rank(&b.id), rank(&a.id)),
            (1, 2, 0),
            "peers shift up one"
        );
        assert_eq!(logs.inserted.lock().unwrap().len(), before, "a reorder never logs");

        // Same-status drag with no rank: unchanged, never sent to the tail.
        let noop = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &b.id, TASK_STATUS_WAITING, None,
        )
        .unwrap();
        assert_eq!(noop.task.sort_order, 2, "omitted rank is a no-op");
        assert_eq!(logs.inserted.lock().unwrap().len(), before);
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_omit_sort_order_prepends_waiting() {
        // A hand-off with no drop position prepends the Waiting pile, like
        // In Progress / Done / Discarded.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let parked = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &peer.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();
        assert_eq!(parked.task.sort_order, 0);

        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, None,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        assert_eq!(response.task.sort_order, 0, "hand-off prepends the Waiting pile");
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(
            stored.iter().find(|row| row.id == peer.id).unwrap().sort_order,
            1,
            "the old WAITING peer shifts down one"
        );
    }

    #[test]
    fn move_rejects_an_unknown_status_and_accepts_waiting() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        for status in ["waiting", "WAITING ", "HANDED_OFF"] {
            let input = MoveTaskInput {
                status: status.to_string(),
                sort_order: Some(0),
                date: None,
            };
            let err = pollster::block_on(move_task(
                Some(&http), &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
                &users, None, "u-1", &task.id, AGENDA_NOW_UNIX, &input, &agenda,
                noop_notify(),
            ))
            .unwrap_err();
            assert!(
                matches!(&err, TasksError::Invalid(message) if message == "unknown task status"),
                "{status}: {err:?}"
            );
        }

        // ...and WAITING itself is a valid target (ADR 0011).
        let accepted = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();
        assert_eq!(accepted.task.status, TASK_STATUS_WAITING);
    }

    #[test]
    fn move_open_to_completed_after_closed_run_does_not_patch() {
        // `/move` into Done uses the same `complete_or_discard`: a run already
        // closed by stop keeps its end, and the move still places.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        // Stop 5 minutes later (22:18:20 → snapped 22:18:00).
        let stop_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        let users = FakeUserRepo::default();
        pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, stop_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(
            stored_end(&events, "g-1"),
            "2023-11-14T22:18:00Z",
            "the stop closed the event"
        );

        // The idle move the next day: a scripted patch route turns a
        // regression into an assertion failure, not only an unscripted panic.
        let complete_unix = NOW_UNIX + 86_400;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T23:13:00Z"),
        )]);
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &task.id,
            complete_unix,
            &MoveTaskInput {
                status: TASK_STATUS_COMPLETED.to_string(),
                sort_order: Some(0),
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert!(response.event.is_none(), "idle move touches no Google event");
        assert!(
            http.patches.lock().unwrap().is_empty(),
            "idle move must not PATCH a stopped run"
        );
        assert_eq!(
            stored_end(&events, "g-1"),
            "2023-11-14T22:18:00Z",
            "the closed event keeps its stop end"
        );
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "stopped", "completed"], "{inserted:?}");

        // A second, independently-closed run: the idle move must not call
        // `require_google`, so `http` is Some and `access` is None.
        let second = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &second.id);
        drop(_start_http);
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&second.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &second.id, stop_unix, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&second.id, NOW_SNAPPED, "2023-11-14T23:13:00Z"),
        )]);
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            None,
            "u-1",
            &second.id,
            complete_unix,
            &MoveTaskInput {
                status: TASK_STATUS_COMPLETED.to_string(),
                sort_order: Some(0),
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert!(response.event.is_none());
        assert!(
            http.patches.lock().unwrap().is_empty(),
            "an idle move with no access still completes without Google"
        );
    }

    #[test]
    fn move_in_progress_to_completed_still_patches() {
        // The IN_PROGRESS branch is unchanged: the living event closes, the
        // `stopped` log precedes `completed`, and the move still places.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        let complete_unix = NOW_UNIX + 300;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:18:00Z"),
        )]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &task.id,
            complete_unix,
            &MoveTaskInput {
                status: TASK_STATUS_COMPLETED.to_string(),
                sort_order: Some(0),
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        let event = response.event.expect("IN_PROGRESS → COMPLETED still PATCHes");
        assert_eq!(event.end_time, "2023-11-14T22:18:00Z", "PATCH end snaps");
        assert_eq!(http.patches.lock().unwrap().len(), 1, "the exit patches once");
        let inserted = logs.inserted.lock().unwrap().clone();
        let types: Vec<&str> = inserted.iter().map(|log| log.r#type.as_str()).collect();
        assert_eq!(types, vec!["started", "stopped", "completed"], "{inserted:?}");
    }

    #[test]
    fn move_to_in_progress_while_another_runs_succeeds() {
        // `/move` to IN_PROGRESS is just `start`: a NEW event opens even while
        // `first` already runs, and both tasks stay IN_PROGRESS. No 409.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let second = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Fitness"), &agenda, &calendars, NOW_UNIX,
        ))
        .unwrap()
        .task;
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &first.id);
        drop(_start_http);

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&second.id, NOW_SNAPPED, NOW_END),
        )]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &second.id,
            NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_IN_PROGRESS.to_string(),
                sort_order: Some(0),
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.id, second.id);
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(response.task.sort_order, 0);
        assert!(response.event.is_some(), "B's new event opens");
        assert_eq!(http.posts.lock().unwrap().len(), 1, "B's insert happens");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&first.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS,
            "first stays IN_PROGRESS"
        );
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&second.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS
        );
    }

    #[test]
    fn move_same_column_reorder_shifts_neighbors() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        // Create A then B then C: create appends, so A=0, B=1, C=2.
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let c = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Drag A (rank 0) down to rank 2: the peers in (0, 2] shift down one.
        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &a.id, TASK_STATUS_OPEN, Some(2),
        )
        .unwrap();
        assert_eq!(response.task.sort_order, 2);
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&a.id), 2);
        assert_eq!(rank(&b.id), 0, "B shifts down one");
        assert_eq!(rank(&c.id), 1, "C shifts down one");
        drop(stored);

        // And back up: A (rank 2) to rank 0 — peers in [0, 2) shift up one.
        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &a.id, TASK_STATUS_OPEN, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.sort_order, 0);
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(stored.iter().find(|row| row.id == a.id).unwrap().sort_order, 0);
        assert_eq!(stored.iter().find(|row| row.id == b.id).unwrap().sort_order, 1);
        assert_eq!(stored.iter().find(|row| row.id == c.id).unwrap().sort_order, 2);
        drop(stored);

        // Reorder is log-free and Google-free.
        assert!(logs.inserted.lock().unwrap().is_empty(), "reorder logs nothing");
        assert!(http.posts.lock().unwrap().is_empty());
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_in_progress_to_in_progress_omit_is_noop() {
        // IN_PROGRESS → IN_PROGRESS with an OMITTED rank is a same-status
        // no-op: the row returns unchanged, no new event, no re-rank.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);

        let http = FakeHttp::new(vec![]);
        let users = FakeUserRepo::default();
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            None, // the no-op never dispatches, so even Google-less works
            "u-1",
            &task.id,
            NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_IN_PROGRESS.to_string(),
                sort_order: None,
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.id, task.id);
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(response.task.sort_order, 0, "same-status omit does not reorder");
        assert!(response.event.is_none());
        assert_eq!(logs.inserted.lock().unwrap().len(), 1, "only the original start log");
        assert!(http.posts.lock().unwrap().is_empty());
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_in_progress_to_in_progress_with_rank_reorders() {
        // In Progress is a real pile: IN_PROGRESS → IN_PROGRESS with a sent
        // rank reorders within the column (no event, no new log).
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 0
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 1
        // Start both against the SAME calendar/event/log fakes (both may run).
        let (_a_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &a.id);
        drop(_a_http);
        let http_b = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&b.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http_b, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &b.id, NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let a = pollster::block_on(tasks.get_by_id(&a.id)).unwrap().unwrap();
        let b = pollster::block_on(tasks.get_by_id(&b.id)).unwrap().unwrap();
        assert_eq!(a.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(b.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(a.sort_order, 0);
        assert_eq!(b.sort_order, 1, "start never ranks; the create order holds");
        assert_eq!(logs.inserted.lock().unwrap().len(), 2, "both starts logged");

        // Swap: drag B (rank 1) to rank 0 — A (rank 0) shifts up to 1.
        let http = FakeHttp::new(vec![]);
        let users = FakeUserRepo::default();
        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &b.id, TASK_STATUS_IN_PROGRESS, Some(0),
        )
        .unwrap();
        assert_eq!(response.task.id, b.id);
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);
        assert_eq!(response.task.sort_order, 0, "B reorders to the front");
        assert!(response.event.is_none(), "reorder touches no event");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&a.id), 1, "the IN_PROGRESS peer shifts up");
        assert_eq!(rank(&b.id), 0);
        drop(stored);
        assert_eq!(
            logs.inserted.lock().unwrap().len(),
            2,
            "reorder logs nothing — the two starts only"
        );
        assert!(http.posts.lock().unwrap().is_empty());
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_validates_status_and_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let unknown = MoveTaskInput {
            status: "GONE".to_string(),
            sort_order: Some(0),
            date: None,
        };
        let err = pollster::block_on(move_task(
            Some(&http), &calendars, &events, &ops(), &lists,             &categories, &tasks, &logs, &users, None,
            "u-1", &task.id, NOW_UNIX, &unknown, &agenda,
            noop_notify(),
        ))
        .unwrap_err();
        let message = match &err {
            TasksError::Invalid(message) => message.as_str(),
            other => panic!("expected the unknown-status error, got {other:?}"),
        };
        assert_eq!(message, "unknown task status");

        let negative = MoveTaskInput {
            status: TASK_STATUS_OPEN.to_string(),
            sort_order: Some(-1),
            date: None,
        };
        let err = pollster::block_on(move_task(
            Some(&http), &calendars, &events, &ops(), &lists,             &categories, &tasks, &logs, &users, None,
            "u-1", &task.id, NOW_UNIX, &negative, &agenda,
            noop_notify(),
        ))
        .unwrap_err();
        let message = match &err {
            TasksError::Invalid(message) => message.as_str(),
            other => panic!("expected the negative-rank error, got {other:?}"),
        };
        assert_eq!(message, "sort_order must not be negative");

        assert_eq!(tasks.stored.lock().unwrap().len(), 1, "nothing changed");
    }

    #[test]
    fn move_missing_or_other_users_task_is_not_found() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);
        let input = MoveTaskInput {
            status: TASK_STATUS_OPEN.to_string(),
            sort_order: Some(0),
            date: None,
        };

        assert!(matches!(
            pollster::block_on(move_task(
                Some(&http), &calendars, &events, &ops(), &lists,                 &categories, &tasks, &logs, &users,
                None, "u-2", &task.id, NOW_UNIX, &input, &agenda,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
        assert!(matches!(
            pollster::block_on(move_task(
                Some(&http), &calendars, &events, &ops(), &lists,                 &categories, &tasks, &logs, &users,
                None, "u-1", "nope", NOW_UNIX, &input, &agenda,
                noop_notify(),
            )),
            Err(TasksError::NotFound)
        ));
    }

    // ──────────────────────────────────────────
    // move_task: omitted sort_order (no-drop column defaults)
    // ──────────────────────────────────────────

    #[test]
    fn move_omit_sort_order_appends_open() {
        // Unplan / reopen-to-OPEN with no drop position appends: the mover is
        // excluded from the max, so its leftover PLANNED rank never inflates
        // the OPEN append target.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 0
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 1
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Plan A with an explicit drop (0 is fine).
        let planned = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &a.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();
        assert_eq!(planned.task.status, TASK_STATUS_PLANNED);

        // Unplan A back to OPEN with NO drop position: it appends after the
        // living OPEN peers (B holds 1), landing at 2 — not at its leftover
        // PLANNED rank and not at the tail of an inflated max.
        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &a.id, TASK_STATUS_OPEN, None,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(response.task.sort_order, 2, "reopen appends after living OPEN peers");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&a.id), 2);
        assert_eq!(rank(&b.id), 1, "the untouched OPEN peer keeps its rank");
        drop(stored);
    }

    #[test]
    fn move_omit_sort_order_appends_planned() {
        // Plan via move with no drop position: from OPEN (not IN_PROGRESS)
        // the PLANNED default is append, so a fresh pile puts A at 0 and B
        // appends at 1 without shifting A.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let first = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &a.id, TASK_STATUS_PLANNED, None,
        )
        .unwrap();
        assert_eq!(
            first.task.sort_order,
            0,
            "first plan lands at the front of an empty Planned pile"
        );

        let second = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &b.id, TASK_STATUS_PLANNED, None,
        )
        .unwrap();
        assert_eq!(second.task.sort_order, 1, "second plan appends at max+1");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&a.id), 0, "the first plan keeps its rank");
        assert_eq!(rank(&b.id), 1, "the second plan appends behind it");
        drop(stored);
    }

    #[test]
    fn move_omit_sort_order_pauses_to_front_of_planned() {
        // Pause (IN_PROGRESS → PLANNED) with no drop position PREPENDS: the
        // paused task takes 0 and the old Planned peer shifts to 1.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Seed a PLANNED peer at 0 (plan via move with an explicit drop).
        let planned = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &peer.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();
        assert_eq!(planned.task.sort_order, 0);

        // Start `task`, then pause it to PLANNED with no drop position.
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);
        let pause_unix = NOW_UNIX + 600;
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2023-11-14T22:23:00Z"),
        )]);
        let response = pollster::block_on(move_task(
            Some(&http),
            &calendars,
            &events, &ops(),
            &lists,
            &categories,
            &tasks,
            &logs,
            &users,
            Some(&access()),
            "u-1",
            &task.id,
            pause_unix,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: None,
                date: None,
            }, &agenda,
            noop_notify(),
        ))
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 0, "pause prepends to Planned");
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(
            stored.iter().find(|row| row.id == peer.id).unwrap().sort_order,
            1,
            "the old Planned peer shifts down one"
        );
        drop(stored);
    }

    #[test]
    fn move_omit_sort_order_prepends_completed() {
        // Complete via move with no drop position prepends 0; an existing
        // COMPLETED peer shifts to 1.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = work_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Seed a COMPLETED peer at 0 (dummy row: set_status + rank).
        pollster::block_on(tasks.set_status(&peer.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_sort_order(&peer.id, 0)).unwrap();

        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_COMPLETED, None,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);
        assert_eq!(response.task.sort_order, 0, "complete prepends to Done");
        let stored = tasks.stored.lock().unwrap();
        assert_eq!(
            stored.iter().find(|row| row.id == peer.id).unwrap().sort_order,
            1,
            "the old COMPLETED peer shifts down one"
        );
        drop(stored);
    }

    #[test]
    fn move_same_status_omit_is_noop() {
        // Same-status move with no drop position returns the row unchanged —
        // never sent to the tail, no peer shift, no log.
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let a = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 0
        let b = work_task(&lists, &categories, &tasks, &agenda, &calendars); // OPEN rank 1
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &b.id, TASK_STATUS_OPEN, None,
        )
        .unwrap();
        assert_eq!(response.task.id, b.id);
        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(response.task.sort_order, 1, "same-status omit does not reorder");
        let stored = tasks.stored.lock().unwrap();
        let rank = |id: &str| stored.iter().find(|row| row.id == id).unwrap().sort_order;
        assert_eq!(rank(&a.id), 0);
        assert_eq!(rank(&b.id), 1);
        drop(stored);
        assert!(logs.inserted.lock().unwrap().is_empty(), "no-op logs nothing");
        assert!(http.posts.lock().unwrap().is_empty());
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_omit_deserializes_from_json_without_field() {
        // The worker accepts a body with no sort_order at all: it
        // deserializes to `None`.
        let input: MoveTaskInput = serde_json::from_str(r#"{"status":"OPEN"}"#).unwrap();
        assert_eq!(input.status, "OPEN");
        assert!(input.sort_order.is_none(), "omitted sort_order deserializes to None");
        assert!(input.date.is_none(), "omitted date deserializes to None");

        let dated: MoveTaskInput =
            serde_json::from_str(r#"{"status":"PLANNED","date":"2026-08-25"}"#).unwrap();
        assert_eq!(dated.date.as_deref(), Some("2026-08-25"));
    }

    // ──────────────────────────────────────────
    // move_task with an agenda date (ADR 0013/0014)
    // ──────────────────────────────────────────

    /// Calls `move_task` for `u-1` on the agenda clock with an explicit date
    /// and optional day rank.
    #[allow(clippy::too_many_arguments)]
    fn agenda_move_to_date(
        http: &FakeHttp,
        calendars: &FakeCalendarRepo,
        events: &FakeEventRepo,
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        tasks: &FakeTaskRepo,
        logs: &FakeTaskLogRepo,
        users: &FakeUserRepo,
        agenda: &FakeAgendaItemRepo,
        access: Option<&GoogleAccess>,
        task_id: &str,
        status: &str,
        sort_order: Option<i64>,
        date: &str,
    ) -> Result<MoveTaskResponse, TasksError> {
        pollster::block_on(move_task(
            Some(http),
            calendars,
            events,
            &ops(),
            lists,
            categories,
            tasks,
            logs,
            users,
            access,
            "u-1",
            task_id,
            AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: status.to_string(),
                sort_order,
                date: Some(date.to_string()),
            },
            agenda,
            noop_notify(),
        ))
    }

    fn row_of(agenda: &FakeAgendaItemRepo, task_id: &str) -> crate::models::AgendaItem {
        agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == task_id)
            .expect("task agenda row")
    }

    fn racing_row(task_id: &str, local_date: &str, sort_order: i64) -> crate::models::AgendaItem {
        crate::models::AgendaItem {
            id: format!("race-{task_id}"),
            user_id: "u-1".to_string(),
            local_date: local_date.to_string(),
            kind: AGENDA_KIND_TASK.to_string(),
            ref_id: task_id.to_string(),
            sort_order,
            created_at: "2026-08-23T00:00:00Z".to_string(),
            updated_at: "2026-08-23T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn move_without_date_leaves_the_agenda_row_untouched() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = row_of(&agenda, &task.id);
        agenda.move_row(&row.id, AGENDA_TODAY, 3);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 0, "Board rank from the request");
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.id, row.id);
        assert_eq!(stored.local_date, AGENDA_TODAY, "date absent keeps the date");
        assert_eq!(stored.sort_order, 3, "date absent keeps the agenda rank");
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: row.id.clone(),
                local_date: AGENDA_TODAY.to_string(),
                undated: false,
            }))
        );
    }

    #[test]
    fn move_with_date_into_planned_sets_column_default_and_day_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let planner = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let peer_row = row_of(&agenda, &peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &planner.id, TASK_STATUS_PLANNED, Some(0),
        )
        .unwrap();

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0), target,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(
            response.task.sort_order, 1,
            "Board rank takes the column default append, not the day rank"
        );
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 0, "named sort_order is the day rank");
        let shifted = row_of(&agenda, &peer.id);
        assert_eq!(shifted.local_date, target);
        assert_eq!(shifted.sort_order, 2, "the day peer at/after the rank shifts up");
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: stored.id.clone(),
                local_date: target.to_string(),
                undated: false,
            }))
        );
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_PLANNED);
    }

    #[test]
    fn move_with_date_into_planned_without_sort_order_appends_the_day() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let peer_row = row_of(&agenda, &peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();

        assert_eq!(response.task.sort_order, 0, "Board column default append");
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 2, "omitted day rank appends at max+1");
        let untouched = row_of(&agenda, &peer.id);
        assert_eq!(untouched.sort_order, 1, "the day peer keeps its rank");
    }

    #[test]
    fn move_with_date_into_waiting_sets_column_default_and_day_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let waiting_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let day_peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&day_peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &waiting_peer.id, TASK_STATUS_WAITING, Some(0),
        )
        .unwrap();

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_WAITING, Some(1), target,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        assert_eq!(
            response.task.sort_order, 0,
            "WAITING column default prepends, not the day rank"
        );
        let waiting_peer_after = pollster::block_on(tasks.get_by_id(&waiting_peer.id))
            .unwrap()
            .unwrap();
        assert_eq!(waiting_peer_after.sort_order, 1, "the WAITING peer shifts down");
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 1, "named sort_order is the day rank");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 2);
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: stored.id.clone(),
                local_date: target.to_string(),
                undated: false,
            }))
        );
    }

    #[test]
    fn move_with_date_into_waiting_without_sort_order_appends_the_day() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let day_peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&day_peer_row.id, target, 0);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_WAITING, None, target,
        )
        .unwrap();

        assert_eq!(response.task.sort_order, 0, "WAITING column default prepend");
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 1, "omitted day rank appends at max+1");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 0);
    }

    #[test]
    fn move_in_progress_to_planned_with_date_moves_the_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);
        let target = "2026-08-25";
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2026-08-23T10:00:00Z"),
        )]);
        let users = FakeUserRepo::default();

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            Some(&access()), &task.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 0, "pause prepends the Planned column");
        assert!(response.event.is_some(), "the pause leg closed the running event");
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target, "the date write follows the pause");
        assert_eq!(stored.sort_order, 0, "omitted day rank appends on an empty day");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_PAUSED);
    }

    #[test]
    fn move_in_progress_to_waiting_with_date_moves_the_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);
        let target = "2026-08-25";
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2026-08-23T10:00:00Z"),
        )]);
        let users = FakeUserRepo::default();

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            Some(&access()), &task.id, TASK_STATUS_WAITING, None, target,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        assert_eq!(response.task.sort_order, 0);
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_HANDED_OFF);
    }

    #[test]
    fn move_in_progress_with_invalid_date_or_rank_writes_nothing_and_calls_no_google() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let (_start_http, calendars, events, logs) =
            start_running(&lists, &categories, &tasks, &agenda, &task.id);
        drop(_start_http);
        let before_row = row_of(&agenda, &task.id);
        let http = FakeHttp::new(vec![]);
        let users = FakeUserRepo::default();

        for (status, date, sort_order, expected) in [
            (
                TASK_STATUS_PLANNED,
                "2026-8-25",
                None,
                "date must be YYYY-MM-DD",
            ),
            (
                TASK_STATUS_PLANNED,
                "2026-08-22",
                None,
                "cannot reschedule into the past",
            ),
            (
                TASK_STATUS_PLANNED,
                "2036-08-23",
                None,
                "cannot reschedule more than 10 years ahead",
            ),
            (
                TASK_STATUS_PLANNED,
                "2026-08-25",
                Some(-1),
                "sort_order must be a non-negative integer",
            ),
            (
                TASK_STATUS_WAITING,
                "not a date",
                None,
                "date must be YYYY-MM-DD",
            ),
        ] {
            let err = agenda_move_to_date(
                &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
                Some(&access()), &task.id, status, sort_order, date,
            )
            .unwrap_err();
            assert!(
                matches!(err, TasksError::Invalid(ref message) if message == expected),
                "{err:?} for {date:?} / {sort_order:?}"
            );
        }

        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_IN_PROGRESS,
            "no status write on a rejected date"
        );
        let after_row = row_of(&agenda, &task.id);
        assert_eq!(after_row.local_date, before_row.local_date);
        assert_eq!(after_row.sort_order, before_row.sort_order);
        assert_eq!(
            logs.inserted.lock().unwrap().len(),
            1,
            "only the start log exists — the running event was never closed"
        );
        assert!(http.posts.lock().unwrap().is_empty());
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_with_date_rejects_disallowed_target_statuses() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = row_of(&agenda, &task.id);
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        for status in [
            TASK_STATUS_OPEN,
            TASK_STATUS_IN_PROGRESS,
            TASK_STATUS_COMPLETED,
            TASK_STATUS_DISCARDED,
        ] {
            let err = agenda_move_to_date(
                &http, &calendars, &FakeEventRepo::new(), &lists, &categories, &tasks, &logs,
                &users, &agenda, None, &task.id, status, None, "2026-08-25",
            )
            .unwrap_err();
            assert!(
                matches!(err, TasksError::Invalid(ref message)
                    if message == "date is only allowed when moving to PLANNED or WAITING"),
                "{err:?} for {status}"
            );
        }

        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_OPEN
        );
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, row.local_date);
        assert_eq!(stored.sort_order, row.sort_order);
        assert!(logs.inserted.lock().unwrap().is_empty(), "no log on a rejected target");
        assert!(http.posts.lock().unwrap().is_empty());
        assert!(http.patches.lock().unwrap().is_empty());
    }

    #[test]
    fn move_same_status_with_date_moves_the_row_without_log_or_board_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let task_row = row_of(&agenda, &task.id);
        agenda.move_row(&task_row.id, AGENDA_TODAY, 2);
        let day_peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&day_peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        move_to(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda, None,
            &task.id, TASK_STATUS_PLANNED, Some(4),
        )
        .unwrap();
        let logs_before = logs.inserted.lock().unwrap().len();

        // Same status + new date: no log, no Board re-rank.
        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 4, "Board rank is untouched");
        let moved = row_of(&agenda, &task.id);
        assert_eq!(moved.local_date, target);
        assert_eq!(moved.sort_order, 2, "appended after the day peer");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);
        assert_eq!(
            logs.inserted.lock().unwrap().len(),
            logs_before,
            "same-status date move logs nothing"
        );

        // Same status + same date, rank omitted: byte-for-byte untouched.
        let snapshot = row_of(&agenda, &task.id);
        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        assert_eq!(response.task.sort_order, 4);
        let untouched = row_of(&agenda, &task.id);
        assert_eq!(untouched, snapshot, "same date with no rank writes nothing");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);

        // Same status + same date, rank named: day reorder, still no Board rank.
        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0), target,
        )
        .unwrap();
        assert_eq!(response.task.sort_order, 4, "day rank never reorders the Board");
        assert_eq!(row_of(&agenda, &task.id).sort_order, 0);
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 2);
        assert_eq!(logs.inserted.lock().unwrap().len(), logs_before);
    }

    #[test]
    fn move_with_date_retry_is_idempotent() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let appended = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let ranked = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let day_peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&day_peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let first = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &appended.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        let logs_after_first = logs.inserted.lock().unwrap().len();
        let row_after_first = row_of(&agenda, &appended.id);
        assert_eq!(row_after_first.sort_order, 2);
        let retry = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &appended.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        assert_eq!(retry.task.sort_order, first.task.sort_order);
        assert_eq!(row_of(&agenda, &appended.id), row_after_first, "retry is a no-op");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);
        assert_eq!(logs.inserted.lock().unwrap().len(), logs_after_first);

        let first = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &ranked.id, TASK_STATUS_PLANNED, Some(1), target,
        )
        .unwrap();
        let ranked_row = row_of(&agenda, &ranked.id);
        assert_eq!(ranked_row.local_date, target);
        assert_eq!(ranked_row.sort_order, 1);
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 2);
        let logs_before_retry = logs.inserted.lock().unwrap().len();
        let retry = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &ranked.id, TASK_STATUS_PLANNED, Some(1), target,
        )
        .unwrap();
        assert_eq!(retry.task.sort_order, first.task.sort_order);
        assert_eq!(row_of(&agenda, &ranked.id), ranked_row);
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 2);
        assert_eq!(logs.inserted.lock().unwrap().len(), logs_before_retry);
    }

    #[test]
    fn move_rowless_task_with_date_inserts_the_row_on_that_date() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let via_status = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let via_same_status = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|row| row.ref_id != via_status.id && row.ref_id != via_same_status.id);
        assert_eq!(agenda.rows("u-1").len(), 1, "only the day peer keeps a row");
        let day_peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&day_peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Cross-column rowless arrival ends on the requested date.
        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &via_status.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        let inserted = row_of(&agenda, &via_status.id);
        assert_eq!(inserted.local_date, target);
        assert_eq!(inserted.sort_order, 2, "appended after the day peer");
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: inserted.id.clone(),
                local_date: target.to_string(),
                undated: false,
            }))
        );
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);

        // Same-status rowless arrival inserts directly at the named day rank.
        pollster::block_on(tasks.set_status(&via_same_status.id, TASK_STATUS_PLANNED, NOW))
            .unwrap();
        let logs_before = logs.inserted.lock().unwrap().len();
        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &via_same_status.id, TASK_STATUS_PLANNED, Some(0), target,
        )
        .unwrap();
        let inserted = row_of(&agenda, &via_same_status.id);
        assert_eq!(inserted.local_date, target);
        assert_eq!(inserted.sort_order, 0, "named day rank");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 2, "the peer shifts up");
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: inserted.id.clone(),
                local_date: target.to_string(),
                undated: false,
            }))
        );
        assert_eq!(
            logs.inserted.lock().unwrap().len(),
            logs_before,
            "same-status date placement logs nothing"
        );
    }

    #[test]
    fn move_date_write_failure_returns_error_after_status_commit_and_retry_lands() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let original = row_of(&agenda, &task.id);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);
        let target = "2026-08-25";

        agenda.fail_date_writes(true);
        let err = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap_err();
        assert!(matches!(err, TasksError::Repo(_)), "{err:?}");
        assert_eq!(
            pollster::block_on(tasks.get_by_id(&task.id)).unwrap().unwrap().status,
            TASK_STATUS_PLANNED,
            "the status write committed before the date write failed"
        );
        assert_eq!(
            logs.inserted.lock().unwrap().last().unwrap().r#type,
            TASK_LOG_PLANNED
        );
        let still = row_of(&agenda, &task.id);
        assert_eq!(still.local_date, original.local_date, "the date write failed");
        assert_eq!(still.sort_order, original.sort_order);

        agenda.fail_date_writes(false);
        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(response.task.sort_order, 0, "Board rank from the first call");
        let landed = row_of(&agenda, &task.id);
        assert_eq!(landed.id, original.id, "the same row travelled");
        assert_eq!(landed.local_date, target);
        assert_eq!(
            logs.inserted.lock().unwrap().len(),
            1,
            "the retry logs nothing"
        );
    }

    #[test]
    fn move_undated_row_dated_today_by_dispatch_keeps_its_day_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_row = row_of(&agenda, &peer.id);
        agenda.move_row(&peer_row.id, AGENDA_TODAY, 0);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // OPEN → WAITING dates the undated row to today (append rank 1) inside
        // the dispatch; the same-date check then sees the row on the target
        // day and leaves its rank alone instead of appending it again to 2.
        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_WAITING, None, AGENDA_TODAY,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, AGENDA_TODAY);
        assert_eq!(stored.sort_order, 1, "the dispatch's append rank is kept");
        assert_eq!(row_of(&agenda, &peer.id).sort_order, 0);
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: stored.id.clone(),
                local_date: AGENDA_TODAY.to_string(),
                undated: false,
            }))
        );
    }

    // ──────────────────────────────────────────
    // move_task: terminal source and day-pile edge cases
    // ──────────────────────────────────────────

    #[test]
    fn terminal_reopen_to_planned_with_date_and_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 0);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0), target,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 0, "named day rank");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);
        assert_eq!(
            response.task.agenda,
            TaskAgenda::Loaded(Some(TaskAgendaView {
                item_id: stored.id.clone(),
                local_date: target.to_string(),
                undated: false,
            }))
        );
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_REOPENED);
    }

    #[test]
    fn terminal_reopen_to_planned_with_date_without_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();

        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 2, "omitted day rank appends at max+1");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);
    }

    #[test]
    fn terminal_reopen_to_planned_on_today_keeps_the_dispatch_rank_without_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_row = row_of(&agenda, &peer.id);
        agenda.move_row(&peer_row.id, AGENDA_TODAY, 0);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, None, AGENDA_TODAY,
        )
        .unwrap();

        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, AGENDA_TODAY);
        assert_eq!(
            stored.sort_order, 1,
            "the reopen dispatch dates the undated row today, appended at 1"
        );
        assert_eq!(row_of(&agenda, &peer.id).sort_order, 0);
        assert_eq!(
            logs.inserted.lock().unwrap().last().unwrap().r#type,
            TASK_LOG_REOPENED
        );
    }

    #[test]
    fn terminal_reopen_to_planned_on_today_with_rank_reorders_the_day() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_row = row_of(&agenda, &peer.id);
        agenda.move_row(&peer_row.id, AGENDA_TODAY, 0);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0), AGENDA_TODAY,
        )
        .unwrap();

        assert_eq!(row_of(&agenda, &task.id).sort_order, 0, "named day rank");
        assert_eq!(
            row_of(&agenda, &peer.id).sort_order,
            1,
            "the dispatch-dated row lands on top and the old peer shifts down"
        );
    }

    #[test]
    fn terminal_hand_off_to_waiting_with_date_and_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_DISCARDED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_WAITING, Some(1), target,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_WAITING);
        assert_eq!(response.task.sort_order, 0, "WAITING column default prepend");
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 1, "named day rank");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 2);
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.last().unwrap().r#type, TASK_LOG_HANDED_OFF);
    }

    #[test]
    fn terminal_hand_off_to_waiting_with_date_without_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_DISCARDED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_WAITING, None, target,
        )
        .unwrap();

        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 2, "omitted day rank appends at max+1");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);
    }

    #[test]
    fn terminal_hand_off_to_waiting_on_today_keeps_the_dispatch_rank_without_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_row = row_of(&agenda, &peer.id);
        agenda.move_row(&peer_row.id, AGENDA_TODAY, 0);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_DISCARDED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_WAITING, None, AGENDA_TODAY,
        )
        .unwrap();

        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, AGENDA_TODAY);
        assert_eq!(
            stored.sort_order, 1,
            "the hand-off dispatch dates the undated row today, appended at 1"
        );
        assert_eq!(row_of(&agenda, &peer.id).sort_order, 0);
        assert_eq!(
            logs.inserted.lock().unwrap().last().unwrap().r#type,
            TASK_LOG_HANDED_OFF
        );
    }

    #[test]
    fn terminal_hand_off_to_waiting_on_today_with_rank_reorders_the_day() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_row = row_of(&agenda, &peer.id);
        agenda.move_row(&peer_row.id, AGENDA_TODAY, 0);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_DISCARDED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_WAITING, Some(0), AGENDA_TODAY,
        )
        .unwrap();

        assert_eq!(row_of(&agenda, &task.id).sort_order, 0, "named day rank");
        assert_eq!(
            row_of(&agenda, &peer.id).sort_order,
            1,
            "the dispatch-dated row lands on top and the old peer shifts down"
        );
    }

    #[test]
    fn move_status_change_with_named_rank_on_row_already_on_date() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let task_row = row_of(&agenda, &task.id);
        agenda.move_row(&task_row.id, target, 2);
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0), target,
        )
        .unwrap();

        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(
            response.task.sort_order, 0,
            "the named rank is the day rank, not the Board rank"
        );
        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 0);
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 2);
        assert_eq!(
            logs.inserted.lock().unwrap().last().unwrap().r#type,
            TASK_LOG_PLANNED
        );
    }

    #[test]
    fn move_same_status_with_date_to_a_later_rank_reorders_the_day_pile() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_a = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer_b = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        for (task_id, rank) in [(&task.id, 0), (&peer_a.id, 1), (&peer_b.id, 2)] {
            let row = row_of(&agenda, task_id);
            agenda.move_row(&row.id, target, rank);
        }
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(2), target,
        )
        .unwrap();

        let mut pile: Vec<(String, i64)> = agenda
            .rows("u-1")
            .into_iter()
            .filter(|row| row.local_date == target)
            .map(|row| (row.ref_id, row.sort_order))
            .collect();
        pile.sort_by_key(|(_, rank)| *rank);
        assert_eq!(
            pile,
            vec![
                (peer_a.id.clone(), 1),
                (task.id.clone(), 2),
                (peer_b.id.clone(), 3),
            ],
            "moving 0 -> 2 lands after the row at 1 and pushes the row at 2 down"
        );
        let board_rank = pollster::block_on(tasks.get_by_id(&task.id))
            .unwrap()
            .unwrap()
            .sort_order;
        assert_eq!(board_rank, 0, "the Board rank is untouched");
        assert!(logs.inserted.lock().unwrap().is_empty(), "no log");
    }

    // ──────────────────────────────────────────
    // move_task: rowless date insert races
    // ──────────────────────────────────────────

    #[test]
    fn move_rowless_date_insert_race_on_another_date_keeps_the_requested_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let task_row = row_of(&agenda, &task.id);
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|row| row.id != task_row.id);
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        agenda.race_insert_with(racing_row(&task.id, AGENDA_TODAY, 4));
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0), target,
        )
        .unwrap();

        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.id, format!("race-{}", task.id));
        assert_eq!(stored.local_date, target, "relocated to the requested date");
        assert_eq!(stored.sort_order, 0, "the requested rank is applied");
        assert_eq!(
            row_of(&agenda, &day_peer.id).sort_order,
            2,
            "the target-day peer shifts once, not twice"
        );
    }

    #[test]
    fn move_rowless_date_insert_race_on_same_date_keeps_the_requested_rank() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let far_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        let task_row = row_of(&agenda, &task.id);
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|row| row.id != task_row.id);
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        let far_row = row_of(&agenda, &far_peer.id);
        agenda.move_row(&far_row.id, target, 4);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        agenda.race_insert_with(racing_row(&task.id, target, 3));
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &task.id, TASK_STATUS_PLANNED, Some(0), target,
        )
        .unwrap();

        let stored = row_of(&agenda, &task.id);
        assert_eq!(stored.id, format!("race-{}", task.id));
        assert_eq!(stored.local_date, target);
        assert_eq!(stored.sort_order, 0, "the requested rank is applied");
        assert_eq!(
            row_of(&agenda, &day_peer.id).sort_order,
            2,
            "the peer at 1 shifted once"
        );
        assert_eq!(
            row_of(&agenda, &far_peer.id).sort_order,
            5,
            "the peer above the requested rank shifted once"
        );
    }

    #[test]
    fn move_rowless_date_insert_race_without_rank_keeps_current_behavior() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let on_other_date = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let on_same_date = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let day_peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let target = "2026-08-25";
        for task_id in [&on_other_date.id, &on_same_date.id] {
            let row = row_of(&agenda, task_id);
            agenda
                .stored
                .lock()
                .unwrap()
                .retain(|stored| stored.id != row.id);
            pollster::block_on(tasks.set_status(task_id, TASK_STATUS_PLANNED, NOW)).unwrap();
        }
        let peer_row = row_of(&agenda, &day_peer.id);
        agenda.move_row(&peer_row.id, target, 1);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Racing row on another date: omitted rank still appends on the target day.
        agenda.race_insert_with(racing_row(&on_other_date.id, AGENDA_TODAY, 4));
        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &on_other_date.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        let moved = row_of(&agenda, &on_other_date.id);
        assert_eq!(moved.local_date, target);
        assert_eq!(moved.sort_order, 2, "appended after the day peer");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);

        // Racing row already on the target day: omitted rank leaves its rank alone.
        agenda.race_insert_with(racing_row(&on_same_date.id, target, 5));
        agenda_move_to_date(
            &http, &calendars, &events, &lists, &categories, &tasks, &logs, &users, &agenda,
            None, &on_same_date.id, TASK_STATUS_PLANNED, None, target,
        )
        .unwrap();
        let untouched = row_of(&agenda, &on_same_date.id);
        assert_eq!(untouched.local_date, target);
        assert_eq!(untouched.sort_order, 5, "the existing day rank is kept");
        assert_eq!(row_of(&agenda, &day_peer.id).sort_order, 1);
    }

    // ──────────────────────────────────────────
    // Agenda placement (ADR 0007): one row per task, by status
    // ──────────────────────────────────────────

    /// Creates a `Work` task at the agenda tests' fixed clock
    /// ([`AGENDA_NOW_UNIX`] — UTC today `2026-08-23`), so their civil-date
    /// assertions never depend on the timer tests' 2023 clock. The create
    /// itself appends the task's first agenda row on the backlog date
    /// (`2076-08-23`), because create always stores `OPEN`.
    fn agenda_task(
        lists: &FakeTaskListRepo,
        categories: &FakeTaskCategoryRepo,
        tasks: &FakeTaskRepo,
        agenda: &FakeAgendaItemRepo,
        calendars: &FakeCalendarRepo,
    ) -> TaskView {
        pollster::block_on(create_task(
            lists, categories, tasks, "u-1", &input("Work"), agenda, calendars, AGENDA_NOW_UNIX,
        ))
        .unwrap()
        .task
    }

    #[test]
    fn create_places_one_agenda_row_on_the_backlog_date_appended() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let first = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let second = pollster::block_on(create_task(
            &lists, &categories, &tasks, "u-1", &input("Fitness"), &agenda, &calendars,
            AGENDA_NOW_UNIX,
        ))
        .unwrap()
        .task;

        // The literal is the helper's answer for this clock — never a
        // hand-rolled day count.
        assert_eq!(AGENDA_BACKLOG, backlog_local_date(AGENDA_TODAY).unwrap());

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one row per task, never a date-scoped duplicate");
        let row_of = |id: &str| rows.iter().find(|row| row.ref_id == id).unwrap().clone();
        assert_eq!(row_of(&first.id).kind, AGENDA_KIND_TASK);
        assert_eq!(row_of(&first.id).local_date, "2076-08-23");
        assert_eq!(row_of(&first.id).sort_order, 0, "first create lands at rank 0");
        assert_eq!(row_of(&second.id).local_date, "2076-08-23");
        assert_eq!(row_of(&second.id).sort_order, 1, "second create appends at max+1");
    }

    #[test]
    fn complete_preserves_a_dated_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_PAST, 4);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_COMPLETED);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "one row per task — never a duplicate");
        assert_eq!(rows[0].id, row.id, "the same row");
        assert_eq!(
            rows[0].local_date, AGENDA_PAST,
            "complete preserves a dated row's scheduling intent"
        );
        assert_eq!(rows[0].sort_order, 4, "and never reshuffles it");

        // Idempotent second complete on an undated history row: the no-op
        // returns before any placement, so the row stays on the sentinel. If
        // the guard regressed, this would be moved onto today.
        agenda.move_row(&row.id, AGENDA_BACKLOG, 0);
        pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX + 2 * 86_400, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "no extra row");
        assert_eq!(
            rows[0].local_date, AGENDA_BACKLOG,
            "the no-op leaves an undated history row undated"
        );
        assert_eq!(rows[0].sort_order, 0, "and never reshuffles");
    }

    #[test]
    fn complete_and_discard_date_an_undated_row_on_today() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let discarded = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        // The peer already sits on today's pile at rank 0, so the appends are
        // visible and the peer's rank can be proven untouched.
        let peer_row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == peer.id)
            .unwrap();
        agenda.move_row(&peer_row.id, AGENDA_TODAY, 0);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        pollster::block_on(discard_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &discarded.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 3, "one row per task — the same rows travelled");
        let completed_row = rows.iter().find(|row| row.ref_id == task.id).unwrap();
        assert_eq!(
            completed_row.local_date, AGENDA_TODAY,
            "an undated row is dated today by complete"
        );
        assert_eq!(completed_row.sort_order, 1, "appended after today's peer");
        let discarded_row = rows.iter().find(|row| row.ref_id == discarded.id).unwrap();
        assert_eq!(
            discarded_row.local_date, AGENDA_TODAY,
            "an undated row is dated today by discard"
        );
        assert_eq!(discarded_row.sort_order, 2, "appended after the completed row");
        let peer_row = rows.iter().find(|row| row.ref_id == peer.id).unwrap();
        assert_eq!(peer_row.local_date, AGENDA_TODAY);
        assert_eq!(peer_row.sort_order, 0, "the peer keeps its rank");
    }

    #[test]
    fn rowless_living_tasks_complete_and_discard_insert_today() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let completed = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let discarded = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        agenda.stored.lock().unwrap().retain(|stored| {
            stored.ref_id != completed.id && stored.ref_id != discarded.id
        });
        assert!(agenda.rows("u-1").is_empty(), "rowless fixture");

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        pollster::block_on(complete_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &completed.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        pollster::block_on(discard_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &discarded.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one inserted row per living task");
        let completed_row = rows.iter().find(|row| row.ref_id == completed.id).unwrap();
        assert_eq!(
            completed_row.local_date, AGENDA_TODAY,
            "a rowless living task completed inserts today"
        );
        assert_eq!(completed_row.sort_order, 0);
        let discarded_row = rows.iter().find(|row| row.ref_id == discarded.id).unwrap();
        assert_eq!(
            discarded_row.local_date, AGENDA_TODAY,
            "a rowless living task discarded inserts today"
        );
        assert_eq!(discarded_row.sort_order, 1);
    }

    #[test]
    fn discard_preserves_a_dated_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_PAST, 3);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(discard_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_DISCARDED);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "one row, never duplicated");
        assert_eq!(rows[0].id, row.id, "the same row");
        assert_eq!(
            rows[0].local_date, AGENDA_PAST,
            "discard preserves a dated row's scheduling intent"
        );
        assert_eq!(rows[0].sort_order, 3, "and never reshuffles it");
    }

    #[test]
    fn reopen_preserves_dated_history_rows() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let open_task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let planned_task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let rows = agenda.rows("u-1");
        let open_row = rows.iter().find(|row| row.ref_id == open_task.id).unwrap().clone();
        let planned_row = rows
            .iter()
            .find(|row| row.ref_id == planned_task.id)
            .unwrap()
            .clone();
        // Both history rows sit on real days before the reopen.
        agenda.move_row(&open_row.id, AGENDA_PAST, 3);
        agenda.move_row(&planned_row.id, AGENDA_FUTURE, 5);
        pollster::block_on(tasks.set_status(&open_task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_status(&planned_task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        // COMPLETED → OPEN.
        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &open_task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_OPEN.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN);

        // COMPLETED → PLANNED.
        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &planned_task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "no second row per task");
        let reopened = rows.iter().find(|row| row.ref_id == open_task.id).unwrap();
        assert_eq!(reopened.id, open_row.id, "the same history row");
        assert_eq!(
            reopened.local_date, AGENDA_PAST,
            "reopen → OPEN preserves the dated history row"
        );
        assert_eq!(reopened.sort_order, 3, "and never reshuffles it");
        let reopened_planned = rows.iter().find(|row| row.ref_id == planned_task.id).unwrap();
        assert_eq!(reopened_planned.id, planned_row.id);
        assert_eq!(
            reopened_planned.local_date, AGENDA_FUTURE,
            "reopen → PLANNED preserves the dated history row"
        );
        assert_eq!(reopened_planned.sort_order, 5, "and never reshuffles it");
    }

    #[test]
    fn reopen_dates_an_undated_planned_row_and_inserts_the_open_sentinel() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let planned_task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let open_task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        // The planned task's row stays on the backlog sentinel (undated): the
        // reopen → PLANNED dates it today. The open task loses its row: the
        // reopen → OPEN inserts the backlog sentinel.
        let open_row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == open_task.id)
            .unwrap();
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|stored| stored.id != open_row.id);
        pollster::block_on(tasks.set_status(&planned_task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_status(&open_task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &planned_task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &open_task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_OPEN.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one row per task after both reopens");
        let planned_row = rows.iter().find(|row| row.ref_id == planned_task.id).unwrap();
        assert_eq!(
            planned_row.local_date, AGENDA_TODAY,
            "reopen → PLANNED dates an undated row today"
        );
        let inserted = rows.iter().find(|row| row.ref_id == open_task.id).unwrap();
        assert_eq!(
            inserted.local_date, AGENDA_BACKLOG,
            "reopen → OPEN inserts the backlog sentinel for a rowless task"
        );
    }

    #[test]
    fn reopen_rowless_planned_dates_today_and_undated_open_stays_undated() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let rowless = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let undated = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        // `rowless` loses its row; `undated` keeps create's sentinel row.
        let rowless_row = agenda
            .rows("u-1")
            .into_iter()
            .find(|row| row.ref_id == rowless.id)
            .unwrap();
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|stored| stored.id != rowless_row.id);
        pollster::block_on(tasks.set_status(&rowless.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_status(&undated.id, TASK_STATUS_COMPLETED, NOW)).unwrap();

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &rowless.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &undated.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_OPEN.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one row per task after both reopens");
        let rowless_row = rows.iter().find(|row| row.ref_id == rowless.id).unwrap();
        assert_eq!(
            rowless_row.local_date, AGENDA_TODAY,
            "reopen → PLANNED dates a rowless task today"
        );
        assert_eq!(rowless_row.sort_order, 0);
        let undated_row = rows.iter().find(|row| row.ref_id == undated.id).unwrap();
        assert_eq!(
            undated_row.local_date, AGENDA_BACKLOG,
            "reopen → OPEN leaves an undated row undated"
        );
        assert_eq!(undated_row.sort_order, 1, "and never reshuffles it");
    }

    #[test]
    fn terminal_to_terminal_move_never_pulls_the_history_row_onto_today() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        // The task was completed days ago: its single row sits in the past,
        // where the history renders.
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_PAST, 3);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_COMPLETED, NOW)).unwrap();

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_DISCARDED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_DISCARDED);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "one row, never duplicated");
        assert_eq!(rows[0].id, row.id);
        assert_eq!(
            rows[0].local_date, AGENDA_PAST,
            "terminal → terminal is a real status change but never drags history onto today"
        );
        assert_eq!(rows[0].sort_order, 3, "and never reshuffles it");
    }

    #[test]
    fn terminal_to_terminal_never_inserts_or_moves_a_history_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let rowless = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let undated = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        // Complete both from a living status, then leave one task rowless and
        // park the other's row on the backlog sentinel (undated).
        for id in [&rowless.id, &undated.id] {
            pollster::block_on(complete_task(
                &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
                &access(), "u-1", id, AGENDA_NOW_UNIX, &agenda,
                noop_notify(),
            ))
            .unwrap();
        }
        let rows = agenda.rows("u-1");
        let rowless_row = rows.iter().find(|row| row.ref_id == rowless.id).unwrap();
        let undated_row = rows.iter().find(|row| row.ref_id == undated.id).unwrap();
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|stored| stored.id != rowless_row.id);
        agenda.move_row(&undated_row.id, AGENDA_BACKLOG, 0);

        for id in [&rowless.id, &undated.id] {
            let response = pollster::block_on(move_task(
                None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
                None, "u-1", id, AGENDA_NOW_UNIX,
                &MoveTaskInput {
                    status: TASK_STATUS_DISCARDED.to_string(),
                    sort_order: Some(0),
                    date: None,
                },
                &agenda,
                noop_notify(),
            ))
            .unwrap();
            assert_eq!(response.task.status, TASK_STATUS_DISCARDED);
        }

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "the rowless task stays rowless — no insert");
        assert!(
            rows.iter().all(|row| row.ref_id != rowless.id),
            "terminal → terminal never inserts a history row"
        );
        let undated_row = rows.iter().find(|row| row.ref_id == undated.id).unwrap();
        assert_eq!(
            undated_row.local_date, AGENDA_BACKLOG,
            "terminal → terminal never dates an undated history row"
        );
        assert_eq!(undated_row.sort_order, 0, "and never reshuffles it");
    }

    #[test]
    fn start_preserves_a_dated_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_PAST, 2);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_IN_PROGRESS);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id, "the same row");
        assert_eq!(
            rows[0].local_date, AGENDA_PAST,
            "start preserves a dated row's scheduling intent"
        );
        assert_eq!(rows[0].sort_order, 2, "and never reshuffles it");
    }

    #[test]
    fn start_preserves_a_dated_future_planned_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_FUTURE, 7);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id);
        assert_eq!(
            rows[0].local_date, AGENDA_FUTURE,
            "starting a PLANNED task keeps its dated day"
        );
        assert_eq!(rows[0].sort_order, 7);
    }

    #[test]
    fn start_preserves_a_dated_waiting_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_WAITING, NOW)).unwrap();
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_PAST, 4);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id);
        assert_eq!(
            rows[0].local_date, AGENDA_PAST,
            "starting a WAITING task keeps its dated day"
        );
        assert_eq!(rows[0].sort_order, 4);
    }

    #[test]
    fn start_dates_an_undated_row_on_today() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        // Create left the only row on the backlog sentinel: undated work.
        let row = agenda.rows("u-1").pop().unwrap();
        assert_eq!(row.local_date, AGENDA_BACKLOG, "rowless-by-date fixture");
        assert_eq!(row.sort_order, 0);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);

        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id, "the same row, dated — never a second");
        assert_eq!(
            rows[0].local_date, AGENDA_TODAY,
            "start dates an undated row on today"
        );
        assert_eq!(rows[0].sort_order, 0, "today's pile was empty → rank 0");
    }

    #[test]
    fn start_on_a_completed_task_keeps_a_dated_row_and_dates_an_undated_one() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let dated = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let undated = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&dated.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        pollster::block_on(tasks.set_status(&undated.id, TASK_STATUS_COMPLETED, NOW)).unwrap();
        let rows = agenda.rows("u-1");
        let dated_row = rows.iter().find(|row| row.ref_id == dated.id).unwrap();
        let undated_row = rows.iter().find(|row| row.ref_id == undated.id).unwrap();
        agenda.move_row(&dated_row.id, AGENDA_PAST, 4);
        // `undated` keeps create's backlog-sentinel row (rank 1).

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();

        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&dated.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &dated.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&undated.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &undated.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one row per task");
        let dated_row = rows.iter().find(|row| row.ref_id == dated.id).unwrap();
        assert_eq!(
            dated_row.local_date, AGENDA_PAST,
            "starting a COMPLETED task keeps its dated history row"
        );
        assert_eq!(dated_row.sort_order, 4);
        let undated_row = rows.iter().find(|row| row.ref_id == undated.id).unwrap();
        assert_eq!(
            undated_row.local_date, AGENDA_TODAY,
            "starting a COMPLETED task dates its undated row today"
        );
        assert_eq!(undated_row.sort_order, 0);
    }

    #[test]
    fn start_while_already_in_progress_never_places_the_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();

        // The real start put the row on today. Relocate it, then start again:
        // the already-IN_PROGRESS 200 no-op must leave the row where it is.
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_FUTURE, 3);
        let http = FakeHttp::new(vec![]);
        let response = pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert!(response.event.is_none(), "no second event");
        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].local_date, AGENDA_FUTURE, "the no-op never places");
        assert_eq!(rows[0].sort_order, 3);
    }

    #[test]
    fn plan_and_unplan_preserve_a_dated_row_then_reorder_and_title_edits_leave_it_alone() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        agenda.move_row(&row.id, AGENDA_PAST, 2);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        // OPEN → PLANNED (plan) is a status-only move: it never moves the
        // dated row, so the past day and its rank survive.
        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(
            agenda.rows("u-1")[0].local_date, AGENDA_PAST,
            "plan preserves the dated row"
        );
        assert_eq!(agenda.rows("u-1")[0].sort_order, 2, "no rank churn");

        // Same-status reorder (a PLANNED → PLANNED drop): never places.
        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(1),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.sort_order, 1);
        assert_eq!(agenda.rows("u-1")[0].local_date, AGENDA_PAST);
        assert_eq!(agenda.rows("u-1")[0].sort_order, 2, "the agenda order is untouched");

        // A title edit (PATCH) never places either.
        pollster::block_on(update_task(
            &categories,
            &tasks,
            "u-1",
            &task.id,
            &UpdateTask {
                title: Some("Fitness".to_string()),
                ..UpdateTask::default()
            },
        ))
        .unwrap();
        assert_eq!(agenda.rows("u-1").len(), 1);
        assert_eq!(agenda.rows("u-1")[0].local_date, AGENDA_PAST);
        assert_eq!(agenda.rows("u-1")[0].sort_order, 2);

        // PLANNED → OPEN (unplan) is the transition back: the dated row still
        // keeps its day and rank.
        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_OPEN.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert_eq!(
            agenda.rows("u-1")[0].local_date, AGENDA_PAST,
            "unplan preserves the dated row"
        );
        assert_eq!(agenda.rows("u-1")[0].sort_order, 2, "still no rank churn");
    }

    #[test]
    fn plan_leaves_an_undated_row_undated() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        assert_eq!(row.local_date, AGENDA_BACKLOG, "create's warehouse default");
        assert_eq!(row.sort_order, 0);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id);
        assert_eq!(
            rows[0].local_date, AGENDA_BACKLOG,
            "a PLANNED target leaves an undated row undated"
        );
        assert_eq!(rows[0].sort_order, 0);
    }

    #[test]
    fn plan_leaves_a_row_already_at_the_horizon_alone() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        // Exactly ON the horizon is already warehouse territory, and it is
        // deliberately NOT the sentinel: a mistaken `place_task_on_backlog`
        // would retarget it to 2076-08-23.
        agenda.move_row(&row.id, "2036-08-23", 4);
        {
            let mut stored = agenda.stored.lock().unwrap();
            let stored_row = stored.iter_mut().find(|stored| stored.id == row.id).unwrap();
            stored_row.updated_at = "2026-08-22T11:22:33Z".to_string();
        }

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        let inserted = logs.inserted.lock().unwrap();
        assert_eq!(inserted.len(), 1, "the plan is still logged");
        assert_eq!(inserted[0].r#type, TASK_LOG_PLANNED);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id, "the same row, never re-placed");
        assert_eq!(rows[0].local_date, "2036-08-23", "not retargeted to the sentinel");
        assert_eq!(rows[0].sort_order, 4, "no rank churn");
        assert_eq!(rows[0].updated_at, "2026-08-22T11:22:33Z", "no write at all");
    }

    #[test]
    fn plan_leaves_a_row_on_an_old_sentinel_alone() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        // Yesterday's +50y sentinel is still warehouse territory: a mistaken
        // retarget would move it to today's exact 2076-08-23 and churn its
        // rank.
        agenda.move_row(&row.id, "2076-08-22", 4);
        {
            let mut stored = agenda.stored.lock().unwrap();
            let stored_row = stored.iter_mut().find(|stored| stored.id == row.id).unwrap();
            stored_row.updated_at = "2026-08-22T11:22:33Z".to_string();
        }

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        let response = pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        assert_eq!(logs.inserted.lock().unwrap().len(), 1, "the plan is logged");

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id, "the same row, never re-placed");
        assert_eq!(rows[0].local_date, "2076-08-22", "not retargeted");
        assert_eq!(rows[0].sort_order, 4, "no rank churn");
        assert_eq!(rows[0].updated_at, "2026-08-22T11:22:33Z", "no write at all");
    }

    #[test]
    fn plan_from_a_missing_row_places_one_on_the_backlog_date() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let row = agenda.rows("u-1").pop().unwrap();
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|stored| stored.id != row.id);
        assert!(agenda.rows("u-1").is_empty(), "rowless fixture");

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_PLANNED.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "the best-effort placement still ran");
        assert_eq!(rows[0].ref_id, task.id);
        assert_eq!(rows[0].local_date, AGENDA_BACKLOG, "the sentinel, never today");
        assert_eq!(rows[0].sort_order, 0, "appended on the empty backlog pile");
    }

    #[test]
    fn unplan_from_a_missing_row_inserts_the_backlog_sentinel() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        let row = agenda.rows("u-1").pop().unwrap();
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|stored| stored.id != row.id);
        assert!(agenda.rows("u-1").is_empty(), "rowless fixture");

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();

        pollster::block_on(move_task(
            None, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            None, "u-1", &task.id, AGENDA_NOW_UNIX,
            &MoveTaskInput {
                status: TASK_STATUS_OPEN.to_string(),
                sort_order: Some(0),
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "one row per living task");
        assert_eq!(rows[0].ref_id, task.id);
        assert_eq!(
            rows[0].local_date, AGENDA_BACKLOG,
            "rowless PLANNED → OPEN inserts the backlog sentinel"
        );
        assert_eq!(rows[0].sort_order, 0);
    }

    #[test]
    fn stop_preserves_the_dated_row_it_started_on() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let row = agenda.rows("u-1").pop().unwrap();
        assert_eq!(row.local_date, AGENDA_TODAY, "the start dated the sentinel");

        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2026-08-23T10:05:00Z"),
        )]);
        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX + 300, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN, "stop still lands OPEN");

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "the same row — no second row");
        assert_eq!(rows[0].id, row.id);
        assert_eq!(
            rows[0].local_date, AGENDA_TODAY,
            "stop preserves today's dated row; it no longer shelves to the backlog"
        );
        assert_eq!(rows[0].sort_order, 0, "and never reshuffles it");
    }

    #[test]
    fn stop_while_already_open_never_inserts_an_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        // The already-OPEN stop is not a status transition: with no row at
        // all, it must not insert one (only a real transition supplies the
        // status default).
        let row = agenda.rows("u-1").pop().unwrap();
        agenda
            .stored
            .lock()
            .unwrap()
            .retain(|stored| stored.id != row.id);
        assert!(agenda.rows("u-1").is_empty(), "rowless fixture");

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        let response = pollster::block_on(stop_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN);
        assert!(response.event.is_none(), "no running event to close");
        let inserted = logs.inserted.lock().unwrap().clone();
        assert_eq!(inserted.len(), 1, "the idempotent stop still logs");
        assert_eq!(inserted[0].r#type, TASK_LOG_STOPPED);

        assert!(
            agenda.rows("u-1").is_empty(),
            "an already-OPEN stop never inserts a status-default row"
        );
    }

    #[test]
    fn board_move_from_in_progress_to_open_preserves_todays_dated_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let row = agenda.rows("u-1").pop().unwrap();
        assert_eq!(row.local_date, AGENDA_TODAY);

        // Board drag In Progress → Open goes through `stop_or_pause` with
        // `place: false` (the board rank is `/move`'s job) — the status-only
        // move preserves the dated agenda row.
        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2026-08-23T10:05:00Z"),
        )]);
        let response = pollster::block_on(move_task(
            Some(&http), &calendars, &events, &ops(), &lists, &categories, &tasks, &logs, &users,
            Some(&access()), "u-1", &task.id, AGENDA_NOW_UNIX + 300,
            &MoveTaskInput {
                status: TASK_STATUS_OPEN.to_string(),
                sort_order: None,
                date: None,
            },
            &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_OPEN);

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1, "one row, never a second insert");
        assert_eq!(rows[0].id, row.id, "the same row stayed");
        assert_eq!(
            rows[0].local_date, AGENDA_TODAY,
            "a stop via the board never shelves a dated row"
        );
        assert_eq!(rows[0].sort_order, 0, "and never reshuffles it");
    }

    #[test]
    fn raw_stop_from_planned_or_waiting_preserves_the_date() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let planned = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let waiting = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&planned.id, TASK_STATUS_PLANNED, NOW)).unwrap();
        pollster::block_on(tasks.set_status(&waiting.id, TASK_STATUS_WAITING, NOW)).unwrap();
        // Both rows sit on real days; `/stop` has no running event to close,
        // so it is a pure status-only transition.
        let rows = agenda.rows("u-1");
        let planned_row = rows.iter().find(|row| row.ref_id == planned.id).unwrap();
        let waiting_row = rows.iter().find(|row| row.ref_id == waiting.id).unwrap();
        agenda.move_row(&planned_row.id, AGENDA_FUTURE, 3);
        agenda.move_row(&waiting_row.id, AGENDA_PAST, 5);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![]);

        for id in [&planned.id, &waiting.id] {
            let response = pollster::block_on(stop_task(
                &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
                &access(), "u-1", id, AGENDA_NOW_UNIX, &agenda,
                noop_notify(),
            ))
            .unwrap();
            assert_eq!(response.task.status, TASK_STATUS_OPEN);
            assert!(response.event.is_none(), "no running event to close");
        }

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one row per task");
        let planned_row = rows.iter().find(|row| row.ref_id == planned.id).unwrap();
        assert_eq!(
            planned_row.local_date, AGENDA_FUTURE,
            "raw /stop from PLANNED preserves the date"
        );
        assert_eq!(planned_row.sort_order, 3);
        let waiting_row = rows.iter().find(|row| row.ref_id == waiting.id).unwrap();
        assert_eq!(
            waiting_row.local_date, AGENDA_PAST,
            "raw /stop from WAITING preserves the date"
        );
        assert_eq!(waiting_row.sort_order, 5);
    }

    #[test]
    fn raw_pause_from_open_and_waiting_preserves_a_dated_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let open = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let waiting = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&waiting.id, TASK_STATUS_WAITING, NOW)).unwrap();
        let rows = agenda.rows("u-1");
        let open_row = rows.iter().find(|row| row.ref_id == open.id).unwrap();
        let waiting_row = rows.iter().find(|row| row.ref_id == waiting.id).unwrap();
        agenda.move_row(&open_row.id, AGENDA_FUTURE, 3);
        agenda.move_row(&waiting_row.id, AGENDA_PAST, 5);

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        // No started log → no Google PATCH; both pauses are status-only.
        let http = FakeHttp::new(vec![]);

        for id in [&open.id, &waiting.id] {
            let response = pollster::block_on(pause_task(
                &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
                &access(), "u-1", id, AGENDA_NOW_UNIX, &agenda,
                noop_notify(),
            ))
            .unwrap();
            assert_eq!(response.task.status, TASK_STATUS_PLANNED);
            assert!(response.event.is_none(), "no running event to close");
        }

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one row per task");
        let open_row = rows.iter().find(|row| row.ref_id == open.id).unwrap();
        assert_eq!(
            open_row.local_date, AGENDA_FUTURE,
            "raw /pause from OPEN preserves the date"
        );
        assert_eq!(open_row.sort_order, 3);
        let waiting_row = rows.iter().find(|row| row.ref_id == waiting.id).unwrap();
        assert_eq!(
            waiting_row.local_date, AGENDA_PAST,
            "raw /pause from WAITING preserves the date"
        );
        assert_eq!(waiting_row.sort_order, 5);
    }

    #[test]
    fn pause_never_places_the_agenda_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let http = FakeHttp::new(vec![(
            "/events",
            200,
            &created_event_json(&task.id, NOW_SNAPPED, NOW_END),
        )]);
        pollster::block_on(start_task(
            &http, &calendars, &events, &ops(), &lists, &categories, &tasks, &logs,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        let row = agenda.rows("u-1").pop().unwrap();
        // Pause must not be *required* to move the row: park it elsewhere
        // directly and prove the verb leaves it there.
        agenda.move_row(&row.id, AGENDA_PAST, 6);

        let http = FakeHttp::new(vec![(
            "/events/g-1",
            200,
            &patched_event_json(&task.id, NOW_SNAPPED, "2026-08-23T10:05:00Z"),
        )]);
        let response = pollster::block_on(pause_task(
            &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
            &access(), "u-1", &task.id, AGENDA_NOW_UNIX + 300, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert_eq!(response.task.status, TASK_STATUS_PLANNED, "pause still lands PLANNED");

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].local_date, AGENDA_PAST, "pause never places");
        assert_eq!(rows[0].sort_order, 6);
    }

    #[test]
    fn raw_pause_from_a_rowless_open_or_waiting_task_inserts_the_backlog_sentinel() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let open = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let waiting = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&waiting.id, TASK_STATUS_WAITING, NOW)).unwrap();
        // Simulate the one-row invariant's gap: both tasks are rowless.
        agenda.stored.lock().unwrap().retain(|stored| {
            stored.ref_id != open.id && stored.ref_id != waiting.id
        });
        assert!(agenda.rows("u-1").is_empty(), "rowless fixture");

        let calendars = FakeCalendarRepo::with(vec![calendar("primary@example.com", true)]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        // No started log → no Google PATCH; the pauses are status-only.
        let http = FakeHttp::new(vec![]);

        for id in [&open.id, &waiting.id] {
            let response = pollster::block_on(pause_task(
                &http, &calendars, &events, &ops(), &categories, &tasks, &logs, &users,
                &access(), "u-1", id, AGENDA_NOW_UNIX, &agenda,
                noop_notify(),
            ))
            .unwrap();
            assert_eq!(response.task.status, TASK_STATUS_PLANNED);
        }

        let rows = agenda.rows("u-1");
        assert_eq!(rows.len(), 2, "one row per living task");
        let open_row = rows.iter().find(|row| row.ref_id == open.id).unwrap();
        assert_eq!(
            open_row.local_date, AGENDA_BACKLOG,
            "PLANNED's default for a rowless OPEN task is the backlog sentinel"
        );
        assert_eq!(open_row.sort_order, 0);
        let waiting_row = rows.iter().find(|row| row.ref_id == waiting.id).unwrap();
        assert_eq!(
            waiting_row.local_date, AGENDA_BACKLOG,
            "PLANNED's default for a rowless WAITING task is the backlog sentinel"
        );
        assert_eq!(waiting_row.sort_order, 1);
    }

    #[test]
    fn delete_removes_the_agenda_row_and_tolerates_a_missing_row() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        assert!(
            pollster::block_on(agenda.get_by_ref("u-1", AGENDA_KIND_TASK, &task.id))
                .unwrap()
                .is_some()
        );

        let calendars = FakeCalendarRepo::with(vec![]);
        let events = FakeEventRepo::new();
        let logs = FakeTaskLogRepo::default();
        let users = FakeUserRepo::default();
        let response = pollster::block_on(delete_task(
            None, &calendars, &events, &ops(), &FakeTaskCategoryRepo::new(), &logs, &users, None,
            &tasks, "u-1", &task.id, "2026-08-23T10:00:00Z", AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert!(response.success);
        assert!(
            pollster::block_on(agenda.get_by_ref("u-1", AGENDA_KIND_TASK, &task.id))
                .unwrap()
                .is_none(),
            "the soft delete takes the membership row with it"
        );

        // A task with no agenda row still deletes cleanly: dropping nothing is
        // not an error.
        let second = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(agenda.delete_by_ref("u-1", AGENDA_KIND_TASK, &second.id)).unwrap();
        let response = pollster::block_on(delete_task(
            None, &calendars, &events, &ops(), &FakeTaskCategoryRepo::new(), &logs, &users, None,
            &tasks, "u-1", &second.id, "2026-08-23T10:00:00Z", AGENDA_NOW_UNIX, &agenda,
            noop_notify(),
        ))
        .unwrap();
        assert!(response.success);
        assert!(agenda.rows("u-1").is_empty());
    }

    // ──────────────────────────────────────────
    // The reschedule / backlog-drop task halves (ADR 0007)
    // ──────────────────────────────────────────

    #[test]
    fn plan_task_for_reschedule_plans_open_and_appends_the_planned_column() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        // The mover's own leftover Backlog rank must not inflate its own
        // append target: the `planned` transition runs first, then the
        // mover-excluded Planned pile decides the landing.
        pollster::block_on(tasks.set_sort_order(&task.id, 9)).unwrap();
        let logs = FakeTaskLogRepo::default();

        pollster::block_on(plan_task_for_reschedule(
            &tasks,
            &logs,
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap();

        let stored = pollster::block_on(tasks.get_by_id(&task.id))
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TASK_STATUS_PLANNED, "OPEN → PLANNED");
        assert_eq!(stored.sort_order, 0, "an empty Planned pile appends at 0");
        let inserted = logs.inserted.lock().unwrap();
        assert_eq!(inserted.len(), 1, "exactly one log");
        assert_eq!(inserted[0].r#type, TASK_LOG_PLANNED);
        assert_eq!(inserted[0].task_id, task.id);
        assert_eq!(inserted[0].user_id, "u-1");
    }

    #[test]
    fn plan_task_for_reschedule_appends_after_the_mover_excluded_planned_pile() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let mover = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&peer.id, TASK_STATUS_PLANNED, AGENDA_TODAY)).unwrap();
        pollster::block_on(tasks.set_sort_order(&peer.id, 4)).unwrap();
        pollster::block_on(tasks.set_sort_order(&mover.id, 9)).unwrap();
        let logs = FakeTaskLogRepo::default();

        pollster::block_on(plan_task_for_reschedule(
            &tasks,
            &logs,
            "u-1",
            &mover.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap();

        let stored = pollster::block_on(tasks.get_by_id(&mover.id))
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TASK_STATUS_PLANNED);
        assert_eq!(
            stored.sort_order, 5,
            "max + 1 over the mover-excluded Planned pile, not the mover's own 9"
        );
        // The append rank is always above the pile's max, so no peer can sit
        // at/after it: the shift is a no-op here and the peer keeps rank 4.
        let peer = pollster::block_on(tasks.get_by_id(&peer.id))
            .unwrap()
            .unwrap();
        assert_eq!(peer.sort_order, 4, "the peer keeps its rank");
        assert_eq!(logs.inserted.lock().unwrap().len(), 1);
    }

    #[test]
    fn plan_task_for_reschedule_leaves_an_already_planned_task_alone() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_PLANNED, AGENDA_TODAY)).unwrap();
        pollster::block_on(tasks.set_sort_order(&task.id, 4)).unwrap();
        let logs = FakeTaskLogRepo::default();

        pollster::block_on(plan_task_for_reschedule(
            &tasks,
            &logs,
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap();

        let stored = pollster::block_on(tasks.get_by_id(&task.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.status, TASK_STATUS_PLANNED,
            "already planned: stays planned"
        );
        assert_eq!(stored.sort_order, 4, "no board re-rank");
        assert!(logs.inserted.lock().unwrap().is_empty(), "no log");
    }

    #[test]
    fn plan_task_for_reschedule_leaves_a_waiting_task_alone() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_WAITING, AGENDA_TODAY)).unwrap();
        pollster::block_on(tasks.set_sort_order(&task.id, 4)).unwrap();
        let logs = FakeTaskLogRepo::default();

        pollster::block_on(plan_task_for_reschedule(
            &tasks,
            &logs,
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap();

        let stored = pollster::block_on(tasks.get_by_id(&task.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.status, TASK_STATUS_WAITING,
            "ADR 0011: a waiting-task reschedule moves the row, not the status"
        );
        assert_eq!(stored.sort_order, 4, "no board re-rank");
        assert!(logs.inserted.lock().unwrap().is_empty(), "no log");
    }

    #[test]
    fn plan_task_for_reschedule_rejects_a_running_or_terminal_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let logs = FakeTaskLogRepo::default();
        for (status, message) in [
            (
                TASK_STATUS_IN_PROGRESS,
                "cannot reschedule an in_progress task",
            ),
            (TASK_STATUS_COMPLETED, "cannot reschedule a terminal task"),
            (TASK_STATUS_DISCARDED, "cannot reschedule a terminal task"),
        ] {
            let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
            pollster::block_on(tasks.set_status(&task.id, status, AGENDA_TODAY)).unwrap();
            pollster::block_on(tasks.set_sort_order(&task.id, 7)).unwrap();

            let err = pollster::block_on(plan_task_for_reschedule(
                &tasks,
                &logs,
                "u-1",
                &task.id,
                AGENDA_NOW_UNIX,
            ))
            .unwrap_err();
            assert!(
                matches!(err, TasksError::Invalid(ref m) if m == message),
                "{err:?} for {status}"
            );
            let stored = pollster::block_on(tasks.get_by_id(&task.id))
                .unwrap()
                .unwrap();
            assert_eq!(stored.status, status, "status unchanged");
            assert_eq!(stored.sort_order, 7, "no board write");
        }
        assert!(
            logs.inserted.lock().unwrap().is_empty(),
            "nothing was logged"
        );
    }

    #[test]
    fn open_task_for_backlog_unplans_and_appends_the_open_column() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let peer = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let mover = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_sort_order(&peer.id, 2)).unwrap();
        pollster::block_on(tasks.set_status(&mover.id, TASK_STATUS_PLANNED, AGENDA_TODAY)).unwrap();
        pollster::block_on(tasks.set_sort_order(&mover.id, 9)).unwrap();
        let logs = FakeTaskLogRepo::default();

        pollster::block_on(open_task_for_backlog(
            &tasks,
            &logs,
            "u-1",
            &mover.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap();

        let stored = pollster::block_on(tasks.get_by_id(&mover.id))
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TASK_STATUS_OPEN, "PLANNED → OPEN");
        assert_eq!(stored.sort_order, 3, "the Open column appends at max+1");
        let peer = pollster::block_on(tasks.get_by_id(&peer.id))
            .unwrap()
            .unwrap();
        assert_eq!(peer.sort_order, 2, "the peer keeps its rank");
        let inserted = logs.inserted.lock().unwrap();
        assert_eq!(inserted.len(), 1, "exactly one log");
        assert_eq!(inserted[0].r#type, TASK_LOG_UNPLANNED);
        assert_eq!(inserted[0].task_id, mover.id);
        assert_eq!(inserted[0].user_id, "u-1");
    }

    #[test]
    fn open_task_for_backlog_leaves_an_open_task_alone() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_sort_order(&task.id, 4)).unwrap();
        let logs = FakeTaskLogRepo::default();

        pollster::block_on(open_task_for_backlog(
            &tasks,
            &logs,
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap();

        let stored = pollster::block_on(tasks.get_by_id(&task.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.status, TASK_STATUS_OPEN,
            "already Backlog: stays OPEN"
        );
        assert_eq!(stored.sort_order, 4, "no board re-rank");
        assert!(logs.inserted.lock().unwrap().is_empty(), "no log");
    }

    #[test]
    fn open_task_for_backlog_rejects_a_waiting_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        pollster::block_on(tasks.set_status(&task.id, TASK_STATUS_WAITING, AGENDA_TODAY)).unwrap();
        pollster::block_on(tasks.set_sort_order(&task.id, 7)).unwrap();
        let logs = FakeTaskLogRepo::default();

        let err = pollster::block_on(open_task_for_backlog(
            &tasks,
            &logs,
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap_err();
        assert!(
            matches!(
                err,
                TasksError::Invalid(ref m)
                    if m == "cannot move a waiting task to the backlog; move it to Open or Planned instead"
            ),
            "{err:?}"
        );
        let stored = pollster::block_on(tasks.get_by_id(&task.id))
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TASK_STATUS_WAITING, "status unchanged");
        assert_eq!(stored.sort_order, 7, "no board write");
        assert!(
            logs.inserted.lock().unwrap().is_empty(),
            "nothing was logged"
        );
    }

    #[test]
    fn open_task_for_backlog_rejects_a_running_or_terminal_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let logs = FakeTaskLogRepo::default();
        for (status, message) in [
            (
                TASK_STATUS_IN_PROGRESS,
                "cannot move an in_progress task to the backlog",
            ),
            (
                TASK_STATUS_COMPLETED,
                "cannot move a terminal task to the backlog",
            ),
            (
                TASK_STATUS_DISCARDED,
                "cannot move a terminal task to the backlog",
            ),
        ] {
            let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
            pollster::block_on(tasks.set_status(&task.id, status, AGENDA_TODAY)).unwrap();
            pollster::block_on(tasks.set_sort_order(&task.id, 7)).unwrap();

            let err = pollster::block_on(open_task_for_backlog(
                &tasks,
                &logs,
                "u-1",
                &task.id,
                AGENDA_NOW_UNIX,
            ))
            .unwrap_err();
            assert!(
                matches!(err, TasksError::Invalid(ref m) if m == message),
                "{err:?} for {status}"
            );
            let stored = pollster::block_on(tasks.get_by_id(&task.id))
                .unwrap()
                .unwrap();
            assert_eq!(stored.status, status, "status unchanged");
            assert_eq!(stored.sort_order, 7, "no board write");
        }
        assert!(
            logs.inserted.lock().unwrap().is_empty(),
            "nothing was logged"
        );
    }

    #[test]
    fn the_reschedule_helpers_404_a_missing_foreign_or_deleted_task() {
        let (lists, categories, tasks, agenda, calendars) = seeded();
        let task = agenda_task(&lists, &categories, &tasks, &agenda, &calendars);
        let logs = FakeTaskLogRepo::default();

        for id in ["nope".to_string(), task.id.clone()] {
            // Another user's task is never reachable — a 404, not a leak.
            let owner = if id == task.id { "u-2" } else { "u-1" };
            let err = pollster::block_on(plan_task_for_reschedule(
                &tasks,
                &logs,
                owner,
                &id,
                AGENDA_NOW_UNIX,
            ))
            .unwrap_err();
            assert!(matches!(err, TasksError::NotFound), "{err:?}");
            let err = pollster::block_on(open_task_for_backlog(
                &tasks,
                &logs,
                owner,
                &id,
                AGENDA_NOW_UNIX,
            ))
            .unwrap_err();
            assert!(matches!(err, TasksError::NotFound), "{err:?}");
        }

        // A soft-deleted task is gone from both paths too.
        pollster::block_on(tasks.soft_delete(&task.id, AGENDA_TODAY)).unwrap();
        let err = pollster::block_on(plan_task_for_reschedule(
            &tasks,
            &logs,
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::NotFound), "{err:?}");
        let err = pollster::block_on(open_task_for_backlog(
            &tasks,
            &logs,
            "u-1",
            &task.id,
            AGENDA_NOW_UNIX,
        ))
        .unwrap_err();
        assert!(matches!(err, TasksError::NotFound), "{err:?}");
        assert!(logs.inserted.lock().unwrap().is_empty(), "404s never write");
    }
}

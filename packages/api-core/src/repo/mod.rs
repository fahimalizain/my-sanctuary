//! Repository traits, errors, and the D1 SQL statements.
//!
//! The traits live in api-core (pure Rust, unit-testable with fakes); the D1
//! implementations live in `apps/worker/src/db/`. SQL is a single source of
//! truth here so it can be reviewed and asserted in tests.
//!
//! Soft-delete rules:
//! - Reads filter `deleted_at IS NULL`.
//! - `TokenRepo::delete` is a soft delete (`UPDATE … SET deleted_at = ?`),
//!   fixing the old Go D1 bug that hard-deleted token rows.
//! - Both upserts set `deleted_at = NULL` on conflict, so a subsequent login
//!   resurrects a soft-deleted user/token row instead of tripping the UNIQUE
//!   constraint.

use async_trait::async_trait;
use thiserror::Error;

use crate::models::{
    AgendaItem, GoogleOAuthToken, LocalCredential, NewAgendaItem, NewLocalCredential, NewRoutine,
    NewRoutineOccurrence, NewStandaloneUser, NewTask, NewTaskCategory, NewTaskCategoryPattern,
    NewTaskList, NewTaskLog, NewToken, NewUser, Routine, RoutineOccurrence, Task, TaskCategory,
    TaskCategoryPattern, TaskList, TaskLog, UpdateRoutine, UpdateTask, UpdateTaskCategory,
    UpdateTaskList, User,
};

/// Errors surfaced by repository operations.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum RepoError {
    #[error("record not found")]
    NotFound,
    #[error("record conflicts with an existing one")]
    Conflict,
    #[error("database error: {0}")]
    Backend(String),
}

pub mod calendar;
pub use calendar::*;

/// Identity persistence. No token methods here — tokens are [`TokenRepo`]'s job.
///
/// `#[async_trait(?Send)]`: the returned futures must not require `Send`
/// because the Worker's D1 (`js_sys` promises) and `worker::Fetch` futures are
/// `!Send` on wasm. The `Send + Sync` supertraits still hold — the D1 repos
/// wrap a `D1Database` (unsafe `Send + Sync` in the worker crate).
#[async_trait(?Send)]
pub trait UserRepo: Send + Sync {
    /// Returns the user with `id`, or `None` when absent or soft-deleted.
    async fn get_by_id(&self, id: &str) -> Result<Option<User>, RepoError>;
    /// Returns the user with `google_id`, or `None` when absent or soft-deleted.
    async fn get_by_google_id(&self, google_id: &str) -> Result<Option<User>, RepoError>;
    /// Inserts a new user or updates the existing one (keyed on `google_id`).
    /// Returns the stored row, including the DB-generated `id`.
    async fn upsert_by_google_id(&self, user: NewUser) -> Result<User, RepoError>;
    /// Inserts a standalone user (ADR 0012) with `integration_type =
    /// 'standalone'` and returns the stored row.
    ///
    /// Deliberately NOT an upsert: one account per username, and the username
    /// lives in [`LocalCredentialRepo`]. Kept for compatibility (identity
    /// tests, repair tooling); registration uses the atomic
    /// [`UserRepo::create_standalone_account`] instead, because a `users` row
    /// without its credential can never log in and its UNIQUE email would
    /// permanently block a retry.
    ///
    /// The default is a loud "not implemented" so existing test fakes keep
    /// compiling; every production repo (`D1UserRepo`, the SQLite test repo)
    /// implements it.
    async fn create_standalone(&self, _user: NewStandaloneUser) -> Result<User, RepoError> {
        Err(RepoError::Backend(
            "create_standalone not implemented".to_string(),
        ))
    }
    /// Inserts a standalone user **and** its `local_credentials` row in one
    /// transaction, returning the inserted `users` row
    /// (`integration_type = 'standalone'`, `picture`/`focused_task_id` NULL,
    /// timestamps from `user`).
    ///
    /// Registration must be all-or-nothing: an orphan `users` row has no login
    /// handle and its UNIQUE email blocks every later attempt, so a failure
    /// here must undo the user insert too. A duplicate username (or duplicate
    /// synthetic id/email) is [`RepoError::Conflict`] and writes nothing;
    /// anything else is [`RepoError::Backend`].
    ///
    /// The default is a loud "not implemented" so existing test fakes keep
    /// compiling; every production repo (`D1UserRepo`, the SQLite test repo)
    /// implements it.
    async fn create_standalone_account(
        &self,
        _user: NewStandaloneUser,
        _credential: NewLocalCredential,
    ) -> Result<User, RepoError> {
        Err(RepoError::Backend(
            "create_standalone_account not implemented".to_string(),
        ))
    }
    /// Sets (or clears, when `task_id` is `None`) the user's focus pointer —
    /// the one-focus lock backing the task-focus feature. `focused_task_id` is
    /// nullable TEXT; untouched by the login upsert. Only ever called with a
    /// living IN_PROGRESS task id of the user (slice 3 enforces that).
    async fn set_focused_task_id(
        &self,
        user_id: &str,
        task_id: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<(), RepoError>;
}

/// Standalone username/password persistence (`local_credentials` rows, ADR
/// 0012).
///
/// One row per standalone user. Usernames are stored trimmed and lowercased by
/// the caller; the UNIQUE column is the registration guard (a race loser gets
/// [`RepoError::Conflict`]). Password hashes are the PBKDF2 strings from
/// [`crate::password`] — this layer never sees a plaintext password.
#[async_trait(?Send)]
pub trait LocalCredentialRepo: Send + Sync {
    /// The credential for `username`, or `None` when no such local account
    /// exists. `username` must already be normalized by the caller.
    async fn get_by_username(&self, username: &str) -> Result<Option<LocalCredential>, RepoError>;
    /// Inserts the row and returns it. A duplicate username is
    /// [`RepoError::Conflict`].
    async fn insert(&self, credential: NewLocalCredential) -> Result<LocalCredential, RepoError>;
    /// Replaces the stored hash for `user_id` and stamps `updated_at`.
    async fn update_password(
        &self,
        user_id: &str,
        password_hash: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError>;
}

/// Google OAuth token persistence.
#[async_trait(?Send)]
pub trait TokenRepo: Send + Sync {
    /// Returns the active token row for `user_id`, or `None` when absent or
    /// soft-deleted. Slice 4's token refresher will consume this.
    async fn get_by_user_id(&self, user_id: &str) -> Result<Option<GoogleOAuthToken>, RepoError>;
    /// Inserts or replaces the token row for `user_id`. A missing/empty
    /// `refresh_token` never blanks a stored one (see `TOKEN_UPSERT_SQL`).
    async fn upsert(&self, token: NewToken) -> Result<(), RepoError>;
    /// SOFT delete: stamps `deleted_at = now_rfc3339` on the active row.
    async fn delete(&self, user_id: &str, now_rfc3339: &str) -> Result<(), RepoError>;
}

/// Task list persistence (`task_lists` rows).
///
/// All deletes are SOFT: `deleted_at` is stamped, rows are never removed.
/// Deletion is guarded in the service: a list with living ROOT categories
/// (`count_root_categories_for_list > 0`) cannot be deleted (409).
#[async_trait(?Send)]
pub trait TaskListRepo: Send + Sync {
    /// The user's living lists, ordered by `sort_order` then `name`.
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<TaskList>, RepoError>;
    /// Returns the list with local `id`, or `None` when absent or soft-deleted.
    /// NOT user-scoped; callers must verify `row.user_id` (the service does).
    async fn get_by_id(&self, id: &str) -> Result<Option<TaskList>, RepoError>;
    /// Inserts a new list and returns the stored row. The D1 implementation
    /// generates the UUID `id` and the `created_at`/`updated_at` timestamps.
    async fn insert(&self, list: NewTaskList) -> Result<TaskList, RepoError>;
    /// Updates `name`/`color`/`sort_order` on a living list (`None` fields are
    /// left unchanged) and returns the updated row, or `None` when the list is
    /// missing or soft-deleted.
    async fn update(&self, id: &str, updates: &UpdateTaskList) -> Result<Option<TaskList>, RepoError>;
    /// SOFT delete: stamps `deleted_at = now_rfc3339`.
    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError>;
    /// Number of living lists for the user (first-visit seed check).
    async fn count_by_user_id(&self, user_id: &str) -> Result<i64, RepoError>;
    /// Number of living ROOT categories (`parent_id IS NULL`) still
    /// referencing the list — the delete guard (409 when non-zero).
    async fn count_root_categories_for_list(&self, list_id: &str) -> Result<i64, RepoError>;
}

/// Task category persistence (`task_categories` + `task_category_patterns`
/// rows).
///
/// Categories form a one-level forest: a root (`parent_id` NULL) owns a
/// `list_id`; children hang off roots with `list_id NULL` (inherited on read).
/// `untracked` is the only root allowed `list_id NULL` and can never be
/// deleted. All category deletes are SOFT; pattern deletes are HARD (`PATCH`
/// replaces the whole set, so stale rows must actually disappear).
#[async_trait(?Send)]
pub trait TaskCategoryRepo: Send + Sync {
    /// The user's living categories, ordered by `sort_order` then `title`.
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<TaskCategory>, RepoError>;
    /// Returns the category with local `id`, or `None` when absent or
    /// soft-deleted. NOT user-scoped; callers must verify `row.user_id`.
    async fn get_by_id(&self, id: &str) -> Result<Option<TaskCategory>, RepoError>;
    /// Inserts a new category and returns the stored row. The D1
    /// implementation generates the UUID `id` and the timestamps.
    async fn insert(&self, category: NewTaskCategory) -> Result<TaskCategory, RepoError>;
    /// Updates the mutable columns on a living category (`None` fields are
    /// left unchanged, including `parent_id`/`list_id` — a `COALESCE` update
    /// can never clear them) and returns the updated row, or `None` when the
    /// category is missing or soft-deleted.
    async fn update(
        &self,
        id: &str,
        updates: &UpdateTaskCategory,
    ) -> Result<Option<TaskCategory>, RepoError>;
    /// SOFT delete: stamps `deleted_at = now_rfc3339`.
    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError>;
    /// Number of living categories for the user (first-visit seed check).
    async fn count_by_user_id(&self, user_id: &str) -> Result<i64, RepoError>;
    /// Number of living children — the delete/reparent guard (409 when
    /// non-zero).
    async fn count_children(&self, category_id: &str) -> Result<i64, RepoError>;
    /// The user's `untracked` sink category (a root with `list_id NULL`), or
    /// `None` before the first seed.
    async fn get_untracked(&self, user_id: &str) -> Result<Option<TaskCategory>, RepoError>;
    /// The category's patterns in `sort_order` order.
    async fn list_patterns_by_category_id(
        &self,
        category_id: &str,
    ) -> Result<Vec<TaskCategoryPattern>, RepoError>;
    /// Every living category's patterns for the user, ordered by category then
    /// `sort_order`. Categories with no patterns are absent from the result.
    async fn list_patterns_by_user_id(
        &self,
        user_id: &str,
    ) -> Result<Vec<TaskCategoryPattern>, RepoError>;
    /// HARD-deletes the existing patterns and inserts `patterns` in order
    /// (each gets `sort_order` = its Vec index). The D1 implementation
    /// generates UUID ids and timestamps.
    async fn replace_patterns(
        &self,
        category_id: &str,
        patterns: Vec<NewTaskCategoryPattern>,
    ) -> Result<(), RepoError>;
    /// HARD-deletes every pattern row for the category (used on category
    /// delete).
    async fn delete_patterns_by_category_id(&self, category_id: &str) -> Result<(), RepoError>;
}

/// Task persistence (`tasks` rows).
///
/// Tasks carry NO `category_id`/`list_id` column: the category is computed per
/// title by the service (`classify`), so the repo stays deliberately thin.
/// All deletes are SOFT: `deleted_at` is stamped, rows are never removed.
#[async_trait(?Send)]
pub trait TaskRepo: Send + Sync {
    /// The user's living tasks, grouped per status and ranked inside it by
    /// `sort_order` then `created_at` (per-status board order; the frontend
    /// regroups by computed category anyway).
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<Task>, RepoError>;
    /// Every living `IN_PROGRESS` task across ALL users — the elongate cron's
    /// work list (IN_PROGRESS is a column, not a singleton lock, so a
    /// stale/expired event cache neither adds nor drops work here).
    async fn list_in_progress(&self) -> Result<Vec<Task>, RepoError>;
    /// Distinct `user_id`s holding at least one living, still-actionable task
    /// (`OPEN | PLANNED | IN_PROGRESS | WAITING`) — the agenda fill cron's user
    /// list: `COMPLETED`/`DISCARDED` rows never need an agenda row, so a user
    /// whose board is done is not a fill candidate. Unordered; the caller sorts
    /// and dedups (a user may appear once per matching row).
    async fn list_user_ids_with_open_tasks(&self) -> Result<Vec<String>, RepoError>;
    /// Returns the task with local `id`, or `None` when absent or soft-deleted.
    /// NOT user-scoped; callers must verify `row.user_id` (the service does).
    async fn get_by_id(&self, id: &str) -> Result<Option<Task>, RepoError>;
    /// Inserts a new task and returns the stored row. The D1 implementation
    /// generates the UUID `id`, stamps `created_at`/`updated_at`, and forces
    /// `status = "OPEN"` (this slice creates no other status).
    async fn insert(&self, task: NewTask) -> Result<Task, RepoError>;
    /// Shifts the living tasks of `user_id` in `status` whose `sort_order` is
    /// `>= from_inclusive` up by one — the peer shift behind the move
    /// endpoint's cross-column placement. Never touches `updated_at`:
    /// re-ranking is not a content change.
    async fn shift_sort_order(
        &self,
        user_id: &str,
        status: &str,
        from_inclusive: i64,
    ) -> Result<(), RepoError>;
    /// Signed peer shift over the closed `[from_inclusive, to_inclusive]`
    /// range (`delta` +1 up, -1 down) — the move endpoint's same-column
    /// neighbor reorder (the moving task itself never falls inside its own
    /// shift range). Never touches `updated_at`.
    async fn shift_sort_order_by(
        &self,
        user_id: &str,
        status: &str,
        from_inclusive: i64,
        to_inclusive: i64,
        delta: i64,
    ) -> Result<(), RepoError>;
    /// Updates `title`/`description`/`duration_minutes`/`priority`/
    /// `difficulty` on a living task (`None` fields are left unchanged; status
    /// is never touched here) and returns the updated row, or `None` when the
    /// task is missing or soft-deleted.
    async fn update(&self, id: &str, updates: &UpdateTask) -> Result<Option<Task>, RepoError>;
    /// Transitions `status` on a living task (slice 4 timer: start/stop/pause/
    /// complete/discard). Returns the updated row, or `None` when the task is
    /// missing or soft-deleted. Deliberately NOT part of `UpdateTask` — the
    /// public PATCH /api/tasks/:id never touches status.
    async fn set_status(
        &self,
        id: &str,
        status: &str,
        now_rfc3339: &str,
    ) -> Result<Option<Task>, RepoError>;
    /// Sets the task's board rank on a living task and returns the updated
    /// row, or `None` when missing/soft-deleted. Deliberately touches NEITHER
    /// `status` NOR `updated_at`: the move endpoint places cards (cross-column
    /// via `set_status` first, then this) without marking them content-updated.
    async fn set_sort_order(&self, id: &str, sort_order: i64) -> Result<Option<Task>, RepoError>;
    /// Highest living `sort_order` for `user_id` in `status`, or `None` when
    /// that pile is empty. Soft-deleted rows, other users/statuses, and the
    /// `exclude_id` row (when `Some`) are ignored — the no-drop `/move`
    /// passes the moving task id so its leftover rank from the source column
    /// never inflates its own append target. Used by `create_task` (`None`)
    /// and the no-drop `/move` to append: `max.map(|m| m + 1).unwrap_or(0)`.
    async fn max_sort_order(
        &self,
        user_id: &str,
        status: &str,
        exclude_id: Option<&str>,
    ) -> Result<Option<i64>, RepoError>;
    /// SOFT delete: stamps `deleted_at = now_rfc3339`.
    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError>;
}

/// Routine persistence (`routines` rows, ADR 0004).
///
/// All deletes are SOFT — the routine is the domain entity, and the statement
/// itself never touches `routine_occurrences` (the service hard-deletes this
/// routine's untouched FUTURE rows around a rule change or a delete; today and
/// the past always stay). Reads filter `deleted_at IS NULL`; a
/// missing/soft-deleted/other-user routine is a 404 at the service layer
/// (ownership checked on the loaded row, like tasks).
#[async_trait(?Send)]
pub trait RoutineRepo: Send + Sync {
    /// The user's living routines, ordered by standing `sort_order` then
    /// creation time (the agenda seed order).
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<Routine>, RepoError>;
    /// Returns the routine with local `id`, or `None` when absent or
    /// soft-deleted. NOT user-scoped; callers must verify `row.user_id` (the
    /// service does).
    async fn get_by_id(&self, id: &str) -> Result<Option<Routine>, RepoError>;
    /// Inserts a new routine and returns the stored row. The D1 implementation
    /// generates the UUID `id` and the `created_at`/`updated_at` timestamps.
    async fn insert(&self, routine: NewRoutine) -> Result<Routine, RepoError>;
    /// Updates `title`/`estimated_minutes`/`rrule`/`sort_order` on a living
    /// routine (`None` fields are left unchanged) and returns the updated row,
    /// or `None` when the routine is missing or soft-deleted.
    async fn update(&self, id: &str, updates: &UpdateRoutine) -> Result<Option<Routine>, RepoError>;
    /// SOFT delete: stamps `deleted_at = now_rfc3339`.
    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError>;
    /// Highest living `sort_order` for the user's routines, or `None` when the
    /// pile is empty. Used by `create_routine` to append: `max+1`, else 0.
    async fn max_sort_order(&self, user_id: &str) -> Result<Option<i64>, RepoError>;
    /// Cosmetic standing-order write. Sets `sort_order` and stamps `updated_at`
    /// on one living routine owned by `user_id`. Does not touch `title`,
    /// `estimated_minutes`, `rrule`, `deleted_at`, occurrences, or agenda rows.
    /// A missing, soft-deleted, or other-user id updates zero rows and is not
    /// an error — `reorder_routines` rejects those ids before calling this.
    /// `updated_at` is stamped, matching rules' `set_sort_order` (a reorder is
    /// a real write, not a silent rank patch).
    async fn set_sort_order(
        &self,
        user_id: &str,
        id: &str,
        sort_order: i64,
        now_rfc3339: &str,
    ) -> Result<(), RepoError>;
    /// Distinct `user_id`s with at least one living routine — the agenda fill
    /// cron's user list (the fill never needs every routine up front, only the
    /// owners; the per-user pass loads them). Unordered; the caller sorts and
    /// dedups.
    async fn list_user_ids_with_living_routines(&self) -> Result<Vec<String>, RepoError>;
    /// Batch lookup **including soft-deleted rows** — the range read's history
    /// path: a deleted routine's `done`/`skipped` occurrences still render
    /// with its title, estimate, and recurrence blob. Deliberately NO
    /// `deleted_at` filter, and NOT user-scoped (callers pass ids already
    /// resolved from this user's occurrences). Empty `ids` → `Ok(vec![])`
    /// without touching the DB.
    async fn list_by_ids_including_deleted(&self, ids: &[String]) -> Result<Vec<Routine>, RepoError>;
}

/// Occurrence persistence (`routine_occurrences` rows, ADR 0004).
///
/// Occurrences are **never soft-deleted** — the table has no `deleted_at`
/// (skip is the decline). Reads carry no deleted filter. Ownership is checked
/// by the service on the loaded row (`get_by_id` is deliberately NOT
/// user-scoped, like `RoutineRepo::get_by_id`); the routine's own soft-delete
/// is checked by the service via the join.
#[async_trait(?Send)]
pub trait OccurrenceRepo: Send + Sync {
    /// Returns the occurrence with local `id`, or `None`. NOT user-scoped;
    /// callers must verify `row.user_id` (the service does).
    async fn get_by_id(&self, id: &str) -> Result<Option<RoutineOccurrence>, RepoError>;
    /// The occurrence of `routine_id` on `local_date`, or `None`. The ensure
    /// path's read side of the `UNIQUE (routine_id, local_date)` idempotency.
    async fn get_by_routine_and_date(
        &self,
        routine_id: &str,
        local_date: &str,
    ) -> Result<Option<RoutineOccurrence>, RepoError>;
    /// The user's occurrences on `local_date` — the embed source for an
    /// agenda read (kind=occurrence items).
    async fn list_by_user_and_date(
        &self,
        user_id: &str,
        local_date: &str,
    ) -> Result<Vec<RoutineOccurrence>, RepoError>;
    /// The user's occurrences whose `local_date` is in the inclusive
    /// `from..=to` civil-date window, in date order — the agenda fill's ONE
    /// read of what already exists in the horizon (never a per-routine
    /// round-trip). No `deleted_at` filter (the table has none).
    async fn list_by_user_and_date_range(
        &self,
        user_id: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<RoutineOccurrence>, RepoError>;
    /// **Idempotent ensure**: inserts the row (`title NULL`, `status
    /// 'pending'`, D1 mints id/timestamps) and returns it; when the `UNIQUE
    /// (routine_id, local_date)` already holds a row, loads and returns the
    /// existing one. Callers get a row either way — seed-on-GET never 500s on
    /// a concurrent duplicate.
    async fn insert(&self, occurrence: NewRoutineOccurrence) -> Result<RoutineOccurrence, RepoError>;
    /// The occurrences whose local `id` is in `ids` — the batch embed source
    /// for an agenda read's kind=occurrence items. Resolution is by `id`
    /// (`ref_id`), NEVER by `local_date`: a pile row rescheduled onto this
    /// date still resolves, because its occurrence's `local_date` is the rule
    /// date. NOT user-scoped (same as `get_by_id`); no `deleted_at` filter
    /// (the table has none). Empty `ids` → `Ok(vec![])`.
    async fn list_by_ids(&self, ids: &[String]) -> Result<Vec<RoutineOccurrence>, RepoError>;
    /// **Idempotent batch ensure** (seed-on-GET): `INSERT OR IGNORE` for many
    /// rows, absorbing the `UNIQUE (routine_id, local_date)` race. Returns
    /// `Ok(())` even when every row already existed (duplicates are silently
    /// not written) — the caller re-lists via [`OccurrenceRepo::list_by_user_and_date`]
    /// to get the surviving ids (a generated UUID can be lost on a concurrent
    /// duplicate). Empty `rows` → `Ok(())` without touching the DB.
    async fn insert_many(&self, rows: Vec<NewRoutineOccurrence>) -> Result<(), RepoError>;
    /// HARD-deletes the occurrences whose local `id` is in `ids` — the agenda
    /// fill's reconcile: a rule change (or a routine delete) drops the
    /// untouched future rows the fill itself materialized. Empty `ids` →
    /// `Ok(())` without touching the DB; chunked like `list_by_ids`. The
    /// caller deletes each row's agenda membership separately — this statement
    /// never touches `agenda_items`.
    async fn delete_by_ids(&self, ids: &[String]) -> Result<(), RepoError>;
    /// Writes the title override; `None` clears it back to inheritance
    /// (stores NULL). No soft-delete filter — the table has none.
    async fn update_title(&self, id: &str, title: Option<&str>) -> Result<(), RepoError>;
    /// Stores the one-shot log's ids on the occurrence (slice 6 — `/start`).
    /// Both are written together; neither may be empty.
    async fn set_event_ids(
        &self,
        id: &str,
        calendar_id: &str,
        google_event_id: &str,
    ) -> Result<(), RepoError>;
    /// Clears the one-shot log's ids on the occurrence (`/reopen`, `/pause`) — the row
    /// goes back to chip-less so a later start mints a NEW Google event; the
    /// closed chip stays on Google as an orphaned log. Literal NULLs, never
    /// bound empty strings. No soft-delete filter — the table has none.
    async fn clear_event_ids(&self, id: &str) -> Result<(), RepoError>;
    /// Transitions `status` (`pending | in_progress | done | skipped`). No
    /// soft-delete filter — the table has none.
    async fn set_status(&self, id: &str, status: &str) -> Result<(), RepoError>;
    /// Every `in_progress` occurrence across ALL users that carries both ids
    /// (`calendar_id`/`google_event_id` NOT NULL) — the elongate cron's
    /// occurrence work list (slice 6: grow living in_progress one-shot logs
    /// the same way tasks are grown; rows without a chip are never recreated).
    async fn list_in_progress(&self) -> Result<Vec<RoutineOccurrence>, RepoError>;
}

/// Agenda membership persistence (`agenda_items` rows, ADR 0004).
///
/// Membership is a subscription, not a domain entity: unpin is a **HARD**
/// delete (the same reasoning as watch channels, ADR 0001). `sort_order`
/// ranks the item inside its `(user, local_date)` pile.
#[async_trait(?Send)]
pub trait AgendaItemRepo: Send + Sync {
    /// The user's items for `local_date` in pile order (`sort_order`, ties by
    /// creation) — the single-day response order.
    async fn list_by_user_and_date(
        &self,
        user_id: &str,
        local_date: &str,
    ) -> Result<Vec<AgendaItem>, RepoError>;
    /// The user's items whose `local_date` is in the inclusive `from..=to`
    /// window, in stream order (`local_date`, then the intra-day pile rank) —
    /// the range read's page.
    async fn list_by_user_and_date_range(
        &self,
        user_id: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<AgendaItem>, RepoError>;
    /// `MIN(local_date)` over EVERY agenda row of the user — orphans, future
    /// rows, and deleted-routine leftovers included. This is the stream's
    /// back-scroll floor, independent of the requested page; `None` when the
    /// user has no rows at all.
    async fn min_local_date(&self, user_id: &str) -> Result<Option<String>, RepoError>;
    /// `MIN(local_date)` strictly before `before` that still holds a
    /// **pending** item — the stream anchor, in one query (never a history
    /// load). Pending means: kind `task` with a living
    /// `OPEN | PLANNED | IN_PROGRESS | WAITING` task row, or kind `occurrence`
    /// with a `pending | in_progress` occurrence whose routine is living.
    /// Orphan rows and terminal states never count. `None` when nothing pends
    /// in the past.
    async fn oldest_pending_local_date_before(
        &self,
        user_id: &str,
        before: &str,
    ) -> Result<Option<String>, RepoError>;
    /// Returns the item with local `id`, or `None`. NOT user-scoped; callers
    /// must verify `row.user_id` (the service does).
    async fn get_by_id(&self, id: &str) -> Result<Option<AgendaItem>, RepoError>;
    /// The item at the `UNIQUE (user_id, local_date, kind, ref_id)` key, or
    /// `None` — the add-task idempotency.
    async fn get_by_key(
        &self,
        user_id: &str,
        local_date: &str,
        kind: &str,
        ref_id: &str,
    ) -> Result<Option<AgendaItem>, RepoError>;
    /// The user's item of `kind` referencing `ref_id` on ANY date, or `None` —
    /// the seed's "no membership anywhere" check: an occurrence whose agenda
    /// row was rescheduled to another day must not be re-attached to its rule
    /// date.
    async fn get_by_ref(
        &self,
        user_id: &str,
        kind: &str,
        ref_id: &str,
    ) -> Result<Option<AgendaItem>, RepoError>;
    /// **Idempotent ensure**: inserts the row and returns it; when the UNIQUE
    /// key already holds a row, loads and returns the existing one (the
    /// caller's sort_order is then ignored — a duplicate never reshuffles).
    async fn insert(&self, item: NewAgendaItem) -> Result<AgendaItem, RepoError>;
    /// The user's items of `kind` referencing any `ref_id` in `ref_ids`, on
    /// ANY date — the batched "no membership anywhere" seed check, and the
    /// hydrate's resolved-ref batch. All matching rows (not `LIMIT 1`); no
    /// `local_date` filter (rescheduled rows live on other dates). Empty
    /// `ref_ids` → `Ok(vec![])` without touching the DB.
    async fn list_by_refs(
        &self,
        user_id: &str,
        kind: &str,
        ref_ids: &[String],
    ) -> Result<Vec<AgendaItem>, RepoError>;
    /// **Idempotent batch ensure** (seed-on-GET): `INSERT OR IGNORE` for many
    /// rows; a duplicate key is silently skipped (its stored `sort_order`
    /// wins — an append never reshuffles). Empty `rows` → `Ok(())` without
    /// touching the DB.
    async fn insert_many(&self, rows: Vec<NewAgendaItem>) -> Result<(), RepoError>;
    /// HARD delete (unpin). The referenced task/occurrence is untouched.
    async fn hard_delete(&self, id: &str) -> Result<(), RepoError>;
    /// HARD deletes **every** row of `kind` referencing `ref_id` for the user
    /// (deliberately not `LIMIT 1` — a hand-edited duplicate must not
    /// survive). No error when none match: the referenced task/occurrence
    /// (already soft-deleted by the caller) is untouched.
    async fn delete_by_ref(&self, user_id: &str, kind: &str, ref_id: &str) -> Result<(), RepoError>;
    /// The batched [`AgendaItemRepo::delete_by_ref`]: HARD deletes every row
    /// of `kind` referencing any id in `ref_ids` for the user, one statement
    /// per chunk (2 fixed binds + ids, [`AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE`]).
    /// Empty `ref_ids` → `Ok(())` without touching the DB; no error when none
    /// match. The reconcile's drop of the pruned occurrences' memberships.
    async fn delete_by_refs(
        &self,
        user_id: &str,
        kind: &str,
        ref_ids: &[String],
    ) -> Result<(), RepoError>;
    /// Highest `sort_order` in the user's `local_date` pile, or `None` when
    /// empty — the append target (`max+1`, else 0).
    async fn max_sort_order(&self, user_id: &str, local_date: &str) -> Result<Option<i64>, RepoError>;
    /// Sets the item's pile rank. No `updated_at`: placement is a position
    /// change, not a content update (same spirit as `TASK_SET_SORT_ORDER_SQL`).
    async fn set_sort_order(&self, id: &str, sort_order: i64) -> Result<(), RepoError>;
    /// Relocates the item to `local_date` at `sort_order` (reschedule appends
    /// `max+1` on the target pile). No `updated_at`: a slot move is a
    /// placement change, not a content update (same spirit as
    /// `set_sort_order`).
    async fn set_local_date(
        &self,
        id: &str,
        local_date: &str,
        sort_order: i64,
    ) -> Result<(), RepoError>;
    /// Shifts every peer of the user's `local_date` pile ranked at or after
    /// `from_rank` by `delta` (+1 up, -1 down) — the reorder's neighbor shift.
    /// Never touches `updated_at` (same spirit as `TASK_SHIFT_SORT_ORDER_SQL`).
    async fn shift_sort_order(
        &self,
        user_id: &str,
        local_date: &str,
        from_rank: i64,
        delta: i64,
    ) -> Result<(), RepoError>;
}

/// Task audit-trail persistence (`task_logs` rows).
///
/// Append-only by design — nothing ever updates or deletes a row. The only
/// read is [`TaskLogRepo::latest_started_by_task_id`]: closing a run PATCHes
/// the Google event the task's newest **event-bearing** row (`started`, or a
/// slice-3 `focused`/`unfocused` segment) points at, so the timer never
/// depends on the event window for identity.
#[async_trait(?Send)]
pub trait TaskLogRepo: Send + Sync {
    /// Inserts one log row. The D1 implementation generates the UUID `id` and
    /// the `created_at` timestamp; `at` (the transition instant) comes from
    /// the service. Returns the generated `id`.
    async fn insert(&self, log: NewTaskLog, now_rfc3339: &str) -> Result<String, RepoError>;
    /// The task's newest **event-bearing** log row — `started`, `focused`, or
    /// `unfocused` with a non-empty `google_event_id`, ties broken by
    /// insertion time — or `None` when the task never opened an event. Its
    /// `calendar_id`/`google_event_id` name the event the exit verbs and the
    /// elongate cron PATCH (the newest focus segment is followed
    /// automatically).
    async fn latest_started_by_task_id(&self, task_id: &str) -> Result<Option<TaskLog>, RepoError>;
}


pub const USER_GET_BY_ID_SQL: &str = "SELECT * FROM users WHERE id = ? AND deleted_at IS NULL";

pub const USER_GET_BY_GOOGLE_ID_SQL: &str =
    "SELECT * FROM users WHERE google_id = ? AND deleted_at IS NULL";

/// Upsert keyed on `google_id`; `deleted_at = NULL` on conflict resurrects a
/// soft-deleted row so the user can log in again.
pub const USER_UPSERT_SQL: &str = "
    INSERT INTO users (id, google_id, email, name, picture, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?)
    ON CONFLICT(google_id) DO UPDATE SET
        email = excluded.email,
        name = excluded.name,
        picture = excluded.picture,
        updated_at = excluded.updated_at,
        deleted_at = NULL
    RETURNING *
";

/// Fallback for D1 deployments where `RETURNING` misbehaves: update the row
/// found by `get_by_google_id` instead. Mirrors the old Go d1_repo.go fallback.
pub const USER_UPDATE_BY_ID_SQL: &str =
    "UPDATE users SET email = ?, name = ?, picture = ?, updated_at = ? WHERE id = ?";

/// The one-focus lock (task-focus, slice 1): writes the user's `focused_task_id`
/// pointer (nullable — `None` clears it) and stamps `updated_at`. Scoped to the
/// living row; writes on a soft-deleted user no-op.
pub const USER_SET_FOCUSED_TASK_ID_SQL: &str = "
    UPDATE users SET focused_task_id = ?, updated_at = ?
    WHERE id = ? AND deleted_at IS NULL
";

/// Insert a standalone user (ADR 0012). Binds: id, google_id, email, name,
/// created_at, updated_at (6). `picture` is literal NULL and
/// `integration_type` is the literal `'standalone'`, so a Google login can
/// never turn a row standalone (and vice versa). A duplicate synthetic
/// `google_id`/email violates the unique constraints.
pub const USER_INSERT_STANDALONE_SQL: &str = "
    INSERT INTO users
        (id, google_id, email, name, picture, integration_type, created_at, updated_at)
    VALUES (?, ?, ?, ?, NULL, 'standalone', ?, ?)
    RETURNING *
";

/// One credential row by its normalized username (ADR 0012). Usernames are
/// UNIQUE, so at most one row matches.
pub const LOCAL_CREDENTIAL_GET_BY_USERNAME_SQL: &str =
    "SELECT * FROM local_credentials WHERE username = ?";

/// Binds: user_id, username, password_hash, created_at, updated_at (5).
///
/// Plain INSERT: the username UNIQUE constraint is the registration guard, so
/// a concurrent duplicate surfaces as a constraint error (never a silent
/// overwrite of another user's password).
/// `UserRepo::create_standalone_account` runs this and
/// [`USER_INSERT_STANDALONE_SQL`] in one transaction.
pub const LOCAL_CREDENTIAL_INSERT_SQL: &str = "
    INSERT INTO local_credentials (user_id, username, password_hash, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?)
";

/// Binds: password_hash, updated_at, user_id (3). Keyed on the primary key, so
/// the username (and therefore the login handle) never changes.
pub const LOCAL_CREDENTIAL_UPDATE_PASSWORD_SQL: &str = "
    UPDATE local_credentials SET password_hash = ?, updated_at = ?
    WHERE user_id = ?
";

pub const TOKEN_GET_BY_USER_ID_SQL: &str =
    "SELECT * FROM google_oauth_tokens WHERE user_id = ? AND deleted_at IS NULL";

/// Upsert keyed on `user_id`; `refresh_token` is preserved when the incoming
/// value is NULL or an empty string, and `deleted_at = NULL` on conflict
/// resurrects a soft-deleted row.
pub const TOKEN_UPSERT_SQL: &str = "
    INSERT INTO google_oauth_tokens
        (id, user_id, access_token, refresh_token, expiry, token_type, scope, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
    ON CONFLICT(user_id) DO UPDATE SET
        access_token = excluded.access_token,
        refresh_token = COALESCE(NULLIF(excluded.refresh_token, ''), google_oauth_tokens.refresh_token),
        expiry = excluded.expiry,
        scope = excluded.scope,
        token_type = excluded.token_type,
        updated_at = excluded.updated_at,
        deleted_at = NULL
";

/// SOFT delete: the row keeps its UNIQUE `user_id` slot but becomes invisible
/// to `deleted_at IS NULL` reads.
pub const TOKEN_DELETE_SQL: &str =
    "UPDATE google_oauth_tokens SET deleted_at = ?, updated_at = ? WHERE user_id = ? AND deleted_at IS NULL";
// Task list SQL
// ──────────────────────────────────────────

pub const TASK_LIST_LIST_BY_USER_ID_SQL: &str =
    "SELECT * FROM task_lists WHERE user_id = ? AND deleted_at IS NULL ORDER BY sort_order ASC, name ASC";

pub const TASK_LIST_GET_BY_ID_SQL: &str =
    "SELECT * FROM task_lists WHERE id = ? AND deleted_at IS NULL";

/// Plain INSERT (no `ON CONFLICT`): lists are user-authored, never upserted
/// (the seed inserts fresh rows per new user). The D1 implementation binds the
/// UUID `id` and the `created_at`/`updated_at` timestamps.
pub const TASK_LIST_INSERT_SQL: &str = "
    INSERT INTO task_lists (id, user_id, name, color, sort_order, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?)
";

/// Partial update: NULL binds leave the column unchanged (`COALESCE`). The D1
/// implementation binds `D1Type::Null` for `None` fields; the service validates
/// non-empty name/color before this runs, so empty strings never reach the DB.
pub const TASK_LIST_UPDATE_SQL: &str = "
    UPDATE task_lists SET
        name = COALESCE(?, name),
        color = COALESCE(?, color),
        sort_order = COALESCE(?, sort_order),
        updated_at = ?
    WHERE id = ? AND deleted_at IS NULL
";

/// SOFT delete: stamps `deleted_at`, keeping the row's data for audit.
pub const TASK_LIST_DELETE_SQL: &str =
    "UPDATE task_lists SET deleted_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL";

pub const TASK_LIST_COUNT_BY_USER_ID_SQL: &str =
    "SELECT COUNT(*) AS count FROM task_lists WHERE user_id = ? AND deleted_at IS NULL";

/// The delete guard: living ROOT categories (`parent_id IS NULL`) still
/// referencing the list. Children store `list_id NULL` (they inherit on read),
/// so only roots matter here.
pub const TASK_LIST_COUNT_ROOT_CATEGORIES_SQL: &str = "
    SELECT COUNT(*) AS count FROM task_categories
    WHERE list_id = ? AND parent_id IS NULL AND deleted_at IS NULL
";

// ──────────────────────────────────────────
// Task category SQL
// ──────────────────────────────────────────

pub const TASK_CATEGORY_LIST_BY_USER_ID_SQL: &str =
    "SELECT * FROM task_categories WHERE user_id = ? AND deleted_at IS NULL ORDER BY sort_order ASC, title ASC";

pub const TASK_CATEGORY_GET_BY_ID_SQL: &str =
    "SELECT * FROM task_categories WHERE id = ? AND deleted_at IS NULL";

/// Plain INSERT (no `ON CONFLICT`): categories are user-authored, never
/// upserted (the seed inserts fresh rows per new user; the unique
/// `(user_id, slug)` partial index guards duplicate slugs). The D1
/// implementation binds the UUID `id`, the timestamps, and INTEGER 0/1 bools
/// for `is_productive`/`is_untracked`.
pub const TASK_CATEGORY_INSERT_SQL: &str = "
    INSERT INTO task_categories
        (id, user_id, list_id, parent_id, title, slug, color, is_productive, google_calendar_id, sort_order, is_untracked, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
";

/// Partial update: NULL binds leave the column unchanged (`COALESCE`). A
/// category can never be *cleared* of `parent_id` or `list_id` through this
/// statement (no UI for promotion/detachment today).
///
/// One exception — moving a root under a parent must NULL its `list_id`:
/// children are stored with `list_id NULL` (they inherit on read), so the
/// update sets `list_id = NULL` whenever a new `parent_id` is bound and only
/// `COALESCE`s otherwise. The D1 implementation binds `parent_id` twice.
pub const TASK_CATEGORY_UPDATE_SQL: &str = "
    UPDATE task_categories SET
        title = COALESCE(?, title),
        slug = COALESCE(?, slug),
        color = COALESCE(?, color),
        is_productive = COALESCE(?, is_productive),
        google_calendar_id = COALESCE(?, google_calendar_id),
        sort_order = COALESCE(?, sort_order),
        parent_id = COALESCE(?, parent_id),
        list_id = CASE WHEN ? IS NOT NULL THEN NULL ELSE COALESCE(?, list_id) END,
        updated_at = ?
    WHERE id = ? AND deleted_at IS NULL
";

/// SOFT delete: stamps `deleted_at`, keeping the row's data for audit.
/// Patterns are hard-deleted first (see `TASK_CATEGORY_PATTERNS_DELETE_SQL`).
pub const TASK_CATEGORY_DELETE_SQL: &str =
    "UPDATE task_categories SET deleted_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL";

pub const TASK_CATEGORY_COUNT_BY_USER_ID_SQL: &str =
    "SELECT COUNT(*) AS count FROM task_categories WHERE user_id = ? AND deleted_at IS NULL";

/// The delete/reparent guard: living children are still hanging off this
/// category, so it cannot be deleted (or reparented) until they are gone.
pub const TASK_CATEGORY_COUNT_CHILDREN_SQL: &str =
    "SELECT COUNT(*) AS count FROM task_categories WHERE parent_id = ? AND deleted_at IS NULL";

/// The `untracked` sink: a root with `list_id NULL` and `is_untracked = 1`,
/// seeded on first visit; there is at most one per user (`slug` unique).
pub const TASK_CATEGORY_GET_UNTRACKED_SQL: &str = "
    SELECT * FROM task_categories
    WHERE user_id = ? AND is_untracked = 1 AND deleted_at IS NULL
    ORDER BY sort_order ASC
    LIMIT 1
";

pub const TASK_CATEGORY_PATTERNS_LIST_SQL: &str =
    "SELECT * FROM task_category_patterns WHERE category_id = ? ORDER BY sort_order ASC";

/// Every living category's patterns for the user in one statement: the
/// patterns table has no `user_id` column, so the JOIN onto `task_categories`
/// carries the user scope and the soft-delete filter (categories with no
/// patterns are simply absent from the result).
pub const TASK_CATEGORY_PATTERNS_LIST_BY_USER_ID_SQL: &str = "
    SELECT p.*
    FROM task_category_patterns p
    INNER JOIN task_categories c ON c.id = p.category_id
    WHERE c.user_id = ? AND c.deleted_at IS NULL
    ORDER BY p.category_id, p.sort_order ASC
";

/// HARD delete: replace_patterns wipes then re-inserts, so stale rows must
/// actually disappear (same rule as watch channels — but note the FKs here
/// are plain, so a hard delete is also required on category delete).
pub const TASK_CATEGORY_PATTERNS_DELETE_SQL: &str =
    "DELETE FROM task_category_patterns WHERE category_id = ?";

/// Plain INSERT: `replace_patterns` deletes first, and the D1 implementation
/// binds the UUID `id`, the timestamps, and `sort_order` = Vec index.
pub const TASK_CATEGORY_PATTERNS_INSERT_SQL: &str = "
    INSERT INTO task_category_patterns (id, category_id, regex, google_calendar_id, sort_order, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?)
";

// ──────────────────────────────────────────
// Task SQL
// ──────────────────────────────────────────

/// Living tasks for the user, grouped per status and ranked inside it by
/// `sort_order` (ties by creation time). The `sort_order` segment carries the
/// per-status board rank; `status ASC` keeps each rank contiguous.
pub const TASK_LIST_BY_USER_ID_SQL: &str =
    "SELECT * FROM tasks WHERE user_id = ? AND deleted_at IS NULL ORDER BY status ASC, sort_order ASC, created_at ASC";

/// The elongate cron's work list: every living IN_PROGRESS task owned by a
/// **Google** user (IN_PROGRESS is a pile — soft-deleted rows are filtered).
///
/// The `integration_type` subquery (ADR 0012) keeps standalone users out:
/// their running chips are local, and there is no Google event to elongate.
/// A subquery (not a join) keeps the `SELECT *` row shape unchanged.
pub const TASK_LIST_IN_PROGRESS_SQL: &str = "
    SELECT * FROM tasks
    WHERE status = 'IN_PROGRESS' AND deleted_at IS NULL
      AND user_id IN (SELECT id FROM users WHERE integration_type = 'google')
";

/// The agenda fill cron's user list: distinct owners of a living task that
/// still needs a place on the agenda. Terminal rows (`COMPLETED`/
/// `DISCARDED`) are excluded — they are never backfilled.
pub const TASK_LIST_USER_IDS_WITH_OPEN_SQL: &str = "
    SELECT DISTINCT user_id FROM tasks
    WHERE deleted_at IS NULL AND status IN ('OPEN', 'PLANNED', 'IN_PROGRESS', 'WAITING')
";

pub const TASK_GET_BY_ID_SQL: &str =
    "SELECT * FROM tasks WHERE id = ? AND deleted_at IS NULL";

/// Plain INSERT (no `ON CONFLICT`): tasks are user-authored, never upserted.
/// The D1 implementation binds the UUID `id`, the timestamps, the hardcoded
/// `status = 'OPEN'`, and the append `sort_order` — `create_task` queries
/// `max(sort_order)+1` (0 on an empty Backlog) and never shifts peers.
pub const TASK_INSERT_SQL: &str = "
    INSERT INTO tasks (id, user_id, title, description, duration_minutes, priority, difficulty, status, sort_order, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
";

/// The cross-column peer shift: every living task of the user in `status`
/// ranked at or after `from_inclusive` moves up one. `updated_at` is left
/// alone on purpose — re-ranking is a position change, not a content update.
pub const TASK_SHIFT_SORT_ORDER_SQL: &str = "
    UPDATE tasks
    SET sort_order = sort_order + 1
    WHERE user_id = ? AND status = ? AND deleted_at IS NULL AND sort_order >= ?
";

/// Signed peer shift over `[from_inclusive, to_inclusive]` (`delta` +1 up,
/// -1 down) — the move endpoint's same-column neighbor reorder. The bounds
/// keep the moving card out of its own shift: front drags shift `[new, old)`
/// up, back drags shift `(old, new]` down. `updated_at` is left alone, same
/// as `TASK_SHIFT_SORT_ORDER_SQL`.
pub const TASK_SHIFT_SORT_ORDER_RANGE_SQL: &str = "
    UPDATE tasks
    SET sort_order = sort_order + ?
    WHERE user_id = ? AND status = ? AND deleted_at IS NULL AND sort_order >= ? AND sort_order <= ?
";

/// Sets the task's board rank on a living row. No `status`, no `updated_at`:
/// placement is a position change, not a content update.
pub const TASK_SET_SORT_ORDER_SQL: &str =
    "UPDATE tasks SET sort_order = ? WHERE id = ? AND deleted_at IS NULL";

/// The highest living `sort_order` in the user's `status` pile — the append
/// target behind `create_task` and the no-drop `/move` (which binds its own
/// id to the `id != ?` filter so the mover's leftover rank never inflates
/// its own append target; `create_task` binds an empty string, which never
/// matches a UUID). `LIMIT 1` over `MAX()` so an empty pile reads as `None`
/// via `first()`, matching the other get-by-id queries.
pub const TASK_MAX_SORT_ORDER_SQL: &str = "
    SELECT sort_order FROM tasks
    WHERE user_id = ? AND status = ? AND deleted_at IS NULL AND id != ?
    ORDER BY sort_order DESC
    LIMIT 1
";

/// Partial update: NULL binds leave the column unchanged (`COALESCE`). Status
/// is intentionally not updatable — slice 4 adds the status transitions. The
/// D1 implementation binds `D1Type::Null` for `None` fields; the service
/// validates values before this runs, so invalid priorities/empty titles never
/// reach the DB.
pub const TASK_UPDATE_SQL: &str = "
    UPDATE tasks SET
        title = COALESCE(?, title),
        description = COALESCE(?, description),
        duration_minutes = COALESCE(?, duration_minutes),
        priority = COALESCE(?, priority),
        difficulty = COALESCE(?, difficulty),
        updated_at = ?
    WHERE id = ? AND deleted_at IS NULL
";

/// SOFT delete: stamps `deleted_at`, keeping the row's data for audit.
pub const TASK_DELETE_SQL: &str =
    "UPDATE tasks SET deleted_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL";

/// Timer transitions only (slice 4): `status` is deliberately not part of the
/// public `TASK_UPDATE_SQL`; this statement is the repo's internal status
/// channel, called by the service's start/stop/pause/complete/discard.
pub const TASK_SET_STATUS_SQL: &str =
    "UPDATE tasks SET status = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL";

/// Append-only audit insert: the D1 implementation binds the UUID `id`, the
/// timestamps, and NULLs for absent `calendar_id`/`google_event_id`.
pub const TASK_LOG_INSERT_SQL: &str = "
    INSERT INTO task_logs (id, task_id, user_id, type, at, calendar_id, google_event_id, created_at)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?)
";

/// The exit verbs' event identity: the task's newest **event-bearing** row —
/// a `started` (the timer's original chapter), `focused`, or `unfocused` log
/// (slice 3 focus segments all land here too — the exit verbs and the
/// elongate cron follow the newest segment automatically) that carries a
/// non-empty `google_event_id`. Terminal/in-between rows (`stopped`, …) never
/// point at an event, so they are skipped (the `type` column is TEXT, so the
/// literal list needs no quote gymnastics; ties by `created_at` keep the D1
/// insertion order).
pub const TASK_LOG_LATEST_STARTED_BY_TASK_ID_SQL: &str = "
    SELECT * FROM task_logs
    WHERE task_id = ? AND type IN ('started', 'focused', 'unfocused')
      AND google_event_id IS NOT NULL AND google_event_id != ''
    ORDER BY at DESC, created_at DESC
    LIMIT 1
";
// ──────────────────────────────────────────
// Routine SQL (ADR 0004)
// ──────────────────────────────────────────

/// Living routines for the user in standing order (`sort_order`, ties by
/// creation time) — the agenda seed order.
pub const ROUTINE_LIST_BY_USER_ID_SQL: &str =
    "SELECT * FROM routines WHERE user_id = ? AND deleted_at IS NULL ORDER BY sort_order ASC, created_at ASC";

pub const ROUTINE_GET_BY_ID_SQL: &str =
    "SELECT * FROM routines WHERE id = ? AND deleted_at IS NULL";

/// Plain INSERT (no `ON CONFLICT`): routines are user-authored, never upserted.
/// The D1 implementation binds the UUID `id` and the timestamps; `rrule`
/// arrives as the two-line recurrence blob (DTSTART + RRULE).
pub const ROUTINE_INSERT_SQL: &str = "
    INSERT INTO routines
        (id, user_id, title, description, estimated_minutes, rrule, sort_order, lead_days, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
";

/// Partial update: NULL binds leave the column unchanged (`COALESCE`). The
/// statement itself never touches materialized occurrences; when the service
/// sees a changed `rrule` it reconciles the future rows around it (untouched
/// ones only). The D1 implementation binds `D1Type::Null` for `None` fields.
pub const ROUTINE_UPDATE_SQL: &str = "
    UPDATE routines SET
        title = COALESCE(?, title),
        description = COALESCE(?, description),
        estimated_minutes = COALESCE(?, estimated_minutes),
        rrule = COALESCE(?, rrule),
        sort_order = COALESCE(?, sort_order),
        lead_days = COALESCE(?, lead_days),
        updated_at = ?
    WHERE id = ? AND deleted_at IS NULL
";

/// SOFT delete: stamps `deleted_at`, keeping the row's data for audit. The
/// statement never touches `routine_occurrences` — the service hard-deletes
/// this routine's untouched future rows separately.
pub const ROUTINE_DELETE_SQL: &str =
    "UPDATE routines SET deleted_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL";

/// The highest living standing rank — the append target behind
/// `create_routine` (`max + 1`, or 0 on an empty pile). `LIMIT 1` over `MAX()`
/// so an empty pile reads as `None` via `first()`.
pub const ROUTINE_MAX_SORT_ORDER_SQL: &str = "
    SELECT sort_order FROM routines
    WHERE user_id = ? AND deleted_at IS NULL
    ORDER BY sort_order DESC
    LIMIT 1
";

/// Binds: sort_order, updated_at, user_id, id (4).
/// Living rows of this user only. Rank + `updated_at`; no other column.
pub const ROUTINE_SET_SORT_ORDER_SQL: &str = "
    UPDATE routines SET sort_order = ?, updated_at = ?
    WHERE user_id = ? AND id = ? AND deleted_at IS NULL
";

/// The agenda fill cron's user list: distinct owners of a living routine.
/// `DISTINCT` because a user owns many routines; the caller sorts and dedups
/// against the task-side list.
pub const ROUTINE_LIST_USER_IDS_WITH_LIVING_SQL: &str = "
    SELECT DISTINCT user_id FROM routines WHERE deleted_at IS NULL
";

/// `list_by_ids_including_deleted` binds 1 id per row → up to 100 ids per
/// statement (the same D1 parameter budget as occurrence `list_by_ids`).
pub const ROUTINE_LIST_BY_IDS_CHUNK_SIZE: usize = 100;

/// Builds a `SELECT * FROM routines WHERE id IN (…)` statement for one chunk
/// of ids (non-empty and ≤ `ROUTINE_LIST_BY_IDS_CHUNK_SIZE`) — the range
/// read's deleted-routine history lookup. Deliberately NO `deleted_at`
/// filter: the caller only asks for ids already loaded from this user's
/// occurrences, and a deleted routine must still lend its display fields to
/// its done/skipped history. Returns `(sql, args)` with every arg a string
/// (bound as `D1Type::Text`).
pub fn build_routine_list_by_ids_sql(ids: &[String]) -> (String, Vec<String>) {
    assert!(!ids.is_empty(), "routine id list must not be empty");
    assert!(
        ids.len() <= ROUTINE_LIST_BY_IDS_CHUNK_SIZE,
        "routine id list exceeds {ROUTINE_LIST_BY_IDS_CHUNK_SIZE} ids"
    );
    let placeholders: Vec<&str> = ids.iter().map(|_| "?").collect();
    let sql = format!("SELECT * FROM routines WHERE id IN ({})", placeholders.join(","));
    (sql, ids.to_vec())
}

// ──────────────────────────────────────────
// Occurrence SQL (ADR 0004)
// ──────────────────────────────────────────

/// Reads carry no `deleted_at` filter: `routine_occurrences` has none (skip
/// is the decline; the routine's own soft-delete is checked by the service).
pub const OCCURRENCE_GET_BY_ID_SQL: &str = "SELECT * FROM routine_occurrences WHERE id = ?";

pub const OCCURRENCE_GET_BY_ROUTINE_AND_DATE_SQL: &str =
    "SELECT * FROM routine_occurrences WHERE routine_id = ? AND local_date = ?";

pub const OCCURRENCE_LIST_BY_USER_AND_DATE_SQL: &str =
    "SELECT * FROM routine_occurrences WHERE user_id = ? AND local_date = ?";

/// The agenda fill's one horizon read: every occurrence of the user inside the
/// inclusive `[from, to]` civil-date window, oldest first. No `deleted_at`
/// filter (the table has none); `YYYY-MM-DD` sorts chronologically, so the
/// string comparison *is* the date comparison.
pub const OCCURRENCE_LIST_BY_USER_AND_DATE_RANGE_SQL: &str = "
    SELECT * FROM routine_occurrences
    WHERE user_id = ? AND local_date >= ? AND local_date <= ?
    ORDER BY local_date ASC, created_at ASC
";

/// Idempotent ensure (seed-on-GET): `OR IGNORE` absorbs the `UNIQUE
/// (routine_id, local_date)` race — the D1 implementation re-reads the row
/// afterwards, so callers get the existing occurrence on a duplicate instead
/// of a constraint error. `title`/`status` take the schema defaults (NULL /
/// 'pending'); seeding copies no title, inheritance stays live.
pub const OCCURRENCE_INSERT_SQL: &str = "
    INSERT OR IGNORE INTO routine_occurrences
        (id, routine_id, user_id, local_date, title, status, created_at, updated_at)
    VALUES (?, ?, ?, ?, NULL, 'pending', ?, ?)
";

/// Writes the title override; binding `NULL` clears it back to inheritance.
/// No `deleted_at` filter — the table has none.
pub const OCCURRENCE_UPDATE_TITLE_SQL: &str =
    "UPDATE routine_occurrences SET title = ?, updated_at = ? WHERE id = ?";

/// Stores the one-shot log's ids on the occurrence (slice 6 — `/start`).
/// No `deleted_at` filter — the table has none.
pub const OCCURRENCE_SET_EVENT_IDS_SQL: &str =
    "UPDATE routine_occurrences SET calendar_id = ?, google_event_id = ?, updated_at = ? WHERE id = ?";

/// Clears the one-shot log's ids on the occurrence (`/reopen`, `/pause`). Literal NULLs
/// — never bound empty strings. No `deleted_at` filter — the table has none.
pub const OCCURRENCE_CLEAR_EVENT_IDS_SQL: &str =
    "UPDATE routine_occurrences SET calendar_id = NULL, google_event_id = NULL, updated_at = ? WHERE id = ?";

/// Occurrence status transitions (start/pause/complete/skip/reopen). No `deleted_at` filter.
pub const OCCURRENCE_SET_STATUS_SQL: &str =
    "UPDATE routine_occurrences SET status = ?, updated_at = ? WHERE id = ?";

/// The elongate cron's occurrence work list (slice 6): every `in_progress`
/// occurrence that actually has a chip. Rows without ids are never recreated
/// here — a start stores both ids together, so a missing one means the row
/// never started (or the ids were lost) and there is nothing to grow.
///
/// The `integration_type` subquery (ADR 0012) keeps standalone users out: a
/// standalone chip has no Google event to elongate. A subquery (not a join)
/// keeps the `SELECT *` row shape unchanged.
pub const OCCURRENCE_LIST_IN_PROGRESS_SQL: &str = "
    SELECT * FROM routine_occurrences
    WHERE status = 'in_progress'
      AND calendar_id IS NOT NULL AND calendar_id != ''
      AND google_event_id IS NOT NULL AND google_event_id != ''
      AND user_id IN (SELECT id FROM users WHERE integration_type = 'google')
";

/// `routine_occurrences` insert binds 6 columns per row (`id`, `routine_id`,
/// `user_id`, `local_date`, and `created_at`/`updated_at` — `title`/`status`
/// are literal schema defaults) → max 16 rows per statement under D1's 100
/// bound-parameter limit.
pub const OCCURRENCE_INSERT_COL_COUNT: usize = 6;
pub const OCCURRENCE_INSERT_CHUNK_SIZE: usize = 100 / OCCURRENCE_INSERT_COL_COUNT; // 16

/// `list_by_ids` binds 1 id per row → up to 100 ids per statement.
pub const OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE: usize = 100;

/// Builds a multi-row `INSERT OR IGNORE` statement for one chunk of
/// occurrences (non-empty and ≤ `OCCURRENCE_INSERT_CHUNK_SIZE`). `ids`
/// supplies the new UUID for each row and must match `rows.len()` — the D1
/// implementation generates them (api-core stays free of a UUID dependency).
/// Reuses `OCCURRENCE_INSERT_SQL`'s column/value template (`title NULL`,
/// `status 'pending'`), repeating the VALUES tuple. Returns `(sql, args)`
/// where every arg is a string; the D1 implementation binds them as
/// `D1Type::Text`.
pub fn build_occurrence_insert_sql(
    rows: &[NewRoutineOccurrence],
    now_rfc3339: &str,
    ids: Vec<String>,
) -> (String, Vec<String>) {
    assert!(!rows.is_empty(), "occurrence insert chunk must not be empty");
    assert!(
        rows.len() <= OCCURRENCE_INSERT_CHUNK_SIZE,
        "occurrence insert chunk exceeds {OCCURRENCE_INSERT_CHUNK_SIZE} rows"
    );
    assert_eq!(rows.len(), ids.len(), "one id per occurrence required");

    let mut sql = String::from(
        "INSERT OR IGNORE INTO routine_occurrences
        (id, routine_id, user_id, local_date, title, status, created_at, updated_at)
        VALUES ",
    );
    let mut args: Vec<String> = Vec::with_capacity(rows.len() * OCCURRENCE_INSERT_COL_COUNT);
    for (index, (row, id)) in rows.iter().zip(ids).enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?,NULL,'pending',?,?)");
        args.extend([
            id,
            row.routine_id.clone(),
            row.user_id.clone(),
            row.local_date.clone(),
            now_rfc3339.to_string(),
            now_rfc3339.to_string(),
        ]);
    }
    (sql, args)
}

/// Builds a `SELECT * FROM routine_occurrences WHERE id IN (…)` statement for
/// one chunk of ids (non-empty and ≤ `OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE`) —
/// the batch embed source for an agenda read. No `deleted_at` filter (the
/// table has none). Returns `(sql, args)` with every arg a string (bound as
/// `D1Type::Text`).
pub fn build_occurrence_list_by_ids_sql(ids: &[String]) -> (String, Vec<String>) {
    assert!(!ids.is_empty(), "occurrence id list must not be empty");
    assert!(
        ids.len() <= OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE,
        "occurrence id list exceeds {OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE} ids"
    );
    let placeholders: Vec<&str> = ids.iter().map(|_| "?").collect();
    let sql = format!("SELECT * FROM routine_occurrences WHERE id IN ({})", placeholders.join(","));
    (sql, ids.to_vec())
}

/// Builds a `DELETE FROM routine_occurrences WHERE id IN (…)` statement for
/// one chunk of ids (non-empty and ≤ `OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE`) —
/// the agenda fill's reconcile. `agenda_items` rows are NOT touched here: the
/// caller deletes each removed occurrence's membership itself. Returns
/// `(sql, args)` with every arg a string (bound as `D1Type::Text`).
pub fn build_occurrence_delete_by_ids_sql(ids: &[String]) -> (String, Vec<String>) {
    assert!(!ids.is_empty(), "occurrence id list must not be empty");
    assert!(
        ids.len() <= OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE,
        "occurrence id list exceeds {OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE} ids"
    );
    let placeholders: Vec<&str> = ids.iter().map(|_| "?").collect();
    let sql = format!("DELETE FROM routine_occurrences WHERE id IN ({})", placeholders.join(","));
    (sql, ids.to_vec())
}

// ──────────────────────────────────────────
// Agenda item SQL (ADR 0004)
// ──────────────────────────────────────────

/// The user's items for a date in pile order — the response order. Ties by
/// creation keep the seed append order deterministic.
pub const AGENDA_ITEM_LIST_BY_USER_AND_DATE_SQL: &str =
    "SELECT * FROM agenda_items WHERE user_id = ? AND local_date = ? ORDER BY sort_order ASC, created_at ASC";

/// The range read's page: an inclusive `[from, to]` civil-date window in
/// stream order — `local_date` first, then the same intra-day tie-break as
/// the single-date pile. The stream pages several days at once, so the day is
/// part of the sort key.
pub const AGENDA_ITEM_LIST_BY_USER_AND_DATE_RANGE_SQL: &str = "
    SELECT * FROM agenda_items
    WHERE user_id = ? AND local_date >= ? AND local_date <= ?
    ORDER BY local_date ASC, sort_order ASC, created_at ASC
";

/// The stream's back-scroll floor: `MIN(local_date)` over all of the user's
/// rows — no kind/pending/orphan filter (whatever exists is what the browser
/// can scroll back to). An empty set yields one row with NULL.
pub const AGENDA_ITEM_MIN_LOCAL_DATE_SQL: &str = "
    SELECT MIN(local_date) AS local_date FROM agenda_items WHERE user_id = ?
";

/// The stream anchor: the oldest past date that still holds a pending item.
/// One query, never a history load — the pending predicate is a pair of
/// `EXISTS` probes (a living task, or a live occurrence of a living routine),
/// so orphans and terminal states fall out. `MIN()` over no match → NULL.
pub const AGENDA_ITEM_OLDEST_PENDING_LOCAL_DATE_BEFORE_SQL: &str = "
    SELECT MIN(a.local_date) AS local_date
    FROM agenda_items a
    WHERE a.user_id = ?
      AND a.local_date < ?
      AND (
        (a.kind = 'task' AND EXISTS (
          SELECT 1 FROM tasks t
          WHERE t.id = a.ref_id
            AND t.user_id = a.user_id
            AND t.deleted_at IS NULL
            AND t.status IN ('OPEN', 'PLANNED', 'IN_PROGRESS', 'WAITING')
        ))
        OR (a.kind = 'occurrence' AND EXISTS (
          SELECT 1 FROM routine_occurrences o
          JOIN routines r ON r.id = o.routine_id
          WHERE o.id = a.ref_id
            AND o.user_id = a.user_id
            AND o.status IN ('pending', 'in_progress')
            AND r.deleted_at IS NULL
        ))
      )
";

pub const AGENDA_ITEM_GET_BY_ID_SQL: &str = "SELECT * FROM agenda_items WHERE id = ?";

pub const AGENDA_ITEM_GET_BY_KEY_SQL: &str =
    "SELECT * FROM agenda_items WHERE user_id = ? AND local_date = ? AND kind = ? AND ref_id = ?";

/// The seed's "no membership anywhere" read: any item of `kind` referencing
/// `ref_id` for the user, on ANY date. An occurrence rescheduled to another
/// day keeps its membership row there, so a GET on its rule date must not
/// re-attach it.
pub const AGENDA_ITEM_GET_BY_REF_SQL: &str =
    "SELECT * FROM agenda_items WHERE user_id = ? AND kind = ? AND ref_id = ? LIMIT 1";

/// Idempotent ensure: `OR IGNORE` absorbs the `UNIQUE (user_id, local_date,
/// kind, ref_id)` race — a duplicate returns the existing row (its stored
/// sort_order wins; an add never reshuffles).
pub const AGENDA_ITEM_INSERT_SQL: &str = "
    INSERT OR IGNORE INTO agenda_items
        (id, user_id, local_date, kind, ref_id, sort_order, created_at, updated_at)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?)
";

/// HARD delete (unpin): membership is a subscription, not a domain entity.
pub const AGENDA_ITEM_DELETE_SQL: &str = "DELETE FROM agenda_items WHERE id = ?";

/// HARD delete by membership identity: **every** row of `kind` referencing
/// `ref_id` for the user — never `LIMIT 1`. Deleting the task drops its
/// agenda row(s); no matching row is not an error.
pub const AGENDA_ITEM_DELETE_BY_REF_SQL: &str =
    "DELETE FROM agenda_items WHERE user_id = ? AND kind = ? AND ref_id = ?";

/// `delete_by_refs` binds 2 fixed args (`user_id`, `kind`) plus 1 id per ref →
/// max 98 refs per statement (2 + 98 = 100), the same budget as
/// `list_by_refs`.
pub const AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE: usize = 98;

/// Highest rank in the user's date pile — the append target (`max+1`, else
/// 0). `LIMIT 1` over `MAX()` so an empty pile reads as `None` via `first()`.
pub const AGENDA_ITEM_MAX_SORT_ORDER_SQL: &str = "
    SELECT sort_order FROM agenda_items
    WHERE user_id = ? AND local_date = ?
    ORDER BY sort_order DESC
    LIMIT 1
";

/// Sets the item's pile rank. No `updated_at`: placement is a position
/// change, not a content update (same spirit as `TASK_SET_SORT_ORDER_SQL`).
pub const AGENDA_ITEM_SET_SORT_ORDER_SQL: &str =
    "UPDATE agenda_items SET sort_order = ? WHERE id = ?";

/// Relocates the item to another date at a new rank (reschedule). No
/// `updated_at`: a slot move is a placement change, not a content update.
pub const AGENDA_ITEM_SET_LOCAL_DATE_SQL: &str =
    "UPDATE agenda_items SET local_date = ?, sort_order = ? WHERE id = ?";

/// The reorder's neighbor shift: every peer of the user's date pile ranked at
/// or after `from_rank` moves by `delta` (+1 up, -1 down). `updated_at` is
/// left alone on purpose, same as `TASK_SHIFT_SORT_ORDER_SQL`.
pub const AGENDA_ITEM_SHIFT_SORT_ORDER_SQL: &str = "
    UPDATE agenda_items
    SET sort_order = sort_order + ?
    WHERE user_id = ? AND local_date = ? AND sort_order >= ?
";

/// `agenda_items` insert binds 8 columns per row (`id`, `user_id`,
/// `local_date`, `kind`, `ref_id`, `sort_order`, and `created_at`/`updated_at`)
/// → max 12 rows per statement under D1's 100 bound-parameter limit.
pub const AGENDA_ITEM_INSERT_COL_COUNT: usize = 8;
pub const AGENDA_ITEM_INSERT_CHUNK_SIZE: usize = 100 / AGENDA_ITEM_INSERT_COL_COUNT; // 12

/// `list_by_refs` binds 2 fixed args (`user_id`, `kind`) plus 1 id per ref →
/// max 98 refs per statement (2 + 98 = 100).
pub const AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE: usize = 98;

/// Builds a multi-row `INSERT OR IGNORE` statement for one chunk of agenda
/// items (non-empty and ≤ `AGENDA_ITEM_INSERT_CHUNK_SIZE`). `ids` supplies the
/// new UUID for each row and must match `rows.len()` — the D1 implementation
/// generates them (api-core stays free of a UUID dependency). Reuses
/// `AGENDA_ITEM_INSERT_SQL`'s column template, repeating the VALUES tuple.
/// Returns `(sql, args)` where every arg is a string (`sort_order` included —
/// the column's INTEGER affinity coerces it); the D1 implementation binds them
/// as `D1Type::Text`.
pub fn build_agenda_item_insert_sql(
    rows: &[NewAgendaItem],
    now_rfc3339: &str,
    ids: Vec<String>,
) -> (String, Vec<String>) {
    assert!(!rows.is_empty(), "agenda item insert chunk must not be empty");
    assert!(
        rows.len() <= AGENDA_ITEM_INSERT_CHUNK_SIZE,
        "agenda item insert chunk exceeds {AGENDA_ITEM_INSERT_CHUNK_SIZE} rows"
    );
    assert_eq!(rows.len(), ids.len(), "one id per agenda item required");

    let mut sql = String::from(
        "INSERT OR IGNORE INTO agenda_items
        (id, user_id, local_date, kind, ref_id, sort_order, created_at, updated_at)
        VALUES ",
    );
    let mut args: Vec<String> = Vec::with_capacity(rows.len() * AGENDA_ITEM_INSERT_COL_COUNT);
    for (index, (row, id)) in rows.iter().zip(ids).enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?,?,?,?,?)");
        args.extend([
            id,
            row.user_id.clone(),
            row.local_date.clone(),
            row.kind.clone(),
            row.ref_id.clone(),
            row.sort_order.to_string(),
            now_rfc3339.to_string(),
            now_rfc3339.to_string(),
        ]);
    }
    (sql, args)
}

/// Builds a `SELECT * FROM agenda_items WHERE user_id = ? AND kind = ? AND
/// ref_id IN (…)` statement for one chunk of refs (non-empty and ≤
/// `AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE`) — the batched "no membership
/// anywhere" read plus the hydrate's resolved-ref batch. Deliberately NO
/// `local_date` filter: rescheduled rows live on other dates and must still
/// match. Returns `(sql, args)` with every arg a string (bound as
/// `D1Type::Text`); `args[0]`/`args[1]` are `user_id`/`kind`.
pub fn build_agenda_item_list_by_refs_sql(
    user_id: &str,
    kind: &str,
    ref_ids: &[String],
) -> (String, Vec<String>) {
    assert!(!ref_ids.is_empty(), "agenda ref list must not be empty");
    assert!(
        ref_ids.len() <= AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE,
        "agenda ref list exceeds {AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE} refs"
    );
    let placeholders: Vec<&str> = ref_ids.iter().map(|_| "?").collect();
    let sql = format!(
        "SELECT * FROM agenda_items WHERE user_id = ? AND kind = ? AND ref_id IN ({})",
        placeholders.join(",")
    );
    let mut args = Vec::with_capacity(ref_ids.len() + 2);
    args.push(user_id.to_string());
    args.push(kind.to_string());
    args.extend(ref_ids.iter().cloned());
    (sql, args)
}

/// Builds a `DELETE FROM agenda_items WHERE user_id = ? AND kind = ? AND
/// ref_id IN (…)` statement for one chunk of refs (non-empty and ≤
/// [`AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE`]) — the reconcile's batched drop of
/// the pruned occurrences' memberships. Deliberately NO `local_date` filter:
/// the membership row lives on whatever date the occurrence was placed.
/// Returns `(sql, args)` with every arg a string (bound as `D1Type::Text`);
/// `args[0]`/`args[1]` are `user_id`/`kind`.
pub fn build_agenda_item_delete_by_refs_sql(
    user_id: &str,
    kind: &str,
    ref_ids: &[String],
) -> (String, Vec<String>) {
    assert!(!ref_ids.is_empty(), "agenda ref list must not be empty");
    assert!(
        ref_ids.len() <= AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE,
        "agenda ref list exceeds {AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE} refs"
    );
    let placeholders: Vec<&str> = ref_ids.iter().map(|_| "?").collect();
    let sql = format!(
        "DELETE FROM agenda_items WHERE user_id = ? AND kind = ? AND ref_id IN ({})",
        placeholders.join(",")
    );
    let mut args = Vec::with_capacity(ref_ids.len() + 2);
    args.push(user_id.to_string());
    args.push(kind.to_string());
    args.extend(ref_ids.iter().cloned());
    (sql, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_reads_filter_soft_deleted_rows() {
        assert!(USER_GET_BY_ID_SQL.contains("deleted_at IS NULL"), "{USER_GET_BY_ID_SQL}");
        assert!(USER_GET_BY_GOOGLE_ID_SQL.contains("deleted_at IS NULL"));
        assert!(TOKEN_GET_BY_USER_ID_SQL.contains("deleted_at IS NULL"));
        assert!(CALENDAR_LIST_BY_USER_ID_SQL.contains("deleted_at IS NULL"));
        assert!(CALENDAR_LIST_SYNC_ENABLED_SQL.contains("deleted_at IS NULL"));
        assert!(CALENDAR_GET_BY_ID_SQL.contains("deleted_at IS NULL"));
        assert!(CALENDAR_GET_BY_GOOGLE_CAL_ID_SQL.contains("deleted_at IS NULL"));
        assert!(EVENT_GET_BY_ID_SQL.contains("deleted_at IS NULL"));
        assert!(EVENT_LIST_BY_USER_ID_AND_TIME_RANGE_SQL.contains("deleted_at IS NULL"));
    }

    #[test]
    fn user_set_focused_task_id_writes_pointer_and_filters_deleted() {
        assert!(
            USER_SET_FOCUSED_TASK_ID_SQL.contains("focused_task_id = ?"),
            "{USER_SET_FOCUSED_TASK_ID_SQL}"
        );
        assert!(
            USER_SET_FOCUSED_TASK_ID_SQL.contains("deleted_at IS NULL"),
            "{USER_SET_FOCUSED_TASK_ID_SQL}"
        );
    }

    #[test]
    fn token_delete_is_soft_not_hard() {
        assert!(TOKEN_DELETE_SQL.starts_with("UPDATE"), "{TOKEN_DELETE_SQL}");
        assert!(TOKEN_DELETE_SQL.contains("SET deleted_at = ?"), "{TOKEN_DELETE_SQL}");
        assert!(!TOKEN_DELETE_SQL.contains("DELETE FROM"), "{TOKEN_DELETE_SQL}");
    }

    #[test]
    fn token_upsert_preserves_existing_refresh_token() {
        assert!(
            TOKEN_UPSERT_SQL.contains(
                "COALESCE(NULLIF(excluded.refresh_token, ''), google_oauth_tokens.refresh_token)"
            ),
            "{TOKEN_UPSERT_SQL}"
        );
    }

    #[test]
    fn upserts_resurrect_soft_deleted_rows() {
        assert!(USER_UPSERT_SQL.contains("deleted_at = NULL"), "{USER_UPSERT_SQL}");
        assert!(TOKEN_UPSERT_SQL.contains("deleted_at = NULL"), "{TOKEN_UPSERT_SQL}");
        assert!(CALENDAR_UPSERT_SQL.contains("deleted_at = NULL"), "{CALENDAR_UPSERT_SQL}");
    }

    #[test]
    fn task_list_reads_filter_soft_deleted_rows_and_order_by_sort_then_name() {
        assert!(TASK_LIST_LIST_BY_USER_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_LIST_LIST_BY_USER_ID_SQL);
        let order_start = TASK_LIST_LIST_BY_USER_ID_SQL
            .find("ORDER BY")
            .expect("has ORDER BY");
        assert_eq!(
            &TASK_LIST_LIST_BY_USER_ID_SQL[order_start..],
            "ORDER BY sort_order ASC, name ASC"
        );
        assert!(TASK_LIST_GET_BY_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_LIST_GET_BY_ID_SQL);
        assert!(TASK_LIST_COUNT_BY_USER_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_LIST_COUNT_BY_USER_ID_SQL);
    }

    #[test]
    fn task_list_insert_binds_all_columns() {
        assert!(TASK_LIST_INSERT_SQL.contains("INSERT INTO task_lists"), "{}", TASK_LIST_INSERT_SQL);
        assert!(!TASK_LIST_INSERT_SQL.contains("ON CONFLICT"), "{}", TASK_LIST_INSERT_SQL);
        assert_eq!(
            TASK_LIST_INSERT_SQL.matches('?').count(),
            7,
            "one placeholder per column: {}",
            TASK_LIST_INSERT_SQL
        );
    }

    #[test]
    fn task_list_update_uses_coalesce_for_partial_updates() {
        let sql = TASK_LIST_UPDATE_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("COALESCE(?, name)"), "{sql}");
        assert!(sql.contains("COALESCE(?, color)"), "{sql}");
        assert!(sql.contains("COALESCE(?, sort_order)"), "{sql}");
        assert!(sql.contains("WHERE id = ? AND deleted_at IS NULL"), "{sql}");
    }

    #[test]
    fn task_list_delete_is_soft_not_hard() {
        assert!(TASK_LIST_DELETE_SQL.starts_with("UPDATE"), "{}", TASK_LIST_DELETE_SQL);
        assert!(TASK_LIST_DELETE_SQL.contains("SET deleted_at = ?"), "{}", TASK_LIST_DELETE_SQL);
        assert!(!TASK_LIST_DELETE_SQL.contains("DELETE FROM"), "{}", TASK_LIST_DELETE_SQL);
    }

    #[test]
    fn task_list_root_category_guard_filters_living_roots() {
        let sql = TASK_LIST_COUNT_ROOT_CATEGORIES_SQL;
        assert!(sql.contains("list_id = ?"), "{sql}");
        assert!(sql.contains("parent_id IS NULL"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
    }

    #[test]
    fn task_category_reads_filter_soft_deleted_rows_and_order_by_sort_then_title() {
        assert!(TASK_CATEGORY_LIST_BY_USER_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_CATEGORY_LIST_BY_USER_ID_SQL);
        let order_start = TASK_CATEGORY_LIST_BY_USER_ID_SQL
            .find("ORDER BY")
            .expect("has ORDER BY");
        assert_eq!(
            &TASK_CATEGORY_LIST_BY_USER_ID_SQL[order_start..],
            "ORDER BY sort_order ASC, title ASC"
        );
        assert!(TASK_CATEGORY_GET_BY_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_CATEGORY_GET_BY_ID_SQL);
        assert!(TASK_CATEGORY_COUNT_BY_USER_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_CATEGORY_COUNT_BY_USER_ID_SQL);
        assert!(TASK_CATEGORY_GET_UNTRACKED_SQL.contains("deleted_at IS NULL"), "{}", TASK_CATEGORY_GET_UNTRACKED_SQL);
    }

    #[test]
    fn task_category_insert_binds_all_13_columns() {
        assert!(TASK_CATEGORY_INSERT_SQL.contains("INSERT INTO task_categories"), "{}", TASK_CATEGORY_INSERT_SQL);
        assert!(!TASK_CATEGORY_INSERT_SQL.contains("ON CONFLICT"), "{}", TASK_CATEGORY_INSERT_SQL);
        assert_eq!(
            TASK_CATEGORY_INSERT_SQL.matches('?').count(),
            13,
            "one placeholder per column: {}",
            TASK_CATEGORY_INSERT_SQL
        );
        for column in [
            "id", "user_id", "list_id", "parent_id", "title", "slug", "color",
            "is_productive", "google_calendar_id", "sort_order",
            "is_untracked", "created_at", "updated_at",
        ] {
            assert!(TASK_CATEGORY_INSERT_SQL.contains(column), "missing {column}");
        }
    }

    #[test]
    fn task_category_update_uses_coalesce_and_nulls_list_id_on_reparent() {
        let sql = TASK_CATEGORY_UPDATE_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("COALESCE(?, title)"), "{sql}");
        assert!(sql.contains("COALESCE(?, parent_id)"), "{sql}");
        assert!(sql.contains("COALESCE(?, list_id)"), "{sql}");
        assert!(sql.contains("CASE WHEN ? IS NOT NULL THEN NULL"), "{sql}");
        assert!(sql.contains("WHERE id = ? AND deleted_at IS NULL"), "{sql}");
        // 10 mutable/now bindings + the id: nothing else.
        assert_eq!(sql.matches('?').count(), 11, "{sql}");
    }

    #[test]
    fn task_category_delete_is_soft_not_hard() {
        assert!(TASK_CATEGORY_DELETE_SQL.starts_with("UPDATE"), "{}", TASK_CATEGORY_DELETE_SQL);
        assert!(TASK_CATEGORY_DELETE_SQL.contains("SET deleted_at = ?"), "{}", TASK_CATEGORY_DELETE_SQL);
        assert!(!TASK_CATEGORY_DELETE_SQL.contains("DELETE FROM"), "{}", TASK_CATEGORY_DELETE_SQL);
    }

    #[test]
    fn task_category_children_guard_filters_living_children() {
        let sql = TASK_CATEGORY_COUNT_CHILDREN_SQL;
        assert!(sql.contains("parent_id = ?"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
    }

    #[test]
    fn task_category_untracked_query_scopes_user_and_flag() {
        let sql = TASK_CATEGORY_GET_UNTRACKED_SQL;
        assert!(sql.contains("user_id = ?"), "{sql}");
        assert!(sql.contains("is_untracked = 1"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
        assert!(sql.contains("LIMIT 1"), "{sql}");
    }

    #[test]
    fn task_category_patterns_are_hard_deleted_and_replaced_in_order() {
        assert!(TASK_CATEGORY_PATTERNS_DELETE_SQL.starts_with("DELETE FROM"), "{}", TASK_CATEGORY_PATTERNS_DELETE_SQL);
        assert!(TASK_CATEGORY_PATTERNS_DELETE_SQL.contains("WHERE category_id = ?"), "{}", TASK_CATEGORY_PATTERNS_DELETE_SQL);
        let insert = TASK_CATEGORY_PATTERNS_INSERT_SQL;
        assert!(insert.contains("INSERT INTO task_category_patterns"), "{insert}");
        assert_eq!(insert.matches('?').count(), 7, "{insert}");
        assert!(TASK_CATEGORY_PATTERNS_LIST_SQL.contains("ORDER BY sort_order ASC"), "{}", TASK_CATEGORY_PATTERNS_LIST_SQL);
    }

    #[test]
    fn task_category_patterns_by_user_join_living_categories() {
        // The bulk list has no user_id column of its own: the JOIN onto
        // task_categories carries the user scope and the soft-delete filter.
        let sql = TASK_CATEGORY_PATTERNS_LIST_BY_USER_ID_SQL;
        assert!(sql.contains("INNER JOIN task_categories c ON c.id = p.category_id"), "{sql}");
        assert!(sql.contains("c.user_id = ?"), "{sql}");
        assert!(sql.contains("c.deleted_at IS NULL"), "{sql}");
        assert!(sql.contains("ORDER BY p.category_id, p.sort_order ASC"), "{sql}");
        assert!(!sql.contains("p.user_id"), "patterns table has no user_id: {sql}");
    }

    #[test]
    fn task_reads_filter_soft_deleted_rows_and_order_by_status_sort_then_created() {
        assert!(TASK_LIST_BY_USER_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_LIST_BY_USER_ID_SQL);
        let order_start = TASK_LIST_BY_USER_ID_SQL
            .find("ORDER BY")
            .expect("has ORDER BY");
        assert_eq!(
            &TASK_LIST_BY_USER_ID_SQL[order_start..],
            "ORDER BY status ASC, sort_order ASC, created_at ASC"
        );
        assert!(TASK_GET_BY_ID_SQL.contains("deleted_at IS NULL"), "{}", TASK_GET_BY_ID_SQL);
    }

    #[test]
    fn task_list_in_progress_filters_status_and_living_rows() {
        // The elongate cron's work list: IN_PROGRESS is a column, not a
        // singleton lock; soft-deleted rows are filtered. It spans all users,
        // but only Google users (ADR 0012): standalone chips are local and
        // have no Google event to elongate.
        let sql = TASK_LIST_IN_PROGRESS_SQL;
        assert!(sql.contains("SELECT * FROM tasks"), "{sql}");
        assert!(sql.contains("status = 'IN_PROGRESS'"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
        assert!(
            sql.contains("user_id IN (SELECT id FROM users WHERE integration_type = 'google')"),
            "must fan out to Google users only: {sql}"
        );
        assert!(
            !sql.contains("user_id = '"),
            "not scoped to a literal user id: {sql}"
        );
        assert!(
            !sql.contains("user_id = ?"),
            "all Google users, not one bound user: {sql}"
        );
        assert_eq!(sql.matches('?').count(), 0, "no binds: {sql}");
    }

    #[test]
    fn user_insert_standalone_is_explicit_and_returns_the_row() {
        let sql = USER_INSERT_STANDALONE_SQL;
        assert!(sql.trim_start().starts_with("INSERT INTO users"), "{sql}");
        assert!(!sql.contains("ON CONFLICT"), "not an upsert: {sql}");
        assert!(sql.contains("'standalone'"), "{sql}");
        assert!(sql.contains("NULL"), "picture starts NULL: {sql}");
        assert!(sql.contains("RETURNING *"), "{sql}");
        for column in [
            "id",
            "google_id",
            "email",
            "name",
            "picture",
            "integration_type",
            "created_at",
            "updated_at",
        ] {
            assert!(sql.contains(column), "missing {column} in {sql}");
        }
        assert_eq!(sql.matches('?').count(), 6, "six binds: {sql}");
    }

    #[test]
    fn local_credential_sql_is_username_scoped_and_never_selects_by_user() {
        let get = LOCAL_CREDENTIAL_GET_BY_USERNAME_SQL;
        assert!(get.starts_with("SELECT * FROM local_credentials"), "{get}");
        assert!(get.contains("username = ?"), "{get}");
        assert_eq!(get.matches('?').count(), 1, "{get}");

        let insert = LOCAL_CREDENTIAL_INSERT_SQL;
        assert!(
            insert.trim_start().starts_with("INSERT INTO local_credentials"),
            "{insert}"
        );
        assert!(!insert.contains("ON CONFLICT"), "duplicates must 409: {insert}");
        for column in [
            "user_id",
            "username",
            "password_hash",
            "created_at",
            "updated_at",
        ] {
            assert!(insert.contains(column), "missing {column} in {insert}");
        }
        assert_eq!(insert.matches('?').count(), 5, "{insert}");

        let update = LOCAL_CREDENTIAL_UPDATE_PASSWORD_SQL;
        assert!(
            update.trim_start().starts_with("UPDATE local_credentials"),
            "{update}"
        );
        assert!(update.contains("password_hash = ?"), "{update}");
        assert!(update.contains("updated_at = ?"), "{update}");
        assert!(update.contains("WHERE user_id = ?"), "{update}");
        assert!(
            !update.contains("username"),
            "the login handle never changes: {update}"
        );
        assert_eq!(update.matches('?').count(), 3, "{update}");
    }

    #[test]
    fn task_insert_binds_all_11_columns_with_status_open() {
        assert!(TASK_INSERT_SQL.contains("INSERT INTO tasks"), "{}", TASK_INSERT_SQL);
        assert!(!TASK_INSERT_SQL.contains("ON CONFLICT"), "{}", TASK_INSERT_SQL);
        assert_eq!(
            TASK_INSERT_SQL.matches('?').count(),
            11,
            "one placeholder per column: {}",
            TASK_INSERT_SQL
        );
        // The status column exists and is not user-bound — the D1 impl binds
        // the literal 'OPEN'.
        assert!(TASK_INSERT_SQL.contains("status"), "{TASK_INSERT_SQL}");
        for column in [
            "id", "user_id", "title", "description", "duration_minutes",
            "priority", "difficulty", "status", "sort_order", "created_at",
            "updated_at",
        ] {
            assert!(TASK_INSERT_SQL.contains(column), "missing {column}");
        }
    }

    #[test]
    fn task_shift_sort_order_shifts_living_peers_without_touching_updated_at() {
        let sql = TASK_SHIFT_SORT_ORDER_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("sort_order = sort_order + 1"), "{sql}");
        assert!(sql.contains("user_id = ?"), "{sql}");
        assert!(sql.contains("status = ?"), "{sql}");
        assert!(sql.contains("sort_order >= ?"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
        assert!(!sql.contains("updated_at"), "peer shifts never bump updated_at: {sql}");
    }

    #[test]
    fn task_set_sort_order_touches_only_rank_on_living_rows() {
        let sql = TASK_SET_SORT_ORDER_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("SET sort_order = ?"), "{sql}");
        assert!(sql.contains("WHERE id = ? AND deleted_at IS NULL"), "{sql}");
        assert!(!sql.contains("status"), "placement never touches status: {sql}");
        assert!(!sql.contains("updated_at"), "placement never bumps updated_at: {sql}");
        assert_eq!(sql.matches('?').count(), 2, "{sql}");
    }

    #[test]
    fn task_shift_sort_order_range_binds_signed_delta_and_both_bounds() {
        let sql = TASK_SHIFT_SORT_ORDER_RANGE_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("sort_order = sort_order + ?"), "{sql}");
        assert!(sql.contains("sort_order >= ? AND sort_order <= ?"), "{sql}");
        assert!(sql.contains("user_id = ?"), "{sql}");
        assert!(sql.contains("status = ?"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
        assert!(!sql.contains("updated_at"), "peer shifts never bump updated_at: {sql}");
        assert_eq!(sql.matches('?').count(), 5, "{sql}");
    }

    #[test]
    fn task_update_uses_coalesce_and_never_touches_status() {
        let sql = TASK_UPDATE_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("COALESCE(?, title)"), "{sql}");
        assert!(sql.contains("COALESCE(?, description)"), "{sql}");
        assert!(sql.contains("COALESCE(?, duration_minutes)"), "{sql}");
        assert!(sql.contains("COALESCE(?, priority)"), "{sql}");
        assert!(sql.contains("COALESCE(?, difficulty)"), "{sql}");
        assert!(!sql.contains("status"), "status is not updatable this slice: {sql}");
        assert!(sql.contains("WHERE id = ? AND deleted_at IS NULL"), "{sql}");
        // 5 COALESCE binds + now + id: nothing else.
        assert_eq!(sql.matches('?').count(), 7, "{sql}");
    }

    #[test]
    fn task_delete_is_soft_not_hard() {
        assert!(TASK_DELETE_SQL.starts_with("UPDATE"), "{}", TASK_DELETE_SQL);
        assert!(TASK_DELETE_SQL.contains("SET deleted_at = ?"), "{}", TASK_DELETE_SQL);
        assert!(!TASK_DELETE_SQL.contains("DELETE FROM"), "{}", TASK_DELETE_SQL);
    }

    #[test]
    fn task_set_status_updates_only_status_on_living_rows() {
        let sql = TASK_SET_STATUS_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("SET status = ?"), "{sql}");
        assert!(sql.contains("updated_at = ?"), "{sql}");
        assert!(sql.contains("WHERE id = ? AND deleted_at IS NULL"), "{sql}");
        assert_eq!(sql.matches('?').count(), 3, "{sql}");
        assert!(!sql.contains("title"), "status transitions only: {sql}");
    }

    #[test]
    fn task_log_insert_binds_all_8_columns() {
        let sql = TASK_LOG_INSERT_SQL;
        assert!(sql.contains("INSERT INTO task_logs"), "{sql}");
        assert!(!sql.contains("ON CONFLICT"), "append-only: {sql}");
        for column in [
            "id",
            "task_id",
            "user_id",
            "type",
            "at",
            "calendar_id",
            "google_event_id",
            "created_at",
        ] {
            assert!(sql.contains(column), "missing {column} in {sql}");
        }
        assert_eq!(sql.matches('?').count(), 8, "{sql}");
    }

    #[test]
    fn task_log_latest_started_query_filters_event_bearing_type_and_takes_newest() {
        let sql = TASK_LOG_LATEST_STARTED_BY_TASK_ID_SQL;
        assert!(sql.contains("SELECT * FROM task_logs"), "{sql}");
        assert!(sql.contains("task_id = ?"), "{sql}");
        // Slice 3: focus segments (`focused`/`unfocused` logs) join `started`
        // as event identity — the exit verbs follow the newest segment.
        assert!(
            sql.contains("type IN ('started', 'focused', 'unfocused')"),
            "only event-bearing types: {sql}"
        );
        assert!(
            sql.contains("google_event_id IS NOT NULL AND google_event_id != ''"),
            "only logs that name an event: {sql}"
        );
        assert!(
            sql.contains("ORDER BY at DESC, created_at DESC"),
            "{sql}"
        );
        assert!(sql.contains("LIMIT 1"), "{sql}");
    }

    #[test]
    fn routine_reads_filter_soft_deleted_rows_and_order_by_standing_sort() {
        assert!(ROUTINE_LIST_BY_USER_ID_SQL.contains("deleted_at IS NULL"), "{}", ROUTINE_LIST_BY_USER_ID_SQL);
        let order_start = ROUTINE_LIST_BY_USER_ID_SQL
            .find("ORDER BY")
            .expect("has ORDER BY");
        assert_eq!(
            &ROUTINE_LIST_BY_USER_ID_SQL[order_start..],
            "ORDER BY sort_order ASC, created_at ASC"
        );
        assert!(ROUTINE_GET_BY_ID_SQL.contains("deleted_at IS NULL"), "{}", ROUTINE_GET_BY_ID_SQL);
    }

    #[test]
    fn routine_insert_binds_all_10_columns() {
        assert!(ROUTINE_INSERT_SQL.contains("INSERT INTO routines"), "{}", ROUTINE_INSERT_SQL);
        assert!(!ROUTINE_INSERT_SQL.contains("ON CONFLICT"), "{}", ROUTINE_INSERT_SQL);
        assert_eq!(
            ROUTINE_INSERT_SQL.matches('?').count(),
            10,
            "one placeholder per column: {}",
            ROUTINE_INSERT_SQL
        );
        for column in [
            "id", "user_id", "title", "description", "estimated_minutes", "rrule",
            "sort_order", "lead_days", "created_at", "updated_at",
        ] {
            assert!(ROUTINE_INSERT_SQL.contains(column), "missing {column}");
        }
        assert!(!ROUTINE_INSERT_SQL.contains("dtstart"), "{}", ROUTINE_INSERT_SQL);
        assert!(!ROUTINE_INSERT_SQL.contains("exdates"), "{}", ROUTINE_INSERT_SQL);
    }

    #[test]
    fn routine_update_uses_coalesce_for_partial_updates() {
        let sql = ROUTINE_UPDATE_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("COALESCE(?, title)"), "{sql}");
        assert!(sql.contains("COALESCE(?, estimated_minutes)"), "{sql}");
        assert!(sql.contains("COALESCE(?, rrule)"), "{sql}");
        assert!(sql.contains("COALESCE(?, sort_order)"), "{sql}");
        assert!(sql.contains("WHERE id = ? AND deleted_at IS NULL"), "{sql}");
        assert!(!sql.contains("dtstart"), "{sql}");
        assert!(!sql.contains("exdates"), "{sql}");
    }

    #[test]
    fn routine_delete_is_soft_not_hard() {
        assert!(ROUTINE_DELETE_SQL.starts_with("UPDATE"), "{}", ROUTINE_DELETE_SQL);
        assert!(ROUTINE_DELETE_SQL.contains("SET deleted_at = ?"), "{}", ROUTINE_DELETE_SQL);
        assert!(!ROUTINE_DELETE_SQL.contains("DELETE FROM"), "{}", ROUTINE_DELETE_SQL);
    }

    #[test]
    fn routine_max_sort_order_scopes_to_living_user_rows() {
        let sql = ROUTINE_MAX_SORT_ORDER_SQL;
        assert!(sql.contains("user_id = ?"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
        assert!(sql.contains("ORDER BY sort_order DESC"), "{sql}");
        assert!(sql.contains("LIMIT 1"), "{sql}");
    }

    #[test]
    fn routine_set_sort_order_touches_only_rank_on_living_rows() {
        let sql = ROUTINE_SET_SORT_ORDER_SQL.trim();
        assert!(sql.starts_with("UPDATE routines SET"), "{sql}");
        assert!(sql.contains("sort_order = ?"), "{sql}");
        assert!(sql.contains("updated_at = ?"), "{sql}");
        assert!(!sql.contains("title"), "{sql}");
        assert!(!sql.contains("estimated_minutes"), "{sql}");
        assert!(!sql.contains("rrule"), "{sql}");
        assert!(!sql.contains("deleted_at ="), "{sql}");
        assert!(
            sql.contains("WHERE user_id = ? AND id = ? AND deleted_at IS NULL"),
            "{sql}"
        );
        assert_eq!(sql.matches('?').count(), 4, "four binds: {sql}");
        assert!(!sql.contains("agenda_items"), "{sql}");
        assert!(!sql.contains("routine_occurrences"), "{sql}");
    }

    #[test]
    fn routine_list_user_ids_scopes_to_living_rows() {
        let sql = ROUTINE_LIST_USER_IDS_WITH_LIVING_SQL;
        assert!(sql.contains("SELECT DISTINCT user_id FROM routines"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
        assert_eq!(sql.matches('?').count(), 0, "no binds: {sql}");
    }

    #[test]
    fn occurrence_reads_have_no_deleted_filter_and_insert_is_idempotent() {
        for sql in [
            OCCURRENCE_GET_BY_ID_SQL,
            OCCURRENCE_GET_BY_ROUTINE_AND_DATE_SQL,
            OCCURRENCE_LIST_BY_USER_AND_DATE_SQL,
        ] {
            assert!(sql.starts_with("SELECT * FROM routine_occurrences"), "{sql}");
            assert!(!sql.contains("deleted_at"), "no soft-delete on occurrences: {sql}");
        }
        assert!(OCCURRENCE_GET_BY_ROUTINE_AND_DATE_SQL.contains("routine_id = ? AND local_date = ?"), "{}", OCCURRENCE_GET_BY_ROUTINE_AND_DATE_SQL);
        assert!(OCCURRENCE_INSERT_SQL.trim_start().starts_with("INSERT OR IGNORE"), "{}", OCCURRENCE_INSERT_SQL);
        assert!(OCCURRENCE_INSERT_SQL.contains("NULL, 'pending'"), "{}", OCCURRENCE_INSERT_SQL);
        assert_eq!(OCCURRENCE_INSERT_SQL.matches('?').count(), 6, "{}", OCCURRENCE_INSERT_SQL);
        assert_eq!(OCCURRENCE_UPDATE_TITLE_SQL.matches('?').count(), 3, "{}", OCCURRENCE_UPDATE_TITLE_SQL);
        assert_eq!(OCCURRENCE_SET_STATUS_SQL.matches('?').count(), 3, "{}", OCCURRENCE_SET_STATUS_SQL);
        assert_eq!(OCCURRENCE_SET_EVENT_IDS_SQL.matches('?').count(), 4, "{}", OCCURRENCE_SET_EVENT_IDS_SQL);
        let clear = OCCURRENCE_CLEAR_EVENT_IDS_SQL;
        assert!(clear.trim_start().starts_with("UPDATE"), "{clear}");
        assert!(
            clear.contains("calendar_id = NULL") && clear.contains("google_event_id = NULL"),
            "literal NULLs, never bound empty strings: {clear}"
        );
        assert!(!clear.contains("deleted_at"), "no soft-delete on occurrences: {clear}");
        assert_eq!(clear.matches('?').count(), 2, "{clear}");
        assert!(
            OCCURRENCE_LIST_IN_PROGRESS_SQL.contains("status = 'in_progress'"),
            "{}",
            OCCURRENCE_LIST_IN_PROGRESS_SQL
        );
        assert!(
            OCCURRENCE_LIST_IN_PROGRESS_SQL.contains("calendar_id") && OCCURRENCE_LIST_IN_PROGRESS_SQL.contains("google_event_id"),
            "both ids required: {}",
            OCCURRENCE_LIST_IN_PROGRESS_SQL
        );
        assert!(
            OCCURRENCE_LIST_IN_PROGRESS_SQL.contains(
                "user_id IN (SELECT id FROM users WHERE integration_type = 'google')"
            ),
            "standalone chips are local, not Google: {}",
            OCCURRENCE_LIST_IN_PROGRESS_SQL
        );
        assert!(
            !OCCURRENCE_LIST_IN_PROGRESS_SQL.contains("user_id = ?"),
            "all Google users, not one bound user: {}",
            OCCURRENCE_LIST_IN_PROGRESS_SQL
        );
    }

    #[test]
    fn agenda_item_list_orders_by_pile_rank_and_delete_is_hard() {
        assert!(
            AGENDA_ITEM_LIST_BY_USER_AND_DATE_SQL.contains("ORDER BY sort_order ASC, created_at ASC"),
            "{}",
            AGENDA_ITEM_LIST_BY_USER_AND_DATE_SQL
        );
        assert!(AGENDA_ITEM_GET_BY_KEY_SQL.contains("user_id = ? AND local_date = ? AND kind = ? AND ref_id = ?"), "{}", AGENDA_ITEM_GET_BY_KEY_SQL);
        assert!(AGENDA_ITEM_GET_BY_REF_SQL.contains("user_id = ? AND kind = ? AND ref_id = ?"), "{}", AGENDA_ITEM_GET_BY_REF_SQL);
        assert!(!AGENDA_ITEM_GET_BY_REF_SQL.contains("local_date"), "any date: {}", AGENDA_ITEM_GET_BY_REF_SQL);
        assert!(AGENDA_ITEM_GET_BY_REF_SQL.contains("LIMIT 1"), "{}", AGENDA_ITEM_GET_BY_REF_SQL);
        assert!(AGENDA_ITEM_INSERT_SQL.trim_start().starts_with("INSERT OR IGNORE"), "{}", AGENDA_ITEM_INSERT_SQL);
        assert_eq!(AGENDA_ITEM_INSERT_SQL.matches('?').count(), 8, "{}", AGENDA_ITEM_INSERT_SQL);
        assert!(AGENDA_ITEM_DELETE_SQL.starts_with("DELETE FROM"), "{}", AGENDA_ITEM_DELETE_SQL);
        assert!(!AGENDA_ITEM_DELETE_SQL.contains("deleted_at"), "{}", AGENDA_ITEM_DELETE_SQL);
        assert_eq!(
            AGENDA_ITEM_DELETE_BY_REF_SQL,
            "DELETE FROM agenda_items WHERE user_id = ? AND kind = ? AND ref_id = ?",
            "every matching row, never LIMIT 1"
        );
        assert!(!AGENDA_ITEM_DELETE_BY_REF_SQL.contains("deleted_at"), "{}", AGENDA_ITEM_DELETE_BY_REF_SQL);
        assert!(AGENDA_ITEM_MAX_SORT_ORDER_SQL.contains("LIMIT 1"), "{}", AGENDA_ITEM_MAX_SORT_ORDER_SQL);
    }

    #[test]
    fn agenda_item_reorder_shifts_peers_without_touching_updated_at() {
        let sql = AGENDA_ITEM_SHIFT_SORT_ORDER_SQL;
        assert!(sql.trim_start().starts_with("UPDATE"), "{sql}");
        assert!(sql.contains("sort_order = sort_order + ?"), "{sql}");
        assert!(sql.contains("user_id = ? AND local_date = ?"), "{sql}");
        assert!(sql.contains("sort_order >= ?"), "{sql}");
        assert!(!sql.contains("updated_at"), "peer shifts never bump updated_at: {sql}");
        assert_eq!(sql.matches('?').count(), 4, "{sql}");
        let set = AGENDA_ITEM_SET_SORT_ORDER_SQL;
        assert!(set.contains("SET sort_order = ?"), "{set}");
        assert!(!set.contains("updated_at"), "placement never bumps updated_at: {set}");
        assert_eq!(set.matches('?').count(), 2, "{set}");
        let set_date = AGENDA_ITEM_SET_LOCAL_DATE_SQL;
        assert!(set_date.contains("local_date = ?"), "{set_date}");
        assert!(set_date.contains("sort_order = ?"), "{set_date}");
        assert!(!set_date.contains("updated_at"), "a slot move never bumps updated_at: {set_date}");
        assert!(!set_date.contains("deleted_at"), "hard-delete table: {set_date}");
        assert_eq!(set_date.matches('?').count(), 3, "{set_date}");
    }

    #[test]
    fn occurrence_insert_many_stays_idempotent_and_chunks_to_100_params() {
        // Column template mirrors OCCURRENCE_INSERT_SQL: title/status are
        // literal schema defaults, `INSERT OR IGNORE` preserved.
        assert_eq!(OCCURRENCE_INSERT_COL_COUNT, 6);
        assert_eq!(OCCURRENCE_INSERT_CHUNK_SIZE, 16);
        assert!(OCCURRENCE_INSERT_CHUNK_SIZE * OCCURRENCE_INSERT_COL_COUNT <= 100);
        assert_eq!(OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE, 100);

        let row = NewRoutineOccurrence {
            routine_id: "rt-1".to_string(),
            user_id: "u-1".to_string(),
            local_date: "2026-08-23".to_string(),
        };
        let rows: Vec<NewRoutineOccurrence> = vec![row.clone(); 2];
        let ids: Vec<String> = vec!["occ-1".to_string(), "occ-2".to_string()];
        let (sql, args) = build_occurrence_insert_sql(&rows, "2026-08-23T00:00:00Z", ids);

        assert!(sql.trim_start().starts_with("INSERT OR IGNORE INTO routine_occurrences"), "{sql}");
        assert_eq!(sql.matches('?').count(), 2 * OCCURRENCE_INSERT_COL_COUNT, "{sql}");
        assert_eq!(args.len(), 2 * OCCURRENCE_INSERT_COL_COUNT);
        assert_eq!(args[0], "occ-1");
        assert_eq!(args[1], "rt-1");
        assert_eq!(args[3], "2026-08-23");
        assert_eq!(args[4], "2026-08-23T00:00:00Z", "created_at bound");
        assert_eq!(args[5], "2026-08-23T00:00:00Z", "updated_at bound");
        assert_eq!(args[6], "occ-2");
    }

    #[test]
    fn occurrence_list_by_ids_is_id_scoped_with_no_deleted_filter() {
        let (sql, args) = build_occurrence_list_by_ids_sql(&[
            "occ-1".to_string(),
            "occ-2".to_string(),
            "occ-3".to_string(),
        ]);
        assert!(sql.starts_with("SELECT * FROM routine_occurrences"), "{sql}");
        assert!(sql.contains("id IN (?,?,?)"), "{sql}");
        assert!(!sql.contains("deleted_at"), "no soft-delete on occurrences: {sql}");
        assert!(!sql.contains("user_id"), "not user-scoped, same as get_by_id: {sql}");
        assert!(!sql.contains("local_date"), "hydration is by ref_id, never local_date: {sql}");
        assert_eq!(args, vec!["occ-1", "occ-2", "occ-3"]);
        assert_eq!(sql.matches('?').count(), 3, "{sql}");
    }

    #[test]
    fn occurrence_range_read_is_inclusive_and_orders_by_date() {
        let sql = OCCURRENCE_LIST_BY_USER_AND_DATE_RANGE_SQL;
        assert!(sql.trim_start().starts_with("SELECT * FROM routine_occurrences"), "{sql}");
        assert!(sql.contains("user_id = ?"), "{sql}");
        assert!(
            sql.contains("local_date >= ? AND local_date <= ?"),
            "inclusive window: {sql}"
        );
        assert!(sql.contains("ORDER BY local_date ASC"), "{sql}");
        assert!(!sql.contains("deleted_at"), "no soft-delete on occurrences: {sql}");
        assert_eq!(sql.matches('?').count(), 3, "{sql}");
    }

    #[test]
    fn occurrence_delete_by_ids_is_id_scoped_and_leaves_agenda_rows_alone() {
        let (sql, args) = build_occurrence_delete_by_ids_sql(&["occ-1".to_string()]);
        assert!(sql.starts_with("DELETE FROM routine_occurrences"), "{sql}");
        assert!(sql.contains("id IN (?)"), "{sql}");
        assert!(!sql.contains("agenda_items"), "memberships are the caller's job: {sql}");
        assert!(!sql.contains("deleted_at"), "no soft-delete on occurrences: {sql}");
        assert_eq!(args, vec!["occ-1"]);
        assert_eq!(sql.matches('?').count(), 1, "{sql}");
    }

    #[test]
    fn task_list_user_ids_with_open_tasks_filters_status_and_living_rows() {
        let sql = TASK_LIST_USER_IDS_WITH_OPEN_SQL;
        assert!(sql.contains("SELECT DISTINCT user_id FROM tasks"), "{sql}");
        assert!(sql.contains("deleted_at IS NULL"), "{sql}");
        assert!(
            sql.contains("status IN ('OPEN', 'PLANNED', 'IN_PROGRESS', 'WAITING')"),
            "terminal rows never need a backfill: {sql}"
        );
        assert_eq!(sql.matches('?').count(), 0, "no binds: {sql}");
    }

    #[test]
    fn agenda_item_insert_many_stays_idempotent_and_chunks_to_100_params() {
        assert_eq!(AGENDA_ITEM_INSERT_COL_COUNT, 8);
        assert_eq!(AGENDA_ITEM_INSERT_CHUNK_SIZE, 12);
        assert!(AGENDA_ITEM_INSERT_CHUNK_SIZE * AGENDA_ITEM_INSERT_COL_COUNT <= 100);
        assert_eq!(AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE, 98);
        assert_eq!(AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE + 2, 100, "2 fixed binds + refs");
        assert_eq!(AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE, 98);
        assert_eq!(AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE + 2, 100, "2 fixed binds + ids");

        let row = NewAgendaItem {
            user_id: "u-1".to_string(),
            local_date: "2026-08-23".to_string(),
            kind: "occurrence".to_string(),
            ref_id: "occ-1".to_string(),
            sort_order: 3,
        };
        let rows: Vec<NewAgendaItem> = vec![row; 1];
        let (sql, args) = build_agenda_item_insert_sql(&rows, "2026-08-23T00:00:00Z", vec!["ai-1".to_string()]);

        assert!(sql.trim_start().starts_with("INSERT OR IGNORE INTO agenda_items"), "{sql}");
        assert_eq!(sql.matches('?').count(), AGENDA_ITEM_INSERT_COL_COUNT, "{sql}");
        assert_eq!(args.len(), AGENDA_ITEM_INSERT_COL_COUNT);
        assert_eq!(args[0], "ai-1");
        assert_eq!(args[4], "occ-1");
        assert_eq!(args[5], "3", "sort_order bound as text, coerced by INTEGER affinity");
    }

    #[test]
    fn agenda_item_list_by_refs_is_any_date_and_all_matching_rows() {
        let (sql, args) = build_agenda_item_list_by_refs_sql(
            "u-1",
            "occurrence",
            &["occ-1".to_string(), "occ-2".to_string()],
        );
        assert!(sql.starts_with("SELECT * FROM agenda_items"), "{sql}");
        assert!(sql.contains("user_id = ? AND kind = ? AND ref_id IN (?,?)"), "{sql}");
        assert!(!sql.contains("local_date"), "any date, never a local_date filter: {sql}");
        assert!(!sql.contains("LIMIT"), "all matching rows, not LIMIT 1: {sql}");
        assert_eq!(sql.matches('?').count(), 4, "{sql}");
        assert_eq!(args, vec!["u-1", "occurrence", "occ-1", "occ-2"]);
    }

    #[test]
    fn agenda_item_delete_by_refs_is_scoped_by_user_kind_and_ref_ids() {
        let (sql, args) = build_agenda_item_delete_by_refs_sql(
            "u-1",
            "occurrence",
            &["occ-1".to_string(), "occ-2".to_string()],
        );
        assert!(sql.starts_with("DELETE FROM agenda_items"), "{sql}");
        assert!(sql.contains("user_id = ? AND kind = ? AND ref_id IN (?,?)"), "{sql}");
        assert!(!sql.contains("local_date"), "any date, never a local_date filter: {sql}");
        assert!(
            !sql.contains("LIMIT"),
            "every matching row, so the prune leaves no dangling membership: {sql}"
        );
        assert!(!sql.contains("deleted_at"), "no soft-delete column here: {sql}");
        assert_eq!(sql.matches('?').count(), 4, "{sql}");
        assert_eq!(args, vec!["u-1", "occurrence", "occ-1", "occ-2"]);
    }

    #[test]
    fn routine_list_by_ids_is_id_scoped_and_includes_soft_deleted() {
        assert_eq!(ROUTINE_LIST_BY_IDS_CHUNK_SIZE, 100);
        let (sql, args) = build_routine_list_by_ids_sql(&[
            "rt-1".to_string(),
            "rt-2".to_string(),
        ]);
        assert!(sql.starts_with("SELECT * FROM routines"), "{sql}");
        assert!(sql.contains("id IN (?,?)"), "{sql}");
        assert!(
            !sql.contains("deleted_at"),
            "history lookup must include soft-deleted routines: {sql}"
        );
        assert!(
            !sql.contains("user_id"),
            "not user-scoped, same as get_by_id: {sql}"
        );
        assert_eq!(args, vec!["rt-1", "rt-2"]);
        assert_eq!(sql.matches('?').count(), 2, "{sql}");
    }

    #[test]
    fn agenda_item_range_read_is_inclusive_and_ordered_by_day_then_rank() {
        let sql = AGENDA_ITEM_LIST_BY_USER_AND_DATE_RANGE_SQL;
        assert!(sql.trim_start().starts_with("SELECT * FROM agenda_items"), "{sql}");
        assert!(sql.contains("user_id = ?"), "{sql}");
        assert!(
            sql.contains("local_date >= ? AND local_date <= ?"),
            "inclusive window: {sql}"
        );
        assert!(
            sql.contains("ORDER BY local_date ASC, sort_order ASC, created_at ASC"),
            "stream order: {sql}"
        );
        assert!(!sql.contains("kind"), "the page is every kind: {sql}");
    }

    #[test]
    fn agenda_item_min_local_date_and_anchor_are_single_scalar_queries() {
        let min = AGENDA_ITEM_MIN_LOCAL_DATE_SQL;
        assert!(min.contains("MIN(local_date)"), "{min}");
        assert!(min.contains("user_id = ?"), "{min}");
        assert!(!min.contains("local_date >="), "all rows, no window: {min}");
        assert!(!min.contains("kind"), "orphans and all kinds count: {min}");
        assert_eq!(min.matches('?').count(), 1, "{min}");

        let anchor = AGENDA_ITEM_OLDEST_PENDING_LOCAL_DATE_BEFORE_SQL;
        assert!(anchor.contains("MIN(a.local_date)"), "{anchor}");
        assert!(anchor.contains("a.user_id = ?"), "{anchor}");
        assert!(anchor.contains("a.local_date < ?"), "strictly past: {anchor}");
        assert!(anchor.contains("a.kind = 'task'"), "{anchor}");
        assert!(
            anchor.contains("t.status IN ('OPEN', 'PLANNED', 'IN_PROGRESS', 'WAITING')"),
            "{anchor}"
        );
        assert!(anchor.contains("t.deleted_at IS NULL"), "{anchor}");
        assert!(anchor.contains("a.kind = 'occurrence'"), "{anchor}");
        assert!(
            anchor.contains("o.status IN ('pending', 'in_progress')"),
            "{anchor}"
        );
        assert!(anchor.contains("JOIN routines r ON r.id = o.routine_id"), "{anchor}");
        assert!(anchor.contains("r.deleted_at IS NULL"), "{anchor}");
        assert_eq!(anchor.matches('?').count(), 2, "{anchor}");
    }
}

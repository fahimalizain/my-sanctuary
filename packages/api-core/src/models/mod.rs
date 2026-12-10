//! Database models.
//!
//! Timestamps are RFC 3339 UTC strings (`TEXT` columns in D1). Nullable
//! columns are `Option<T>`. The `User`/`GoogleOAuthToken` types double as D1
//! row projections: they derive `Deserialize` so `D1PreparedStatement::first`
//! can map rows straight onto them (field names match the schema).

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// Deserializes a D1 `INTEGER 0/1` column (a JS number) — or a plain JSON
/// boolean — into a `bool`. D1 does NOT store booleans as JSON `true`/`false`;
/// `is_primary`/`sync_enabled` come back as `0`/`1`, which serde would reject
/// for a `bool` field without this visitor.
pub fn de_d1_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    struct D1BoolVisitor;

    impl<'de> serde::de::Visitor<'de> for D1BoolVisitor {
        type Value = bool;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a boolean or an integer 0/1")
        }

        fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
            Ok(value)
        }
        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
            Ok(value != 0)
        }
        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
            Ok(value != 0)
        }
        fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
            Ok(value != 0.0)
        }
    }

    deserializer.deserialize_any(D1BoolVisitor)
}

/// Deserializes a nullable TEXT column as a plain `String`, mapping D1 `NULL`
/// (a JS `null`) to `""`. Mirrors the old Go D1 scanner, which read NULL
/// strings as empty strings. Required because `serde`'s built-in `String`
/// deserializer rejects `null`, and `D1Result::results` unwraps row
/// deserialization (a NULL would panic the Worker).
pub fn de_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct EmptyStringVisitor;

    impl<'de> serde::de::Visitor<'de> for EmptyStringVisitor {
        type Value = String;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a string or null")
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(String::new())
        }
        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
            Ok(value.to_string())
        }
        fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
            Ok(value)
        }
    }

    deserializer.deserialize_any(EmptyStringVisitor)
}

/// Deserializes a nullable TEXT column as `Option<String>`, mapping **both** D1
/// `NULL` (a JS `null`) and the empty string to `None`. Used by app-owned
/// optional columns where `""` and `NULL` both mean "absent" — e.g.
/// `calendar_events.category_id`, which the upsert binds as `NULLIF(?, '')`.
pub fn de_optional_empty_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptionalEmptyStringVisitor;

    impl<'de> serde::de::Visitor<'de> for OptionalEmptyStringVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a string or null")
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
            Ok(normalize_optional_string(value))
        }
        fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
            Ok(normalize_optional_string(&value))
        }
    }

    deserializer.deserialize_any(OptionalEmptyStringVisitor)
}

/// Blank (empty or whitespace-only) → `None`; otherwise the trimmed value.
fn normalize_optional_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub mod calendar;
pub use calendar::*;

/// Which identity/calendar provider a user belongs to (ADR 0012).
///
/// Stored lowercase in `users.integration_type`. `Google` is the default so a
/// pre-migration row (or JSON without the field) is always a Google user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IntegrationType {
    #[default]
    Google,
    Standalone,
}

impl IntegrationType {
    /// The stored/REST form (`"google"` / `"standalone"`).
    pub fn as_str(self) -> &'static str {
        match self {
            IntegrationType::Google => "google",
            IntegrationType::Standalone => "standalone",
        }
    }
}

impl fmt::Display for IntegrationType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A user identity as stored in the `users` table.
///
/// Identity only — Google OAuth tokens live in [`GoogleOAuthToken`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct User {
    pub id: String,
    pub google_id: String,
    pub email: String,
    pub name: String,
    pub picture: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Soft-delete marker; reads filter on `deleted_at IS NULL`.
    pub deleted_at: Option<String>,
    /// The one-focus lock (task-focus, slice 1): id of the task this user's
    /// board pin points at, or `None` when nothing is focused. Nullable TEXT,
    /// never written by a login upsert. `#[serde(default)]` so older JSON (no
    /// such field) still deserializes as `None`.
    #[serde(default)]
    pub focused_task_id: Option<String>,
    /// `google` (the default) or `standalone` (ADR 0012). `#[serde(default)]`
    /// so rows/JSON predating migration 0024 read as Google users.
    #[serde(default)]
    pub integration_type: IntegrationType,
}

/// Insert/update input for [`crate::repo::UserRepo::upsert_by_google_id`].
///
/// The D1 implementation generates the UUID `id` and the timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewUser {
    pub google_id: String,
    pub email: String,
    pub name: String,
    pub picture: Option<String>,
}

/// Insert input for [`crate::repo::UserRepo::create_standalone`] and
/// [`crate::repo::UserRepo::create_standalone_account`] (ADR 0012).
///
/// Unlike a Google login this is a plain INSERT (one account per username, no
/// upsert). The caller mints the id, the synthetic `google_id`
/// (`standalone:<uuid>`), the `.invalid` email, and both timestamps; the row is
/// always written with `integration_type = 'standalone'` and no picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewStandaloneUser {
    pub id: String,
    pub google_id: String,
    pub email: String,
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
}

/// One `local_credentials` row — a standalone user's username/password login.
///
/// `password_hash` is the PBKDF2 string from [`crate::password`]; the plaintext
/// password never reaches the database. Doubles as the D1 row projection
/// (field names match the schema).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LocalCredential {
    pub user_id: String,
    /// Stored trimmed and lowercased; UNIQUE across the deployment.
    pub username: String,
    pub password_hash: String,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
}

/// Insert input for [`crate::repo::LocalCredentialRepo::insert`].
///
/// The caller mints both timestamps (the Worker uses `worker::Date`) and hashes
/// the password before this reaches the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLocalCredential {
    pub user_id: String,
    pub username: String,
    pub password_hash: String,
    pub created_at: String,
    pub updated_at: String,
}

impl NewLocalCredential {
    /// The row [`crate::repo::LocalCredentialRepo::insert`] returns, built from
    /// the same values (no `RETURNING`).
    pub fn into_row(self) -> LocalCredential {
        LocalCredential {
            user_id: self.user_id,
            username: self.username,
            password_hash: self.password_hash,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// A Google OAuth token as stored in the `google_oauth_tokens` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GoogleOAuthToken {
    pub id: String,
    pub user_id: String,
    pub access_token: String,
    /// `None` when Google only issued an access token (e.g. a later login);
    /// the upsert keeps any previously stored refresh token in that case.
    pub refresh_token: Option<String>,
    /// RFC 3339 UTC instant when the access token expires.
    pub expiry: String,
    pub token_type: String,
    pub scope: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Soft-delete marker; reads filter on `deleted_at IS NULL`.
    pub deleted_at: Option<String>,
}

/// Insert/update input for [`crate::repo::TokenRepo::upsert`].
///
/// The D1 implementation generates the UUID `id` and the timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewToken {
    pub user_id: String,
    pub access_token: String,
    /// `None` (or empty) when Google omitted `refresh_token`; the SQL
    /// `COALESCE(NULLIF(...))` keeps the stored value in that case.
    pub refresh_token: Option<String>,
    /// RFC 3339 UTC instant when the access token expires.
    pub expiry: String,
    pub token_type: String,
    pub scope: Option<String>,
}

/// A task list (the former "stream"), as stored in `task_lists`. Doubles as
/// the D1 row projection AND the API response payload: serde field names are
/// already snake_case and match the frontend `TaskList` in
/// `apps/web/app/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskList {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub color: String,
    pub sort_order: i64,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
    /// Soft-delete marker; reads filter on `deleted_at IS NULL`.
    pub deleted_at: Option<String>,
}

/// Insert input for [`crate::repo::TaskListRepo::insert`]. The D1
/// implementation generates the UUID `id` and the `created_at`/`updated_at`
/// timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskList {
    pub user_id: String,
    pub name: String,
    pub color: String,
    pub sort_order: i64,
}

/// Update input for [`crate::repo::TaskListRepo::update`] (`PATCH
/// /api/lists/:id`). `None` fields are left unchanged; the service rejects a
/// body where every field is `None` (400 "nothing to update").
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
pub struct UpdateTaskList {
    pub name: Option<String>,
    pub color: Option<String>,
    pub sort_order: Option<i64>,
}

/// A category in the one-level task taxonomy, as stored in `task_categories`.
///
/// Doubles as the D1 row projection: field names match the schema,
/// `is_productive`/`is_untracked` deserialize from D1's `INTEGER 0/1` via
/// [`de_d1_bool`], and the nullable columns stay `Option<String>` (`NULL` in
/// D1). Not the HTTP response shape — [`crate::categories`] wraps rows into
/// `CategoryView` (plus patterns and the inherited list id).
///
/// Tree rules (enforced by the service): a category is either a root
/// (`parent_id` NULL) or a child of a root. `list_id` is meaningful only on
/// roots; children store NULL and inherit the parent's list on read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCategory {
    pub id: String,
    pub user_id: String,
    /// Root's owning list; NULL for children and for `untracked`.
    pub list_id: Option<String>,
    /// NULL for roots; otherwise the parent root's id.
    pub parent_id: Option<String>,
    pub title: String,
    /// Unique per user among living categories; `work`/`fitness`/`family`/
    /// `personal`/`untracked` for seeds.
    pub slug: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub color: String,
    /// D1 stores this as `INTEGER 0/1`.
    #[serde(default, deserialize_with = "de_d1_bool")]
    pub is_productive: bool,
    /// Optional Google Calendar id that anchors this category to a calendar.
    pub google_calendar_id: Option<String>,
    pub sort_order: i64,
    /// `1` only for the undeletable `untracked` sink category.
    #[serde(default, deserialize_with = "de_d1_bool")]
    pub is_untracked: bool,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
    /// Soft-delete marker; reads filter on `deleted_at IS NULL`.
    pub deleted_at: Option<String>,
}

/// Insert input for [`crate::repo::TaskCategoryRepo::insert`]. The D1
/// implementation generates the UUID `id` and the timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskCategory {
    pub user_id: String,
    /// `Some` only for roots; children are stored with `None`.
    pub list_id: Option<String>,
    /// `Some` only for children (of a root).
    pub parent_id: Option<String>,
    pub title: String,
    pub slug: String,
    pub color: String,
    pub is_productive: bool,
    pub google_calendar_id: Option<String>,
    pub sort_order: i64,
    /// `true` only for `untracked` (seeded by the system, never via the API).
    pub is_untracked: bool,
}

/// Request body for `POST /api/categories`.
///
/// `is_untracked` is accepted so the service can reject it (400): the sink
/// category is seeded by the system and never user-creatable.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NewTaskCategoryInput {
    pub title: String,
    /// Omitted (or empty) → derived from `title` via slugification.
    pub slug: Option<String>,
    pub color: String,
    pub is_productive: Option<bool>,
    pub google_calendar_id: Option<String>,
    /// Required for roots, forbidden for children (service 400).
    pub list_id: Option<String>,
    /// Required for children, forbidden for grandchildren (service 400).
    pub parent_id: Option<String>,
    pub sort_order: Option<i64>,
    #[serde(default)]
    pub is_untracked: Option<bool>,
    #[serde(default)]
    pub patterns: Vec<NewTaskCategoryPattern>,
}

/// Update input for [`crate::repo::TaskCategoryRepo::update`] (`PATCH
/// /api/categories/:id`). `None` fields are left unchanged (COALESCE in SQL);
/// the service rejects a body where every field is `None` (400).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
pub struct UpdateTaskCategory {
    pub title: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub is_productive: Option<bool>,
    pub google_calendar_id: Option<String>,
    /// `Some` only for roots; a child given a non-null `list_id` is a 400.
    pub list_id: Option<String>,
    /// `Some` moves this category under a root; never settable to a child.
    pub parent_id: Option<String>,
    pub sort_order: Option<i64>,
    /// Accepted so the service can reject it (400).
    pub is_untracked: Option<bool>,
    /// `Some` replaces the category's whole pattern set; `None` leaves it.
    #[serde(default)]
    pub patterns: Option<Vec<NewTaskCategoryPattern>>,
}

/// A title-matching regex attached to a category, as stored in
/// `task_category_patterns`. Doubles as the D1 row projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCategoryPattern {
    pub id: String,
    pub category_id: String,
    /// The user-authored regex. Stored patterns are validated on write, but
    /// the matcher skips any that fail to compile on read regardless.
    pub regex: String,
    /// Write destination for tasks whose titles match, and the inbound
    /// Event filter for a future event classifier. The matcher consults it
    /// only under [`crate::categories::CalendarScope::Event`];
    /// [`crate::categories::CalendarScope::Ignore`] (task titles) matches on
    /// regex alone.
    pub google_calendar_id: Option<String>,
    pub sort_order: i64,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
}

/// Insert input for one pattern row. `sort_order` is derived from the Vec
/// index by the D1 implementation; ids/timestamps are generated there too.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NewTaskCategoryPattern {
    pub regex: String,
    #[serde(default)]
    pub google_calendar_id: Option<String>,
}

/// A task, as stored in `tasks`.
///
/// Doubles as the D1 row projection AND part of the API response payload:
/// serde field names are snake_case and match the frontend `TaskRecord`
/// (`title, description, duration_minutes, priority, difficulty, status` plus
/// ids and timestamps). Classification lives on the **category** side only —
/// there is deliberately no `category_id`/`list_id` column; the service
/// computes the category per title via `classify` and attaches it to the task
/// view.
///
/// Create stamps `status = "OPEN"`. Transitions — `IN_PROGRESS`, back to
/// `OPEN` (stop), `PLANNED` (pause), `COMPLETED`, `DISCARDED` — happen
/// exclusively through the timer endpoints (start/stop/pause/complete/
/// discard); the public `UpdateTask` has no status field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub user_id: String,
    pub title: String,
    /// Nullable column mapped to `""` via [`de_empty_string`].
    #[serde(default, deserialize_with = "de_empty_string")]
    pub description: String,
    /// Planned duration in minutes; service enforces `>= 1` (default 15).
    pub duration_minutes: i64,
    /// `high|medium|low`; service enforces the enum (default `medium`).
    pub priority: String,
    /// `easy|medium|hard`; service enforces the enum (default `easy`).
    pub difficulty: String,
    /// Per-user, per-status board rank (0 = front of the column). `default`
    /// so a row JSON that predates migration 0005 (or omits the column) reads
    /// as 0 — the schema default.
    #[serde(default)]
    pub sort_order: i64,
    /// `OPEN` for every created task; the timer moves it through the states.
    pub status: String,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
    /// Soft-delete marker; reads filter on `deleted_at IS NULL`.
    pub deleted_at: Option<String>,
}

/// Insert input for [`crate::repo::TaskRepo::insert`]. The D1 implementation
/// generates the UUID `id`, the `created_at`/`updated_at` timestamps, and
/// stamps `status = "OPEN"` (tasks are never created in any other state).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub user_id: String,
    pub title: String,
    /// Empty string when the caller omitted a description.
    pub description: String,
    pub duration_minutes: i64,
    pub priority: String,
    pub difficulty: String,
    /// Backlog rank; `create_task` passes the append rank —
    /// `max(sort_order)+1` for the user's living OPEN rows, or 0 when the
    /// pile is empty (peers are never shifted).
    pub sort_order: i64,
}

/// Request body for `POST /api/tasks`. `duration_minutes`/`priority`/
/// `difficulty` default server-side (15, `medium`, `easy`); `description`
/// defaults to `""`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NewTaskInput {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub duration_minutes: Option<i64>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub difficulty: Option<String>,
}

/// One entry of the task audit trail, as stored in `task_logs`.
///
/// Doubles as the D1 row projection: field names match the schema (the column
/// is `type`, hence the raw identifier, which serde serializes as `"type"`).
/// Append-only by construction — nothing ever updates or deletes these rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLog {
    pub id: String,
    pub task_id: String,
    pub user_id: String,
    /// `started|stopped|paused|completed|discarded`.
    pub r#type: String,
    /// RFC 3339 instant of the transition.
    pub at: String,
    /// Local calendar id of the Google event the transition touched; `""`
    /// when no calendar was involved (e.g. `completed` without a running
    /// event). Nullable column mapped via [`de_empty_string`].
    #[serde(default, deserialize_with = "de_empty_string")]
    pub calendar_id: String,
    /// Google event id of the touched event; `""` when none.
    #[serde(default, deserialize_with = "de_empty_string")]
    pub google_event_id: String,
    pub created_at: String,
}

/// Insert input for [`crate::repo::TaskLogRepo::insert`]. The D1
/// implementation generates the UUID `id` and the `created_at` timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskLog {
    pub task_id: String,
    pub user_id: String,
    /// `started|stopped|paused|completed|discarded`.
    pub r#type: String,
    /// RFC 3339 instant of the transition.
    pub at: String,
    /// Local calendar id of the touched event (when any).
    pub calendar_id: Option<String>,
    /// Google event id of the touched event (when any).
    pub google_event_id: Option<String>,
}

/// Update input for [`crate::repo::TaskRepo::update`] (`PATCH /api/tasks/:id`).
/// `None` fields are left unchanged (COALESCE in SQL); the service rejects a
/// body where every field is `None` (400 "nothing to update"). Status is
/// deliberately absent — transitions go through the timer endpoints only
/// (`TaskRepo::set_status`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
pub struct UpdateTask {
    pub title: Option<String>,
    pub description: Option<String>,
    pub duration_minutes: Option<i64>,
    pub priority: Option<String>,
    pub difficulty: Option<String>,
}

// ──────────────────────────────────────────
// Routines (ADR 0004)
// ──────────────────────────────────────────

/// A routine (ADR 0004): a standing definition of repeated work. Never
/// completable, never on the Board. Doubles as the D1 row projection AND the
/// stored-shape payload (the HTTP view is [`crate::routines::RoutineView`],
/// which adds the computed category).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routine {
    pub id: String,
    pub user_id: String,
    pub title: String,
    /// Optional notes, mirroring `tasks.description`. Nullable column mapped
    /// to `""` via [`de_empty_string`]; blank means "no description".
    #[serde(default, deserialize_with = "de_empty_string")]
    pub description: String,
    /// Planned estimate in minutes; service enforces `>= 1` (default 15).
    /// Deliberately NOT `duration_minutes` — that stays the task column.
    pub estimated_minutes: i64,
    /// The whole recurrence in one TEXT blob — exactly two `\n`-separated
    /// lines (ADR 0004 amendment):
    /// `DTSTART:YYYYMMDDTHHMMSS` (floating local, no Z/TZID) + `RRULE:<body>`.
    /// No EXDATE/RDATE/EXRULE/TZID anywhere; never sent to Google.
    pub rrule: String,
    /// Per-user standing rank (agenda seeding order). Not unique per title —
    /// titles are not unique either.
    pub sort_order: i64,
    /// Number of civil days after today for which the fill materializes this
    /// routine's occurrences; `0` = today only. A *creation* rule — rows
    /// already materialized outside the window survive the fill, and drain
    /// only when a save carries `lead_days` (every web-form save does).
    #[serde(default)]
    pub lead_days: i64,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
    /// Soft-delete marker; reads filter on `deleted_at IS NULL`. Materialized
    /// occurrences are NOT deleted with the routine.
    pub deleted_at: Option<String>,
}

/// Insert input for [`crate::repo::RoutineRepo::insert`]. The D1
/// implementation generates the UUID `id` and the `created_at`/`updated_at`
/// timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRoutine {
    pub user_id: String,
    pub title: String,
    /// Empty string when the caller omitted a description.
    pub description: String,
    pub estimated_minutes: i64,
    /// The two-line recurrence blob (`DTSTART:` line + `RRULE:` line).
    pub rrule: String,
    /// Standing rank; `create_routine` passes the append rank
    /// (`max(sort_order)+1`, or 0 when the pile is empty).
    pub sort_order: i64,
    /// How many civil days ahead of today the fill materializes occurrences.
    pub lead_days: i64,
}

/// Request body for `POST /api/routines`. `estimated_minutes` defaults to 15
/// server-side; `lead_days` defaults to 0 and must be `0..=MAX_LEAD_DAYS`
/// (400 otherwise).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NewRoutineInput {
    pub title: String,
    /// Optional notes, trimmed on create. Omitted and blank both store `""`.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub estimated_minutes: Option<i64>,
    /// The two-line recurrence blob (`DTSTART:` line + `RRULE:` line),
    /// validated on create.
    pub rrule: String,
    /// `0..=MAX_LEAD_DAYS`; defaults to `0` (today only) server-side.
    #[serde(default)]
    pub lead_days: Option<i64>,
}

/// Update input for [`crate::repo::RoutineRepo::update`] (`PATCH
/// /api/routines/:id`). `None` fields are left unchanged; the service rejects
/// a body where every field is `None` (400 "nothing to update"). `lead_days`
/// must be `0..=MAX_LEAD_DAYS` (400 otherwise). A changed `rrule` reconciles
/// the untouched future rows; a present `lead_days` prunes the untouched rows
/// beyond the new window — both before the row is saved.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
pub struct UpdateRoutine {
    pub title: Option<String>,
    /// Present `""` clears the description; absent leaves it unchanged.
    pub description: Option<String>,
    pub estimated_minutes: Option<i64>,
    /// The two-line recurrence blob (`DTSTART:` line + `RRULE:` line).
    pub rrule: Option<String>,
    pub sort_order: Option<i64>,
    pub lead_days: Option<i64>,
}

/// One local-date instance of a routine (ADR 0004), as stored in
/// `routine_occurrences`. Doubles as the D1 row projection: field names match
/// the schema. Unlike `routines` there is **no `deleted_at`** — occurrences
/// are never soft-deleted (skip is the decline); the routine's own
/// soft-delete is checked by the service via the join.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineOccurrence {
    pub id: String,
    pub routine_id: String,
    pub user_id: String,
    /// Local civil date `YYYY-MM-DD` (the occurrence's day).
    pub local_date: String,
    /// Nullable title override. `NULL` = inherit `routines.title`; the
    /// resolved title is `override ?? routine.title`.
    pub title: Option<String>,
    /// `pending | in_progress | done | skipped` (occurrence states, lowercase
    /// — deliberately NOT task statuses).
    pub status: String,
    /// Local calendar id once the occurrence has been started (slice 6);
    /// `None` until then.
    pub calendar_id: Option<String>,
    /// Google event id of the one-shot log (slice 6); `None` until then.
    pub google_event_id: Option<String>,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
}

/// Insert input for [`crate::repo::OccurrenceRepo::insert`]. The D1
/// implementation generates the UUID `id`, the timestamps, and stamps
/// `status = 'pending'` / `title = NULL` (the schema defaults) — seeding
/// never copies the routine title, inheritance stays live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRoutineOccurrence {
    pub routine_id: String,
    pub user_id: String,
    pub local_date: String,
}

/// Request body for `PATCH /api/occurrences/:id`. `title` present (even `""`)
/// writes the override; `""`/whitespace-only clears it back to inheritance
/// (stores NULL). An empty body is rejected by the service (400).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
pub struct UpdateOccurrence {
    pub title: Option<String>,
}

/// A date-scoped membership row in the run-of-show (ADR 0004), as stored in
/// `agenda_items`. Doubles as the D1 row projection. There is no unpin: a
/// task holds at most ONE row across all days (the 0018 invariant) and a
/// reschedule moves that row between days.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaItem {
    pub id: String,
    pub user_id: String,
    /// Local civil date `YYYY-MM-DD` the item belongs to.
    pub local_date: String,
    /// `task | occurrence` (v1: only `task` is addable; occurrences seed).
    pub kind: String,
    /// `tasks.id` for kind=task, `routine_occurrences.id` for kind=occurrence.
    pub ref_id: String,
    /// Rank inside that date's pile (0 = top). Peers shift on reorder.
    pub sort_order: i64,
    /// RFC 3339 instant.
    pub created_at: String,
    /// RFC 3339 instant.
    pub updated_at: String,
}

/// Insert input for [`crate::repo::AgendaItemRepo::insert`]. The D1
/// implementation generates the UUID `id` and the timestamps; the service
/// computes the append rank (`max+1` for the date, or 0 when empty) unless
/// the caller named one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgendaItem {
    pub user_id: String,
    pub local_date: String,
    pub kind: String,
    pub ref_id: String,
    pub sort_order: i64,
}

/// Request body for `POST /api/agenda/items/:id/move`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MoveAgendaItemInput {
    /// Target rank inside that item's date pile (>= 0, required).
    pub sort_order: i64,
}

/// Request body for `POST /api/agenda/items/:id/reschedule` (ADR 0007,
/// amended by ADR 0010): a dated reschedule
/// (`{ "date": "YYYY-MM-DD", "sort_order"?: n }`), a backlog drop
/// (`{ "backlog": true }`), or an unschedule (`{ "unschedule": true }`). The
/// service rejects the forms in combination.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RescheduleAgendaItemInput {
    /// Local civil date `YYYY-MM-DD` the slot moves to — a real day inside
    /// `[today, today+10y)`. Absent when `backlog` or `unschedule` is true.
    /// Present-but-blank is still a date and fails `date must be YYYY-MM-DD`
    /// unless one of those forms is set (both ignore a blank date).
    #[serde(default)]
    pub date: Option<String>,
    /// Optional landing rank inside the target day's pile. Absent/null →
    /// append at `max+1` (0 when empty); a named rank first shifts that day's
    /// peers at/after it up one (same gap semantics as `/move`). Never used
    /// on a same-date call — same-day placement is `/move` — nor on a backlog
    /// drop or an unschedule (Planned/Open order is the Board's
    /// `tasks.sort_order`).
    #[serde(default)]
    pub sort_order: Option<i64>,
    /// Drop the task into the backlog. Mutually exclusive with a non-blank
    /// `date` and with `unschedule`.
    #[serde(default)]
    pub backlog: bool,
    /// Park a dated `PLANNED` task's row on the backlog sentinel: the status
    /// stays `PLANNED`, no `task_logs` row is written, the Board rank is not
    /// touched, and the row moves to the sentinel unless it is already
    /// `>= today+10y` (200 no-op). Mutually exclusive with a non-blank `date`
    /// and with `backlog`. `sort_order` is ignored on this path.
    #[serde(default)]
    pub unschedule: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integration_type_serializes_lowercase_and_defaults_to_google() {
        assert_eq!(
            serde_json::to_string(&IntegrationType::Google).unwrap(),
            r#""google""#
        );
        assert_eq!(
            serde_json::to_string(&IntegrationType::Standalone).unwrap(),
            r#""standalone""#
        );
        assert_eq!(
            serde_json::from_str::<IntegrationType>(r#""standalone""#).unwrap(),
            IntegrationType::Standalone
        );
        assert_eq!(IntegrationType::default(), IntegrationType::Google);
        assert_eq!(IntegrationType::Google.as_str(), "google");
        assert_eq!(IntegrationType::Standalone.as_str(), "standalone");
        assert_eq!(IntegrationType::Standalone.to_string(), "standalone");
    }

    #[test]
    fn user_integration_type_defaults_to_google_when_column_is_missing() {
        // A row (or JSON payload) predating migration 0024 has no
        // `integration_type`; it must read as a Google user, never standalone.
        let user: User = serde_json::from_str(
            r##"{
                "id": "u-1", "google_id": "google-1", "email": "u@example.com",
                "name": "U1", "picture": null,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z", "deleted_at": null
            }"##,
        )
        .unwrap();
        assert_eq!(user.integration_type, IntegrationType::Google);
        assert_eq!(user.focused_task_id, None);
    }

    #[test]
    fn user_reads_standalone_integration_type_from_d1_row() {
        let user: User = serde_json::from_str(
            r##"{
                "id": "u-2", "google_id": "standalone:abc", "email": "ada@standalone.invalid",
                "name": "Ada", "picture": null,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z", "deleted_at": null,
                "focused_task_id": null, "integration_type": "standalone"
            }"##,
        )
        .unwrap();
        assert_eq!(user.integration_type, IntegrationType::Standalone);
    }

    #[test]
    fn new_local_credential_builds_its_row_without_returning() {
        let credential = NewLocalCredential {
            user_id: "u-2".to_string(),
            username: "ada".to_string(),
            password_hash: "pbkdf2-sha256$1$c2FsdA==$aGFzaA==".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let row = credential.clone().into_row();
        assert_eq!(row.user_id, credential.user_id);
        assert_eq!(row.username, "ada");
        assert_eq!(row.password_hash, credential.password_hash);
        assert_eq!(row.created_at, credential.created_at);
        assert_eq!(row.updated_at, credential.updated_at);
    }

    #[test]
    fn d1_integer_bools_deserialize_to_bool() {
        // D1 returns 0/1 as JS numbers; serde_json numbers exercise the same
        // visitor path (visit_i64).
        let calendar: GoogleCalendar = serde_json::from_str(
            r#"{
                "id": "cal-1", "user_id": "u-1", "google_calendar_id": "primary@example.com",
                "summary": "Work", "time_zone": "UTC", "is_primary": 1, "access_role": "owner",
                "sync_enabled": 0, "sync_token": "tok", "last_synced_at": null,
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "deleted_at": null
            }"#,
        )
        .unwrap();
        assert!(calendar.is_primary);
        assert!(!calendar.sync_enabled);
        assert_eq!(calendar.last_synced_at, None);
    }

    #[test]
    fn json_booleans_also_deserialize() {
        // Real JSON booleans (e.g. tests, or future JSON-backed stores) work too.
        let calendar: GoogleCalendar = serde_json::from_str(
            r#"{"id":"cal-1","user_id":"u-1","google_calendar_id":"c","is_primary":true,"sync_enabled":false,"created_at":"x","updated_at":"x"}"#,
        )
        .unwrap();
        assert!(calendar.is_primary);
        assert!(!calendar.sync_enabled);
        assert_eq!(calendar.summary, "", "missing fields default");
    }

    #[test]
    fn null_text_columns_map_to_empty_string() {
        let calendar: GoogleCalendar = serde_json::from_str(
            r#"{
                "id": "cal-1", "user_id": "u-1", "google_calendar_id": "c",
                "summary": null, "time_zone": null, "is_primary": 0, "access_role": null,
                "sync_enabled": 1, "sync_token": null, "last_synced_at": null,
                "created_at": "x", "updated_at": "x", "deleted_at": null
            }"#,
        )
        .unwrap();
        assert_eq!(calendar.summary, "");
        assert_eq!(calendar.time_zone, "");
        assert_eq!(calendar.access_role, "");
        assert_eq!(calendar.sync_token, "");
        assert!(!calendar.is_primary);
        assert!(calendar.sync_enabled);
    }

    #[test]
    fn task_list_deserializes_from_d1_row_shape() {
        // D1 returns `sort_order` as a JS number and `deleted_at` as null.
        let list: TaskList = serde_json::from_str(
            r##"{
                "id": "l-1", "user_id": "u-1", "name": "Work", "color": "#2a5c8a",
                "sort_order": 0, "created_at": "2026-08-18T00:00:00Z",
                "updated_at": "2026-08-18T00:00:00Z", "deleted_at": null
            }"##,
        )
        .unwrap();
        assert_eq!(list.name, "Work");
        assert_eq!(list.color, "#2a5c8a");
        assert_eq!(list.sort_order, 0);
        assert_eq!(list.deleted_at, None);
    }

    #[test]
    fn task_list_serializes_snake_case_for_frontend() {
        let list = TaskList {
            id: "l-1".to_string(),
            user_id: "u-1".to_string(),
            name: "Work".to_string(),
            color: "#2a5c8a".to_string(),
            sort_order: 2,
            created_at: "2026-08-18T00:00:00Z".to_string(),
            updated_at: "2026-08-18T00:00:00Z".to_string(),
            deleted_at: None,
        };
        let value: serde_json::Value = serde_json::to_value(&list).unwrap();
        // Every field the frontend `TaskList` requires.
        for key in [
            "id",
            "user_id",
            "name",
            "color",
            "sort_order",
            "created_at",
            "updated_at",
        ] {
            assert!(value.get(key).is_some(), "missing {key}: {value}");
        }
        assert_eq!(value["sort_order"], 2);
    }

    #[test]
    fn update_task_list_missing_fields_deserialize_to_none() {
        // A PATCH body that omits a field must not wipe it; an empty `{}`
        // body yields all-`None` (the service rejects that as 400).
        let updates: UpdateTaskList = serde_json::from_str("{}").unwrap();
        assert_eq!(
            updates,
            UpdateTaskList {
                name: None,
                color: None,
                sort_order: None
            }
        );
    }

    #[test]
    fn task_category_deserializes_from_d1_row_shape() {
        // D1 returns INTEGER 0/1 bools and NULL for the nullable columns.
        let category: TaskCategory = serde_json::from_str(
            r##"{
                "id": "c-1", "user_id": "u-1", "list_id": "l-1", "parent_id": null,
                "title": "Deep Work", "slug": "deep-work", "color": "#2a5c8a",
                "is_productive": 1, "google_calendar_id": null,
                "sort_order": 0, "is_untracked": 0,
                "created_at": "2026-08-18T00:00:00Z", "updated_at": "2026-08-18T00:00:00Z",
                "deleted_at": null
            }"##,
        )
        .unwrap();
        assert_eq!(category.list_id.as_deref(), Some("l-1"));
        assert_eq!(category.parent_id, None);
        assert!(category.is_productive);
        assert!(!category.is_untracked);
        assert_eq!(category.google_calendar_id, None);
        assert_eq!(category.sort_order, 0);
    }

    #[test]
    fn task_category_child_row_has_null_list_id() {
        let category: TaskCategory = serde_json::from_str(
            r##"{
                "id": "c-2", "user_id": "u-1", "list_id": null, "parent_id": "c-1",
                "title": "Code Reviews", "slug": "code-reviews", "color": "",
                "is_productive": 0, "google_calendar_id": "work@x.com",
                "sort_order": 1, "is_untracked": 0,
                "created_at": "2026-08-18T00:00:00Z", "updated_at": "2026-08-18T00:00:00Z",
                "deleted_at": null
            }"##,
        )
        .unwrap();
        assert_eq!(category.list_id, None);
        assert_eq!(category.parent_id.as_deref(), Some("c-1"));
        assert_eq!(category.color, "", "color defaults to empty string");
        assert_eq!(category.google_calendar_id.as_deref(), Some("work@x.com"));
    }

    #[test]
    fn task_category_pattern_deserializes_from_d1_row_shape() {
        let pattern: TaskCategoryPattern = serde_json::from_str(
            r#"{
                "id": "p-1", "category_id": "c-1", "regex": "^Work$",
                "google_calendar_id": null, "sort_order": 0,
                "created_at": "x", "updated_at": "x"
            }"#,
        )
        .unwrap();
        assert_eq!(pattern.regex, "^Work$");
        assert_eq!(pattern.google_calendar_id, None);
        assert_eq!(pattern.sort_order, 0);
    }

    #[test]
    fn task_deserializes_from_d1_row_shape() {
        // D1 returns numbers as JS numbers and NULL for `deleted_at`.
        let task: Task = serde_json::from_str(
            r##"{
                "id": "t-1", "user_id": "u-1", "title": "Review | Work",
                "description": null, "duration_minutes": 15, "priority": "high",
                "difficulty": "hard", "sort_order": 3, "status": "OPEN",
                "created_at": "2026-08-18T00:00:00Z",
                "updated_at": "2026-08-18T00:00:00Z", "deleted_at": null
            }"##,
        )
        .unwrap();
        assert_eq!(task.title, "Review | Work");
        assert_eq!(task.description, "", "NULL maps to empty string");
        assert_eq!(task.duration_minutes, 15);
        assert_eq!(task.priority, "high");
        assert_eq!(task.difficulty, "hard");
        assert_eq!(task.sort_order, 3, "rank is part of the row shape");
        assert_eq!(task.status, "OPEN");
        assert_eq!(task.deleted_at, None);
    }

    #[test]
    fn routine_deserializes_from_d1_row_shape_with_null_description() {
        let routine: Routine = serde_json::from_str(
            r#"{
                "id": "r-1", "user_id": "u-1", "title": "Fajr",
                "description": null, "estimated_minutes": 15,
                "rrule": "DTSTART:20260101T053000\nRRULE:FREQ=DAILY",
                "sort_order": 0,
                "created_at": "2026-08-18T00:00:00Z",
                "updated_at": "2026-08-18T00:00:00Z", "deleted_at": null
            }"#,
        )
        .unwrap();
        assert_eq!(routine.description, "", "NULL maps to empty string");
        assert_eq!(routine.title, "Fajr");
    }

    #[test]
    fn task_sort_order_defaults_to_zero_when_omitted() {
        // Rows created before migration 0005 (and any JSON that leaves the
        // column out) must read as 0, matching the schema default.
        let task: Task = serde_json::from_str(
            r##"{
                "id": "t-2", "user_id": "u-1", "title": "Old",
                "description": null, "duration_minutes": 15, "priority": "low",
                "difficulty": "easy", "status": "OPEN",
                "created_at": "2026-08-18T00:00:00Z",
                "updated_at": "2026-08-18T00:00:00Z", "deleted_at": null
            }"##,
        )
        .unwrap();
        assert_eq!(task.sort_order, 0);
    }

    #[test]
    fn task_serializes_snake_case_for_frontend() {
        let task = Task {
            id: "t-1".to_string(),
            user_id: "u-1".to_string(),
            title: "Work".to_string(),
            description: "Deep focus".to_string(),
            duration_minutes: 25,
            priority: "medium".to_string(),
            difficulty: "easy".to_string(),
            sort_order: 4,
            status: "OPEN".to_string(),
            created_at: "2026-08-18T00:00:00Z".to_string(),
            updated_at: "2026-08-18T00:00:00Z".to_string(),
            deleted_at: None,
        };
        let value: serde_json::Value = serde_json::to_value(&task).unwrap();
        // Every field the frontend `TaskRecord` requires.
        for key in [
            "id",
            "user_id",
            "title",
            "description",
            "duration_minutes",
            "priority",
            "difficulty",
            "sort_order",
            "status",
            "created_at",
            "updated_at",
        ] {
            assert!(value.get(key).is_some(), "missing {key}: {value}");
        }
        assert_eq!(value["duration_minutes"], 25);
        assert_eq!(value["priority"], "medium");
        assert_eq!(value["difficulty"], "easy");
        assert_eq!(value["sort_order"], 4);
        assert_eq!(value["status"], "OPEN");
    }

    #[test]
    fn new_task_input_defaults_to_none_for_optional_fields() {
        // A body with only the title must not fail: description/duration/
        // priority/difficulty default server-side.
        let input: NewTaskInput = serde_json::from_str(r#"{"title": "Work"}"#).unwrap();
        assert_eq!(input.title, "Work");
        assert_eq!(input.description, None);
        assert_eq!(input.duration_minutes, None);
        assert_eq!(input.priority, None);
        assert_eq!(input.difficulty, None);
    }

    #[test]
    fn update_task_missing_fields_deserialize_to_none() {
        // An empty `{}` body yields all-`None` (the service rejects that 400).
        let updates: UpdateTask = serde_json::from_str("{}").unwrap();
        assert_eq!(
            updates,
            UpdateTask {
                title: None,
                description: None,
                duration_minutes: None,
                priority: None,
                difficulty: None,
            }
        );
    }

    #[test]
    fn task_log_deserializes_from_d1_row_shape() {
        // D1 returns NULL for the nullable columns and a plain `type` column.
        let log: TaskLog = serde_json::from_str(
            r#"{
                "id": "log-1", "task_id": "t-1", "user_id": "u-1", "type": "started",
                "at": "2026-08-18T09:00:00Z", "calendar_id": null, "google_event_id": null,
                "created_at": "2026-08-18T09:00:00Z"
            }"#,
        )
        .unwrap();
        assert_eq!(log.r#type, "started");
        assert_eq!(log.calendar_id, "");
        assert_eq!(log.google_event_id, "");
    }

    #[test]
    fn task_log_serializes_type_column_name() {
        let log = TaskLog {
            id: "log-1".to_string(),
            task_id: "t-1".to_string(),
            user_id: "u-1".to_string(),
            r#type: "stopped".to_string(),
            at: "2026-08-18T09:30:00Z".to_string(),
            calendar_id: "cal-1".to_string(),
            google_event_id: "g-1".to_string(),
            created_at: "2026-08-18T09:30:00Z".to_string(),
        };
        let value: serde_json::Value = serde_json::to_value(&log).unwrap();
        assert_eq!(value["type"], "stopped", "raw identifier serializes as `type`");
    }

    #[test]
    fn reschedule_agenda_item_input_defaults_and_backlog_flag() {
        // A dated reschedule without a rank: `date` is the only required
        // field, and every optional one defaults (ADR 0007).
        let input: RescheduleAgendaItemInput =
            serde_json::from_str(r#"{"date":"2026-08-24"}"#).unwrap();
        assert_eq!(input.date.as_deref(), Some("2026-08-24"));
        assert_eq!(input.sort_order, None);
        assert!(!input.backlog);
        assert!(!input.unschedule);

        let input: RescheduleAgendaItemInput =
            serde_json::from_str(r#"{"date":"2026-08-24","sort_order":2}"#).unwrap();
        assert_eq!(input.date.as_deref(), Some("2026-08-24"));
        assert_eq!(input.sort_order, Some(2));
        assert!(!input.backlog);
        assert!(!input.unschedule);

        // The backlog drop carries no date at all.
        let input: RescheduleAgendaItemInput = serde_json::from_str(r#"{"backlog":true}"#).unwrap();
        assert_eq!(input.date, None);
        assert_eq!(input.sort_order, None);
        assert!(input.backlog);
        assert!(!input.unschedule);

        // A named rank parses; the service ignores it on this path.
        let input: RescheduleAgendaItemInput =
            serde_json::from_str(r#"{"backlog":true,"sort_order":3}"#).unwrap();
        assert_eq!(input.date, None);
        assert_eq!(input.sort_order, Some(3));
        assert!(input.backlog);
        assert!(!input.unschedule);

        // The unschedule form (ADR 0010) is the third shape: no date, no
        // rank, `backlog` stays false. The service owns the combination
        // errors.
        let input: RescheduleAgendaItemInput =
            serde_json::from_str(r#"{"unschedule":true}"#).unwrap();
        assert_eq!(input.date, None);
        assert_eq!(input.sort_order, None);
        assert!(!input.backlog);
        assert!(input.unschedule);

        // A blank date is still "no target" on this path.
        let input: RescheduleAgendaItemInput =
            serde_json::from_str(r#"{"unschedule":true,"date":"  "}"#).unwrap();
        assert_eq!(input.date.as_deref(), Some("  "));
        assert!(input.unschedule);
    }
}

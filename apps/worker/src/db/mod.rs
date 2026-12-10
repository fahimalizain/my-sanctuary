//! D1-backed implementations of the api-core repository traits.
//!
//! IDs are UUIDv4 strings generated here; timestamps are RFC 3339 UTC strings
//! sourced from `worker::Date::now()` (JS `Date.now()` — never `SystemTime`)
//! and formatted by the shared `api_core::unix_secs_to_rfc3339` helper.
//!
//! Row mapping uses `D1PreparedStatement::first` with serde: `api_core::User`
//! and `api_core::GoogleOAuthToken` derive `Deserialize` with field names that
//! match the D1 schema, so rows deserialize straight onto the models.
//!
//! Binding uses the worker 0.8 `bind_refs` API with `D1Type` values
//! (`Text`/`Null`); nullable columns bind `D1Type::Null`.

use api_core::models::{
    AgendaItem, GoogleOAuthToken, IntegrationType, NewAgendaItem, NewLocalCredential, NewRoutine,
    NewRoutineOccurrence, NewStandaloneUser, NewTask, NewTaskCategory, NewTaskCategoryPattern,
    NewTaskList, NewTaskLog, NewToken, NewUser, Routine, RoutineOccurrence, Task, TaskCategory,
    TaskCategoryPattern, TaskList, TaskLog, UpdateRoutine, UpdateTask, UpdateTaskCategory,
    UpdateTaskList, User,
};
use api_core::repo::{
    build_agenda_item_delete_by_refs_sql, build_agenda_item_insert_sql,
    build_agenda_item_list_by_refs_sql, build_occurrence_delete_by_ids_sql,
    build_occurrence_insert_sql,
    build_occurrence_list_by_ids_sql, build_routine_list_by_ids_sql, AgendaItemRepo,
    OccurrenceRepo, RepoError, RoutineRepo,
    TaskCategoryRepo, TaskListRepo, TaskLogRepo, TaskRepo, TokenRepo, UserRepo,
    AGENDA_ITEM_DELETE_BY_REF_SQL, AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE,
    AGENDA_ITEM_DELETE_SQL, AGENDA_ITEM_GET_BY_ID_SQL,
    AGENDA_ITEM_GET_BY_KEY_SQL, AGENDA_ITEM_GET_BY_REF_SQL, AGENDA_ITEM_INSERT_SQL,
    AGENDA_ITEM_INSERT_CHUNK_SIZE, AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE,
    AGENDA_ITEM_LIST_BY_USER_AND_DATE_SQL, AGENDA_ITEM_LIST_BY_USER_AND_DATE_RANGE_SQL,
    AGENDA_ITEM_MAX_SORT_ORDER_SQL, AGENDA_ITEM_MIN_LOCAL_DATE_SQL,
    AGENDA_ITEM_OLDEST_PENDING_LOCAL_DATE_BEFORE_SQL,
    AGENDA_ITEM_SET_LOCAL_DATE_SQL, AGENDA_ITEM_SET_SORT_ORDER_SQL,
    AGENDA_ITEM_SHIFT_SORT_ORDER_SQL, OCCURRENCE_GET_BY_ID_SQL, OCCURRENCE_GET_BY_ROUTINE_AND_DATE_SQL,
    OCCURRENCE_INSERT_SQL, OCCURRENCE_INSERT_CHUNK_SIZE, OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE,
    OCCURRENCE_LIST_BY_USER_AND_DATE_SQL, OCCURRENCE_LIST_BY_USER_AND_DATE_RANGE_SQL,
    OCCURRENCE_LIST_IN_PROGRESS_SQL,
    OCCURRENCE_CLEAR_EVENT_IDS_SQL, OCCURRENCE_SET_EVENT_IDS_SQL, OCCURRENCE_SET_STATUS_SQL,
    OCCURRENCE_UPDATE_TITLE_SQL, ROUTINE_DELETE_SQL, ROUTINE_GET_BY_ID_SQL, ROUTINE_INSERT_SQL,
    ROUTINE_LIST_BY_IDS_CHUNK_SIZE, ROUTINE_LIST_BY_USER_ID_SQL,
    ROUTINE_LIST_USER_IDS_WITH_LIVING_SQL, ROUTINE_MAX_SORT_ORDER_SQL,
    ROUTINE_SET_SORT_ORDER_SQL, ROUTINE_UPDATE_SQL,
    TASK_CATEGORY_COUNT_BY_USER_ID_SQL, TASK_CATEGORY_COUNT_CHILDREN_SQL, TASK_CATEGORY_DELETE_SQL,
    TASK_CATEGORY_GET_BY_ID_SQL, TASK_CATEGORY_GET_UNTRACKED_SQL, TASK_CATEGORY_INSERT_SQL,
    TASK_CATEGORY_LIST_BY_USER_ID_SQL, TASK_CATEGORY_PATTERNS_DELETE_SQL,
    TASK_CATEGORY_PATTERNS_INSERT_SQL, TASK_CATEGORY_PATTERNS_LIST_BY_USER_ID_SQL,
    TASK_CATEGORY_PATTERNS_LIST_SQL, TASK_CATEGORY_UPDATE_SQL, TASK_DELETE_SQL, TASK_GET_BY_ID_SQL,
    TASK_INSERT_SQL, TASK_LIST_BY_USER_ID_SQL, TASK_LIST_IN_PROGRESS_SQL,
    TASK_LIST_USER_IDS_WITH_OPEN_SQL,
    TASK_LIST_COUNT_BY_USER_ID_SQL, TASK_LIST_COUNT_ROOT_CATEGORIES_SQL, TASK_LIST_DELETE_SQL,
    TASK_LIST_GET_BY_ID_SQL, TASK_LIST_INSERT_SQL, TASK_LIST_LIST_BY_USER_ID_SQL,
    TASK_LIST_UPDATE_SQL, TASK_MAX_SORT_ORDER_SQL, TASK_SET_SORT_ORDER_SQL,
    TASK_SHIFT_SORT_ORDER_RANGE_SQL, TASK_SHIFT_SORT_ORDER_SQL, TASK_UPDATE_SQL,
    TASK_LOG_INSERT_SQL, TASK_LOG_LATEST_STARTED_BY_TASK_ID_SQL, TASK_SET_STATUS_SQL,
    LOCAL_CREDENTIAL_INSERT_SQL, TOKEN_DELETE_SQL, TOKEN_GET_BY_USER_ID_SQL, TOKEN_UPSERT_SQL,
    USER_GET_BY_GOOGLE_ID_SQL, USER_GET_BY_ID_SQL, USER_INSERT_STANDALONE_SQL,
    USER_UPDATE_BY_ID_SQL, USER_SET_FOCUSED_TASK_ID_SQL, USER_UPSERT_SQL,
};
use serde::Deserialize;
use worker::{D1Database, D1PreparedStatement, D1Result, D1Type};

/// Current time as an RFC 3339 UTC string, from the JS clock.
pub(crate) fn now_rfc3339() -> String {
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    api_core::unix_secs_to_rfc3339(now_unix)
}

pub(crate) fn backend(err: worker::Error) -> RepoError {
    RepoError::Backend(err.to_string())
}

/// Maps a D1 failure to [`RepoError::Conflict`] when a UNIQUE index rejected
/// the row (a duplicate username, or the synthetic standalone id/email), and
/// to [`RepoError::Backend`] otherwise.
///
/// `D1PreparedStatement::run`/`D1Database::batch` either throw (the JS promise
/// rejects) or resolve with `success: false`; both carry the SQLite message, so
/// both paths go through this matcher.
pub(crate) fn unique_constraint_error(message: String) -> RepoError {
    if message.contains("UNIQUE constraint failed") {
        RepoError::Conflict
    } else {
        RepoError::Backend(message)
    }
}

/// Runs a statement, surfacing D1's `success`/`error` metadata.
pub(crate) async fn run_stmt(stmt: D1PreparedStatement) -> Result<(), RepoError> {
    let result = stmt.run().await.map_err(backend)?;
    if !result.success() {
        return Err(RepoError::Backend(result.error().unwrap_or_default()));
    }
    Ok(())
}

/// Runs a statement and returns D1 `changes` (rows matched/updated), or 0 when
/// meta is missing. Used by fenced lease / success writes.
pub(crate) async fn run_stmt_changes(stmt: D1PreparedStatement) -> Result<usize, RepoError> {
    let result = stmt.run().await.map_err(backend)?;
    result_changes(&result)
}

/// Binds all-string args and returns the prepared statement, unexecuted, so
/// callers can [`D1Database::batch`] a page of writes into one round trip.
pub(crate) fn prepare_text(
    db: &D1Database,
    sql: &str,
    args: &[String],
) -> Result<D1PreparedStatement, RepoError> {
    let refs: Vec<D1Type> = args.iter().map(|arg| D1Type::Text(arg)).collect();
    db.prepare(sql).bind_refs(&refs).map_err(backend)
}

/// One D1 round trip for `statements`. Empty input does not call D1.
/// A failed statement fails the batch; callers still check per-statement
/// `changes` when a zero-row fence means "lost lease" rather than an error.
pub(crate) async fn run_batch(
    db: &D1Database,
    statements: Vec<D1PreparedStatement>,
) -> Result<Vec<D1Result>, RepoError> {
    if statements.is_empty() {
        return Ok(Vec::new());
    }
    db.batch(statements).await.map_err(backend)
}

/// D1 `changes`, or `rows_written` when `changes` is absent. Errors if the
/// statement itself failed.
pub(crate) fn result_changes(result: &D1Result) -> Result<usize, RepoError> {
    if !result.success() {
        return Err(RepoError::Backend(result.error().unwrap_or_default()));
    }
    let changes = result
        .meta()
        .map_err(|err| RepoError::Backend(err.to_string()))?
        .and_then(|meta| meta.changes.or(meta.rows_written))
        .unwrap_or(0);
    Ok(changes)
}

/// Executes a select and maps every row through serde (`D1Result::results`).
pub(crate) async fn query_vec<T>(stmt: D1PreparedStatement) -> Result<Vec<T>, RepoError>
where
    T: for<'a> serde::Deserialize<'a>,
{
    let result = stmt.all().await.map_err(backend)?;
    result.results::<T>().map_err(backend)
}

/// Binds all-string args as `D1Type::Text` — the batch SQL builders
/// (`build_occurrence_insert_sql`, `build_agenda_item_insert_sql`,
/// `build_occurrence_list_by_ids_sql`, `build_agenda_item_list_by_refs_sql`)
/// return string args; INTEGER columns coerce the text via their affinity
/// (same pattern as `D1CalendarEventRepo::run_upsert`).
pub(crate) fn bind_text(args: &[String]) -> Vec<D1Type> {
    args.iter().map(|arg| D1Type::Text(arg)).collect()
}

pub mod api_keys;
pub use api_keys::*;

pub mod calendar;
pub use calendar::*;

pub mod credentials;
pub use credentials::*;

pub mod digest;
pub use digest::*;

pub mod rules;
pub use rules::*;

pub mod record;
pub use record::*;

/// `users` table persistence.
pub struct D1UserRepo {
    db: D1Database,
}

impl D1UserRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

/// `google_oauth_tokens` table persistence.
pub struct D1TokenRepo {
    db: D1Database,
}

impl D1TokenRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl UserRepo for D1UserRepo {
    async fn get_by_id(&self, id: &str) -> Result<Option<User>, RepoError> {
        let stmt = self
            .db
            .prepare(USER_GET_BY_ID_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        stmt.first::<User>(None).await.map_err(backend)
    }

    async fn get_by_google_id(&self, google_id: &str) -> Result<Option<User>, RepoError> {
        let stmt = self
            .db
            .prepare(USER_GET_BY_GOOGLE_ID_SQL)
            .bind_refs(&[D1Type::Text(google_id)])
            .map_err(backend)?;
        stmt.first::<User>(None).await.map_err(backend)
    }

    async fn upsert_by_google_id(&self, user: NewUser) -> Result<User, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(USER_UPSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&user.google_id),
                D1Type::Text(&user.email),
                D1Type::Text(&user.name),
                D1Type::Text(user.picture.as_deref().unwrap_or("")),
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;

        match stmt.first::<User>(None).await {
            Ok(Some(row)) => Ok(row),
            Ok(None) => Err(RepoError::Backend(
                "user upsert returned no rows".to_string(),
            )),
            // D1 `RETURNING` fallback (mirrors the old Go d1_repo.go): read the
            // existing row and update it in place. If the read also fails,
            // surface the original upsert error.
            Err(err) => {
                let existing = self
                    .get_by_google_id(&user.google_id)
                    .await
                    .map_err(|_| RepoError::Backend(err.to_string()))?;
                let existing = existing.ok_or_else(|| {
                    RepoError::Backend("user upsert failed and no existing row found".to_string())
                })?;
                let now = now_rfc3339();
                let stmt = self
                    .db
                    .prepare(USER_UPDATE_BY_ID_SQL)
                    .bind_refs(&[
                        D1Type::Text(&user.email),
                        D1Type::Text(&user.name),
                        D1Type::Text(user.picture.as_deref().unwrap_or("")),
                        D1Type::Text(&now),
                        D1Type::Text(&existing.id),
                    ])
                    .map_err(backend)?;
                stmt.run().await.map_err(backend)?;
                Ok(User {
                    id: existing.id,
                    google_id: user.google_id,
                    email: user.email,
                    name: user.name,
                    picture: user.picture,
                    created_at: existing.created_at,
                    updated_at: now,
                    deleted_at: existing.deleted_at,
                    // The focus pointer is never part of a login upsert: keep
                    // whatever the stored row held (login must not wipe it).
                    focused_task_id: existing.focused_task_id,
                    // A Google login is always a Google user; the stored row is
                    // Google too (the read is keyed on `google_id`).
                    integration_type: existing.integration_type,
                })
            }
        }
    }

    async fn create_standalone(&self, user: NewStandaloneUser) -> Result<User, RepoError> {
        // One plain INSERT: no upsert, no RETURNING fallback. The synthetic
        // `google_id`/email are minted by the caller (ADR 0012). Kept for
        // compatibility — `register` uses `create_standalone_account`, which
        // writes this row and its credential in one batch.
        let stmt = self
            .db
            .prepare(USER_INSERT_STANDALONE_SQL)
            .bind_refs(&[
                D1Type::Text(&user.id),
                D1Type::Text(&user.google_id),
                D1Type::Text(&user.email),
                D1Type::Text(&user.name),
                D1Type::Text(&user.created_at),
                D1Type::Text(&user.updated_at),
            ])
            .map_err(backend)?;

        match stmt.first::<User>(None).await {
            Ok(Some(row)) => Ok(row),
            Ok(None) => Err(RepoError::Backend(
                "standalone user insert returned no rows".to_string(),
            )),
            Err(err) => Err(unique_constraint_error(err.to_string())),
        }
    }

    async fn create_standalone_account(
        &self,
        user: NewStandaloneUser,
        credential: NewLocalCredential,
    ) -> Result<User, RepoError> {
        // One `batch` is one D1 transaction: the user and its credential land
        // together or not at all. Two independent `run()` calls would leave an
        // orphan `users` row on failure — no login handle, and its UNIQUE email
        // would block every retry (ADR 0012).
        let user_stmt = self
            .db
            .prepare(USER_INSERT_STANDALONE_SQL)
            .bind_refs(&[
                D1Type::Text(&user.id),
                D1Type::Text(&user.google_id),
                D1Type::Text(&user.email),
                D1Type::Text(&user.name),
                D1Type::Text(&user.created_at),
                D1Type::Text(&user.updated_at),
            ])
            .map_err(backend)?;
        let credential_stmt = self
            .db
            .prepare(LOCAL_CREDENTIAL_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&credential.user_id),
                D1Type::Text(&credential.username),
                D1Type::Text(&credential.password_hash),
                D1Type::Text(&credential.created_at),
                D1Type::Text(&credential.updated_at),
            ])
            .map_err(backend)?;

        let results = self
            .db
            .batch(vec![user_stmt, credential_stmt])
            .await
            .map_err(|err| unique_constraint_error(err.to_string()))?;
        // D1 can also resolve with `success: false` instead of throwing; the
        // whole batch is rolled back either way.
        for result in &results {
            if !result.success() {
                return Err(unique_constraint_error(
                    result
                        .error()
                        .unwrap_or_else(|| "standalone account insert failed".to_string()),
                ));
            }
        }

        // The INSERT writes exactly the bound values (no upsert, no defaults
        // beyond `picture`/`focused_task_id` NULL and the `'standalone'`
        // literal), so no read-back is needed.
        Ok(User {
            id: user.id,
            google_id: user.google_id,
            email: user.email,
            name: user.name,
            picture: None,
            created_at: user.created_at,
            updated_at: user.updated_at,
            deleted_at: None,
            focused_task_id: None,
            integration_type: IntegrationType::Standalone,
        })
    }

    async fn set_focused_task_id(
        &self,
        user_id: &str,
        task_id: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(USER_SET_FOCUSED_TASK_ID_SQL)
            .bind_refs(&[
                optional_text(task_id),
                D1Type::Text(now_rfc3339),
                D1Type::Text(user_id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }
}

#[async_trait::async_trait(?Send)]
impl TokenRepo for D1TokenRepo {
    async fn get_by_user_id(&self, user_id: &str) -> Result<Option<GoogleOAuthToken>, RepoError> {
        let stmt = self
            .db
            .prepare(TOKEN_GET_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        stmt.first::<GoogleOAuthToken>(None).await.map_err(backend)
    }

    async fn upsert(&self, token: NewToken) -> Result<(), RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let refresh_token = match token.refresh_token.as_deref() {
            Some(value) => D1Type::Text(value),
            // NULL flows through COALESCE(NULLIF(excluded.refresh_token, ''), …)
            // and keeps any previously stored refresh token.
            None => D1Type::Null,
        };
        let scope = match token.scope.as_deref() {
            Some(value) => D1Type::Text(value),
            None => D1Type::Null,
        };
        let stmt = self
            .db
            .prepare(TOKEN_UPSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&token.user_id),
                D1Type::Text(&token.access_token),
                refresh_token,
                D1Type::Text(&token.expiry),
                D1Type::Text(&token.token_type),
                scope,
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;
        let result = stmt.run().await.map_err(backend)?;
        if !result.success() {
            return Err(RepoError::Backend(result.error().unwrap_or_default()));
        }
        Ok(())
    }

    async fn delete(&self, user_id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(TOKEN_DELETE_SQL)
            .bind_refs(&[
                D1Type::Text(now_rfc3339),
                D1Type::Text(now_rfc3339),
                D1Type::Text(user_id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }
}

/// Row projection for `SELECT COUNT(*) AS count` statements.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct CountRow {
    pub count: i64,
}

/// Row projection for the `SELECT sort_order … LIMIT 1` statements (one
/// column only — no point deserializing a full `Task`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct SortOrderRow {
    pub sort_order: i64,
}

/// Row projection for the `SELECT DISTINCT user_id …` statements behind the
/// agenda fill cron's work list (one column only).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct UserIdRow {
    pub user_id: String,
}

/// Row projection for the agenda stream's `MIN(local_date)` statements. The
/// aggregate always yields one row; `None` means the matched set was empty
/// (`MIN()` over zero rows is NULL).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct LocalDateRow {
    pub local_date: Option<String>,
}

/// `task_lists` table persistence.
pub struct D1TaskListRepo {
    db: D1Database,
}

impl D1TaskListRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl TaskListRepo for D1TaskListRepo {
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<TaskList>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_LIST_LIST_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<TaskList>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_LIST_GET_BY_ID_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        stmt.first::<TaskList>(None).await.map_err(backend)
    }

    async fn insert(&self, list: NewTaskList) -> Result<TaskList, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(TASK_LIST_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&list.user_id),
                D1Type::Text(&list.name),
                D1Type::Text(&list.color),
                D1Type::Integer(list.sort_order as i32),
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        Ok(TaskList {
            id: id.clone(),
            user_id: list.user_id,
            name: list.name,
            color: list.color,
            sort_order: list.sort_order,
            created_at: now.clone(),
            updated_at: now,
            deleted_at: None,
        })
    }

    async fn update(
        &self,
        id: &str,
        updates: &UpdateTaskList,
    ) -> Result<Option<TaskList>, RepoError> {
        // NULL binds flow through COALESCE and leave the column unchanged.
        let name = match updates.name.as_deref() {
            Some(value) => D1Type::Text(value),
            None => D1Type::Null,
        };
        let color = match updates.color.as_deref() {
            Some(value) => D1Type::Text(value),
            None => D1Type::Null,
        };
        let sort_order = match updates.sort_order {
            Some(value) => D1Type::Integer(value as i32),
            None => D1Type::Null,
        };
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(TASK_LIST_UPDATE_SQL)
            .bind_refs(&[
                name,
                color,
                sort_order,
                D1Type::Text(&now),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        self.get_by_id(id).await
    }

    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(TASK_LIST_DELETE_SQL)
            .bind_refs(&[
                D1Type::Text(now_rfc3339),
                D1Type::Text(now_rfc3339),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn count_by_user_id(&self, user_id: &str) -> Result<i64, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_LIST_COUNT_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        let row = stmt.first::<CountRow>(None).await.map_err(backend)?;
        Ok(row.map(|row| row.count).unwrap_or(0))
    }

    async fn count_root_categories_for_list(&self, list_id: &str) -> Result<i64, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_LIST_COUNT_ROOT_CATEGORIES_SQL)
            .bind_refs(&[D1Type::Text(list_id)])
            .map_err(backend)?;
        let row = stmt.first::<CountRow>(None).await.map_err(backend)?;
        Ok(row.map(|row| row.count).unwrap_or(0))
    }
}

/// `routines` table persistence (ADR 0004).
pub struct D1RoutineRepo {
    db: D1Database,
}

impl D1RoutineRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl RoutineRepo for D1RoutineRepo {
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<Routine>, RepoError> {
        let stmt = self
            .db
            .prepare(ROUTINE_LIST_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<Routine>, RepoError> {
        let stmt = self
            .db
            .prepare(ROUTINE_GET_BY_ID_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        stmt.first::<Routine>(None).await.map_err(backend)
    }

    async fn insert(&self, routine: NewRoutine) -> Result<Routine, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(ROUTINE_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&routine.user_id),
                D1Type::Text(&routine.title),
                D1Type::Text(&routine.description),
                D1Type::Integer(routine.estimated_minutes as i32),
                D1Type::Text(&routine.rrule),
                D1Type::Integer(routine.sort_order as i32),
                D1Type::Integer(routine.lead_days as i32),
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        Ok(Routine {
            id: id.clone(),
            user_id: routine.user_id,
            title: routine.title,
            description: routine.description,
            estimated_minutes: routine.estimated_minutes,
            rrule: routine.rrule,
            sort_order: routine.sort_order,
            lead_days: routine.lead_days,
            created_at: now.clone(),
            updated_at: now,
            deleted_at: None,
        })
    }

    async fn update(
        &self,
        id: &str,
        updates: &UpdateRoutine,
    ) -> Result<Option<Routine>, RepoError> {
        // NULL binds flow through COALESCE and leave the column unchanged.
        let title = optional_text(updates.title.as_deref());
        let description = optional_text(updates.description.as_deref());
        let estimated_minutes = match updates.estimated_minutes {
            Some(value) => D1Type::Integer(value as i32),
            None => D1Type::Null,
        };
        let rrule = optional_text(updates.rrule.as_deref());
        let sort_order = match updates.sort_order {
            Some(value) => D1Type::Integer(value as i32),
            None => D1Type::Null,
        };
        let lead_days = match updates.lead_days {
            Some(value) => D1Type::Integer(value as i32),
            None => D1Type::Null,
        };
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(ROUTINE_UPDATE_SQL)
            .bind_refs(&[
                title,
                description,
                estimated_minutes,
                rrule,
                sort_order,
                lead_days,
                D1Type::Text(&now),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        self.get_by_id(id).await
    }

    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(ROUTINE_DELETE_SQL)
            .bind_refs(&[
                D1Type::Text(now_rfc3339),
                D1Type::Text(now_rfc3339),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn max_sort_order(&self, user_id: &str) -> Result<Option<i64>, RepoError> {
        let stmt = self
            .db
            .prepare(ROUTINE_MAX_SORT_ORDER_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        let row = stmt.first::<SortOrderRow>(None).await.map_err(backend)?;
        Ok(row.map(|row| row.sort_order))
    }

    async fn set_sort_order(
        &self,
        user_id: &str,
        id: &str,
        sort_order: i64,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        // Standing-order write only: rank + `updated_at`, living rows of the
        // owner. A miss is a 0-row UPDATE (the service rejects bad ids first).
        let stmt = self
            .db
            .prepare(ROUTINE_SET_SORT_ORDER_SQL)
            .bind_refs(&[
                D1Type::Integer(sort_order as i32),
                D1Type::Text(now_rfc3339),
                D1Type::Text(user_id),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn list_user_ids_with_living_routines(&self) -> Result<Vec<String>, RepoError> {
        // The agenda fill cron's routine-side user list: no binds, so
        // `prepare` returns the statement directly.
        let rows: Vec<UserIdRow> = query_vec(self.db.prepare(ROUTINE_LIST_USER_IDS_WITH_LIVING_SQL)).await?;
        Ok(rows.into_iter().map(|row| row.user_id).collect())
    }

    async fn list_by_ids_including_deleted(&self, ids: &[String]) -> Result<Vec<Routine>, RepoError> {
        // Empty IN list → no SQL at all.
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // Deliberately no `deleted_at` filter: the range read's history path
        // needs a soft-deleted routine's display fields.
        let mut rows = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(ROUTINE_LIST_BY_IDS_CHUNK_SIZE) {
            let (sql, args) = build_routine_list_by_ids_sql(chunk);
            let stmt = self
                .db
                .prepare(&sql)
                .bind_refs(&bind_text(&args))
                .map_err(backend)?;
            rows.extend(query_vec(stmt).await?);
        }
        Ok(rows)
    }
}

/// `routine_occurrences` table persistence (ADR 0004).
///
/// No `deleted_at` anywhere — occurrences are never soft-deleted (skip is the
/// decline); the routine's own soft-delete is checked by the service.
pub struct D1OccurrenceRepo {
    db: D1Database,
}

impl D1OccurrenceRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl OccurrenceRepo for D1OccurrenceRepo {
    async fn get_by_id(&self, id: &str) -> Result<Option<RoutineOccurrence>, RepoError> {
        let stmt = self
            .db
            .prepare(OCCURRENCE_GET_BY_ID_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        stmt.first::<RoutineOccurrence>(None).await.map_err(backend)
    }

    async fn get_by_routine_and_date(
        &self,
        routine_id: &str,
        local_date: &str,
    ) -> Result<Option<RoutineOccurrence>, RepoError> {
        let stmt = self
            .db
            .prepare(OCCURRENCE_GET_BY_ROUTINE_AND_DATE_SQL)
            .bind_refs(&[D1Type::Text(routine_id), D1Type::Text(local_date)])
            .map_err(backend)?;
        stmt.first::<RoutineOccurrence>(None).await.map_err(backend)
    }

    async fn list_by_user_and_date(
        &self,
        user_id: &str,
        local_date: &str,
    ) -> Result<Vec<RoutineOccurrence>, RepoError> {
        let stmt = self
            .db
            .prepare(OCCURRENCE_LIST_BY_USER_AND_DATE_SQL)
            .bind_refs(&[D1Type::Text(user_id), D1Type::Text(local_date)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn list_by_user_and_date_range(
        &self,
        user_id: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<RoutineOccurrence>, RepoError> {
        // The agenda fill's one horizon read; no `deleted_at` filter (the
        // table has none).
        let stmt = self
            .db
            .prepare(OCCURRENCE_LIST_BY_USER_AND_DATE_RANGE_SQL)
            .bind_refs(&[
                D1Type::Text(user_id),
                D1Type::Text(from),
                D1Type::Text(to),
            ])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn insert(&self, occurrence: NewRoutineOccurrence) -> Result<RoutineOccurrence, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(OCCURRENCE_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&occurrence.routine_id),
                D1Type::Text(&occurrence.user_id),
                D1Type::Text(&occurrence.local_date),
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        // INSERT OR IGNORE: the row exists either way (a concurrent duplicate
        // kept the original) — read it back under the UNIQUE key.
        self.get_by_routine_and_date(&occurrence.routine_id, &occurrence.local_date)
            .await?
            .ok_or_else(|| RepoError::Backend("occurrence insert produced no row".to_string()))
    }

    async fn list_by_ids(&self, ids: &[String]) -> Result<Vec<RoutineOccurrence>, RepoError> {
        // Empty IN list → no SQL at all.
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE) {
            let (sql, args) = build_occurrence_list_by_ids_sql(chunk);
            let stmt = self
                .db
                .prepare(&sql)
                .bind_refs(&bind_text(&args))
                .map_err(backend)?;
            rows.extend(query_vec(stmt).await?);
        }
        Ok(rows)
    }

    async fn insert_many(&self, rows: Vec<NewRoutineOccurrence>) -> Result<(), RepoError> {
        // Empty batch → no SQL at all.
        if rows.is_empty() {
            return Ok(());
        }
        // Chunk to stay under D1's 100 bound-parameter limit (16 rows of 6
        // columns per statement); each chunk is one D1 subrequest. INSERT OR
        // IGNORE absorbs concurrent duplicates; the caller re-lists for ids.
        let now = now_rfc3339();
        for chunk in rows.chunks(OCCURRENCE_INSERT_CHUNK_SIZE) {
            let ids: Vec<String> = chunk.iter().map(|_| uuid::Uuid::new_v4().to_string()).collect();
            let (sql, args) = build_occurrence_insert_sql(chunk, &now, ids);
            let stmt = self
                .db
                .prepare(&sql)
                .bind_refs(&bind_text(&args))
                .map_err(backend)?;
            run_stmt(stmt).await?;
        }
        Ok(())
    }

    async fn delete_by_ids(&self, ids: &[String]) -> Result<(), RepoError> {
        // Empty IN list → no SQL at all.
        if ids.is_empty() {
            return Ok(());
        }
        // HARD delete: a rule change / routine delete drops the untouched
        // future rows the fill materialized. Their `agenda_items` rows are the
        // caller's separate deletes.
        for chunk in ids.chunks(OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE) {
            let (sql, args) = build_occurrence_delete_by_ids_sql(chunk);
            let stmt = self
                .db
                .prepare(&sql)
                .bind_refs(&bind_text(&args))
                .map_err(backend)?;
            run_stmt(stmt).await?;
        }
        Ok(())
    }

    async fn update_title(&self, id: &str, title: Option<&str>) -> Result<(), RepoError> {
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(OCCURRENCE_UPDATE_TITLE_SQL)
            .bind_refs(&[optional_text(title), D1Type::Text(&now), D1Type::Text(id)])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn set_event_ids(
        &self,
        id: &str,
        calendar_id: &str,
        google_event_id: &str,
    ) -> Result<(), RepoError> {
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(OCCURRENCE_SET_EVENT_IDS_SQL)
            .bind_refs(&[
                D1Type::Text(calendar_id),
                D1Type::Text(google_event_id),
                D1Type::Text(&now),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn clear_event_ids(&self, id: &str) -> Result<(), RepoError> {
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(OCCURRENCE_CLEAR_EVENT_IDS_SQL)
            .bind_refs(&[D1Type::Text(&now), D1Type::Text(id)])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn set_status(&self, id: &str, status: &str) -> Result<(), RepoError> {
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(OCCURRENCE_SET_STATUS_SQL)
            .bind_refs(&[D1Type::Text(status), D1Type::Text(&now), D1Type::Text(id)])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn list_in_progress(&self) -> Result<Vec<RoutineOccurrence>, RepoError> {
        // The elongate cron's occurrence work list: every `in_progress` row
        // that carries both ids, all users. No binds — `prepare` returns the
        // statement directly when there is nothing to bind.
        query_vec(self.db.prepare(OCCURRENCE_LIST_IN_PROGRESS_SQL)).await
    }
}

/// `agenda_items` table persistence (ADR 0004).
///
/// Membership rows are HARD-deleted on unpin — a subscription, not a domain
/// entity (same reasoning as watch channels).
pub struct D1AgendaItemRepo {
    db: D1Database,
}

impl D1AgendaItemRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl AgendaItemRepo for D1AgendaItemRepo {
    async fn list_by_user_and_date(
        &self,
        user_id: &str,
        local_date: &str,
    ) -> Result<Vec<AgendaItem>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_LIST_BY_USER_AND_DATE_SQL)
            .bind_refs(&[D1Type::Text(user_id), D1Type::Text(local_date)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn list_by_user_and_date_range(
        &self,
        user_id: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<AgendaItem>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_LIST_BY_USER_AND_DATE_RANGE_SQL)
            .bind_refs(&[
                D1Type::Text(user_id),
                D1Type::Text(from),
                D1Type::Text(to),
            ])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn min_local_date(&self, user_id: &str) -> Result<Option<String>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_MIN_LOCAL_DATE_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        let row = stmt.first::<LocalDateRow>(None).await.map_err(backend)?;
        Ok(row.and_then(|row| row.local_date))
    }

    async fn oldest_pending_local_date_before(
        &self,
        user_id: &str,
        before: &str,
    ) -> Result<Option<String>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_OLDEST_PENDING_LOCAL_DATE_BEFORE_SQL)
            .bind_refs(&[D1Type::Text(user_id), D1Type::Text(before)])
            .map_err(backend)?;
        let row = stmt.first::<LocalDateRow>(None).await.map_err(backend)?;
        Ok(row.and_then(|row| row.local_date))
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<AgendaItem>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_GET_BY_ID_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        stmt.first::<AgendaItem>(None).await.map_err(backend)
    }

    async fn get_by_key(
        &self,
        user_id: &str,
        local_date: &str,
        kind: &str,
        ref_id: &str,
    ) -> Result<Option<AgendaItem>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_GET_BY_KEY_SQL)
            .bind_refs(&[
                D1Type::Text(user_id),
                D1Type::Text(local_date),
                D1Type::Text(kind),
                D1Type::Text(ref_id),
            ])
            .map_err(backend)?;
        stmt.first::<AgendaItem>(None).await.map_err(backend)
    }

    async fn get_by_ref(
        &self,
        user_id: &str,
        kind: &str,
        ref_id: &str,
    ) -> Result<Option<AgendaItem>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_GET_BY_REF_SQL)
            .bind_refs(&[D1Type::Text(user_id), D1Type::Text(kind), D1Type::Text(ref_id)])
            .map_err(backend)?;
        stmt.first::<AgendaItem>(None).await.map_err(backend)
    }

    async fn insert(&self, item: NewAgendaItem) -> Result<AgendaItem, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&item.user_id),
                D1Type::Text(&item.local_date),
                D1Type::Text(&item.kind),
                D1Type::Text(&item.ref_id),
                D1Type::Integer(item.sort_order as i32),
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        // INSERT OR IGNORE: a duplicate key kept the existing row (stored
        // sort_order wins) — read it back under the UNIQUE key.
        if let Some(row) = self
            .get_by_key(&item.user_id, &item.local_date, &item.kind, &item.ref_id)
            .await?
        {
            return Ok(row);
        }
        // A task holds ONE row on ANY date (idx_agenda_items_one_per_task), so
        // the ignored insert may have collided with that row on another day:
        // read it back by ref before calling the insert a failure.
        if item.kind == api_core::AGENDA_KIND_TASK {
            if let Some(row) = self
                .get_by_ref(&item.user_id, &item.kind, &item.ref_id)
                .await?
            {
                return Ok(row);
            }
        }
        Err(RepoError::Backend("agenda item insert produced no row".to_string()))
    }

    async fn list_by_refs(
        &self,
        user_id: &str,
        kind: &str,
        ref_ids: &[String],
    ) -> Result<Vec<AgendaItem>, RepoError> {
        // Empty IN list → no SQL at all.
        if ref_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = Vec::with_capacity(ref_ids.len());
        for chunk in ref_ids.chunks(AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE) {
            let (sql, args) = build_agenda_item_list_by_refs_sql(user_id, kind, chunk);
            let stmt = self
                .db
                .prepare(&sql)
                .bind_refs(&bind_text(&args))
                .map_err(backend)?;
            rows.extend(query_vec(stmt).await?);
        }
        Ok(rows)
    }

    async fn insert_many(&self, rows: Vec<NewAgendaItem>) -> Result<(), RepoError> {
        // Empty batch → no SQL at all.
        if rows.is_empty() {
            return Ok(());
        }
        // Chunk to stay under D1's 100 bound-parameter limit (12 rows of 8
        // columns per statement); each chunk is one D1 subrequest. INSERT OR
        // IGNORE skips duplicates (their stored sort_order wins).
        let now = now_rfc3339();
        for chunk in rows.chunks(AGENDA_ITEM_INSERT_CHUNK_SIZE) {
            let ids: Vec<String> = chunk.iter().map(|_| uuid::Uuid::new_v4().to_string()).collect();
            let (sql, args) = build_agenda_item_insert_sql(chunk, &now, ids);
            let stmt = self
                .db
                .prepare(&sql)
                .bind_refs(&bind_text(&args))
                .map_err(backend)?;
            run_stmt(stmt).await?;
        }
        Ok(())
    }

    async fn hard_delete(&self, id: &str) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_DELETE_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn delete_by_ref(
        &self,
        user_id: &str,
        kind: &str,
        ref_id: &str,
    ) -> Result<(), RepoError> {
        // Every matching row (never `LIMIT 1`); zero rows is a no-op.
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_DELETE_BY_REF_SQL)
            .bind_refs(&[
                D1Type::Text(user_id),
                D1Type::Text(kind),
                D1Type::Text(ref_id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn delete_by_refs(
        &self,
        user_id: &str,
        kind: &str,
        ref_ids: &[String],
    ) -> Result<(), RepoError> {
        // Empty IN list → no SQL at all.
        if ref_ids.is_empty() {
            return Ok(());
        }
        // Chunk to stay under D1's 100 bound-parameter limit (2 fixed binds +
        // 98 ids per statement); each chunk is one D1 subrequest. Every
        // matching row goes; zero matches is a no-op.
        for chunk in ref_ids.chunks(AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE) {
            let (sql, args) = build_agenda_item_delete_by_refs_sql(user_id, kind, chunk);
            let stmt = self
                .db
                .prepare(&sql)
                .bind_refs(&bind_text(&args))
                .map_err(backend)?;
            run_stmt(stmt).await?;
        }
        Ok(())
    }

    async fn max_sort_order(&self, user_id: &str, local_date: &str) -> Result<Option<i64>, RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_MAX_SORT_ORDER_SQL)
            .bind_refs(&[D1Type::Text(user_id), D1Type::Text(local_date)])
            .map_err(backend)?;
        let row = stmt.first::<SortOrderRow>(None).await.map_err(backend)?;
        Ok(row.map(|row| row.sort_order))
    }

    async fn set_sort_order(&self, id: &str, sort_order: i64) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_SET_SORT_ORDER_SQL)
            .bind_refs(&[D1Type::Integer(sort_order as i32), D1Type::Text(id)])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn set_local_date(
        &self,
        id: &str,
        local_date: &str,
        sort_order: i64,
    ) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_SET_LOCAL_DATE_SQL)
            .bind_refs(&[
                D1Type::Text(local_date),
                D1Type::Integer(sort_order as i32),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn shift_sort_order(
        &self,
        user_id: &str,
        local_date: &str,
        from_rank: i64,
        delta: i64,
    ) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(AGENDA_ITEM_SHIFT_SORT_ORDER_SQL)
            .bind_refs(&[
                D1Type::Integer(delta as i32),
                D1Type::Text(user_id),
                D1Type::Text(local_date),
                D1Type::Integer(from_rank as i32),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }
}

/// `task_categories` + `task_category_patterns` persistence.
pub struct D1TaskCategoryRepo {
    db: D1Database,
}

impl D1TaskCategoryRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl TaskCategoryRepo for D1TaskCategoryRepo {
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<TaskCategory>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_LIST_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<TaskCategory>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_GET_BY_ID_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        stmt.first::<TaskCategory>(None).await.map_err(backend)
    }

    async fn insert(&self, category: NewTaskCategory) -> Result<TaskCategory, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        // Nullable columns bind NULL; `is_productive`/`is_untracked` are
        // INTEGER 0/1 columns in D1.
        let list_id = optional_text(category.list_id.as_deref());
        let parent_id = optional_text(category.parent_id.as_deref());
        let google_calendar_id = optional_text(category.google_calendar_id.as_deref());
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&category.user_id),
                list_id,
                parent_id,
                D1Type::Text(&category.title),
                D1Type::Text(&category.slug),
                D1Type::Text(&category.color),
                D1Type::Integer(i32::from(category.is_productive)),
                google_calendar_id,
                D1Type::Integer(category.sort_order as i32),
                D1Type::Integer(i32::from(category.is_untracked)),
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        Ok(TaskCategory {
            id: id.clone(),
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
            created_at: now.clone(),
            updated_at: now,
            deleted_at: None,
        })
    }

    async fn update(
        &self,
        id: &str,
        updates: &UpdateTaskCategory,
    ) -> Result<Option<TaskCategory>, RepoError> {
        // NULL binds flow through COALESCE and leave the column unchanged.
        // `parent_id` is bound twice: once for the COALESCE and once for the
        // CASE that NULLs `list_id` when a new parent is bound (children never
        // store a list_id — they inherit on read).
        let title = optional_text(updates.title.as_deref());
        let slug = optional_text(updates.slug.as_deref());
        let color = optional_text(updates.color.as_deref());
        let is_productive = match updates.is_productive {
            Some(value) => D1Type::Integer(i32::from(value)),
            None => D1Type::Null,
        };
        let google_calendar_id = optional_text(updates.google_calendar_id.as_deref());
        let sort_order = match updates.sort_order {
            Some(value) => D1Type::Integer(value as i32),
            None => D1Type::Null,
        };
        let parent_id = updates.parent_id.as_deref();
        let list_id = optional_text(updates.list_id.as_deref());
        let now = now_rfc3339();
        // A Vec (not an array) so the `parent_id` binding can be repeated
        // (once for the COALESCE, once for the CASE WHEN ? IS NOT NULL).
        let refs: Vec<D1Type> = vec![
            title,
            slug,
            color,
            is_productive,
            google_calendar_id,
            sort_order,
            optional_text(parent_id),
            optional_text(parent_id),
            list_id,
            D1Type::Text(&now),
            D1Type::Text(id),
        ];
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_UPDATE_SQL)
            .bind_refs(&refs)
            .map_err(backend)?;
        run_stmt(stmt).await?;
        self.get_by_id(id).await
    }

    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_DELETE_SQL)
            .bind_refs(&[
                D1Type::Text(now_rfc3339),
                D1Type::Text(now_rfc3339),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn count_by_user_id(&self, user_id: &str) -> Result<i64, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_COUNT_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        let row = stmt.first::<CountRow>(None).await.map_err(backend)?;
        Ok(row.map(|row| row.count).unwrap_or(0))
    }

    async fn count_children(&self, category_id: &str) -> Result<i64, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_COUNT_CHILDREN_SQL)
            .bind_refs(&[D1Type::Text(category_id)])
            .map_err(backend)?;
        let row = stmt.first::<CountRow>(None).await.map_err(backend)?;
        Ok(row.map(|row| row.count).unwrap_or(0))
    }

    async fn get_untracked(&self, user_id: &str) -> Result<Option<TaskCategory>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_GET_UNTRACKED_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        stmt.first::<TaskCategory>(None).await.map_err(backend)
    }

    async fn list_patterns_by_category_id(
        &self,
        category_id: &str,
    ) -> Result<Vec<TaskCategoryPattern>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_PATTERNS_LIST_SQL)
            .bind_refs(&[D1Type::Text(category_id)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn list_patterns_by_user_id(
        &self,
        user_id: &str,
    ) -> Result<Vec<TaskCategoryPattern>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_PATTERNS_LIST_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn replace_patterns(
        &self,
        category_id: &str,
        patterns: Vec<NewTaskCategoryPattern>,
    ) -> Result<(), RepoError> {
        let delete = self
            .db
            .prepare(TASK_CATEGORY_PATTERNS_DELETE_SQL)
            .bind_refs(&[D1Type::Text(category_id)])
            .map_err(backend)?;
        run_stmt(delete).await?;
        let now = now_rfc3339();
        for (sort_order, pattern) in patterns.into_iter().enumerate() {
            let id = uuid::Uuid::new_v4().to_string();
            let stmt = self
                .db
                .prepare(TASK_CATEGORY_PATTERNS_INSERT_SQL)
                .bind_refs(&[
                    D1Type::Text(&id),
                    D1Type::Text(category_id),
                    D1Type::Text(&pattern.regex),
                    optional_text(pattern.google_calendar_id.as_deref()),
                    D1Type::Integer(sort_order as i32),
                    D1Type::Text(&now),
                    D1Type::Text(&now),
                ])
                .map_err(backend)?;
            run_stmt(stmt).await?;
        }
        Ok(())
    }

    async fn delete_patterns_by_category_id(&self, category_id: &str) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(TASK_CATEGORY_PATTERNS_DELETE_SQL)
            .bind_refs(&[D1Type::Text(category_id)])
            .map_err(backend)?;
        run_stmt(stmt).await
    }
}

/// Binds an optional string as `D1Type::Text` or `D1Type::Null`.
fn optional_text(value: Option<&str>) -> D1Type<'_> {
    match value {
        Some(value) => D1Type::Text(value),
        None => D1Type::Null,
    }
}

/// `tasks` table persistence.
pub struct D1TaskRepo {
    db: D1Database,
}

impl D1TaskRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl TaskRepo for D1TaskRepo {
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<Task>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_LIST_BY_USER_ID_SQL)
            .bind_refs(&[D1Type::Text(user_id)])
            .map_err(backend)?;
        query_vec(stmt).await
    }

    async fn list_in_progress(&self) -> Result<Vec<Task>, RepoError> {
        // The elongate cron's work list: every living IN_PROGRESS row, all
        // users (IN_PROGRESS is a column, not a singleton lock). No binds —
        // `prepare` returns the statement directly when there is nothing to
        // bind.
        query_vec(self.db.prepare(TASK_LIST_IN_PROGRESS_SQL)).await
    }

    async fn list_user_ids_with_open_tasks(&self) -> Result<Vec<String>, RepoError> {
        // The agenda fill cron's task-side user list: no binds, so `prepare`
        // returns the statement directly.
        let rows: Vec<UserIdRow> = query_vec(self.db.prepare(TASK_LIST_USER_IDS_WITH_OPEN_SQL)).await?;
        Ok(rows.into_iter().map(|row| row.user_id).collect())
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<Task>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_GET_BY_ID_SQL)
            .bind_refs(&[D1Type::Text(id)])
            .map_err(backend)?;
        stmt.first::<Task>(None).await.map_err(backend)
    }

    async fn insert(&self, task: NewTask) -> Result<Task, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        // This slice creates tasks in exactly one status; the literal is bound
        // here (the schema's DEFAULT 'OPEN' is a backstop only). The caller
        // (create_task) never shifts peers: `sort_order` is the append rank —
        // 0 on an empty Backlog, otherwise max(sort_order)+1.
        let stmt = self
            .db
            .prepare(TASK_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&task.user_id),
                D1Type::Text(&task.title),
                D1Type::Text(&task.description),
                D1Type::Integer(task.duration_minutes as i32),
                D1Type::Text(&task.priority),
                D1Type::Text(&task.difficulty),
                D1Type::Text(api_core::TASK_STATUS_OPEN),
                D1Type::Integer(task.sort_order as i32),
                D1Type::Text(&now),
                D1Type::Text(&now),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        Ok(Task {
            id: id.clone(),
            user_id: task.user_id,
            title: task.title,
            description: task.description,
            duration_minutes: task.duration_minutes,
            priority: task.priority,
            difficulty: task.difficulty,
            sort_order: task.sort_order,
            status: api_core::TASK_STATUS_OPEN.to_string(),
            created_at: now.clone(),
            updated_at: now,
            deleted_at: None,
        })
    }

    async fn shift_sort_order(
        &self,
        user_id: &str,
        status: &str,
        from_inclusive: i64,
    ) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(TASK_SHIFT_SORT_ORDER_SQL)
            .bind_refs(&[
                D1Type::Text(user_id),
                D1Type::Text(status),
                D1Type::Integer(from_inclusive as i32),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn shift_sort_order_by(
        &self,
        user_id: &str,
        status: &str,
        from_inclusive: i64,
        to_inclusive: i64,
        delta: i64,
    ) -> Result<(), RepoError> {
        // Signed peer shift over `[from_inclusive, to_inclusive]` — bound
        // both ends so the moving card never shifts itself, regardless of
        // the delta's sign.
        let stmt = self
            .db
            .prepare(TASK_SHIFT_SORT_ORDER_RANGE_SQL)
            .bind_refs(&[
                D1Type::Integer(delta as i32),
                D1Type::Text(user_id),
                D1Type::Text(status),
                D1Type::Integer(from_inclusive as i32),
                D1Type::Integer(to_inclusive as i32),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }

    async fn update(&self, id: &str, updates: &UpdateTask) -> Result<Option<Task>, RepoError> {
        // NULL binds flow through COALESCE and leave the column unchanged;
        // status is deliberately not bound (this slice has no transitions).
        let title = optional_text(updates.title.as_deref());
        let description = optional_text(updates.description.as_deref());
        let duration_minutes = match updates.duration_minutes {
            Some(value) => D1Type::Integer(value as i32),
            None => D1Type::Null,
        };
        let priority = optional_text(updates.priority.as_deref());
        let difficulty = optional_text(updates.difficulty.as_deref());
        let now = now_rfc3339();
        let stmt = self
            .db
            .prepare(TASK_UPDATE_SQL)
            .bind_refs(&[
                title,
                description,
                duration_minutes,
                priority,
                difficulty,
                D1Type::Text(&now),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        self.get_by_id(id).await
    }

    async fn set_status(
        &self,
        id: &str,
        status: &str,
        now_rfc3339: &str,
    ) -> Result<Option<Task>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_SET_STATUS_SQL)
            .bind_refs(&[D1Type::Text(status), D1Type::Text(now_rfc3339), D1Type::Text(id)])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        self.get_by_id(id).await
    }

    async fn set_sort_order(&self, id: &str, sort_order: i64) -> Result<Option<Task>, RepoError> {
        // Placement only: no status, no `updated_at` (re-ranking is not a
        // content change). The fresh row is re-read like `set_status` does.
        let stmt = self
            .db
            .prepare(TASK_SET_SORT_ORDER_SQL)
            .bind_refs(&[D1Type::Integer(sort_order as i32), D1Type::Text(id)])
            .map_err(backend)?;
        run_stmt(stmt).await?;
        self.get_by_id(id).await
    }

    async fn max_sort_order(
        &self,
        user_id: &str,
        status: &str,
        exclude_id: Option<&str>,
    ) -> Result<Option<i64>, RepoError> {
        // The append target: highest living `sort_order` of the pile, `None`
        // when empty (`LIMIT 1` + `first`). `exclude_id` keeps the mover's
        // leftover rank out of its own append target; `unwrap_or("")` binds
        // an empty string for `create_task`, which never matches a UUID.
        // Mirrors the get-by-id reads.
        let stmt = self
            .db
            .prepare(TASK_MAX_SORT_ORDER_SQL)
            .bind_refs(&[
                D1Type::Text(user_id),
                D1Type::Text(status),
                D1Type::Text(exclude_id.unwrap_or("")),
            ])
            .map_err(backend)?;
        let row = stmt.first::<SortOrderRow>(None).await.map_err(backend)?;
        Ok(row.map(|row| row.sort_order))
    }

    async fn soft_delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let stmt = self
            .db
            .prepare(TASK_DELETE_SQL)
            .bind_refs(&[
                D1Type::Text(now_rfc3339),
                D1Type::Text(now_rfc3339),
                D1Type::Text(id),
            ])
            .map_err(backend)?;
        run_stmt(stmt).await
    }
}

/// `task_logs` table persistence (append-only audit trail).
pub struct D1TaskLogRepo {
    db: D1Database,
}

impl D1TaskLogRepo {
    pub fn new(db: D1Database) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl TaskLogRepo for D1TaskLogRepo {
    async fn insert(&self, log: NewTaskLog, now_rfc3339: &str) -> Result<String, RepoError> {
        let id = uuid::Uuid::new_v4().to_string();
        let stmt = self
            .db
            .prepare(TASK_LOG_INSERT_SQL)
            .bind_refs(&[
                D1Type::Text(&id),
                D1Type::Text(&log.task_id),
                D1Type::Text(&log.user_id),
                D1Type::Text(&log.r#type),
                D1Type::Text(&log.at),
                optional_text(log.calendar_id.as_deref()),
                optional_text(log.google_event_id.as_deref()),
                D1Type::Text(now_rfc3339),
            ])
            .map_err(backend)?;
        let result = stmt.run().await.map_err(backend)?;
        if !result.success() {
            return Err(RepoError::Backend(result.error().unwrap_or_default()));
        }
        Ok(id)
    }

    async fn latest_started_by_task_id(
        &self,
        task_id: &str,
    ) -> Result<Option<TaskLog>, RepoError> {
        let stmt = self
            .db
            .prepare(TASK_LOG_LATEST_STARTED_BY_TASK_ID_SQL)
            .bind_refs(&[D1Type::Text(task_id)])
            .map_err(backend)?;
        stmt.first::<TaskLog>(None).await.map_err(backend)
    }
}


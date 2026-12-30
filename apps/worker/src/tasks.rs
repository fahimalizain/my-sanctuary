//! `/api/tasks/*` handlers: task CRUD (classified by title regex), the timer
//! (start/stop/pause/complete/discard), and the board move — all backed by
//! Google Calendar events where the action touches Google.
//!
//! CRUD is gated on the session cookie or an API key bearer — like
//! `/api/lists/*` and `/api/categories/*`. The timer actions additionally
//! resolve a calendar backend through [`crate::calendar_access`]: a Google
//! user whose token cannot be refreshed gets `401 {"error":"unauthorized"}`,
//! and a standalone user writes to the local stand-in (same 401 when the
//! standalone gate is closed).
//!
//! The move endpoint uses a **per-action gate** (ADR 0002 § Move API): moves
//! that would call Google — target IN_PROGRESS (start), leaving IN_PROGRESS
//! (stop/pause/complete/discard) — refresh the token like the timer verbs;
//! status-only moves (plan/unplan/reopen/reorder/idle complete/discard) use
//! the session cookie like CRUD. IN_PROGRESS is a column, not a singleton
//! lock: moves/start that target IN_PROGRESS open a NEW event regardless of
//! what else is running, so they never conflict.
//!
//! The orchestration lives in `api_core::tasks` (pure, unit-tested); this
//! file extracts the authenticated user, wires the D1 repos, refreshes the
//! OAuth token for the timer, and maps errors to HTTP responses.
//!
//! Status map: 401 unauthorized, 400 invalid input (title/category rules, bad
//! duration or priority, empty PATCH body, terminal-task stop/pause, no
//! writable calendar, move validation), 404 not found (missing/soft-deleted/
//! other-user task), 502 Google API failures, 500 logged database errors.

use worker::*;

use api_core::models::{NewTaskInput, UpdateTask};
use api_core::tasks::{MoveTaskInput, TasksError};
use api_core::{TaskRepo, UserRepo};

/// 401 body for missing/invalid sessions and failed token refreshes.
fn unauthorized(ctx: &RouteContext<Option<api_core::Config>>) -> Result<Response> {
    json_error(ctx, 401, "unauthorized")
}

/// Builds a JSON `{"error": msg}` response with JSON + CORS headers.
fn json_error(
    ctx: &RouteContext<Option<api_core::Config>>,
    status: u16,
    message: &str,
) -> Result<Response> {
    let headers = crate::auth::json_headers(crate::auth::frontend_url(ctx))?;
    let response = Response::from_json(&serde_json::json!({ "error": message }))?
        .with_status(status)
        .with_headers(headers);
    Ok(response)
}

/// Maps a service error to its HTTP response.
fn map_error(ctx: &RouteContext<Option<api_core::Config>>, err: TasksError) -> Result<Response> {
    match err {
        TasksError::Invalid(message) => json_error(ctx, 400, &message),
        TasksError::NotFound => json_error(ctx, 404, "task not found"),
        TasksError::GoogleApi(message) => json_error(ctx, 502, &message),
        TasksError::Repo(err) => {
            console_log!("tasks: database error: {err}");
            json_error(ctx, 500, "failed to load tasks")
        }
        TasksError::Calendar(api_core::CalendarError::GoogleApi(message)) => {
            json_error(ctx, 502, &message)
        }
        TasksError::Calendar(api_core::CalendarError::Conflict) => {
            json_error(ctx, 409, "event write conflict")
        }
        TasksError::Calendar(err) => {
            console_log!("tasks: calendar error: {err}");
            json_error(ctx, 500, "failed to update task")
        }
    }
}

/// Calendar-access gate for the Google-touching task verbs. The caller has
/// already authenticated and keeps that user; the inner `Err` carries the
/// already-built `401` response.
///
/// Google users get a refreshed token; standalone users get
/// [`api_core::StandaloneCalendarHttp`] for their local calendar (the
/// `ALLOW_STANDALONE_AUTH`/request-host gate still applies). Either way an
/// unavailable backend — an unrefreshable grant, a closed standalone gate, or
/// no config — is the same 401 the old token gate produced.
async fn task_access(
    req: &Request,
    ctx: &RouteContext<Option<api_core::Config>>,
    user: &api_core::SessionUser,
) -> Result<Result<crate::calendar_access::CalendarSession, Response>> {
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    match crate::calendar_access::calendar_access(ctx, req, user, now_unix).await {
        Ok(session) => Ok(Ok(session)),
        Err(crate::calendar_access::CalendarAccessError::Unauthorized) => {
            Ok(Err(unauthorized(ctx)?))
        }
        Err(crate::calendar_access::CalendarAccessError::GoogleRefresh(err)) => {
            console_log!("tasks: token refresh failed: {err}");
            Ok(Err(unauthorized(ctx)?))
        }
    }
}

fn d1(ctx: &RouteContext<Option<api_core::Config>>) -> Result<crate::db::D1TaskRepo> {
    let db = ctx
        .d1("DB")
        .map_err(|_| Error::RustError("d1 binding not configured".to_string()))?;
    Ok(crate::db::D1TaskRepo::new(db))
}

fn categories_d1(
    ctx: &RouteContext<Option<api_core::Config>>,
) -> Result<crate::db::D1TaskCategoryRepo> {
    let db = ctx
        .d1("DB")
        .map_err(|_| Error::RustError("d1 binding not configured".to_string()))?;
    Ok(crate::db::D1TaskCategoryRepo::new(db))
}

fn lists_d1(ctx: &RouteContext<Option<api_core::Config>>) -> Result<crate::db::D1TaskListRepo> {
    let db = ctx
        .d1("DB")
        .map_err(|_| Error::RustError("d1 binding not configured".to_string()))?;
    Ok(crate::db::D1TaskListRepo::new(db))
}

fn agenda_d1(ctx: &RouteContext<Option<api_core::Config>>) -> Result<crate::db::D1AgendaItemRepo> {
    let db = ctx
        .d1("DB")
        .map_err(|_| Error::RustError("d1 binding not configured".to_string()))?;
    Ok(crate::db::D1AgendaItemRepo::new(db))
}

fn calendars_d1(ctx: &RouteContext<Option<api_core::Config>>) -> Result<crate::db::D1CalendarRepo> {
    let db = ctx
        .d1("DB")
        .map_err(|_| Error::RustError("d1 binding not configured".to_string()))?;
    Ok(crate::db::D1CalendarRepo::new(db))
}

fn users_d1(ctx: &RouteContext<Option<api_core::Config>>) -> Result<crate::db::D1UserRepo> {
    let db = ctx
        .d1("DB")
        .map_err(|_| Error::RustError("d1 binding not configured".to_string()))?;
    Ok(crate::db::D1UserRepo::new(db))
}

/// `GET /api/tasks` → 200 `{"tasks":[...]}`; each task carries its computed
/// `category` (the client never reimplements the matcher). Seeds the taxonomy
/// (count-gated) so a tasks-only first visitor still has categories.
///
/// The focused flag is painted from the user's `focused_task_id` pointer — a
/// read; a missing/soft-deleted user row (or a failed load) just lists with
/// `focused: false` everywhere rather than failing the board.
pub async fn list_tasks(
    req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let users = users_d1(&ctx)?;
    let (lists, categories, tasks) = (lists_d1(&ctx)?, categories_d1(&ctx)?, d1(&ctx)?);
    let agendas = agenda_d1(&ctx)?;
    let calendars = calendars_d1(&ctx)?;
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    // The user row (focus pointer) is independent of the taxonomy and tasks
    // reads, so all of them are in flight together (one round trip deep).
    let (user_row, snapshot) = futures::join!(
        users.get_by_id(&user.id),
        api_core::load_tasks_snapshot(
            &lists,
            &categories,
            &tasks,
            &agendas,
            &calendars,
            &user.id,
            now_unix,
        ),
    );
    let focused_task_id = user_row.ok().flatten().and_then(|row| row.focused_task_id);
    match snapshot.map(|snapshot| snapshot.into_response(focused_task_id.as_deref())) {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(&ctx))?))
        }
        Err(err) => map_error(&ctx, err),
    }
}

/// `GET /api/tasks/classify?title=…&category_id=…` → 200 `ClassifyResponse`. A
/// read: runs the title→category matcher the create/update endpoints enforce,
/// but never writes. Used by the TaskModal's blur preview. `title` is always
/// read (default `""`); without a `category_id` lock a blank title is 400
/// (same rule as create). `category_id` optionally locks the preview to one
/// category — blank titles are allowed then, and a missing/other-user/
/// untracked id is a 400 "category not found". Seeds the taxonomy (count-
/// gated) so a first-visit caller still has a matcher — same as `list_tasks`.
pub async fn classify_title(
    req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let pairs: Vec<(String, String)> = {
        let url = req.url()?;
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    };
    let title = pairs
        .iter()
        .find(|(key, _)| key == "title")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let category_id = pairs
        .iter()
        .find(|(key, _)| key == "category_id")
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty());
    match api_core::classify_title(
        &lists_d1(&ctx)?,
        &categories_d1(&ctx)?,
        &user.id,
        &title,
        category_id,
    )
    .await
    {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(&ctx))?))
        }
        Err(err) => map_error(&ctx, err),
    }
}

/// `POST /api/tasks` → 200 `{"task":{...}}`. Body: `{title, description?,
/// duration_minutes?, priority?, difficulty?}`. The title must uniquely match
/// a non-untracked category (400 otherwise, with the reason in `error`).
pub async fn create_task(
    mut req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let input: NewTaskInput = match req.json().await {
        Ok(input) => input,
        Err(_) => return json_error(&ctx, 400, "invalid body"),
    };
    // Today is civil-in-the-primary-calendar: the service reads the calendars
    // repo, so create needs both the agenda row repo and the clock.
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    match api_core::create_task(
        &lists_d1(&ctx)?,
        &categories_d1(&ctx)?,
        &d1(&ctx)?,
        &user.id,
        &input,
        &agenda_d1(&ctx)?,
        &calendars_d1(&ctx)?,
        now_unix,
    )
    .await
    {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(&ctx))?))
        }
        Err(err) => map_error(&ctx, err),
    }
}

/// `PATCH /api/tasks/:id` → 200 `{"task":{...}}`. Body: `UpdateTask` — every
/// field optional; a present `title` must uniquely match a non-untracked
/// category (400 otherwise). Status is never updatable this slice.
pub async fn update_task(
    mut req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let Some(id) = ctx.param("id") else {
        return json_error(&ctx, 404, "task not found");
    };
    let updates: UpdateTask = match req.json().await {
        Ok(updates) => updates,
        Err(_) => return json_error(&ctx, 400, "invalid body"),
    };
    match api_core::update_task(&categories_d1(&ctx)?, &d1(&ctx)?, &user.id, id, &updates).await {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(&ctx))?))
        }
        Err(err) => map_error(&ctx, err),
    }
}

/// `DELETE /api/tasks/:id` → 200 `{"success":true}` (soft delete; 404 for
/// missing/other-user tasks).
///
/// The focus pointer decides the auth gate: deleting the user's **focused**
/// task snaps its living event, so it uses the timer's Google gate (401
/// without a refreshable token); every other delete needs only the credential
/// (no Google token). The pointer is always cleared when it points at the
/// deleted id.
pub async fn delete_task(
    req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let Some(id) = ctx.param("id") else {
        return json_error(&ctx, 404, "task not found");
    };
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    let now_rfc3339 = api_core::unix_secs_to_rfc3339(now_unix);

    let users = users_d1(&ctx)?;
    let focused_task_id = users
        .get_by_id(&user.id)
        .await
        .ok()
        .flatten()
        .and_then(|row| row.focused_task_id);
    let is_focused = focused_task_id.as_deref() == Some(id);
    let repos = timer_d1(&ctx)?;
    let notify = crate::user_hub::UserHubNotify::new(&ctx.env);
    let session = if is_focused {
        match task_access(&req, &ctx, &user).await? {
            Ok(session) => Some(session),
            Err(response) => return Ok(response),
        }
    } else {
        None
    };
    let http = session
        .as_ref()
        .map(|session| session.http.as_ref() as &dyn api_core::HttpClient);
    let access = session.as_ref().map(|session| &session.access);

    match api_core::delete_task(
        http,
        &repos.calendars,
        &repos.events,
        &repos.operations,
        &repos.categories,
        &repos.logs,
        &users,
        access,
        &d1(&ctx)?,
        &user.id,
        id,
        &now_rfc3339,
        now_unix,
        &agenda_d1(&ctx)?,
        &notify,
    )
    .await
    {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(&ctx))?))
        }
        Err(err) => map_error(&ctx, err),
    }
}

// ──────────────────────────────────────────
// Timer actions (Google OAuth-gated)
// ──────────────────────────────────────────

/// D1 handles for one timer action. Every repo is constructed from a fresh
/// `ctx.d1("DB")` wrapper (D1Database is not Clone in worker 0.8.5).
struct TimerRepos {
    tasks: crate::db::D1TaskRepo,
    categories: crate::db::D1TaskCategoryRepo,
    lists: crate::db::D1TaskListRepo,
    calendars: crate::db::D1CalendarRepo,
    events: crate::db::D1CalendarEventRepo,
    operations: crate::db::D1CalendarEventOperationRepo,
    logs: crate::db::D1TaskLogRepo,
}

fn timer_d1(ctx: &RouteContext<Option<api_core::Config>>) -> Result<TimerRepos> {
    let db = || {
        ctx.d1("DB")
            .map_err(|_| Error::RustError("d1 binding not configured".to_string()))
    };
    Ok(TimerRepos {
        tasks: crate::db::D1TaskRepo::new(db()?),
        categories: crate::db::D1TaskCategoryRepo::new(db()?),
        lists: crate::db::D1TaskListRepo::new(db()?),
        calendars: crate::db::D1CalendarRepo::new(db()?),
        events: crate::db::D1CalendarEventRepo::new(db()?),
        operations: crate::db::D1CalendarEventOperationRepo::new(db()?),
        logs: crate::db::D1TaskLogRepo::new(db()?),
    })
}

/// POST /api/tasks/:id/start → 200 `{"task":{...},"event":{...}}`.
///
/// Opens a Google Calendar event now → now + 15 min — a fixed live marker,
/// independent of `duration_minutes` — (summary = task title,
/// `extendedProperties.shared.sanctuary_task_id` = task UUID) and marks the
/// task IN_PROGRESS. IN_PROGRESS is a column, not a singleton lock: starting
/// a task that is already IN_PROGRESS is a 200 no-op (event omitted), and
/// starting any other task opens a NEW event regardless of what else is
/// running. 400 on a missing writable calendar. Nothing is terminal since
/// the board slice: starting a COMPLETED/DISCARDED task opens a NEW event
/// (history stays).
pub async fn start_task(
    req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let session = match task_access(&req, &ctx, &user).await? {
        Ok(session) => session,
        Err(response) => return Ok(response),
    };
    let Some(id) = ctx.param("id") else {
        return json_error(&ctx, 404, "task not found");
    };
    let repos = timer_d1(&ctx)?;
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    let notify = crate::user_hub::UserHubNotify::new(&ctx.env);
    let result = api_core::start_task(
        session.http.as_ref(),
        &repos.calendars,
        &repos.events,
        &repos.operations,
        &repos.lists,
        &repos.categories,
        &repos.tasks,
        &repos.logs,
        &session.access,
        &user.id,
        id,
        now_unix,
        &agenda_d1(&ctx)?,
        &notify,
    )
    .await;
    respond_action(&ctx, result)
}

/// Runs one stop/pause/complete/discard handler body (all five share the
/// session gate, the id param, and the response serialization; `start` is
/// spelled out above because it takes the extra list repo).
macro_rules! timer_action {
    ($name:ident, $path:path, $doc:literal) => {
        #[doc = $doc]
        pub async fn $name(
            req: Request,
            ctx: RouteContext<Option<api_core::Config>>,
        ) -> Result<Response> {
            let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
                return unauthorized(&ctx);
            };
            let session = match task_access(&req, &ctx, &user).await? {
                Ok(session) => session,
                Err(response) => return Ok(response),
            };
            let Some(id) = ctx.param("id") else {
                return json_error(&ctx, 404, "task not found");
            };
            let repos = timer_d1(&ctx)?;
            let users = users_d1(&ctx)?;
            let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
            let notify = crate::user_hub::UserHubNotify::new(&ctx.env);
            let result = $path(
                session.http.as_ref(),
                &repos.calendars,
                &repos.events,
                &repos.operations,
                &repos.categories,
                &repos.tasks,
                &repos.logs,
                &users,
                &session.access,
                &user.id,
                id,
                now_unix,
                &agenda_d1(&ctx)?,
                &notify,
            )
            .await;
            respond_action(&ctx, result)
        }
    };
}

timer_action!(
    stop_task,
    api_core::stop_task,
    "POST /api/tasks/:id/stop → 200 `{\"task\":{...},\"event\":{...}|null}`. Patches the running event's end to now and flips the task back to OPEN (idempotent when the event is already closed in Google)."
);

timer_action!(
    pause_task,
    api_core::pause_task,
    "POST /api/tasks/:id/pause → 200 `{\"task\":{...},\"event\":{...}|null}`. Same event close as stop; the log row says `paused`."
);

timer_action!(
    complete_task,
    api_core::complete_task,
    "POST /api/tasks/:id/complete → 200 `{\"task\":{...},\"event\":{...}|null}`. PATCHes the latest started event to now only while the task is still IN_PROGRESS (`stopped` then `completed` logs); otherwise it writes the terminal status + `completed` log and leaves the already-closed event's end alone. Idempotent 200 for already COMPLETED tasks."
);

timer_action!(
    discard_task,
    api_core::discard_task,
    "POST /api/tasks/:id/discard → 200 `{\"task\":{...},\"event\":{...}|null}`. PATCHes the latest started event to now only while the task is still IN_PROGRESS (`stopped` then `discarded` logs); otherwise it writes the terminal status + `discarded` log and leaves the already-closed event's end alone. Idempotent 200 for already DISCARDED tasks."
);

/// Serializes a `TaskActionResponse` (or maps the error).
fn respond_action(
    ctx: &RouteContext<Option<api_core::Config>>,
    result: Result<api_core::TaskActionResponse, TasksError>,
) -> Result<Response> {
    match result {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(ctx))?))
        }
        Err(err) => map_error(ctx, err),
    }
}

/// POST /api/tasks/:id/move → 200 `{"task":{...},"event":{...}|null}`.
///
/// The board drop (ADR 0002 § Move API): dispatches the transition matrix
/// (start/stop/pause/complete/discard/plan/unplan/reopen) through the
/// existing timer verbs, then places the task at `sort_order` in the target
/// status. `sort_order` is optional: omitted (or null) means "no drop
/// position" and the server applies the column default (OPEN/PLANNED append
/// except a pause prepends; Done/Discarded/In Progress prepend; same-status
/// omit is a no-op). Same-status moves with a rank are reorders — including
/// IN_PROGRESS → IN_PROGRESS: In Progress is a real pile, not a singleton.
/// A move to IN_PROGRESS is just `start` and opens a NEW event even while
/// other tasks already run (never a 409).
///
/// Optional `date` (`YYYY-MM-DD`, `PLANNED`/`WAITING` targets only, ADR 0013
/// § `/move` with a date): runs the status transition first, then places the
/// task's single agenda row on that date. With `date`, `sort_order` is the
/// position within that day and the Board column takes its default rank;
/// same status + `date` writes no log and never re-ranks the Board. Invalid
/// date/rank is a 400 before any write or Google call; a failed explicit date
/// write is returned as an error after the committed status.
///
/// The auth gate is **per action** (credential + token refresh only when Google
/// would be touched):
/// - `needs_google`: target is IN_PROGRESS (start), or the current status is
///   IN_PROGRESS and the target is not (exit: stop/pause/complete/discard).
/// - Otherwise the session cookie or API key bearer is enough, like CRUD.
///
/// Body faults (unknown status, a `date` outside `PLANNED`/`WAITING`, invalid
/// date, negative `sort_order`) are 400; a missing/other-user/soft-deleted
/// task is 404 (checked before the gate, so a nonexistent task is never a
/// 401).
pub async fn move_task(
    mut req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let Some(id) = ctx.param("id") else {
        return json_error(&ctx, 404, "task not found");
    };
    let input: MoveTaskInput = match req.json().await {
        Ok(input) => input,
        Err(_) => return json_error(&ctx, 400, "invalid body"),
    };
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    let repos = timer_d1(&ctx)?;
    let notify = crate::user_hub::UserHubNotify::new(&ctx.env);

    // Load the task BEFORE choosing the gate: a missing/soft-deleted/
    // other-user task is a plain 404, never a 401.
    let task = match repos.tasks.get_by_id(id).await {
        Ok(Some(task)) => task,
        Ok(None) => return json_error(&ctx, 404, "task not found"),
        Err(err) => return map_error(&ctx, TasksError::Repo(err)),
    };
    if task.user_id != user.id {
        return json_error(&ctx, 404, "task not found");
    }

    let needs_google = input.status == api_core::TASK_STATUS_IN_PROGRESS
        || (task.status == api_core::TASK_STATUS_IN_PROGRESS
            && input.status != api_core::TASK_STATUS_IN_PROGRESS);
    let session = if needs_google {
        match task_access(&req, &ctx, &user).await? {
            Ok(session) => Some(session),
            Err(response) => return Ok(response),
        }
    } else {
        None
    };
    let http = session
        .as_ref()
        .map(|session| session.http.as_ref() as &dyn api_core::HttpClient);
    let access = session.as_ref().map(|session| &session.access);

    let result = api_core::move_task(
        http,
        &repos.calendars,
        &repos.events,
        &repos.operations,
        &repos.lists,
        &repos.categories,
        &repos.tasks,
        &repos.logs,
        &users_d1(&ctx)?,
        access,
        &user.id,
        id,
        now_unix,
        &input,
        &agenda_d1(&ctx)?,
        &notify,
    )
    .await;
    match result {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(&ctx))?))
        }
        Err(err) => map_error(&ctx, err),
    }
}

// ──────────────────────────────────────────
// Focus verbs (task-focus, slice 3)
// ──────────────────────────────────────────

/// Serializes a `FocusTaskResponse` (or maps the error).
fn respond_focus(
    ctx: &RouteContext<Option<api_core::Config>>,
    result: Result<api_core::FocusTaskResponse, TasksError>,
) -> Result<Response> {
    match result {
        Ok(response) => {
            let response = Response::from_json(&response)?;
            Ok(response.with_headers(crate::auth::json_headers(crate::auth::frontend_url(ctx))?))
        }
        Err(err) => map_error(ctx, err),
    }
}

/// `POST /api/tasks/:id/focus` → 200 `{"task":{...},"previous":{...}|null,"events":[...]}`.
///
/// Focuses the task's live calendar segment (task-focus, slice 3): on a
/// switch the previous focused task is snapped and its unfocused continuation
/// opens, the focused task gets a flagged segment, and the user's
/// `focused_task_id` pointer moves. Focus is IN_PROGRESS-only (400 otherwise);
/// a missing/other-user/soft-deleted task is 404; already-focused is a 200
/// no-op (or a repair when the flagged chip is gone).
///
/// Same gate as `/start`: session + a refreshable Google token (401 otherwise)
/// — even for the 200 no-op.
pub async fn focus_task(
    req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let session = match task_access(&req, &ctx, &user).await? {
        Ok(session) => session,
        Err(response) => return Ok(response),
    };
    let Some(id) = ctx.param("id") else {
        return json_error(&ctx, 404, "task not found");
    };
    let repos = timer_d1(&ctx)?;
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    let notify = crate::user_hub::UserHubNotify::new(&ctx.env);
    let result = api_core::focus_task(
        session.http.as_ref(),
        &repos.calendars,
        &repos.events,
        &repos.operations,
        &repos.lists,
        &repos.categories,
        &repos.tasks,
        &repos.logs,
        &users_d1(&ctx)?,
        &session.access,
        &user.id,
        id,
        now_unix,
        &notify,
    )
    .await;
    respond_focus(&ctx, result)
}

/// `DELETE /api/focus` → 200 `{"task":{...}|null,"previous":null,"events":[...]}`.
///
/// Drops the focus pointer, snapping the focused chip and opening an
/// unprefixed continuation. An empty/invalid pointer is a 200 no-op
/// (`task: null`). Same gate as `/start` (session + refreshable token,
/// required even for the no-op). `DELETE /api/focus` is NOT under
/// `/api/tasks/:id`.
pub async fn delete_focus(
    req: Request,
    ctx: RouteContext<Option<api_core::Config>>,
) -> Result<Response> {
    let Some(user) = crate::auth::authenticate(&req, &ctx).await else {
        return unauthorized(&ctx);
    };
    let session = match task_access(&req, &ctx, &user).await? {
        Ok(session) => session,
        Err(response) => return Ok(response),
    };
    let repos = timer_d1(&ctx)?;
    let now_unix = (worker::Date::now().as_millis() / 1000) as i64;
    let notify = crate::user_hub::UserHubNotify::new(&ctx.env);
    let result = api_core::delete_focus(
        session.http.as_ref(),
        &repos.calendars,
        &repos.events,
        &repos.operations,
        &repos.categories,
        &repos.tasks,
        &repos.logs,
        &users_d1(&ctx)?,
        &session.access,
        &user.id,
        now_unix,
        &notify,
    )
    .await;
    respond_focus(&ctx, result)
}

//! rusqlite implementations of api-core calendar/token repo traits.
//!
//! Bind order mirrors `apps/worker/src/db/calendar.rs` and
//! `apps/worker/src/db/mod.rs` (`D1TokenRepo`). SQL constants come from
//! `api_core::repo::*`.

use api_core::models::{
    CalendarEvent, CalendarEventOperation, GoogleCalendar, GoogleOAuthToken, NewCalendar,
    NewCalendarEvent, NewCalendarEventOperation, NewToken, NewWatchChannel, StandaloneCalendarSeed,
    WatchChannel,
};
use api_core::digest::repo::{EventSpan, EventSpanKeyRow, EventSpanRow};
use api_core::digest::upsert_dirty_dates;
use api_core::repo::{
    build_event_upsert_if_owner_sql, build_event_upsert_sql, build_replica_seen_insert_sql,
    chunk_events_for_upsert, CalendarEventOperationRepo, CalendarEventRepo, CalendarRepo, RepoError,
    TokenRepo,
    WatchChannelRepo, CALENDAR_BEGIN_REPLICA_RESEED_SQL, CALENDAR_BUMP_DIRTY_REQUESTED_SQL,
    CALENDAR_CLEAR_AUTHORIZATION_REQUIRED_SQL, CALENDAR_DELETE_SQL,
    CALENDAR_GET_BY_GOOGLE_CAL_ID_SQL, CALENDAR_GET_BY_ID_SQL,
    CALENDAR_GET_BY_ID_UNFILTERED_SQL, CALENDAR_INSERT_STANDALONE_SQL, CALENDAR_LEASE_HELD_SQL,
    CALENDAR_LIST_BY_USER_ID_SQL, CALENDAR_LIST_STATE_GET_SQL, CALENDAR_LIST_STATE_UPSERT_SQL,
    CALENDAR_LIST_SYNC_ENABLED_SQL,
    CALENDAR_LIST_USER_IDS_SQL, CALENDAR_MARK_DIRTY_APPLIED_SQL, CALENDAR_RECORD_SYNC_ATTEMPT_SQL,
    CALENDAR_RECORD_SYNC_CONTENTION_SQL, CALENDAR_RECORD_SYNC_FAILURE_SQL,
    CALENDAR_RECORD_SYNC_SUCCESS_IF_OWNER_SQL,
    CALENDAR_RECORD_SYNC_SUCCESS_SQL, CALENDAR_RELEASE_LEASE_SQL, CALENDAR_RENEW_LEASE_SQL,
    CALENDAR_SET_EVENT_COVERAGE_SQL, CALENDAR_SET_EVENT_LABELS_SQL, CALENDAR_SET_SYNC_ENABLED_SQL,
    CALENDAR_SET_WATCH_COVERAGE_SQL, CALENDAR_TRY_ACQUIRE_LEASE_SQL, CALENDAR_UPDATE_SYNC_STATE_SQL,
    CALENDAR_UPSERT_SQL, EVENT_CLEAR_QUARANTINE_FOR_CALENDAR_SQL,
    EVENT_CLEAR_REPLICA_SEEN_FOR_CALENDAR_SQL, EVENT_DELETE_BY_GOOGLE_EVENT_ID_IF_OWNER_SQL,
    EVENT_DELETE_BY_GOOGLE_EVENT_ID_SQL, EVENT_DELETE_SQL, EVENT_DELETE_STALE_SQL,
    EVENT_GET_BY_CALENDAR_AND_GOOGLE_ID_SQL, EVENT_GET_BY_ID_SQL, EVENT_GET_ID_BY_NATURAL_KEY_SQL,
    EVENT_LIST_BY_USER_ID_AND_TIME_RANGE_SQL, EVENT_LIST_RUNNING_BY_USER_ID_SQL,
    EVENT_REASSIGN_CALENDAR_SQL, EVENT_SWEEP_ABSENT_IF_OWNER_SQL,
    EVENT_SWEEP_ABSENT_SPANS_IF_OWNER_SQL,
    EVENT_UPSERT_QUARANTINE_SQL,
    OPERATION_GET_BY_ID_SQL,
    OPERATION_INSERT_SQL, OPERATION_UPDATE_PROGRESS_SQL, OPERATION_UPDATE_STATUS_SQL,
    REPLICA_SEEN_INSERT_CHUNK_SIZE, TOKEN_DELETE_SQL, TOKEN_GET_BY_USER_ID_SQL, TOKEN_UPSERT_SQL,
    WATCH_CHANNEL_DELETE_BY_CALENDAR_ID_SQL, WATCH_CHANNEL_DELETE_BY_ID_SQL,
    WATCH_CHANNEL_GET_BY_CHANNEL_ID_SQL, WATCH_CHANNEL_INSERT_SQL, WATCH_CHANNEL_LIST_ALL_SQL,
    WATCH_CHANNEL_LIST_BY_CALENDAR_ID_SQL, WATCH_CHANNEL_LIST_BY_USER_ID_SQL,
    WATCH_CHANNEL_LIST_UNEXPIRED_BY_CALENDAR_ID_SQL,
};
use rusqlite::Connection;
use serde::Deserialize;

use crate::{exec, exec_changes, query_one, query_vec, Db};

use super::{
    calendar_owner, event_span, mark_dirty_both, mark_dirty_for_deleted_calendar, mark_dirty_spans,
    run_calendar_upsert,
};

/// One event's dirty-marking inputs for the single-event write paths (upsert,
/// delete): the calendar it belongs to plus the span(s) it touches.
struct DirtySpan {
    calendar_id: String,
    old: Option<EventSpanRow>,
    new: OwnedSpan,
}

/// One upsert chunk's dirty-marking inputs, captured **before** the events move
/// into the upsert SQL.
///
/// The owner is resolved **once per chunk** and every stored span comes back in
/// one `google_event_id IN (…)` SELECT, so a batch costs two reads and one
/// dirty statement instead of three round trips per event. The batch shares one
/// calendar (the fenced upsert already binds `chunk[0].calendar_id`), so one
/// owner is correct; a missing/soft-deleted calendar means no mark at all.
struct DirtyChunk {
    user_id: Option<String>,
    /// Local dates touched by new or changed events.
    dates: Vec<String>,
}

/// Owned copy of [`EventSpan`].
struct OwnedSpan {
    start: String,
    end: String,
    start_tz: String,
    end_tz: String,
}

impl OwnedSpan {
    fn as_span(&self) -> EventSpan<'_> {
        EventSpan {
            start_rfc3339: &self.start,
            end_rfc3339: &self.end,
            start_time_zone: &self.start_tz,
            end_time_zone: &self.end_tz,
        }
    }

    fn from_row(row: &EventSpanRow) -> Self {
        Self {
            start: row.start_time.clone(),
            end: row.end_time.clone(),
            start_tz: row.start_time_zone.clone(),
            end_tz: row.end_time_zone.clone(),
        }
    }
}

pub(crate) fn lock(db: &Db) -> Result<std::sync::MutexGuard<'_, Connection>, RepoError> {
    db.lock()
        .map_err(|_| RepoError::Backend("sqlite mutex poisoned".into()))
}

pub(crate) fn now_rfc3339_wall() -> String {
    // Repos that generate timestamps for upsert without a caller clock use a
    // fixed far-past stamp only if needed; calendar upsert in tests seeds rows
    // directly. Prefer a deterministic clock for pure SQL tests.
    "2026-01-01T00:00:00Z".to_string()
}

// ── CalendarRepo ────────────────────────────────────────────────────────────

pub struct SqliteCalendarRepo {
    db: Db,
}

impl SqliteCalendarRepo {
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl CalendarRepo for SqliteCalendarRepo {
    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<GoogleCalendar>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(&conn, CALENDAR_LIST_BY_USER_ID_SQL, &[&user_id])
    }

    async fn list_sync_enabled(&self) -> Result<Vec<GoogleCalendar>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(&conn, CALENDAR_LIST_SYNC_ENABLED_SQL, &[])
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<GoogleCalendar>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(&conn, CALENDAR_GET_BY_ID_SQL, &[&id])
    }

    async fn get_by_id_unfiltered(&self, id: &str) -> Result<Option<GoogleCalendar>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(&conn, CALENDAR_GET_BY_ID_UNFILTERED_SQL, &[&id])
    }

    async fn get_by_google_cal_id(
        &self,
        user_id: &str,
        google_cal_id: &str,
    ) -> Result<Option<GoogleCalendar>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(
            &conn,
            CALENDAR_GET_BY_GOOGLE_CAL_ID_SQL,
            &[&user_id, &google_cal_id],
        )
    }

    async fn upsert(&self, calendar: NewCalendar) -> Result<(), RepoError> {
        self.upsert_batch(vec![calendar]).await
    }

    async fn upsert_batch(&self, calendars: Vec<NewCalendar>) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        for calendar in calendars {
            let id = uuid::Uuid::new_v4().to_string();
            let now = now_rfc3339_wall();
            let is_primary = i64::from(calendar.is_primary);
            let sync_enabled = i64::from(calendar.sync_enabled);
            let last_synced: Option<&str> = calendar.last_synced_at.as_deref();
            run_calendar_upsert(
                &conn,
                &calendar.user_id,
                &calendar.google_calendar_id,
                &now,
                |conn| {
                    exec(
                        conn,
                        CALENDAR_UPSERT_SQL,
                        &[
                            &id,
                            &calendar.user_id,
                            &calendar.google_calendar_id,
                            &calendar.summary,
                            &calendar.time_zone,
                            &is_primary,
                            &calendar.access_role,
                            &sync_enabled,
                            &calendar.sync_token,
                            &last_synced,
                            &now,
                            &now,
                        ],
                    )
                },
            )?;
        }
        Ok(())
    }

    async fn insert_standalone(&self, seed: &StandaloneCalendarSeed) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // Every health/identity column lives in the statement; the conflict
        // clause only clears `deleted_at`, so an existing row (and its
        // zone/labels) is kept and a soft-deleted one lives again.
        run_calendar_upsert(
            &conn,
            &seed.user_id,
            &seed.google_calendar_id,
            &seed.now_rfc3339,
            |conn| {
                exec(
                    conn,
                    CALENDAR_INSERT_STANDALONE_SQL,
                    &[
                        &seed.id,
                        &seed.user_id,
                        &seed.google_calendar_id,
                        &seed.summary,
                        &seed.time_zone,
                        &seed.now_rfc3339, // last_synced_at
                        &seed.now_rfc3339, // last_success_at
                        &seed.event_labels,
                        &seed.now_rfc3339, // event_labels_updated_at
                        &seed.now_rfc3339, // created_at
                        &seed.now_rfc3339, // updated_at
                    ],
                )
            },
        )
    }

    async fn update_sync_state(
        &self,
        id: &str,
        sync_token: &str,
        last_synced_at_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        let now = now_rfc3339_wall();
        exec(
            &conn,
            CALENDAR_UPDATE_SYNC_STATE_SQL,
            &[&sync_token, &last_synced_at_rfc3339, &now, &id],
        )
    }

    async fn record_sync_attempt(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // Binds: now, now, id
        exec(
            &conn,
            CALENDAR_RECORD_SYNC_ATTEMPT_SQL,
            &[&now_rfc3339, &now_rfc3339, &id],
        )
    }

    async fn record_sync_success(
        &self,
        id: &str,
        sync_token: &str,
        query_fingerprint: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // Binds: token, last_synced_at, last_success_at, last_attempt_at,
        // fingerprint, updated_at, id
        exec(
            &conn,
            CALENDAR_RECORD_SYNC_SUCCESS_SQL,
            &[
                &sync_token,
                &now_rfc3339,
                &now_rfc3339,
                &now_rfc3339,
                &query_fingerprint,
                &now_rfc3339,
                &id,
            ],
        )
    }

    async fn record_sync_success_if_owner(
        &self,
        id: &str,
        sync_token: &str,
        query_fingerprint: &str,
        lease_owner: &str,
        now_rfc3339: &str,
    ) -> Result<bool, RepoError> {
        let conn = lock(&self.db)?;
        // Binds: token, last_synced_at, last_success_at, last_attempt_at,
        // fingerprint, updated_at, id, lease_owner, now (lease check).
        let changes = exec_changes(
            &conn,
            CALENDAR_RECORD_SYNC_SUCCESS_IF_OWNER_SQL,
            &[
                &sync_token,
                &now_rfc3339,
                &now_rfc3339,
                &now_rfc3339,
                &query_fingerprint,
                &now_rfc3339,
                &id,
                &lease_owner,
                &now_rfc3339,
            ],
        )?;
        Ok(changes > 0)
    }

    async fn record_sync_failure(
        &self,
        id: &str,
        error_code: &str,
        sync_status: &str,
        next_retry_rfc3339: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_RECORD_SYNC_FAILURE_SQL,
            &[
                &error_code,
                &sync_status,
                &next_retry_rfc3339,
                &now_rfc3339,
                &id,
            ],
        )
    }

    async fn record_sync_contention(
        &self,
        id: &str,
        error_code: &str,
        sync_status: &str,
        next_retry_rfc3339: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_RECORD_SYNC_CONTENTION_SQL,
            &[
                &error_code,
                &sync_status,
                &next_retry_rfc3339,
                &now_rfc3339,
                &id,
            ],
        )
    }

    async fn begin_replica_reseed(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_BEGIN_REPLICA_RESEED_SQL,
            &[&now_rfc3339, &id],
        )
    }

    async fn try_acquire_lease(
        &self,
        id: &str,
        owner: &str,
        now_rfc3339: &str,
        expires_rfc3339: &str,
    ) -> Result<bool, RepoError> {
        // Binds: owner, expires, now, id, owner, now.
        {
            let conn = lock(&self.db)?;
            exec(
                &conn,
                CALENDAR_TRY_ACQUIRE_LEASE_SQL,
                &[
                    &owner,
                    &expires_rfc3339,
                    &now_rfc3339,
                    &id,
                    &owner,
                    &now_rfc3339,
                ],
            )?;
        }
        // Verify ownership (same as D1).
        match self.get_by_id(id).await? {
            Some(cal) => Ok(cal.lease_owner == owner),
            None => Ok(false),
        }
    }

    async fn release_lease(
        &self,
        id: &str,
        owner: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_RELEASE_LEASE_SQL,
            &[&now_rfc3339, &id, &owner],
        )
    }

    async fn renew_lease(
        &self,
        id: &str,
        owner: &str,
        expires_rfc3339: &str,
        now_rfc3339: &str,
    ) -> Result<bool, RepoError> {
        let conn = lock(&self.db)?;
        let changes = exec_changes(
            &conn,
            CALENDAR_RENEW_LEASE_SQL,
            &[&expires_rfc3339, &now_rfc3339, &id, &owner],
        )?;
        Ok(changes > 0)
    }

    async fn bump_dirty_requested(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_BUMP_DIRTY_REQUESTED_SQL,
            &[&now_rfc3339, &id],
        )
    }

    async fn mark_dirty_applied(
        &self,
        id: &str,
        generation: i64,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // Binds: gen, now, id, gen
        exec(
            &conn,
            CALENDAR_MARK_DIRTY_APPLIED_SQL,
            &[&generation, &now_rfc3339, &id, &generation],
        )
    }

    async fn set_sync_enabled(
        &self,
        id: &str,
        enabled: bool,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        let enabled_i = i64::from(enabled);
        exec(
            &conn,
            CALENDAR_SET_SYNC_ENABLED_SQL,
            &[&enabled_i, &now_rfc3339, &id],
        )
    }

    async fn set_event_labels(
        &self,
        id: &str,
        event_labels_json: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_SET_EVENT_LABELS_SQL,
            &[&event_labels_json, &now_rfc3339, &now_rfc3339, &id],
        )
    }

    async fn set_watch_coverage(
        &self,
        id: &str,
        coverage: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_SET_WATCH_COVERAGE_SQL,
            &[&coverage, &now_rfc3339, &id],
        )
    }

    async fn set_event_coverage(
        &self,
        id: &str,
        coverage: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_SET_EVENT_COVERAGE_SQL,
            &[&coverage, &now_rfc3339, &id],
        )
    }

    async fn delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // The owner is read **before** the soft delete: the calendar is
        // invisible to `DIGEST_CALENDAR_OWNER_SQL` afterwards.
        let owner = calendar_owner(&conn, id).ok().flatten();
        let changes = exec_changes(
            &conn,
            CALENDAR_DELETE_SQL,
            &[&now_rfc3339, &now_rfc3339, &id],
        )?;
        // Best-effort: a lost dirty mark only delays a rebuild, while a failed
        // delete would lose the calendar. Only a delete that actually happened
        // marks (a re-delete of an already-deleted calendar is a no-op).
        if changes > 0 {
            if let Some(user_id) = owner {
                let _ = mark_dirty_for_deleted_calendar(&conn, &user_id, id, now_rfc3339);
            }
        }
        Ok(())
    }

    async fn get_calendar_list_sync_token(
        &self,
        user_id: &str,
    ) -> Result<Option<String>, RepoError> {
        #[derive(Deserialize)]
        struct Row {
            sync_token: String,
        }
        let conn = lock(&self.db)?;
        let row: Option<Row> = query_one(&conn, CALENDAR_LIST_STATE_GET_SQL, &[&user_id])?;
        Ok(row.map(|r| r.sync_token))
    }

    async fn set_calendar_list_sync_token(
        &self,
        user_id: &str,
        token: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            CALENDAR_LIST_STATE_UPSERT_SQL,
            &[&user_id, &token, &now_rfc3339],
        )
    }

    async fn list_user_ids_with_calendars(&self) -> Result<Vec<String>, RepoError> {
        #[derive(Deserialize)]
        struct Row {
            user_id: String,
        }
        let conn = lock(&self.db)?;
        let rows: Vec<Row> = query_vec(&conn, CALENDAR_LIST_USER_IDS_SQL, &[])?;
        Ok(rows.into_iter().map(|r| r.user_id).collect())
    }

    async fn clear_authorization_required_for_user(
        &self,
        user_id: &str,
        next_retry_rfc3339: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // Binds: next_retry, now, user_id.
        exec(
            &conn,
            CALENDAR_CLEAR_AUTHORIZATION_REQUIRED_SQL,
            &[&next_retry_rfc3339, &now_rfc3339, &user_id],
        )
    }
}

// ── CalendarEventRepo ───────────────────────────────────────────────────────

pub struct SqliteCalendarEventRepo {
    db: Db,
}

impl SqliteCalendarEventRepo {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Best-effort dirty marking for one event: unions the stored span (when
    /// there is one) with the incoming span and upserts their local dates ±1
    /// day. A missing/soft-deleted calendar, an unknown event or an
    /// unparseable stamp is a silent no-op — the Google cache stays the source
    /// of truth and a calendar write must never fail over digest bookkeeping.
    fn mark_dirty(
        conn: &Connection,
        calendar_id: &str,
        old_span: Option<&EventSpanRow>,
        new_span: Option<EventSpan>,
        now_rfc3339: &str,
    ) {
        let Ok(Some(user_id)) = calendar_owner(conn, calendar_id) else {
            return;
        };
        let mut spans: Vec<EventSpan<'_>> = Vec::new();
        if let Some(span) = old_span {
            spans.push(span.as_span());
        }
        if let Some(span) = new_span {
            spans.push(span);
        }
        let _ = mark_dirty_spans(conn, &user_id, &spans, now_rfc3339);
    }

    /// Best-effort dirty marking for several **stored** spans of one calendar
    /// (the absent sweep): one owner lookup and one dirty statement for the
    /// union of their dates, not one round trip per row.
    fn mark_dirty_for_stored_spans(
        conn: &Connection,
        calendar_id: &str,
        rows: &[EventSpanRow],
        now_rfc3339: &str,
    ) {
        if rows.is_empty() {
            return;
        }
        let Ok(Some(user_id)) = calendar_owner(conn, calendar_id) else {
            return;
        };
        let spans: Vec<EventSpan<'_>> = rows.iter().map(EventSpanRow::as_span).collect();
        let _ = mark_dirty_spans(conn, &user_id, &spans, now_rfc3339);
    }

    /// Dirty-marking inputs for one batch, captured **before** the events move
    /// into the upsert SQL.
    ///
    /// Batching: one owner lookup and **one** span SELECT (`google_event_id IN
    /// (…)`) per chunk, not one of each per event. The chunk shares a calendar,
    /// so the owner is a single answer.
    fn gather_dirty(
        conn: &Connection,
        events: &[NewCalendarEvent],
    ) -> Result<DirtyChunk, RepoError> {
        let Some(first) = events.first() else {
            return Ok(DirtyChunk {
                user_id: None,
                dates: Vec::new(),
            });
        };
        let calendar_id = first.calendar_id.as_str();
        let user_id = calendar_owner(conn, calendar_id)?;
        if user_id.is_none() {
            // Missing/soft-deleted calendar: no mark at all.
            return Ok(DirtyChunk {
                user_id: None,
                dates: Vec::new(),
            });
        }
        let google_event_ids: Vec<String> = events
            .iter()
            .map(|event| event.google_event_id.clone())
            .collect();
        let (sql, args) =
            api_core::digest::build_event_spans_by_google_ids_sql(calendar_id, &google_event_ids);
        let params: Vec<&dyn rusqlite::types::ToSql> = args
            .iter()
            .map(|arg| arg as &dyn rusqlite::types::ToSql)
            .collect();
        let stored: Vec<EventSpanKeyRow> = query_vec(conn, &sql, &params)?;
        Ok(DirtyChunk {
            user_id,
            dates: upsert_dirty_dates(&stored, events),
        })
    }

    /// One dirty statement per consumer for the whole chunk.
    fn apply_dirty(conn: &Connection, pending: &DirtyChunk, now_rfc3339: &str) {
        let Some(user_id) = pending.user_id.as_deref() else {
            return;
        };
        let _ = mark_dirty_both(conn, user_id, &pending.dates, now_rfc3339);
    }

    /// Dirty-marking input from a stored row (a delete has no incoming span).
    fn dirty_from_stored(calendar_id: &str, stored: Option<EventSpanRow>) -> Option<DirtySpan> {
        let stored = stored?;
        Some(DirtySpan {
            calendar_id: calendar_id.to_string(),
            new: OwnedSpan::from_row(&stored),
            old: None,
        })
    }

    /// The stored span of one event by local id, for a delete.
    fn stored_span_by_id(conn: &Connection, id: &str) -> Result<Option<DirtySpan>, RepoError> {
        #[derive(Deserialize)]
        struct KeyRow {
            calendar_id: String,
            google_event_id: String,
        }
        let key: Option<KeyRow> = query_one(
            conn,
            "SELECT calendar_id, google_event_id FROM calendar_events WHERE id = ?",
            &[&id],
        )?;
        let Some(key) = key else {
            return Ok(None);
        };
        let stored = event_span(conn, &key.calendar_id, &key.google_event_id)?;
        Ok(Self::dirty_from_stored(&key.calendar_id, stored))
    }

    fn lookup_id_by_natural_key(
        conn: &Connection,
        calendar_id: &str,
        google_event_id: &str,
    ) -> Result<Option<String>, RepoError> {
        #[derive(Deserialize)]
        struct EventIdRow {
            id: String,
        }
        let row: Option<EventIdRow> = query_one(
            conn,
            EVENT_GET_ID_BY_NATURAL_KEY_SQL,
            &[&calendar_id, &google_event_id],
        )?;
        Ok(row.map(|r| r.id))
    }

    fn run_upsert(conn: &Connection, sql: &str, args: &[String]) -> Result<(), RepoError> {
        let params: Vec<&dyn rusqlite::types::ToSql> = args
            .iter()
            .map(|a| a as &dyn rusqlite::types::ToSql)
            .collect();
        exec(conn, sql, &params)
    }

    fn run_upsert_changes(
        conn: &Connection,
        sql: &str,
        args: &[String],
    ) -> Result<usize, RepoError> {
        let params: Vec<&dyn rusqlite::types::ToSql> = args
            .iter()
            .map(|a| a as &dyn rusqlite::types::ToSql)
            .collect();
        exec_changes(conn, sql, &params)
    }
}

#[async_trait::async_trait(?Send)]
impl CalendarEventRepo for SqliteCalendarEventRepo {
    async fn upsert(
        &self,
        event: NewCalendarEvent,
        now_rfc3339: &str,
    ) -> Result<String, RepoError> {
        let conn = lock(&self.db)?;
        let id = match Self::lookup_id_by_natural_key(
            &conn,
            &event.calendar_id,
            &event.google_event_id,
        )? {
            Some(existing) => existing,
            None => uuid::Uuid::new_v4().to_string(),
        };
        let old = event_span(&conn, &event.calendar_id, &event.google_event_id)?;
        let user_id = calendar_owner(&conn, &event.calendar_id)?;
        let mut spans = vec![EventSpan {
            start_rfc3339: &event.start_time,
            end_rfc3339: &event.end_time,
            start_time_zone: &event.start_time_zone,
            end_time_zone: &event.end_time_zone,
        }];
        spans.extend(old.as_ref().map(EventSpanRow::as_span));
        let pending = DirtyChunk {
            user_id,
            dates: api_core::digest::dirty_dates_for_spans(&spans),
        };
        let (sql, args) = build_event_upsert_sql(
            std::slice::from_ref(&event),
            now_rfc3339,
            vec![id.clone()],
        );
        Self::run_upsert(&conn, &sql, &args)?;
        Self::apply_dirty(&conn, &pending, now_rfc3339);
        Ok(id)
    }

    async fn upsert_batch(
        &self,
        events: Vec<NewCalendarEvent>,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        // Mint candidate UUIDs; ON CONFLICT(calendar_id, google_event_id)
        // preserves existing id and sets deleted_at = NULL (no per-event SELECT).
        // Chunks never mix `preserve_category`: both category merge guards bind
        // one statement-level flag.
        let conn = lock(&self.db)?;
        for chunk in chunk_events_for_upsert(&events) {
            let pending = Self::gather_dirty(&conn, chunk)?;
            let ids: Vec<String> = (0..chunk.len())
                .map(|_| uuid::Uuid::new_v4().to_string())
                .collect();
            let (sql, args) = build_event_upsert_sql(chunk, now_rfc3339, ids);
            Self::run_upsert(&conn, &sql, &args)?;
            Self::apply_dirty(&conn, &pending, now_rfc3339);
        }
        Ok(())
    }

    async fn upsert_batch_if_owner(
        &self,
        events: Vec<NewCalendarEvent>,
        lease_owner: &str,
        now_rfc3339: &str,
    ) -> Result<bool, RepoError> {
        if events.is_empty() {
            return Ok(true);
        }
        // Same mint-UUID + chunking as upsert_batch; fence binds unchanged.
        let conn = lock(&self.db)?;
        for chunk in chunk_events_for_upsert(&events) {
            let calendar_id = chunk[0].calendar_id.as_str();
            let pending = Self::gather_dirty(&conn, chunk)?;
            let ids: Vec<String> = (0..chunk.len())
                .map(|_| uuid::Uuid::new_v4().to_string())
                .collect();
            let (sql, args) = build_event_upsert_if_owner_sql(
                chunk,
                now_rfc3339,
                ids,
                calendar_id,
                lease_owner,
            );
            let changes = Self::run_upsert_changes(&conn, &sql, &args)?;
            if changes == 0 {
                return Ok(false);
            }
            Self::apply_dirty(&conn, &pending, now_rfc3339);
        }
        Ok(true)
    }


    async fn get_by_id(&self, id: &str) -> Result<Option<CalendarEvent>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(&conn, EVENT_GET_BY_ID_SQL, &[&id])
    }

    async fn get_by_calendar_and_google_id(
        &self,
        calendar_id: &str,
        google_event_id: &str,
    ) -> Result<Option<CalendarEvent>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(
            &conn,
            EVENT_GET_BY_CALENDAR_AND_GOOGLE_ID_SQL,
            &[&calendar_id, &google_event_id],
        )
    }

    async fn list_by_user_id_and_time_range(
        &self,
        user_id: &str,
        start_rfc3339: &str,
        end_rfc3339: &str,
    ) -> Result<Vec<CalendarEvent>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(
            &conn,
            EVENT_LIST_BY_USER_ID_AND_TIME_RANGE_SQL,
            &[&user_id, &end_rfc3339, &start_rfc3339],
        )
    }

    async fn list_running_by_user_id(
        &self,
        user_id: &str,
        now_rfc3339: &str,
    ) -> Result<Vec<CalendarEvent>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(
            &conn,
            EVENT_LIST_RUNNING_BY_USER_ID_SQL,
            &[&user_id, &now_rfc3339, &now_rfc3339],
        )
    }

    async fn delete(&self, id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        let stored = Self::stored_span_by_id(&conn, id)?;
        exec(
            &conn,
            EVENT_DELETE_SQL,
            &[&now_rfc3339, &now_rfc3339, &id],
        )?;
        if let Some(pending) = stored {
            Self::mark_dirty(
                &conn,
                &pending.calendar_id,
                pending.old.as_ref(),
                Some(pending.new.as_span()),
                now_rfc3339,
            );
        }
        Ok(())
    }

    async fn reassign_calendar(
        &self,
        id: &str,
        new_calendar_id: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            EVENT_REASSIGN_CALENDAR_SQL,
            &[&new_calendar_id, &now_rfc3339, &id],
        )
    }

    async fn delete_by_google_event_id(
        &self,
        calendar_id: &str,
        google_event_id: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        let stored = event_span(&conn, calendar_id, google_event_id)?;
        exec(
            &conn,
            EVENT_DELETE_BY_GOOGLE_EVENT_ID_SQL,
            &[&now_rfc3339, &now_rfc3339, &calendar_id, &google_event_id],
        )?;
        if let Some(pending) = Self::dirty_from_stored(calendar_id, stored) {
            Self::mark_dirty(
                &conn,
                &pending.calendar_id,
                pending.old.as_ref(),
                Some(pending.new.as_span()),
                now_rfc3339,
            );
        }
        Ok(())
    }

    async fn delete_by_google_event_id_if_owner(
        &self,
        calendar_id: &str,
        google_event_id: &str,
        lease_owner: &str,
        now_rfc3339: &str,
    ) -> Result<bool, RepoError> {
        let conn = lock(&self.db)?;
        let stored = event_span(&conn, calendar_id, google_event_id)?;
        exec(
            &conn,
            EVENT_DELETE_BY_GOOGLE_EVENT_ID_IF_OWNER_SQL,
            &[
                &now_rfc3339,
                &now_rfc3339,
                &calendar_id,
                &google_event_id,
                &lease_owner,
                &now_rfc3339,
            ],
        )?;
        if let Some(pending) = Self::dirty_from_stored(calendar_id, stored) {
            Self::mark_dirty(
                &conn,
                &pending.calendar_id,
                pending.old.as_ref(),
                Some(pending.new.as_span()),
                now_rfc3339,
            );
        }
        #[derive(Deserialize)]
        struct LeaseHeldRow {
            #[allow(dead_code)]
            ok: i64,
        }
        let held: Option<LeaseHeldRow> = query_one(
            &conn,
            CALENDAR_LEASE_HELD_SQL,
            &[&calendar_id, &lease_owner, &now_rfc3339],
        )?;
        Ok(held.is_some())
    }

    async fn delete_stale(
        &self,
        calendar_id: &str,
        older_than_rfc3339: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            EVENT_DELETE_STALE_SQL,
            &[
                &now_rfc3339,
                &now_rfc3339,
                &calendar_id,
                &older_than_rfc3339,
            ],
        )
    }

    async fn record_replica_seen(
        &self,
        calendar_id: &str,
        run_id: &str,
        google_event_ids: Vec<String>,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        if google_event_ids.is_empty() {
            return Ok(());
        }
        let conn = lock(&self.db)?;
        for chunk in google_event_ids.chunks(REPLICA_SEEN_INSERT_CHUNK_SIZE) {
            let (sql, args) =
                build_replica_seen_insert_sql(calendar_id, run_id, chunk, now_rfc3339);
            Self::run_upsert(&conn, &sql, &args)?;
        }
        Ok(())
    }

    async fn clear_replica_seen_for_calendar(&self, calendar_id: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(&conn, EVENT_CLEAR_REPLICA_SEEN_FOR_CALENDAR_SQL, &[&calendar_id])
    }

    async fn sweep_absent_if_owner(
        &self,
        calendar_id: &str,
        run_id: &str,
        lease_owner: &str,
        now_rfc3339: &str,
    ) -> Result<bool, RepoError> {
        let conn = lock(&self.db)?;
        // Candidate spans before the UPDATE tombstones them: the SELECT shares
        // the UPDATE's predicate (lease gate included), so a lost lease yields
        // no candidates.
        let spans: Vec<EventSpanRow> = query_vec(
            &conn,
            EVENT_SWEEP_ABSENT_SPANS_IF_OWNER_SQL,
            &[
                &calendar_id,
                &calendar_id,
                &run_id,
                &lease_owner,
                &now_rfc3339,
            ],
        )?;
        exec(
            &conn,
            EVENT_SWEEP_ABSENT_IF_OWNER_SQL,
            &[
                &now_rfc3339,
                &now_rfc3339,
                &calendar_id,
                &calendar_id,
                &run_id,
                &lease_owner,
                &now_rfc3339,
            ],
        )?;
        #[derive(Deserialize)]
        struct LeaseHeldRow {
            #[allow(dead_code)]
            ok: i64,
        }
        let held: Option<LeaseHeldRow> = query_one(
            &conn,
            CALENDAR_LEASE_HELD_SQL,
            &[&calendar_id, &lease_owner, &now_rfc3339],
        )?;
        let held = held.is_some();
        if held {
            // Best-effort (the helper swallows the error): the tombstone is
            // already committed, and a lost dirty mark only delays a rebuild.
            // One owner lookup and one dirty statement for every swept span,
            // not one per row.
            Self::mark_dirty_for_stored_spans(&conn, calendar_id, &spans, now_rfc3339);
        }
        Ok(held)
    }

    async fn upsert_quarantine(
        &self,
        calendar_id: &str,
        google_event_id: &str,
        phase: &str,
        error_class: &str,
        replay_payload: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // Binds: calendar_id, google_event_id, phase, error_class,
        // replay_payload, first_seen_at, last_attempt_at.
        exec(
            &conn,
            EVENT_UPSERT_QUARANTINE_SQL,
            &[
                &calendar_id,
                &google_event_id,
                &phase,
                &error_class,
                &replay_payload,
                &now_rfc3339,
                &now_rfc3339,
            ],
        )
    }

    async fn clear_quarantine_for_calendar(&self, calendar_id: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            EVENT_CLEAR_QUARANTINE_FOR_CALENDAR_SQL,
            &[&calendar_id],
        )
    }
}

// ── WatchChannelRepo ────────────────────────────────────────────────────────

pub struct SqliteWatchChannelRepo {
    db: Db,
}

impl SqliteWatchChannelRepo {
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl WatchChannelRepo for SqliteWatchChannelRepo {
    async fn insert(
        &self,
        channel: NewWatchChannel,
        now_rfc3339: &str,
    ) -> Result<String, RepoError> {
        let conn = lock(&self.db)?;
        let id = uuid::Uuid::new_v4().to_string();
        exec(
            &conn,
            WATCH_CHANNEL_INSERT_SQL,
            &[
                &id,
                &channel.calendar_id,
                &channel.channel_id,
                &channel.resource_id,
                &channel.token,
                &channel.expiration,
                &now_rfc3339,
                &now_rfc3339,
            ],
        )?;
        Ok(id)
    }

    async fn get_by_channel_id(
        &self,
        channel_id: &str,
    ) -> Result<Option<WatchChannel>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(&conn, WATCH_CHANNEL_GET_BY_CHANNEL_ID_SQL, &[&channel_id])
    }

    async fn list_by_calendar_id(
        &self,
        calendar_id: &str,
    ) -> Result<Vec<WatchChannel>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(
            &conn,
            WATCH_CHANNEL_LIST_BY_CALENDAR_ID_SQL,
            &[&calendar_id],
        )
    }

    async fn list_by_user_id(&self, user_id: &str) -> Result<Vec<WatchChannel>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(&conn, WATCH_CHANNEL_LIST_BY_USER_ID_SQL, &[&user_id])
    }

    async fn list_all(&self) -> Result<Vec<WatchChannel>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(&conn, WATCH_CHANNEL_LIST_ALL_SQL, &[])
    }

    async fn list_unexpired_by_calendar_id(
        &self,
        calendar_id: &str,
        now_rfc3339: &str,
    ) -> Result<Vec<WatchChannel>, RepoError> {
        let conn = lock(&self.db)?;
        query_vec(
            &conn,
            WATCH_CHANNEL_LIST_UNEXPIRED_BY_CALENDAR_ID_SQL,
            &[&calendar_id, &now_rfc3339],
        )
    }

    async fn delete_by_id(&self, id: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(&conn, WATCH_CHANNEL_DELETE_BY_ID_SQL, &[&id])
    }

    async fn delete_by_calendar_id(&self, calendar_id: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            WATCH_CHANNEL_DELETE_BY_CALENDAR_ID_SQL,
            &[&calendar_id],
        )
    }
}

// ── CalendarEventOperationRepo ──────────────────────────────────────────────

pub struct SqliteCalendarEventOperationRepo {
    db: Db,
}

impl SqliteCalendarEventOperationRepo {
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl CalendarEventOperationRepo for SqliteCalendarEventOperationRepo {
    async fn insert(
        &self,
        op: NewCalendarEventOperation,
        now_rfc3339: &str,
    ) -> Result<String, RepoError> {
        let conn = lock(&self.db)?;
        let id = uuid::Uuid::new_v4().to_string();
        exec(
            &conn,
            OPERATION_INSERT_SQL,
            &[
                &id,
                &op.user_id,
                &op.calendar_id,
                &op.local_event_id,
                &op.google_event_id,
                &op.verb,
                &op.payload_fingerprint,
                &op.payload_json,
                &op.status,
                &op.google_etag,
                &now_rfc3339,
                &now_rfc3339,
            ],
        )?;
        Ok(id)
    }

    async fn get_by_id(&self, id: &str) -> Result<Option<CalendarEventOperation>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(&conn, OPERATION_GET_BY_ID_SQL, &[&id])
    }

    async fn list_by_statuses(
        &self,
        _statuses: &[&str],
    ) -> Result<Vec<CalendarEventOperation>, RepoError> {
        // Cron repair may call this; empty is correct when nothing is inflight.
        Ok(Vec::new())
    }

    async fn list_inflight_google_ids(
        &self,
        _calendar_id: &str,
    ) -> Result<Vec<String>, RepoError> {
        // Cron / replica skip path; empty means no inflight writes.
        Ok(Vec::new())
    }

    async fn update_status(
        &self,
        id: &str,
        status: &str,
        last_error: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            OPERATION_UPDATE_STATUS_SQL,
            &[&status, &last_error, &now_rfc3339, &id],
        )
    }

    async fn update_progress(
        &self,
        id: &str,
        status: &str,
        google_event_id: &str,
        local_event_id: &str,
        google_etag: &str,
        last_error: &str,
        bump_attempt: bool,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        let bump = if bump_attempt { "1" } else { "0" };
        exec(
            &conn,
            OPERATION_UPDATE_PROGRESS_SQL,
            &[
                &status,
                &google_event_id,
                &local_event_id,
                &google_etag,
                &last_error,
                &bump,
                &now_rfc3339,
                &id,
            ],
        )
    }
}

// ── TokenRepo ───────────────────────────────────────────────────────────────

pub struct SqliteTokenRepo {
    db: Db,
}

impl SqliteTokenRepo {
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait(?Send)]
impl TokenRepo for SqliteTokenRepo {
    async fn get_by_user_id(
        &self,
        user_id: &str,
    ) -> Result<Option<GoogleOAuthToken>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(&conn, TOKEN_GET_BY_USER_ID_SQL, &[&user_id])
    }

    async fn upsert(&self, token: NewToken) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339_wall();
        let refresh: Option<&str> = token.refresh_token.as_deref();
        let scope: Option<&str> = token.scope.as_deref();
        exec(
            &conn,
            TOKEN_UPSERT_SQL,
            &[
                &id,
                &token.user_id,
                &token.access_token,
                &refresh,
                &token.expiry,
                &token.token_type,
                &scope,
                &now,
                &now,
            ],
        )
    }

    async fn delete(&self, user_id: &str, now_rfc3339: &str) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            TOKEN_DELETE_SQL,
            &[&now_rfc3339, &now_rfc3339, &user_id],
        )
    }
}

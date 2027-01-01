//! rusqlite implementations of the digest repo traits.
//!
//! Bind order mirrors `apps/worker/src/db/digest.rs`; SQL constants come from
//! `api_core::digest::repo`. The point of this impl is that
//! `cargo test -p d1-sync` can apply the real Worker migrations and round-trip
//! a day, so production SQL (affinity, primary keys, `NULLIF`) is exercised
//! without D1.

use api_core::digest::repo::{
    build_digest_category_insert_sql, build_digest_hour_insert_sql,
    build_digest_night_insert_sql, build_mark_dirty_days_sql, DigestRepo, DirtyConsumer, DirtyDay,
    EventSpan, EventSpanRow, JobStatus, NightInsert, ReclassifyRow,
    DIGEST_CATEGORY_INSERT_CHUNK_SIZE, DIGEST_DELETE_CATEGORY_SQL, DIGEST_DELETE_HOURS_SQL,
    DIGEST_DELETE_NIGHTS_SQL, DIGEST_EARLIEST_EVENT_DATE_SQL, DIGEST_EVENT_SPAN_SQL,
    DIGEST_HAS_LIVING_EVENT_SQL, DIGEST_HAS_META_SQL, DIGEST_HAS_STALE_META_SQL, DIGEST_HAS_UNSTAMPED_SQL, DIGEST_JOB_STATUS_SQL,
    DIGEST_LATEST_EVENT_END_DATE_SQL, DIGEST_LATEST_TIME_ZONE_SQL, DIGEST_LATEST_ZONE_BEFORE_SQL,
    DIGEST_LOAD_EVENTS_SQL, DIGEST_NIGHT_INSERT_CHUNK_SIZE, DIGEST_PRIMARY_TIME_ZONE_SQL,
    DIGEST_RECLASSIFY_BATCH_SQL, DIGEST_SET_CATEGORY_SQL, DIGEST_SLEEP_TARGET_PARAMS_SQL,
    DIGEST_UNSTAMPED_BATCH_SQL, DIGEST_UPSERT_JOB_STATUS_SQL, DIGEST_UPSERT_META_SQL,
    DIGEST_USERS_WITH_WORK_SQL, DIRTY_DAYS_CLEAR_SQL, DIRTY_DAYS_CLEAR_UNSTAMPED_SQL,
    DIRTY_DAYS_COUNT_SQL, DIRTY_DAYS_LIST_SQL, DIRTY_DAYS_MARK_CHUNK_SIZE,
    DISTRIBUTION_EVENT_UPDATE_SQL,
};
use api_core::digest::{sleep_target_secs_from_params, DayDigest};
use api_core::repo::RepoError;
use rusqlite::Connection;
use serde::Deserialize;

use crate::repos::lock;
use crate::{exec, query_one, query_vec, Db};

/// `daily_meta` / `daily_category_minutes` / `daily_hour_seconds` /
/// `sleep_nights` / `dirty_days` (both consumers) / `report_job_status`
/// persistence.
pub struct SqliteDigestRepo {
    db: Db,
}

impl SqliteDigestRepo {
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

fn run_args(
    conn: &Connection,
    sql: &str,
    args: &[String],
) -> Result<(), RepoError> {
    let params: Vec<&dyn rusqlite::types::ToSql> = args
        .iter()
        .map(|arg| arg as &dyn rusqlite::types::ToSql)
        .collect();
    exec(conn, sql, &params)
}

/// The calendar owner of one event, or `None` when the calendar is missing or
/// soft-deleted.
pub fn calendar_owner(conn: &Connection, calendar_id: &str) -> Result<Option<String>, RepoError> {
    #[derive(Deserialize)]
    struct OwnerRow {
        user_id: String,
    }
    let row: Option<OwnerRow> = query_one(
        conn,
        api_core::digest::repo::DIGEST_CALENDAR_OWNER_SQL,
        &[&calendar_id],
    )?;
    Ok(row.map(|row| row.user_id))
}

/// The stored span of one event (no `deleted_at` filter).
pub fn event_span(
    conn: &Connection,
    calendar_id: &str,
    google_event_id: &str,
) -> Result<Option<EventSpanRow>, RepoError> {
    query_one(conn, DIGEST_EVENT_SPAN_SQL, &[&calendar_id, &google_event_id])
}

/// Marks `dates` dirty for one consumer, chunked under D1's 100-bind limit —
/// one statement per chunk.
fn mark_consumer_dates(
    conn: &Connection,
    user_id: &str,
    consumer: DirtyConsumer,
    dates: &[String],
    now_rfc3339: &str,
) -> Result<(), RepoError> {
    for chunk in dates.chunks(DIRTY_DAYS_MARK_CHUNK_SIZE) {
        let (sql, args) = build_mark_dirty_days_sql(user_id, consumer, chunk, now_rfc3339);
        run_args(conn, &sql, &args)?;
    }
    Ok(())
}

/// Best-effort dirty marking shared by the SQLite calendar-event writes: the
/// union of the stored and incoming spans, plus their ±1 calendar-day sleep
/// neighbours.
///
/// Both consumers are marked: `'digest'` (the `daily_*` day rollups) and
/// `'distribution'` (per-event refined durations). The fan-out lives here — not
/// in [`mark_dirty_dates`] — so [`DigestRepo::mark_dirty`] stays digest-only.
///
/// The error is deliberately swallowed by the callers — the Google cache is
/// the source of truth and a calendar-event write must never fail over a
/// digest bookkeeping row.
pub fn mark_dirty_spans(
    conn: &Connection,
    user_id: &str,
    spans: &[EventSpan<'_>],
    now_rfc3339: &str,
) -> Result<(), RepoError> {
    let dates = api_core::digest::dirty_dates_for_spans(spans);
    mark_dirty_both(conn, user_id, &dates, now_rfc3339)
}

/// Marks `dates` for both consumers.
pub(crate) fn mark_dirty_both(
    conn: &Connection,
    user_id: &str,
    dates: &[String],
    now_rfc3339: &str,
) -> Result<(), RepoError> {
    mark_consumer_dates(conn, user_id, DirtyConsumer::Digest, dates, now_rfc3339)?;
    mark_consumer_dates(
        conn,
        user_id,
        DirtyConsumer::Distribution,
        dates,
        now_rfc3339,
    )
}

/// Marks `dates` digest-dirty (the day-rollup queue), chunked under D1's
/// 100-bind limit.
pub fn mark_dirty_dates(
    conn: &Connection,
    user_id: &str,
    dates: &[String],
    now_rfc3339: &str,
) -> Result<(), RepoError> {
    mark_consumer_dates(conn, user_id, DirtyConsumer::Digest, dates, now_rfc3339)
}

/// Dirty-marks every local date a **soft-deleted** calendar's living events
/// touch: the digest drops a soft-deleted calendar's events, so the days those
/// events used to fill must be rebuilt.
///
/// The owner is resolved by the caller **before** the soft-delete (the calendar
/// is invisible to [`calendar_owner`] afterwards). One SELECT reads every living
/// span; the exact per-event union (`dirty_dates_for_spans`) is preferred over a
/// cheaper min/max closed range because a calendar delete is rare and the closed
/// range would also dirty the days in between.
pub fn mark_dirty_for_deleted_calendar(
    conn: &Connection,
    user_id: &str,
    calendar_id: &str,
    now_rfc3339: &str,
) -> Result<(), RepoError> {
    let rows: Vec<EventSpanRow> = query_vec(
        conn,
        api_core::digest::repo::DIGEST_CALENDAR_EVENT_SPANS_SQL,
        &[&calendar_id],
    )?;
    let spans: Vec<EventSpan<'_>> = rows.iter().map(EventSpanRow::as_span).collect();
    mark_dirty_spans(conn, user_id, &spans, now_rfc3339)
}

/// Runs a calendar upsert, marking the calendar's days in the same transaction
/// when it resurrects a soft-deleted row.
pub(crate) fn run_calendar_upsert(
    conn: &Connection,
    user_id: &str,
    google_calendar_id: &str,
    now_rfc3339: &str,
    upsert: impl FnOnce(&Connection) -> Result<(), RepoError>,
) -> Result<(), RepoError> {
    #[derive(Deserialize)]
    struct IdRow {
        id: String,
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|err| RepoError::Backend(err.to_string()))?;
    let restored: Option<IdRow> = query_one(
        &tx,
        api_core::digest::repo::DIGEST_DELETED_CALENDAR_SQL,
        &[&user_id, &google_calendar_id],
    )?;
    upsert(&tx)?;
    if let Some(row) = restored {
        mark_dirty_for_deleted_calendar(&tx, user_id, &row.id, now_rfc3339)?;
    }
    tx.commit()
        .map_err(|err| RepoError::Backend(err.to_string()))
}

#[async_trait::async_trait(?Send)]
impl DigestRepo for SqliteDigestRepo {
    async fn mark_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
        dates: &[String],
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        if dates.is_empty() {
            return Ok(());
        }
        let conn = lock(&self.db)?;
        mark_consumer_dates(&conn, user_id, consumer, dates, now_rfc3339)
    }

    async fn list_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
        limit: usize,
    ) -> Result<Vec<DirtyDay>, RepoError> {
        #[derive(Deserialize)]
        struct DirtyRow {
            local_date: String,
            enqueued_at: String,
        }
        let conn = lock(&self.db)?;
        let limit = limit as i64;
        let consumer = consumer.as_str();
        let rows: Vec<DirtyRow> =
            query_vec(&conn, DIRTY_DAYS_LIST_SQL, &[&user_id, &consumer, &limit])?;
        Ok(rows
            .into_iter()
            .map(|row| DirtyDay {
                local_date: row.local_date,
                enqueued_at: row.enqueued_at,
            })
            .collect())
    }

    async fn count_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
    ) -> Result<i64, RepoError> {
        #[derive(Deserialize)]
        struct CountRow {
            dirty_days: i64,
        }
        let conn = lock(&self.db)?;
        let consumer = consumer.as_str();
        let row: Option<CountRow> =
            query_one(&conn, DIRTY_DAYS_COUNT_SQL, &[&user_id, &consumer])?;
        Ok(row.map(|row| row.dirty_days).unwrap_or(0))
    }

    async fn clear_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
        days: &[DirtyDay],
    ) -> Result<(), RepoError> {
        if days.is_empty() {
            return Ok(());
        }
        let conn = lock(&self.db)?;
        let consumer = consumer.as_str();
        for day in days {
            exec(
                &conn,
                DIRTY_DAYS_CLEAR_SQL,
                &[&user_id, &consumer, &day.local_date, &day.enqueued_at],
            )?;
        }
        Ok(())
    }

    async fn clear_dirty(&self, user_id: &str, dates: &[String]) -> Result<(), RepoError> {
        if dates.is_empty() {
            return Ok(());
        }
        let conn = lock(&self.db)?;
        let consumer = DirtyConsumer::Digest.as_str();
        for date in dates {
            exec(
                &conn,
                DIRTY_DAYS_CLEAR_UNSTAMPED_SQL,
                &[&user_id, &consumer, date],
            )?;
        }
        Ok(())
    }

    async fn users_with_work(&self, limit: usize) -> Result<Vec<String>, RepoError> {
        #[derive(Deserialize)]
        struct UserRow {
            user_id: String,
        }
        let conn = lock(&self.db)?;
        let limit = limit as i64;
        let rows: Vec<UserRow> = query_vec(&conn, DIGEST_USERS_WITH_WORK_SQL, &[&limit])?;
        Ok(rows.into_iter().map(|row| row.user_id).collect())
    }

    async fn replace_day(&self, user_id: &str, day: &DayDigest) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        // A logical replace, not a transaction: DELETEs then INSERTs, so a
        // crash midway leaves a partial day that the next dirty rebuild
        // repairs. Idempotence is what matters, and a second identical run
        // leaves identical rows.
        exec(
            &conn,
            DIGEST_DELETE_CATEGORY_SQL,
            &[&user_id, &day.local_date],
        )?;
        exec(&conn, DIGEST_DELETE_HOURS_SQL, &[&user_id, &day.local_date])?;
        exec(&conn, DIGEST_DELETE_NIGHTS_SQL, &[&user_id, &day.local_date])?;

        let category_rows: Vec<(String, i64)> = day
            .category_seconds
            .iter()
            .map(|row| (row.category_id.clone(), row.seconds))
            .collect();
        for chunk in category_rows.chunks(DIGEST_CATEGORY_INSERT_CHUNK_SIZE) {
            let (sql, args) = build_digest_category_insert_sql(user_id, &day.local_date, chunk);
            run_args(&conn, &sql, &args)?;
        }

        let hour_rows: Vec<(i64, String, i64)> = day
            .hour_seconds
            .iter()
            .map(|row| (row.hour, row.category_id.clone(), row.seconds))
            .collect();
        for chunk in hour_rows.chunks(api_core::digest::repo::DIGEST_HOUR_INSERT_CHUNK_SIZE) {
            let (sql, args) = build_digest_hour_insert_sql(user_id, &day.local_date, chunk);
            run_args(&conn, &sql, &args)?;
        }

        let night_rows: Vec<NightInsert> = day
            .nights
            .iter()
            .map(|night| NightInsert {
                wake_date: night.wake_date.clone(),
                asleep_at: night.asleep_at.clone(),
                woke_at: night.woke_at.clone(),
                seconds: night.seconds,
                bed_min_past_noon: night.bed_min_past_noon,
                wake_min_past_midnight: night.wake_min_past_midnight,
                source: night.source.as_str().to_string(),
            })
            .collect();
        for chunk in night_rows.chunks(DIGEST_NIGHT_INSERT_CHUNK_SIZE) {
            let (sql, args) = build_digest_night_insert_sql(user_id, chunk);
            run_args(&conn, &sql, &args)?;
        }

        exec(
            &conn,
            DIGEST_UPSERT_META_SQL,
            &[
                &user_id,
                &day.local_date,
                &day.time_zone,
                &day.tracked_seconds,
                &day.sleep_seconds,
                &api_core::digest::ALGO_VERSION,
                &day.computed_at,
            ],
        )
    }

    async fn load_events_touching(
        &self,
        user_id: &str,
        from_date: &str,
        to_date: &str,
    ) -> Result<Vec<api_core::digest::DigestEvent>, RepoError> {
        let conn = lock(&self.db)?;
        let rows: Vec<api_core::digest::DigestEventRow> = query_vec(
            &conn,
            DIGEST_LOAD_EVENTS_SQL,
            &[&user_id, &to_date, &from_date],
        )?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn primary_time_zone(&self, user_id: &str) -> Result<Option<String>, RepoError> {
        #[derive(Deserialize)]
        struct ZoneRow {
            time_zone: String,
        }
        let conn = lock(&self.db)?;
        let row: Option<ZoneRow> =
            query_one(&conn, DIGEST_PRIMARY_TIME_ZONE_SQL, &[&user_id])?;
        Ok(row.map(|row| row.time_zone))
    }

    async fn latest_time_zone(&self, user_id: &str) -> Result<Option<String>, RepoError> {
        #[derive(Deserialize)]
        struct ZoneRow {
            time_zone: String,
        }
        let conn = lock(&self.db)?;
        let row: Option<ZoneRow> =
            query_one(&conn, DIGEST_LATEST_TIME_ZONE_SQL, &[&user_id])?;
        Ok(row.map(|row| row.time_zone))
    }

    async fn latest_zone_before(
        &self,
        user_id: &str,
        date: &str,
    ) -> Result<Option<String>, RepoError> {
        #[derive(Deserialize)]
        struct ZoneRow {
            time_zone: String,
        }
        let conn = lock(&self.db)?;
        let row: Option<ZoneRow> =
            query_one(&conn, DIGEST_LATEST_ZONE_BEFORE_SQL, &[&user_id, &date])?;
        Ok(row.map(|row| row.time_zone))
    }

    async fn job_status(&self, user_id: &str, kind: &str) -> Result<Option<JobStatus>, RepoError> {
        let conn = lock(&self.db)?;
        query_one(&conn, DIGEST_JOB_STATUS_SQL, &[&user_id, &kind])
    }

    async fn upsert_job_status(
        &self,
        user_id: &str,
        kind: &str,
        status: &str,
        cursor: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        exec(
            &conn,
            DIGEST_UPSERT_JOB_STATUS_SQL,
            &[&user_id, &kind, &status, &cursor, &now_rfc3339],
        )
    }

    async fn reclassify_batch(
        &self,
        user_id: &str,
        after_id: &str,
        limit: usize,
    ) -> Result<Vec<ReclassifyRow>, RepoError> {
        let conn = lock(&self.db)?;
        let limit = limit as i64;
        query_vec(
            &conn,
            DIGEST_RECLASSIFY_BATCH_SQL,
            &[&user_id, &after_id, &limit],
        )
    }

    async fn set_category(&self, id: &str, category_id: Option<&str>) -> Result<(), RepoError> {
        let conn = lock(&self.db)?;
        let category = category_id.unwrap_or("");
        exec(&conn, DIGEST_SET_CATEGORY_SQL, &[&category, &id])
    }

    async fn unstamped_batch(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<ReclassifyRow>, RepoError> {
        let conn = lock(&self.db)?;
        let limit = limit as i64;
        query_vec(&conn, DIGEST_UNSTAMPED_BATCH_SQL, &[&user_id, &limit])
    }

    async fn has_unstamped_event(&self, user_id: &str) -> Result<bool, RepoError> {
        #[derive(Deserialize)]
        struct PresentRow {
            #[allow(dead_code)]
            present: i64,
        }
        let conn = lock(&self.db)?;
        let row: Option<PresentRow> = query_one(&conn, DIGEST_HAS_UNSTAMPED_SQL, &[&user_id])?;
        Ok(row.is_some())
    }

    async fn sleep_target_secs(&self, user_id: &str) -> Result<Option<i64>, RepoError> {
        #[derive(Deserialize)]
        struct ParamsRow {
            params_json: String,
        }
        let conn = lock(&self.db)?;
        let row: Option<ParamsRow> = query_one(&conn, DIGEST_SLEEP_TARGET_PARAMS_SQL, &[&user_id])?;
        Ok(row.and_then(|row| sleep_target_secs_from_params(&row.params_json)))
    }

    async fn has_meta(&self, user_id: &str) -> Result<bool, RepoError> {
        #[derive(Deserialize)]
        struct PresentRow {
            #[allow(dead_code)]
            present: i64,
        }
        let conn = lock(&self.db)?;
        let row: Option<PresentRow> = query_one(&conn, DIGEST_HAS_META_SQL, &[&user_id])?;
        Ok(row.is_some())
    }

    async fn has_stale_meta(&self, user_id: &str, algo_version: i64) -> Result<bool, RepoError> {
        #[derive(Deserialize)]
        struct PresentRow {
            #[allow(dead_code)]
            present: i64,
        }
        let conn = lock(&self.db)?;
        let row: Option<PresentRow> =
            query_one(&conn, DIGEST_HAS_STALE_META_SQL, &[&user_id, &algo_version])?;
        Ok(row.is_some())
    }

    async fn earliest_event_date(&self, user_id: &str) -> Result<Option<String>, RepoError> {
        #[derive(Deserialize)]
        struct EarliestRow {
            earliest_date: Option<String>,
        }
        let conn = lock(&self.db)?;
        let row: Option<EarliestRow> =
            query_one(&conn, DIGEST_EARLIEST_EVENT_DATE_SQL, &[&user_id])?;
        Ok(row.and_then(|row| row.earliest_date))
    }

    async fn has_living_event(&self, user_id: &str) -> Result<bool, RepoError> {
        #[derive(Deserialize)]
        struct PresentRow {
            #[allow(dead_code)]
            present: i64,
        }
        let conn = lock(&self.db)?;
        let row: Option<PresentRow> =
            query_one(&conn, DIGEST_HAS_LIVING_EVENT_SQL, &[&user_id])?;
        Ok(row.is_some())
    }

    async fn latest_event_end_date(&self, user_id: &str) -> Result<Option<String>, RepoError> {
        #[derive(Deserialize)]
        struct LatestRow {
            latest_date: Option<String>,
        }
        let conn = lock(&self.db)?;
        let row: Option<LatestRow> =
            query_one(&conn, DIGEST_LATEST_EVENT_END_DATE_SQL, &[&user_id])?;
        Ok(row.and_then(|row| row.latest_date))
    }

    async fn set_event_distributed_durations(
        &self,
        updates: &[(String, i64)],
    ) -> Result<(), RepoError> {
        if updates.is_empty() {
            return Ok(());
        }
        let conn = lock(&self.db)?;
        for (id, seconds) in updates {
            // Bind the integer as an integer (not a string), and keep the two
            // heterogeneous values in one trait-object slice for `exec`.
            let params: [&dyn rusqlite::types::ToSql; 2] = [seconds, id];
            exec(&conn, DISTRIBUTION_EVENT_UPDATE_SQL, &params)?;
        }
        Ok(())
    }
}

/// Counts rows in one digest table (test helper).
pub fn count_rows(conn: &Connection, table: &str) -> Result<i64, RepoError> {
    let sql = format!("SELECT COUNT(*) AS n FROM {table}");
    #[derive(Deserialize)]
    struct CountRow {
        n: i64,
    }
    let row: Option<CountRow> = query_one(conn, &sql, &[])?;
    Ok(row.map(|row| row.n).unwrap_or(0))
}

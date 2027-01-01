//! Digest persistence: the [`DigestRepo`] trait, D1-ready SQL, and the pure
//! dirty-date helpers.
//!
//! SQL is a single source of truth here (same pattern as
//! [`crate::repo::calendar`]) so the statements can be asserted in tests, the
//! worker's D1 repos and `packages/d1-sync`'s rusqlite repos share them, and
//! d1-sync can apply the real migrations and round-trip a day.
//!
//! Every statement stays under D1's 100-bound-parameter limit: chunked
//! builders assert their own limit at call time.

use std::collections::{BTreeSet, HashMap};

use async_trait::async_trait;
use serde::Deserialize;

use crate::models::{
    de_d1_bool, de_empty_string, de_optional_empty_string, NewCalendarEvent,
};
use crate::repo::RepoError;
use crate::time::{civil_date_in_zone, rfc3339_to_unix_secs};

use super::{effective_zone_name, shift_date, DayDigest, DigestEvent};

// ──────────────────────────────────────────
// dirty_days
// ──────────────────────────────────────────

/// Which consumer a dirty row belongs to. Both queues share `dirty_days`; the
/// `consumer` column keeps them independent (a digest rebuild never drains
/// distribution work and vice versa).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyConsumer {
    /// The `daily_*` day rollups.
    Digest,
    /// `calendar_events.distributed_duration_seconds`.
    Distribution,
}

impl DirtyConsumer {
    /// The stored `dirty_days.consumer` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Digest => "digest",
            Self::Distribution => "distribution",
        }
    }
}

/// One pending dirty day, with the stamp that enqueued it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyDay {
    pub local_date: String,
    pub enqueued_at: String,
}

/// Marks days dirty for one consumer. `enqueued_at` is refreshed on conflict so
/// the newest cause wins (the tick does not care *when*, only *that*).
///
/// Binds: user_id, consumer, local_date, enqueued_at (4 per row).
pub const DIRTY_DAYS_MARK_SQL: &str = "
    INSERT INTO dirty_days (user_id, consumer, local_date, enqueued_at)
    VALUES (?, ?, ?, ?)
    ON CONFLICT(user_id, consumer, local_date) DO UPDATE SET enqueued_at = excluded.enqueued_at
";

/// Rows per dirty-mark statement (4 binds each).
///
/// The chunk keeps one bind of headroom back (`(100 - 1) / 4 = 24` rows = 96
/// binds): a statement-level bind added later must not push a full chunk over
/// D1's 100-parameter limit — the category merge flag taught us that
/// (`EVENT_UPSERT_PRESERVE_BIND`).
pub const DIRTY_DAYS_MARK_COL_COUNT: usize = 4;
/// Headroom kept back for a future statement-level bind.
pub const DIRTY_DAYS_MARK_SPARE_BINDS: usize = 1;
pub const DIRTY_DAYS_MARK_CHUNK_SIZE: usize =
    (100 - DIRTY_DAYS_MARK_SPARE_BINDS) / DIRTY_DAYS_MARK_COL_COUNT; // 24

/// Compile-time guard: a full dirty-mark chunk plus its spare bind stays inside
/// D1's 100-parameter limit.
const _: () = assert!(
    DIRTY_DAYS_MARK_CHUNK_SIZE * DIRTY_DAYS_MARK_COL_COUNT + DIRTY_DAYS_MARK_SPARE_BINDS <= 100
);

/// A day that may be touched by an interval, plus its ±1 calendar-day sleep
/// neighbours.
///
/// **Deliberate improvement over `calendar-ipynb`:** the civil dates come from
/// the event's **start IANA zone** (chrono-tz), not from the numeric offset
/// embedded in the RFC 3339 string. `end_tz` is consulted only when the start
/// zone is empty/unknown, mirroring the digest's dating rule.
///
/// Invalid timestamps yield no dates (the caller must not fail the write over
/// a bad dirty mark). The span is capped at [`DIRTY_SPAN_MAX_DAYS`] days: a
/// malformed/huge interval must not turn one write into thousands of rows.
pub fn dirty_dates_for_span(
    start_rfc3339: &str,
    end_rfc3339: &str,
    start_tz: &str,
    end_tz: &str,
) -> Vec<String> {
    let (Some(start), Some(end)) = (
        rfc3339_to_unix_secs(start_rfc3339),
        rfc3339_to_unix_secs(end_rfc3339),
    ) else {
        return Vec::new();
    };
    let zone = effective_zone_name(start_tz, end_tz);
    let first = civil_date_in_zone(start, &zone);
    // The interval is half-open, so `end` itself belongs to the next date only
    // when it is not exactly on a boundary; stepping back one second is the
    // cheap, correct way to name the last date the interval actually touches.
    let last_instant = if end > start { end - 1 } else { start };
    let last = civil_date_in_zone(last_instant, &zone);

    let mut dates: Vec<String> = Vec::new();
    let mut cursor = first;
    loop {
        dates.push(cursor.clone());
        if cursor == last || dates.len() >= DIRTY_SPAN_MAX_DAYS {
            break;
        }
        match shift_date(&cursor, 1) {
            Some(next) => cursor = next,
            None => break,
        }
    }

    let mut out: BTreeSet<String> = BTreeSet::new();
    for date in dates {
        if let Some(previous) = shift_date(&date, -1) {
            out.insert(previous);
        }
        out.insert(date.clone());
        if let Some(next) = shift_date(&date, 1) {
            out.insert(next);
        }
    }
    out.into_iter().collect()
}

/// Cap on one interval's dirty span (see [`dirty_dates_for_span`]).
pub const DIRTY_SPAN_MAX_DAYS: usize = 400;

/// One event span, as dirty marking sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventSpan<'a> {
    pub start_rfc3339: &'a str,
    pub end_rfc3339: &'a str,
    pub start_time_zone: &'a str,
    pub end_time_zone: &'a str,
}

/// Union of [`dirty_dates_for_span`] over several spans (an upsert unions the
/// stored span with the incoming one), sorted and deduplicated.
pub fn dirty_dates_for_spans(spans: &[EventSpan<'_>]) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for span in spans {
        out.extend(dirty_dates_for_span(
            span.start_rfc3339,
            span.end_rfc3339,
            span.start_time_zone,
            span.end_time_zone,
        ));
    }
    out.into_iter().collect()
}

/// Builds one chunk of the dirty-day upsert (`args` are the raw bound values in
/// statement order; INTEGER affinity coerces the timestamps it needs to).
pub fn build_mark_dirty_days_sql(
    user_id: &str,
    consumer: DirtyConsumer,
    dates: &[String],
    now_rfc3339: &str,
) -> (String, Vec<String>) {
    assert!(!dates.is_empty(), "dirty-day chunk must not be empty");
    assert!(
        dates.len() <= DIRTY_DAYS_MARK_CHUNK_SIZE,
        "dirty-day chunk exceeds {DIRTY_DAYS_MARK_CHUNK_SIZE} rows"
    );
    let mut sql = String::from(
        "INSERT INTO dirty_days (user_id, consumer, local_date, enqueued_at) VALUES ",
    );
    let mut args: Vec<String> = Vec::with_capacity(dates.len() * DIRTY_DAYS_MARK_COL_COUNT);
    for (index, date) in dates.iter().enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?)");
        args.push(user_id.to_string());
        args.push(consumer.as_str().to_string());
        args.push(date.clone());
        args.push(now_rfc3339.to_string());
    }
    sql.push_str(" ON CONFLICT(user_id, consumer, local_date) DO UPDATE SET enqueued_at = excluded.enqueued_at");
    (sql, args)
}

/// The next dirty days for one consumer, oldest first.
///
/// `enqueued_at` travels with the date: the clear step is fenced on it, so a
/// day re-marked *after* this read is not erased by the stale clear.
pub const DIRTY_DAYS_LIST_SQL: &str = "
    SELECT local_date, enqueued_at FROM dirty_days
    WHERE user_id = ? AND consumer = ?
    ORDER BY local_date
    LIMIT ?
";

/// How many days are waiting for one consumer.
pub const DIRTY_DAYS_COUNT_SQL: &str =
    "SELECT COUNT(*) AS dirty_days FROM dirty_days WHERE user_id = ? AND consumer = ?";

/// Clears one day for one consumer, but only while its stamp is still the one
/// that was listed: a concurrent re-mark bumps `enqueued_at`, so `<= ?` leaves
/// the newer mark in place. Idempotent — a missing/advanced row deletes
/// nothing.
pub const DIRTY_DAYS_CLEAR_SQL: &str =
    "DELETE FROM dirty_days WHERE user_id = ? AND consumer = ? AND local_date = ? AND enqueued_at <= ?";

/// Date-only clear (no stamp fence) — the digest rebuild path does not carry
/// `enqueued_at`. Binds: user_id, consumer, local_date.
pub const DIRTY_DAYS_CLEAR_UNSTAMPED_SQL: &str =
    "DELETE FROM dirty_days WHERE user_id = ? AND consumer = ? AND local_date = ?";

/// Users with work: a dirty day for either consumer, or a job still `running`
/// (so a stuck job is always picked up again).
///
/// Ordered by the **oldest** stamp a tick can retire, then `user_id`: without an
/// `ORDER BY` the same user can be picked tick after tick while everyone else
/// starves. The digest rebuild never clears a date past the user's today, so a
/// future digest stamp would outrank live work forever; digest rows after
/// `date('now', '+1 day')` are dropped instead. Exactly one UTC day ahead may
/// still be the user's today (UTC+14), so it stays eligible but contributes
/// `NULL`: its ancient stamp cannot win, and within 24h it becomes `<= now` and
/// the real stamp applies. Distribution is never date-filtered — it clears
/// future dates on sight, so those are real work at their real stamp. Work with
/// no stamp (a boundary row, or a `running` job) sorts after every real stamp,
/// and `MIN` ignores `NULL`, so a user with any stamped row keeps that stamp. A
/// running job is drained within a tick or two, so its last place cannot starve
/// the queue; it is still never dropped.
pub const DIGEST_USERS_WITH_WORK_SQL: &str = "
    SELECT user_id, MIN(oldest_dirty) AS oldest_dirty FROM (
      SELECT user_id, MIN(enqueued_at) AS oldest_dirty
      FROM dirty_days
      WHERE consumer != 'digest' OR local_date <= date('now')
      GROUP BY user_id
      UNION ALL
      SELECT user_id, NULL AS oldest_dirty
      FROM dirty_days
      WHERE consumer = 'digest'
        AND local_date = date('now', '+1 day')
      GROUP BY user_id
      UNION ALL
      SELECT user_id, NULL AS oldest_dirty
      FROM report_job_status
      WHERE status = 'running'
    )
    GROUP BY user_id
    ORDER BY oldest_dirty IS NULL, oldest_dirty, user_id
    LIMIT ?
";

// ──────────────────────────────────────────
// daily_meta / daily_category_minutes / daily_hour_seconds / sleep_nights
// ──────────────────────────────────────────

/// Replaces the day's meta row. Binds: user_id, local_date, time_zone,
/// tracked_seconds, sleep_seconds, algo_version, computed_at (7).
pub const DIGEST_UPSERT_META_SQL: &str = "
    INSERT INTO daily_meta (
      user_id, local_date, time_zone, tracked_seconds, sleep_seconds,
      algo_version, computed_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?)
    ON CONFLICT(user_id, local_date) DO UPDATE SET
      time_zone = excluded.time_zone,
      tracked_seconds = excluded.tracked_seconds,
      sleep_seconds = excluded.sleep_seconds,
      algo_version = excluded.algo_version,
      computed_at = excluded.computed_at
";

/// One rebuilt day drops its category rows before re-inserting them.
pub const DIGEST_DELETE_CATEGORY_SQL: &str =
    "DELETE FROM daily_category_minutes WHERE user_id = ? AND local_date = ?";

/// One rebuilt day drops its hour rows before re-inserting them.
pub const DIGEST_DELETE_HOURS_SQL: &str =
    "DELETE FROM daily_hour_seconds WHERE user_id = ? AND local_date = ?";

/// One rebuilt day drops the nights that **wake** on it. A night belongs to
/// its `wake_date`; its pre-midnight synthetic seconds live in the previous
/// date's rows instead.
pub const DIGEST_DELETE_NIGHTS_SQL: &str =
    "DELETE FROM sleep_nights WHERE user_id = ? AND wake_date = ?";

/// Binds: user_id, local_date, category_id, seconds (4 per row).
pub const DIGEST_CATEGORY_INSERT_COL_COUNT: usize = 4;
pub const DIGEST_CATEGORY_INSERT_CHUNK_SIZE: usize = 100 / DIGEST_CATEGORY_INSERT_COL_COUNT; // 25

/// Binds: user_id, local_date, hour, category_id, seconds (5 per row).
pub const DIGEST_HOUR_INSERT_COL_COUNT: usize = 5;
pub const DIGEST_HOUR_INSERT_CHUNK_SIZE: usize = 100 / DIGEST_HOUR_INSERT_COL_COUNT; // 20

/// Binds: user_id, wake_date, asleep_at, woke_at, seconds,
/// bed_min_past_noon, wake_min_past_midnight, source (8 per row).
pub const DIGEST_NIGHT_INSERT_COL_COUNT: usize = 8;
pub const DIGEST_NIGHT_INSERT_CHUNK_SIZE: usize = 100 / DIGEST_NIGHT_INSERT_COL_COUNT; // 12

/// Builds one chunk of the category-seconds insert.
pub fn build_digest_category_insert_sql(
    user_id: &str,
    local_date: &str,
    rows: &[(String, i64)],
) -> (String, Vec<String>) {
    assert!(!rows.is_empty(), "category insert chunk must not be empty");
    assert!(
        rows.len() <= DIGEST_CATEGORY_INSERT_CHUNK_SIZE,
        "category insert chunk exceeds {DIGEST_CATEGORY_INSERT_CHUNK_SIZE} rows"
    );
    let mut sql = String::from(
        "INSERT INTO daily_category_minutes (user_id, local_date, category_id, seconds) VALUES ",
    );
    let mut args: Vec<String> = Vec::with_capacity(rows.len() * DIGEST_CATEGORY_INSERT_COL_COUNT);
    for (index, (category_id, seconds)) in rows.iter().enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?)");
        args.push(user_id.to_string());
        args.push(local_date.to_string());
        args.push(category_id.clone());
        args.push(seconds.to_string());
    }
    (sql, args)
}

/// Builds one chunk of the hour-seconds insert.
pub fn build_digest_hour_insert_sql(
    user_id: &str,
    local_date: &str,
    rows: &[(i64, String, i64)],
) -> (String, Vec<String>) {
    assert!(!rows.is_empty(), "hour insert chunk must not be empty");
    assert!(
        rows.len() <= DIGEST_HOUR_INSERT_CHUNK_SIZE,
        "hour insert chunk exceeds {DIGEST_HOUR_INSERT_CHUNK_SIZE} rows"
    );
    let mut sql = String::from(
        "INSERT INTO daily_hour_seconds (user_id, local_date, hour, category_id, seconds) VALUES ",
    );
    let mut args: Vec<String> = Vec::with_capacity(rows.len() * DIGEST_HOUR_INSERT_COL_COUNT);
    for (index, (hour, category_id, seconds)) in rows.iter().enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?,?)");
        args.push(user_id.to_string());
        args.push(local_date.to_string());
        args.push(hour.to_string());
        args.push(category_id.clone());
        args.push(seconds.to_string());
    }
    (sql, args)
}

/// Builds one chunk of the night insert. `args` binds the pre-rendered
/// RFC 3339 `Z` instants.
pub fn build_digest_night_insert_sql(
    user_id: &str,
    rows: &[NightInsert],
) -> (String, Vec<String>) {
    assert!(!rows.is_empty(), "night insert chunk must not be empty");
    assert!(
        rows.len() <= DIGEST_NIGHT_INSERT_CHUNK_SIZE,
        "night insert chunk exceeds {DIGEST_NIGHT_INSERT_CHUNK_SIZE} rows"
    );
    let mut sql = String::from(
        "INSERT OR REPLACE INTO sleep_nights (
           user_id, wake_date, asleep_at, woke_at, seconds,
           bed_min_past_noon, wake_min_past_midnight, source
         ) VALUES ",
    );
    let mut args: Vec<String> = Vec::with_capacity(rows.len() * DIGEST_NIGHT_INSERT_COL_COUNT);
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?,?,?,?,?)");
        args.push(user_id.to_string());
        args.push(row.wake_date.clone());
        args.push(row.asleep_at.clone());
        args.push(row.woke_at.clone());
        args.push(row.seconds.to_string());
        args.push(row.bed_min_past_noon.to_string());
        args.push(row.wake_min_past_midnight.to_string());
        args.push(row.source.to_string());
    }
    (sql, args)
}

/// One night row, ready to bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NightInsert {
    pub wake_date: String,
    pub asleep_at: String,
    pub woke_at: String,
    pub seconds: i64,
    pub bed_min_past_noon: i64,
    pub wake_min_past_midnight: i64,
    pub source: String,
}

// ──────────────────────────────────────────
// Source reads
// ──────────────────────────────────────────

/// Loads every cached event that *may* touch the inclusive civil-date window.
///
/// The window is **padded by the caller** (±2 days): `substr(start_time,1,10)`
/// compares RFC 3339 text lexicographically, which is not a true instant
/// compare across offsets, and a zone-shifted instant can land one civil date
/// away from its UTC stamp. Two days of slack is the documented compromise.
///
/// Deliberately unfiltered: soft-deleted rows, masters, all-day rows and
/// non-self-organized rows all come back — the pure pipeline drops them, so
/// the SQL stays a coarse index scan and the filter lives in one place.
pub const DIGEST_LOAD_EVENTS_SQL: &str = "
    SELECT
      e.id AS id,
      e.title AS title,
      e.start_time AS start_rfc3339,
      e.end_time AS end_rfc3339,
      e.start_time_zone AS start_time_zone,
      e.end_time_zone AS end_time_zone,
      e.category_id AS category_id,
      e.is_all_day AS is_all_day,
      e.is_self_organized AS is_self_organized,
      e.event_type AS event_type,
      e.recurrence AS recurrence,
      e.status AS status,
      e.deleted_at AS deleted_at,
      e.distributed_duration_seconds AS distributed_duration_seconds
    FROM calendar_events e
    JOIN google_calendars c ON c.id = e.calendar_id
    WHERE c.user_id = ?
      AND c.deleted_at IS NULL
      AND substr(e.start_time, 1, 10) <= ?
      AND substr(e.end_time, 1, 10) >= ?
";

/// One `calendar_events` row, as the digest reads it.
#[derive(Debug, Clone, Deserialize)]
pub struct DigestEventRow {
    pub id: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub title: String,
    pub start_rfc3339: String,
    pub end_rfc3339: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub start_time_zone: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub end_time_zone: String,
    #[serde(default, deserialize_with = "de_optional_empty_string")]
    pub category_id: Option<String>,
    #[serde(default, deserialize_with = "de_d1_bool")]
    pub is_all_day: bool,
    #[serde(default = "default_true", deserialize_with = "de_d1_bool")]
    pub is_self_organized: bool,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub event_type: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub recurrence: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub status: String,
    pub deleted_at: Option<String>,
    #[serde(default)]
    pub distributed_duration_seconds: Option<i64>,
}

fn default_true() -> bool {
    true
}

impl From<DigestEventRow> for DigestEvent {
    fn from(row: DigestEventRow) -> Self {
        Self {
            id: row.id,
            title: row.title,
            start_rfc3339: row.start_rfc3339,
            end_rfc3339: row.end_rfc3339,
            start_time_zone: row.start_time_zone,
            end_time_zone: row.end_time_zone,
            category_id: row.category_id.filter(|id| !id.is_empty()),
            is_all_day: row.is_all_day,
            is_self_organized: row.is_self_organized,
            event_type: row.event_type,
            recurrence: row.recurrence,
            status: row.status,
            deleted: row.deleted_at.is_some_and(|value| !value.is_empty()),
            distributed_duration_seconds: row.distributed_duration_seconds,
        }
    }
}

/// The user's primary calendar zone — the digest's `fallback_tz`.
pub const DIGEST_PRIMARY_TIME_ZONE_SQL: &str = "
    SELECT time_zone FROM google_calendars
    WHERE user_id = ? AND is_primary = 1 AND deleted_at IS NULL
    ORDER BY created_at
    LIMIT 1
";

/// The zone of the newest persisted day — the zone to use before any primary
/// calendar exists.
///
/// A user who has been digested (a backfill, a cron tick) but whose calendar
/// list has not synced yet still knows their own zone: reading it here keeps
/// "today" from jumping to UTC and moving every window by a day.
pub const DIGEST_LATEST_TIME_ZONE_SQL: &str = "
    SELECT time_zone FROM daily_meta
    WHERE user_id = ?
    ORDER BY local_date DESC
    LIMIT 1
";

/// The nearest **persisted** day zone strictly before one date — the
/// `prior_zone` a rebuild of that date must inherit when the date itself has
/// no voting segment.
///
/// Without it the inferred zone would depend on which other dirty dates
/// happened to share the batch: a one-day rebuild of an empty date would fall
/// straight through to the primary zone (or UTC) even though the previous day
/// is stored as `Asia/Kolkata`.
pub const DIGEST_LATEST_ZONE_BEFORE_SQL: &str = "
    SELECT time_zone FROM daily_meta
    WHERE user_id = ? AND local_date < ?
    ORDER BY local_date DESC
    LIMIT 1
";

/// The earliest civil date any living event starts on — the backfill floor.
pub const DIGEST_EARLIEST_EVENT_DATE_SQL: &str = "
    SELECT MIN(substr(e.start_time, 1, 10)) AS earliest_date
    FROM calendar_events e
    JOIN google_calendars c ON c.id = e.calendar_id
    WHERE c.user_id = ?
      AND c.deleted_at IS NULL
      AND e.deleted_at IS NULL
";

/// The latest civil date any living event ends on — the distribution job's
/// horizon. Same living-event/living-calendar scope as
/// [`DIGEST_LOAD_EVENTS_SQL`]; no `sync_enabled` filter (a disabled calendar's
/// cached events are still digest input).
pub const DIGEST_LATEST_EVENT_END_DATE_SQL: &str = "
    SELECT MAX(substr(e.end_time, 1, 10)) AS latest_date
    FROM calendar_events e
    JOIN google_calendars c ON c.id = e.calendar_id
    WHERE c.user_id = ?
      AND c.deleted_at IS NULL
      AND e.deleted_at IS NULL
";

/// Does the user have any living event? Driven by the user's calendars: a
/// `JOIN … LIMIT 1` would start from `idx_events_deleted` and walk every user's
/// events.
pub const DIGEST_HAS_LIVING_EVENT_SQL: &str = "
    SELECT 1 AS present FROM google_calendars c
    WHERE c.user_id = ?
      AND c.deleted_at IS NULL
      AND EXISTS (
        SELECT 1 FROM calendar_events e
        WHERE e.calendar_id = c.id AND e.deleted_at IS NULL
      )
    LIMIT 1
";

// ──────────────────────────────────────────
// report_job_status
// ──────────────────────────────────────────

pub const DIGEST_JOB_STATUS_SQL: &str =
    "SELECT status, cursor FROM report_job_status WHERE user_id = ? AND kind = ?";

/// Binds: user_id, kind, status, cursor, updated_at.
pub const DIGEST_UPSERT_JOB_STATUS_SQL: &str = "
    INSERT INTO report_job_status (user_id, kind, status, cursor, updated_at)
    VALUES (?, ?, ?, ?, ?)
    ON CONFLICT(user_id, kind) DO UPDATE SET
      status = excluded.status,
      cursor = excluded.cursor,
      updated_at = excluded.updated_at
";

/// Has this user ever been computed?
pub const DIGEST_HAS_META_SQL: &str = "
    SELECT 1 AS present FROM daily_meta WHERE user_id = ? LIMIT 1
";

/// Any row computed by a different [`super::ALGO_VERSION`]?
pub const DIGEST_HAS_STALE_META_SQL: &str = "
    SELECT 1 AS present FROM daily_meta WHERE user_id = ? AND algo_version != ? LIMIT 1
";

// ──────────────────────────────────────────
// Reclassify
// ──────────────────────────────────────────

/// One reclassify batch: every living event of the user whose id sorts after
/// the cursor, oldest id first.
///
/// `category_id` / `category_classified` are read as well as written: the edge
/// case "the id did not change ⇒ no dirty mark" needs the stored stamp, the
/// flag says whether the row was ever classified, and re-writing an identical
/// pair would only churn.
pub const DIGEST_RECLASSIFY_BATCH_SQL: &str = "
    SELECT
      e.id AS id,
      e.title AS title,
      c.google_calendar_id AS google_calendar_id,
      e.start_time AS start_time,
      e.end_time AS end_time,
      e.start_time_zone AS start_time_zone,
      e.end_time_zone AS end_time_zone,
      e.category_id AS category_id,
      e.category_classified AS category_classified
    FROM calendar_events e
    JOIN google_calendars c ON c.id = e.calendar_id
    WHERE c.user_id = ?
      AND c.deleted_at IS NULL
      AND e.deleted_at IS NULL
      AND e.id > ?
    ORDER BY e.id
    LIMIT ?
";

/// The next living events for a user that were **never classified**, oldest id
/// first — the verification scan behind [`DIGEST_RECLASSIFY_BATCH_SQL`].
///
/// The pending predicate is `category_classified = 0`, never
/// `category_id IS NULL`: a title matching no pattern legitimately keeps a
/// NULL leaf forever, so a NULL leaf on its own means "no match", not "not
/// scanned". Ids are random UUIDs, so a row inserted while the scan is walking
/// can sort *before* the cursor and would never be visited again. A short batch
/// therefore only finishes the job when this comes back empty; the same columns
/// as the batch query, so the caller stamps both through one path.
pub const DIGEST_UNSTAMPED_BATCH_SQL: &str = "
    SELECT
      e.id AS id,
      e.title AS title,
      c.google_calendar_id AS google_calendar_id,
      e.start_time AS start_time,
      e.end_time AS end_time,
      e.start_time_zone AS start_time_zone,
      e.end_time_zone AS end_time_zone,
      e.category_id AS category_id,
      e.category_classified AS category_classified
    FROM calendar_events e
    JOIN google_calendars c ON c.id = e.calendar_id
    WHERE c.user_id = ?
      AND c.deleted_at IS NULL
      AND e.deleted_at IS NULL
      AND e.category_classified = 0
    ORDER BY e.id
    LIMIT ?
";

/// Does the user still have a living event that was never classified?
///
/// A `done` reclassify job may only be left alone when this is `false`: a
/// taxonomy edit that lands after the scan finished must restart it, while a
/// finished scan with nothing left must not. `category_classified = 0` — not a
/// NULL leaf, which a title matching no pattern keeps forever — is the
/// "pending work" signal.
pub const DIGEST_HAS_UNSTAMPED_SQL: &str = "
    SELECT 1 AS present
    FROM calendar_events e
    JOIN google_calendars c ON c.id = e.calendar_id
    WHERE c.user_id = ?
      AND c.deleted_at IS NULL
      AND e.deleted_at IS NULL
      AND e.category_classified = 0
    LIMIT 1
";

/// One row of a reclassify batch.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReclassifyRow {
    pub id: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub title: String,
    /// **Google** calendar id — the scope for pattern matching.
    pub google_calendar_id: String,
    pub start_time: String,
    pub end_time: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub start_time_zone: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub end_time_zone: String,
    #[serde(default, deserialize_with = "de_optional_empty_string")]
    pub category_id: Option<String>,
    /// `1` = classified at least once (a real leaf **or** a deliberate
    /// no-match), `0` = never classified. Only the latter is pending work for
    /// the verification scan; defaulted so older fixtures still deserialize.
    #[serde(default)]
    pub category_classified: i64,
}

/// Writes the classifier's verdict and marks the row classified.
/// `NULLIF(?, '')` turns an empty string into SQL `NULL`, so a `None`
/// (no match) clears a stale stamp while `category_classified = 1` records that
/// the row was looked at — that is what keeps a NULL leaf out of the
/// verification scan. Deliberately does NOT touch `updated_at`: a re-stamp is
/// not a content change.
pub const DIGEST_SET_CATEGORY_SQL: &str =
    "UPDATE calendar_events SET category_id = NULLIF(?, ''), category_classified = 1 WHERE id = ? AND deleted_at IS NULL";

/// Writes one event's refined `distributed_duration_seconds`. The digest owns
/// every non-NULL value; the cache upsert never writes the column.
/// Binds: seconds, id (2 per row).
pub const DISTRIBUTION_EVENT_UPDATE_SQL: &str =
    "UPDATE calendar_events SET distributed_duration_seconds = ? WHERE id = ? AND deleted_at IS NULL";

/// Binds per [`DISTRIBUTION_EVENT_UPDATE_SQL`] statement (seconds, id).
pub const DISTRIBUTION_EVENT_UPDATE_BIND: usize = 2;
/// Update statements per D1 batch (50). Each statement is its own two-bind
/// UPDATE, so this sizes the **batch**, not one statement's binds: 50
/// statements go out in one round trip.
pub const DISTRIBUTION_EVENT_UPDATE_CHUNK_SIZE: usize = 50;

/// Compile-time guard on the batch budget: 50 statements × 2 binds is 100
/// bound parameters in total (a batch-sized ceiling, not a per-statement one).
const _: () = assert!(DISTRIBUTION_EVENT_UPDATE_CHUNK_SIZE * DISTRIBUTION_EVENT_UPDATE_BIND <= 100);

/// The stored span of one event, for dirty marking an edit/delete. No
/// `deleted_at` filter — a resurrected row's old span still matters.
pub const DIGEST_EVENT_SPAN_SQL: &str = "
    SELECT start_time, end_time, start_time_zone, end_time_zone
    FROM calendar_events
    WHERE calendar_id = ? AND google_event_id = ?
";

/// The owner of a calendar, for dirty marking. A missing/soft-deleted calendar
/// skips the mark (the event write must never fail because of it).
pub const DIGEST_CALENDAR_OWNER_SQL: &str =
    "SELECT user_id FROM google_calendars WHERE id = ? AND deleted_at IS NULL";

/// One stored event span.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EventSpanRow {
    pub start_time: String,
    pub end_time: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub start_time_zone: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub end_time_zone: String,
}

impl EventSpanRow {
    /// Borrows the row as an [`EventSpan`].
    pub fn as_span(&self) -> EventSpan<'_> {
        EventSpan {
            start_rfc3339: &self.start_time,
            end_rfc3339: &self.end_time,
            start_time_zone: &self.start_time_zone,
            end_time_zone: &self.end_time_zone,
        }
    }
}

/// The stored columns the digest and distribution read, keyed by Google event
/// id — the batch upsert's view of a row before it is overwritten.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EventSpanKeyRow {
    pub google_event_id: String,
    pub start_time: String,
    pub end_time: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub start_time_zone: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub end_time_zone: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub title: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub category_id: String,
    #[serde(default, deserialize_with = "de_d1_bool")]
    pub is_all_day: bool,
    #[serde(default, deserialize_with = "de_d1_bool")]
    pub is_self_organized: bool,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub event_type: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub recurrence: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub status: String,
    pub deleted_at: Option<String>,
}

impl EventSpanKeyRow {
    /// Borrows the row as an [`EventSpan`].
    pub fn as_span(&self) -> EventSpan<'_> {
        EventSpan {
            start_rfc3339: &self.start_time,
            end_rfc3339: &self.end_time,
            start_time_zone: &self.start_time_zone,
            end_time_zone: &self.end_time_zone,
        }
    }

    /// Whether upserting `event` over this row changes anything a rollup or
    /// the distribution reads.
    fn changed_by(&self, event: &NewCalendarEvent) -> bool {
        self.deleted_at.is_some()
            || self.start_time != event.start_time
            || self.end_time != event.end_time
            || self.start_time_zone != event.start_time_zone
            || self.end_time_zone != event.end_time_zone
            || self.title != event.title
            || self.is_all_day != event.is_all_day
            || self.is_self_organized != event.is_self_organized
            || self.event_type != event.event_type
            || self.recurrence != event.recurrence
            || self.status != event.status
            || (!event.preserve_category
                && self.category_id != event.category_id.as_deref().unwrap_or_default())
    }
}

/// The days a batch upsert must mark: the stored and incoming spans of every
/// event that is new or changed. An event missing from `stored` counts as new.
pub fn upsert_dirty_dates(
    stored: &[EventSpanKeyRow],
    events: &[NewCalendarEvent],
) -> Vec<String> {
    let stored: HashMap<&str, &EventSpanKeyRow> = stored
        .iter()
        .map(|row| (row.google_event_id.as_str(), row))
        .collect();
    let mut spans: Vec<EventSpan<'_>> = Vec::new();
    for event in events {
        let row = stored.get(event.google_event_id.as_str());
        if row.is_some_and(|row| !row.changed_by(event)) {
            continue;
        }
        spans.extend(row.map(|row| row.as_span()));
        spans.push(EventSpan {
            start_rfc3339: &event.start_time,
            end_rfc3339: &event.end_time,
            start_time_zone: &event.start_time_zone,
            end_time_zone: &event.end_time_zone,
        });
    }
    dirty_dates_for_spans(&spans)
}

/// Ids one span-lookup statement may bind: one bind per id **plus** the
/// `calendar_id`, with one bind of headroom (`99 + 1 = 100`).
pub const DIGEST_EVENT_SPANS_SPARE_BINDS: usize = 1;
pub const DIGEST_EVENT_SPANS_MAX_IDS: usize = 100 - DIGEST_EVENT_SPANS_SPARE_BINDS; // 99

/// Compile-time guard: `calendar_id` + one id per row + the spare bind stays
/// inside D1's 100-parameter limit.
const _: () = assert!(DIGEST_EVENT_SPANS_MAX_IDS + DIGEST_EVENT_SPANS_SPARE_BINDS <= 100);

/// Builds the whole chunk's stored-span lookup: `calendar_id` plus
/// `google_event_id IN (…)`. One statement replaces N per-event SELECTs on the
/// batch upsert path; the caller maps rows back by `google_event_id`.
pub fn build_event_spans_by_google_ids_sql(
    calendar_id: &str,
    google_event_ids: &[String],
) -> (String, Vec<String>) {
    assert!(
        !google_event_ids.is_empty(),
        "span lookup chunk must not be empty"
    );
    assert!(
        google_event_ids.len() <= DIGEST_EVENT_SPANS_MAX_IDS,
        "span lookup chunk exceeds {DIGEST_EVENT_SPANS_MAX_IDS} ids"
    );
    let mut sql = String::from(
        "SELECT google_event_id, start_time, end_time, start_time_zone, end_time_zone,
                title, category_id, is_all_day, is_self_organized, event_type, recurrence,
                status, deleted_at
         FROM calendar_events
         WHERE calendar_id = ? AND google_event_id IN (",
    );
    let mut args: Vec<String> = Vec::with_capacity(google_event_ids.len() + 1);
    args.push(calendar_id.to_string());
    for (index, google_event_id) in google_event_ids.iter().enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push('?');
        args.push(google_event_id.clone());
    }
    sql.push(')');
    (sql, args)
}

/// Every **living** event span of one calendar, for dirty-marking a calendar
/// soft-delete.
///
/// The digest drops a soft-deleted calendar's events (`DIGEST_LOAD_EVENTS_SQL`
/// filters `c.deleted_at IS NULL`), so the days those events used to fill must
/// be rebuilt once the calendar goes away. Soft-deleting a calendar is rare, so
/// the exact per-event union (`dirty_dates_for_spans`, each event's own zone
/// and ±1 neighbours) is preferred over a cheaper min/max closed range that
/// would also dirty the days in between. Soft-deleted events are skipped: they
/// are already out of the digest.
pub const DIGEST_CALENDAR_EVENT_SPANS_SQL: &str = "
    SELECT start_time, end_time, start_time_zone, end_time_zone
    FROM calendar_events
    WHERE calendar_id = ? AND deleted_at IS NULL
";

/// The soft-deleted calendar an upsert on this key is about to resurrect.
/// Binds: user_id, google_calendar_id.
pub const DIGEST_DELETED_CALENDAR_SQL: &str = "
    SELECT id FROM google_calendars
    WHERE user_id = ? AND google_calendar_id = ? AND deleted_at IS NOT NULL
";

/// `target_hours * 3600`, rounded, from a `sleep_duration` revision's params
/// JSON. `None` when the JSON is not a usable params object or names no
/// positive duration — the caller keeps [`super::DEFAULT_SLEEP_SECS`].
pub fn sleep_target_secs_from_params(params_json: &str) -> Option<i64> {
    #[derive(Deserialize)]
    struct SleepDurationParams {
        target_hours: f64,
    }
    let params: SleepDurationParams = serde_json::from_str(params_json).ok()?;
    if !params.target_hours.is_finite() || params.target_hours <= 0.0 {
        return None;
    }
    Some((params.target_hours * 3600.0).round() as i64)
}

/// The **latest** `sleep_duration` revision's params JSON for one user.
///
/// The estimation default is the user's real number: the rule's target is
/// seeded at 6.5h but editable, so a rebuild must read it instead of the
/// constant. Latest revision of the newest revision set wins (`effective_from`
/// descending, ties by `created_at` then `id` — the rules service's own
/// "latest wins" rule); archived rules are out of play.
pub const DIGEST_SLEEP_TARGET_PARAMS_SQL: &str = "
    SELECT rev.params_json AS params_json
    FROM rules r
    JOIN rule_revisions rev ON rev.rule_id = r.id
    WHERE r.user_id = ?
      AND r.kind = 'sleep_duration'
      AND r.status != 'archived'
    ORDER BY rev.effective_from DESC, rev.created_at DESC, rev.id DESC
    LIMIT 1
";

/// A `report_job_status` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct JobStatus {
    pub status: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub cursor: String,
}

impl JobStatus {
    /// `status == "running"`.
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }
}

// ──────────────────────────────────────────
// The trait
// ──────────────────────────────────────────

/// Persistence for the digest tables.
///
/// Two implementations exist: `apps/worker/src/db/digest.rs` (`D1DigestRepo`,
/// production) and `packages/d1-sync/src/digest.rs` (`SqliteDigestRepo`, which
/// applies the real migrations and round-trips a day in `cargo test -p
/// d1-sync`).
///
/// `replace_day` is a **logical** replace, not required to be atomic: the
/// DELETEs and INSERTs are idempotent, so running the same day twice leaves
/// identical rows. `D1DigestRepo` runs them as one batch (atomic);
/// `SqliteDigestRepo` does not.
#[async_trait(?Send)]
pub trait DigestRepo: Send + Sync {
    /// Upserts dirty days for one consumer (`enqueued_at` refreshed). Empty
    /// `dates` is a no-op.
    async fn mark_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
        dates: &[String],
        now_rfc3339: &str,
    ) -> Result<(), RepoError>;
    /// The next dirty days for one consumer, oldest first, each with the
    /// `enqueued_at` stamp that got it listed.
    async fn list_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
        limit: usize,
    ) -> Result<Vec<DirtyDay>, RepoError>;
    /// How many days are waiting for one consumer.
    async fn count_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
    ) -> Result<i64, RepoError>;
    /// Clears each listed day only when it has not been re-enqueued since the
    /// list was read. Empty = no-op. Idempotent.
    ///
    /// **Concurrency guard:** the delete is fenced on the listed `enqueued_at`
    /// (`... AND enqueued_at <= ?`), so a day an event write re-marked while
    /// this batch ran keeps its newer stamp and is rebuilt again on the next
    /// tick instead of being lost.
    async fn clear_dirty_days(
        &self,
        user_id: &str,
        consumer: DirtyConsumer,
        days: &[DirtyDay],
    ) -> Result<(), RepoError>;

    /// Upserts digest dirty days (`enqueued_at` refreshed). Empty `dates` is a
    /// no-op.
    async fn mark_dirty(
        &self,
        user_id: &str,
        dates: &[String],
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        self.mark_dirty_days(user_id, DirtyConsumer::Digest, dates, now_rfc3339)
            .await
    }
    /// The next digest dirty days to rebuild, oldest first.
    async fn list_dirty(&self, user_id: &str, limit: usize) -> Result<Vec<String>, RepoError> {
        let days = self
            .list_dirty_days(user_id, DirtyConsumer::Digest, limit)
            .await?;
        Ok(days.into_iter().map(|day| day.local_date).collect())
    }
    /// How many digest days are waiting to be rebuilt.
    async fn count_dirty(&self, user_id: &str) -> Result<i64, RepoError> {
        self.count_dirty_days(user_id, DirtyConsumer::Digest).await
    }
    /// Drops digest dirty rows for the days a caller just rebuilt. Date-only:
    /// no stamp fence (the digest rebuild does not carry `enqueued_at`). Empty
    /// `dates` is a no-op.
    async fn clear_dirty(&self, user_id: &str, dates: &[String]) -> Result<(), RepoError>;

    /// Upserts distribution dirty days (`enqueued_at` refreshed). Empty `dates`
    /// is a no-op.
    ///
    /// **Eventual consistency:** a mark only promises the day's
    /// `distributed_duration_seconds` is refined on a later tick. A lost mark
    /// delays the refinement (readers keep the raw span / the stale stored
    /// value); it never fails the calendar write that caused it.
    async fn mark_distribution_dirty(
        &self,
        user_id: &str,
        dates: &[String],
        now_rfc3339: &str,
    ) -> Result<(), RepoError> {
        self.mark_dirty_days(user_id, DirtyConsumer::Distribution, dates, now_rfc3339)
            .await
    }
    /// The next distribution dirty days to refine, oldest first, each with the
    /// `enqueued_at` stamp that got it listed.
    async fn list_distribution_dirty(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DirtyDay>, RepoError> {
        self.list_dirty_days(user_id, DirtyConsumer::Distribution, limit)
            .await
    }
    /// How many days are waiting for their distributed durations to be refined.
    async fn count_distribution_dirty(&self, user_id: &str) -> Result<i64, RepoError> {
        self.count_dirty_days(user_id, DirtyConsumer::Distribution)
            .await
    }
    /// Clears each listed day only when it has not been re-enqueued since the
    /// list was read. Empty = no-op. Idempotent (see [`Self::clear_dirty_days`]).
    async fn clear_distribution_dirty(
        &self,
        user_id: &str,
        days: &[DirtyDay],
    ) -> Result<(), RepoError> {
        self.clear_dirty_days(user_id, DirtyConsumer::Distribution, days)
            .await
    }
    /// Latest civil date any living event ends on (MAX(substr(end_time,1,10))).
    async fn latest_event_end_date(&self, user_id: &str) -> Result<Option<String>, RepoError>;
    /// Writes refined values; only rows whose value changed. Empty = no-op.
    ///
    /// **Eventual consistency:** the write is deliberately not fenced on the
    /// dirty stamp — a concurrent cache upsert keeps the Google span, and the
    /// stale refinement is corrected by the next mark. Each tuple is
    /// `(event_id, seconds)`.
    async fn set_event_distributed_durations(
        &self,
        updates: &[(String, i64)],
    ) -> Result<(), RepoError>;

    /// Users with a dirty digest day, a dirty distribution day, or a `running`
    /// job, at most `limit`.
    async fn users_with_work(&self, limit: usize) -> Result<Vec<String>, RepoError>;
    /// Replaces one day's meta + category + hour rows and its `wake_date`
    /// nights. Idempotent.
    async fn replace_day(&self, user_id: &str, day: &DayDigest) -> Result<(), RepoError>;
    /// Every cached event that may touch the (already padded) civil-date
    /// window. See [`DIGEST_LOAD_EVENTS_SQL`].
    async fn load_events_touching(
        &self,
        user_id: &str,
        from_date: &str,
        to_date: &str,
    ) -> Result<Vec<DigestEvent>, RepoError>;
    /// The user's primary calendar IANA zone, or `None` before the first sync.
    async fn primary_time_zone(&self, user_id: &str) -> Result<Option<String>, RepoError>;
    /// The `daily_meta.time_zone` of the newest persisted day, or `None` when
    /// no day was ever computed.
    ///
    /// This is the zone fallback for `today` before a primary calendar exists:
    /// a user with digested history but no synced calendar still has a zone.
    async fn latest_time_zone(&self, user_id: &str) -> Result<Option<String>, RepoError>;
    /// The `daily_meta.time_zone` of the nearest row **before** `date`, or
    /// `None` when no earlier day was ever computed.
    ///
    /// This is `digest_days`' `prior_zone`: persisted history that a date with
    /// no voting segment inherits, so the inferred zone does not depend on
    /// which other dirty dates shared the rebuild batch.
    async fn latest_zone_before(
        &self,
        user_id: &str,
        date: &str,
    ) -> Result<Option<String>, RepoError>;
    /// A job's status row, or `None` when it never ran.
    async fn job_status(&self, user_id: &str, kind: &str) -> Result<Option<JobStatus>, RepoError>;
    /// Upserts a job's status + cursor.
    async fn upsert_job_status(
        &self,
        user_id: &str,
        kind: &str,
        status: &str,
        cursor: &str,
        now_rfc3339: &str,
    ) -> Result<(), RepoError>;
    /// The next `limit` living events after `after_id`, ordered by id.
    async fn reclassify_batch(
        &self,
        user_id: &str,
        after_id: &str,
        limit: usize,
    ) -> Result<Vec<ReclassifyRow>, RepoError>;
    /// The next `limit` living events with **no** classification yet
    /// (`category_classified = 0`), ordered by id — the verification scan a
    /// finished id walk runs before it may complete. A NULL leaf that was
    /// already classified is not pending.
    async fn unstamped_batch(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<ReclassifyRow>, RepoError>;
    /// Whether any living event was never classified (`category_classified =
    /// 0`).
    async fn has_unstamped_event(&self, user_id: &str) -> Result<bool, RepoError>;
    /// The user's `sleep_duration` target in seconds (`target_hours * 3600`,
    /// rounded) from the latest non-archived rule, or `None` when they have no
    /// such rule — the caller falls back to
    /// [`super::DEFAULT_SLEEP_SECS`].
    async fn sleep_target_secs(&self, user_id: &str) -> Result<Option<i64>, RepoError>;
    /// Rewrites one event's leaf stamp (`None`/empty clears it to `NULL`) and
    /// marks the row classified (`category_classified = 1`).
    async fn set_category(&self, id: &str, category_id: Option<&str>) -> Result<(), RepoError>;
    /// Whether any `daily_meta` row exists for the user.
    async fn has_meta(&self, user_id: &str) -> Result<bool, RepoError>;
    /// Whether any `daily_meta` row was computed by a different `algo_version`.
    async fn has_stale_meta(&self, user_id: &str, algo_version: i64) -> Result<bool, RepoError>;
    /// The earliest civil date a living event starts on.
    async fn earliest_event_date(&self, user_id: &str) -> Result<Option<String>, RepoError>;
    /// Whether the user has any living event on a living calendar.
    async fn has_living_event(&self, user_id: &str) -> Result<bool, RepoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_mark_builder_binds_four_per_row() {
        let dates = vec!["2026-01-01".to_string(), "2026-01-02".to_string()];
        let now = "2026-01-03T00:00:00Z";
        let (sql, args) =
            build_mark_dirty_days_sql("u-1", DirtyConsumer::Distribution, &dates, now);

        assert!(sql.starts_with("INSERT INTO dirty_days"));
        assert!(sql.contains(
            "ON CONFLICT(user_id, consumer, local_date) DO UPDATE SET enqueued_at = excluded.enqueued_at"
        ));
        assert_eq!(sql.matches('?').count(), dates.len() * DIRTY_DAYS_MARK_COL_COUNT);
        assert_eq!(args.len(), dates.len() * DIRTY_DAYS_MARK_COL_COUNT);
        assert_eq!(args[0], "u-1");
        assert_eq!(args[1], "distribution");
        assert_eq!(args[2], dates[0]);
        assert_eq!(args[3], now);
    }

    #[test]
    fn dirty_consumers_name_their_rows() {
        assert_eq!(DirtyConsumer::Digest.as_str(), "digest");
        assert_eq!(DirtyConsumer::Distribution.as_str(), "distribution");
    }

    #[test]
    fn dirty_day_statements_target_the_shared_table() {
        for sql in [
            DIRTY_DAYS_MARK_SQL,
            DIRTY_DAYS_LIST_SQL,
            DIRTY_DAYS_COUNT_SQL,
            DIRTY_DAYS_CLEAR_SQL,
            DIRTY_DAYS_CLEAR_UNSTAMPED_SQL,
        ] {
            assert!(sql.contains("dirty_days"), "{sql}");
        }
        assert!(DIRTY_DAYS_LIST_SQL.contains("SELECT local_date, enqueued_at"));
        assert!(DIRTY_DAYS_LIST_SQL.contains("AND consumer = ?"));
        assert!(DIRTY_DAYS_LIST_SQL.contains("ORDER BY local_date"));
        assert!(DIRTY_DAYS_COUNT_SQL.contains("COUNT(*) AS dirty_days"));
        assert!(DIRTY_DAYS_CLEAR_SQL.contains("consumer = ?"));
        assert!(DIRTY_DAYS_CLEAR_SQL.contains("enqueued_at <= ?"));
        assert_eq!(DIRTY_DAYS_CLEAR_SQL.matches('?').count(), 4);
        assert_eq!(DIRTY_DAYS_CLEAR_UNSTAMPED_SQL.matches('?').count(), 3);
        assert!(!DIRTY_DAYS_CLEAR_UNSTAMPED_SQL.contains("enqueued_at"));
    }

    #[test]
    fn event_distribution_statements_target_calendar_events() {
        assert!(DIGEST_LATEST_EVENT_END_DATE_SQL.contains("MAX(substr(e.end_time, 1, 10))"));
        assert!(DIGEST_LATEST_EVENT_END_DATE_SQL.contains("FROM calendar_events e"));
        assert!(DIGEST_LATEST_EVENT_END_DATE_SQL.contains("c.deleted_at IS NULL"));
        assert!(DIGEST_LATEST_EVENT_END_DATE_SQL.contains("e.deleted_at IS NULL"));
        assert!(!DIGEST_LATEST_EVENT_END_DATE_SQL.contains("sync_enabled"));

        assert!(DISTRIBUTION_EVENT_UPDATE_SQL.starts_with("UPDATE calendar_events"));
        assert!(DISTRIBUTION_EVENT_UPDATE_SQL.contains("distributed_duration_seconds = ?"));
        assert!(DISTRIBUTION_EVENT_UPDATE_SQL.contains("deleted_at IS NULL"));
        assert_eq!(
            DISTRIBUTION_EVENT_UPDATE_SQL.matches('?').count(),
            DISTRIBUTION_EVENT_UPDATE_BIND
        );
        assert_eq!(DISTRIBUTION_EVENT_UPDATE_BIND, 2);
        assert_eq!(DISTRIBUTION_EVENT_UPDATE_CHUNK_SIZE, 50);
        assert_eq!(
            DISTRIBUTION_EVENT_UPDATE_CHUNK_SIZE * DISTRIBUTION_EVENT_UPDATE_BIND,
            100
        );
    }

    #[test]
    fn the_event_projection_reads_the_stored_distribution() {
        assert!(DIGEST_LOAD_EVENTS_SQL
            .contains("e.distributed_duration_seconds AS distributed_duration_seconds"));
    }

    #[test]
    fn the_work_order_reads_the_shared_dirty_table() {
        assert!(DIGEST_USERS_WITH_WORK_SQL.contains("dirty_days"));
        assert!(!DIGEST_USERS_WITH_WORK_SQL.contains("dirty_local_days"));
        assert!(DIGEST_USERS_WITH_WORK_SQL.contains("ORDER BY oldest_dirty IS NULL"));
    }

    fn synced_event() -> NewCalendarEvent {
        NewCalendarEvent {
            calendar_id: "cal-1".to_string(),
            google_event_id: "g-1".to_string(),
            google_etag: "etag-1".to_string(),
            google_updated_at: "2026-09-01T00:00:00Z".to_string(),
            last_synced_at: "2026-09-01T00:00:00Z".to_string(),
            title: "Holiday".to_string(),
            description: String::new(),
            start_time: "2026-09-10T00:00:00Z".to_string(),
            end_time: "2026-09-11T00:00:00Z".to_string(),
            recurrence: String::new(),
            task_id: String::new(),
            ical_uid: String::new(),
            sequence: 0,
            status: "confirmed".to_string(),
            recurring_event_id: String::new(),
            original_start: String::new(),
            start_time_zone: "UTC".to_string(),
            end_time_zone: "UTC".to_string(),
            is_all_day: true,
            raw_json: String::new(),
            category_id: None,
            preserve_category: false,
            is_self_organized: true,
            event_type: "default".to_string(),
        }
    }

    fn stored_row(event: &NewCalendarEvent) -> EventSpanKeyRow {
        EventSpanKeyRow {
            google_event_id: event.google_event_id.clone(),
            start_time: event.start_time.clone(),
            end_time: event.end_time.clone(),
            start_time_zone: event.start_time_zone.clone(),
            end_time_zone: event.end_time_zone.clone(),
            title: event.title.clone(),
            category_id: event.category_id.clone().unwrap_or_default(),
            is_all_day: event.is_all_day,
            is_self_organized: event.is_self_organized,
            event_type: event.event_type.clone(),
            recurrence: event.recurrence.clone(),
            status: event.status.clone(),
            deleted_at: None,
        }
    }

    #[test]
    fn upsert_marks_nothing_for_an_unchanged_event() {
        let mut event = synced_event();
        let stored = stored_row(&event);
        // Google-only metadata moves on every full resync.
        event.google_etag = "etag-2".to_string();
        event.google_updated_at = "2026-09-02T00:00:00Z".to_string();
        event.last_synced_at = "2026-09-02T00:00:00Z".to_string();
        event.sequence = 1;
        assert!(upsert_dirty_dates(&[stored], &[event]).is_empty());
    }

    #[test]
    fn upsert_marks_each_change_the_digest_reads() {
        let base = synced_event();
        let stored = [stored_row(&base)];
        let changes: [fn(&mut NewCalendarEvent); 11] = [
            |e| e.start_time = "2026-09-10T01:00:00Z".to_string(),
            |e| e.end_time = "2026-09-10T23:00:00Z".to_string(),
            |e| e.start_time_zone = "Asia/Kolkata".to_string(),
            |e| e.end_time_zone = "Asia/Kolkata".to_string(),
            |e| e.title = "Renamed".to_string(),
            |e| e.is_all_day = false,
            |e| e.is_self_organized = false,
            |e| e.event_type = "focusTime".to_string(),
            |e| e.recurrence = "[\"RRULE:FREQ=DAILY\"]".to_string(),
            |e| e.status = "cancelled".to_string(),
            |e| e.category_id = Some("cat-1".to_string()),
        ];
        for (index, change) in changes.iter().enumerate() {
            let mut event = base.clone();
            change(&mut event);
            assert!(
                !upsert_dirty_dates(&stored, &[event]).is_empty(),
                "change {index} must mark"
            );
        }
    }

    #[test]
    fn upsert_marks_new_restored_and_both_ends_of_a_move() {
        let event = synced_event();
        let days = ["2026-09-09", "2026-09-10", "2026-09-11"];
        assert_eq!(upsert_dirty_dates(&[], std::slice::from_ref(&event)), days);

        let mut deleted = stored_row(&event);
        deleted.deleted_at = Some("2026-09-02T00:00:00Z".to_string());
        assert_eq!(
            upsert_dirty_dates(&[deleted], std::slice::from_ref(&event)),
            days
        );

        let mut moved = event.clone();
        moved.start_time = "2026-09-20T00:00:00Z".to_string();
        moved.end_time = "2026-09-21T00:00:00Z".to_string();
        let dates = upsert_dirty_dates(&[stored_row(&event)], &[moved]);
        assert_eq!(
            dates,
            [
                "2026-09-09",
                "2026-09-10",
                "2026-09-11",
                "2026-09-19",
                "2026-09-20",
                "2026-09-21",
            ]
        );
    }

    #[test]
    fn a_preserving_upsert_ignores_the_category() {
        let mut event = synced_event();
        let mut stored = stored_row(&event);
        stored.category_id = "cat-1".to_string();
        event.preserve_category = true;
        assert!(upsert_dirty_dates(&[stored], &[event]).is_empty());
    }
}

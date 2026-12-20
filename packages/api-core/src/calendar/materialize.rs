//! Materialize recurring Google Calendar instances into standalone events.
//!
//! Each tick lists the rolling window (today + [`MATERIALIZE_DAYS`] days in the
//! user's primary calendar time zone) with `singleEvents=true`, copies
//! self-owned confirmed recurring instances to standalone events, then cancels
//! the originals. The copy's client event id is deterministic from
//! `(google_calendar_id, instance_id)` so a crash between insert and cancel is
//! safe: the next tick hits 409 + GET and retries the cancel.

use std::collections::BTreeMap;

use chrono::{Duration, LocalResult, NaiveDate, TimeZone};
use chrono_tz::Tz;

use super::journal::deterministic_google_event_id;
use super::window::google_window_events_url;
use super::write::{delete_event, insert_raw_event};
use crate::config::OAuthConfig;
use crate::oauth::HttpClient;
use crate::repo::{
    CalendarEventOperationRepo, CalendarEventRepo, CalendarRepo, TaskCategoryRepo, TokenRepo,
};
use crate::time::{parse_iana_tz, unix_secs_to_rfc3339};
use crate::token::{refresh_if_needed, GoogleAccess};

/// Rolling materialization window length in civil days.
pub const MATERIALIZE_DAYS: i64 = 3;

/// Cap on materialized instances per tick (Worker subrequest budget).
pub const MAX_MATERIALIZE_PER_TICK: usize = 25;

const COPY_KEYS: [&str; 10] = [
    "summary",
    "description",
    "location",
    "start",
    "end",
    "attendees",
    "reminders",
    "colorId",
    "visibility",
    "transparency",
];

/// Counters and sanitized failures from one materialization tick.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MaterializeReport {
    pub users: usize,
    pub calendars: usize,
    pub attempted: usize,
    pub materialized: usize,
    pub errors: Vec<String>,
}

fn local_midnight_unix(date: NaiveDate, tz: Tz) -> i64 {
    let naive = date
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid civil time");
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => dt.timestamp(),
        LocalResult::Ambiguous(a, b) => a.timestamp().min(b.timestamp()),
        LocalResult::None => {
            // Midnight skipped by a DST jump: the civil day begins at the first
            // instant after the gap.
            let mut probe = naive + Duration::minutes(1);
            for _ in 0..(24 * 60) {
                if let Some(dt) = tz.from_local_datetime(&probe).earliest() {
                    return dt.timestamp();
                }
                probe += Duration::minutes(1);
            }
            naive.and_utc().timestamp()
        }
    }
}

/// RFC 3339 UTC instants for local midnight of today and today+3 in `iana_tz`.
/// Empty/invalid time zones fall back to UTC.
pub fn materialize_window(now_unix: i64, iana_tz: &str) -> (String, String) {
    let tz = parse_iana_tz(iana_tz).unwrap_or(Tz::UTC);
    let instant = chrono::DateTime::from_timestamp(now_unix, 0)
        .unwrap_or_else(|| chrono::DateTime::from_timestamp(0, 0).expect("epoch is valid"));
    let today = instant.with_timezone(&tz).date_naive();
    let start = local_midnight_unix(today, tz);
    let end = local_midnight_unix(today + Duration::days(MATERIALIZE_DAYS), tz);
    (
        unix_secs_to_rfc3339(start),
        unix_secs_to_rfc3339(end),
    )
}

/// Whether a `singleEvents=true` item is a self-owned confirmed recurring
/// instance eligible for materialization.
pub fn should_materialize(item: &serde_json::Value, owner_email: &str) -> bool {
    let has_recurring = item
        .get("recurringEventId")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.trim().is_empty());
    if !has_recurring {
        return false;
    }
    if item.get("status").and_then(serde_json::Value::as_str) != Some("confirmed") {
        return false;
    }
    match item.get("eventType").and_then(serde_json::Value::as_str) {
        None | Some("default") | Some("fromGmail") => {}
        Some(_) => return false,
    }
    match item.get("creator") {
        None | Some(serde_json::Value::Null) => true,
        Some(creator) => {
            if creator.get("self").and_then(serde_json::Value::as_bool) == Some(true) {
                return true;
            }
            let owner = owner_email.trim();
            !owner.is_empty()
                && creator
                    .get("email")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|email| email.trim().eq_ignore_ascii_case(owner))
        }
    }
}

/// Builds the standalone `events.insert` copy payload from a recurring
/// instance, preserving only copy-safe fields and recording the source id in
/// `extendedProperties.shared.sanctuary_materialized_from`.
pub fn build_copy_payload(item: &serde_json::Value) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for key in COPY_KEYS {
        if let Some(value) = item.get(key) {
            if !value.is_null() {
                out.insert(key.to_string(), value.clone());
            }
        }
    }

    let mut ext = serde_json::Map::new();
    if let Some(src_ext) = item
        .get("extendedProperties")
        .and_then(serde_json::Value::as_object)
    {
        if let Some(private) = src_ext.get("private") {
            if !private.is_null() {
                ext.insert("private".to_string(), private.clone());
            }
        }
        if let Some(shared) = src_ext.get("shared").and_then(serde_json::Value::as_object) {
            let mut shared = shared.clone();
            shared.remove("sanctuary_event_id");
            ext.insert("shared".to_string(), serde_json::Value::Object(shared));
        }
    }

    let instance_id = item
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let shared = ext
        .entry("shared".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if let Some(shared_obj) = shared.as_object_mut() {
        shared_obj.insert(
            "sanctuary_materialized_from".to_string(),
            serde_json::Value::String(instance_id.to_string()),
        );
    }
    out.insert(
        "extendedProperties".to_string(),
        serde_json::Value::Object(ext),
    );

    serde_json::Value::Object(out)
}

fn is_writable(access_role: &str) -> bool {
    access_role == "owner" || access_role == "writer"
}

/// Materializes recurring instances for the rolling window of every
/// sync-enabled writable calendar, capped at [`MAX_MATERIALIZE_PER_TICK`].
/// Per-user and per-calendar failures are collected in the report; this never
/// panics or returns an error.
#[allow(clippy::too_many_arguments)]
pub async fn run_materialize_recurring_cron(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    tokens: &dyn TokenRepo,
    oauth: &OAuthConfig,
    now_unix: i64,
    category_repo: &dyn TaskCategoryRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> MaterializeReport {
    let mut report = MaterializeReport::default();

    let cals = match calendars.list_sync_enabled().await {
        Ok(cals) => cals,
        Err(err) => {
            report
                .errors
                .push(format!("list_sync_enabled failed: {err}"));
            return report;
        }
    };

    let mut by_user: BTreeMap<String, Vec<crate::models::GoogleCalendar>> = BTreeMap::new();
    for cal in cals {
        if !is_writable(&cal.access_role) {
            continue;
        }
        by_user.entry(cal.user_id.clone()).or_default().push(cal);
    }

    'users: for (user_id, user_cals) in &by_user {
        report.users += 1;
        let access: GoogleAccess =
            match refresh_if_needed(http, tokens, oauth, user_id, now_unix).await {
                Ok(access) => access,
                Err(err) => {
                    report.errors.push(format!(
                        "token refresh failed for user {user_id}: {err}"
                    ));
                    continue;
                }
            };

        let (iana_tz, owner_email) = match calendars.list_by_user_id(user_id).await {
            Ok(cals) => cals
                .into_iter()
                .find(|c| c.is_primary)
                .map(|c| (c.time_zone, c.google_calendar_id))
                .unwrap_or_default(),
            Err(err) => {
                report.errors.push(format!(
                    "list_by_user_id failed for user {user_id}: {err}"
                ));
                (String::new(), String::new())
            }
        };
        let (time_min, time_max) = materialize_window(now_unix, &iana_tz);

        for cal in user_cals {
            report.calendars += 1;
            let mut page_token: Option<String> = None;
            loop {
                let url = google_window_events_url(
                    &cal.google_calendar_id,
                    &time_min,
                    &time_max,
                    page_token.as_deref(),
                );
                let (status, body) = match http.get_bearer_raw(&url, &access.access_token).await {
                    Ok(pair) => pair,
                    Err(err) => {
                        report.errors.push(format!(
                            "materialize events.list failed for calendar {} ({}): {err}",
                            cal.id, cal.google_calendar_id
                        ));
                        break;
                    }
                };
                if !(200..300).contains(&status) {
                    report.errors.push(format!(
                        "materialize events.list failed for calendar {} ({}): google returned {status}",
                        cal.id, cal.google_calendar_id
                    ));
                    break;
                }
                let page: serde_json::Value = match serde_json::from_slice::<serde_json::Value>(&body) {
                    Ok(page) if page.is_object() => page,
                    Ok(_) => {
                        report.errors.push(format!(
                            "materialize events.list failed for calendar {} ({}): invalid response shape",
                            cal.id, cal.google_calendar_id
                        ));
                        break;
                    }
                    Err(err) => {
                        report.errors.push(format!(
                            "materialize events.list failed for calendar {} ({}): invalid json: {err}",
                            cal.id, cal.google_calendar_id
                        ));
                        break;
                    }
                };

                if let Some(items) = page.get("items").and_then(serde_json::Value::as_array) {
                    for item in items {
                        if report.attempted >= MAX_MATERIALIZE_PER_TICK {
                            break 'users;
                        }
                        if !should_materialize(item, &owner_email) {
                            continue;
                        }
                        let Some(instance_id) = item.get("id").and_then(serde_json::Value::as_str)
                        else {
                            continue;
                        };
                        if instance_id.is_empty() {
                            continue;
                        }
                        let seed = format!("{}:{}", cal.google_calendar_id, instance_id);
                        let google_id = deterministic_google_event_id(&seed);
                        let payload = build_copy_payload(item);

                        report.attempted += 1;
                        match insert_raw_event(
                            http,
                            calendars,
                            events,
                            operations,
                            &access,
                            user_id,
                            &cal.id,
                            &google_id,
                            payload,
                            now_unix,
                            category_repo,
                            notify,
                        )
                        .await
                        {
                            Err(err) => {
                                report.errors.push(format!(
                                    "materialize insert failed for instance {instance_id} in calendar {}: {err}",
                                    cal.id
                                ));
                            }
                            Ok(_) => match delete_event(
                                http,
                                calendars,
                                events,
                                operations,
                                &access,
                                &cal.id,
                                instance_id,
                                "",
                                now_unix,
                                notify,
                            )
                            .await
                            {
                                Err(err) => {
                                    report.errors.push(format!(
                                        "materialize cancel failed for instance {instance_id} in calendar {}: {err}",
                                        cal.id
                                    ));
                                }
                                Ok(()) => report.materialized += 1,
                            },
                        }
                        if report.attempted >= MAX_MATERIALIZE_PER_TICK {
                            break 'users;
                        }
                    }
                }

                match page
                    .get("nextPageToken")
                    .and_then(serde_json::Value::as_str)
                    .filter(|token| !token.is_empty())
                {
                    Some(token) => page_token = Some(token.to_string()),
                    None => break,
                }
            }
        }
    }

    report
}

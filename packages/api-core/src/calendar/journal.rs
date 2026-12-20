//! Outbound insert journal: client-supplied Google event ids, payload
//! fingerprints, and the journaled `events.insert` path (issue #50 / V4).
//!
//! Create flow: mint id → stamp shared props → fingerprint → journal
//! `pending` → Google POST → `google_committed` (or 409+GET) → cache upsert
//! → `cache_applied`. Cache failure after Google commit is a hard
//! [`CalendarError::Repo`] (never a 200 with a phantom local id).
//!
//! Patch/delete live in [`super::write_journal`].

use sha2::{Digest, Sha256};

use super::apply::{map_cached_event, row_from_new_event, EventClassifyCtx, GoogleEvent};
use super::google::encode_path_segment;
use super::labels::CachedEventLabel;
use super::write::{build_shared_properties, CreateEventOutput};
use super::write_journal::civil_date_from_patch_value;
use super::{CalendarError, GOOGLE_EVENTS_BASE_URL};
use crate::google_color::snap_to_event_label_hex;
use crate::models::{
    GoogleCalendar, NewCalendarEventOperation, NewEventInput, OP_STATUS_CACHE_APPLIED,
    OP_STATUS_FAILED, OP_STATUS_GOOGLE_COMMITTED, OP_STATUS_PENDING, OP_VERB_INSERT,
};
use crate::calendar_color::load_classify_taxonomy;
use crate::oauth::HttpClient;
use crate::repo::{CalendarEventOperationRepo, CalendarEventRepo, CalendarRepo, TaskCategoryRepo};
use crate::time::unix_secs_to_rfc3339;
use crate::token::GoogleAccess;


/// Google client-supplied event id: `sanc` + 32 lowercase hex chars.
///
/// Hex is a subset of Google's base32hex alphabet `[0-9a-v]`; length 36 is
/// within the 5–1024 bound. Minted once per create and reused on 409 retry
/// (GET by id — never a second POST with a new id).
pub(crate) fn mint_google_event_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    let mut id = String::with_capacity(4 + 32);
    id.push_str("sanc");
    id.push_str(&hex_encode(&bytes));
    id
}

/// Stable Google client-supplied event id: `sancm` + first 32 lowercase hex chars of SHA-256(seed).
#[allow(dead_code)]
pub(crate) fn deterministic_google_event_id(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut id = String::with_capacity(37);
    id.push_str("sancm");
    id.push_str(&hex_encode(&digest)[..32]);
    id
}

/// SHA-256 hex (64 lowercase chars) of the exact POST body bytes.
pub(crate) fn payload_fingerprint(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

/// Start/end Google objects for a journaled insert, following the patch rule
/// in [`super::write_journal::build_patch_payload`]: all-day (`is_all_day:
/// Some(true)`) emits civil `date` objects and requires both values to yield
/// a civil date through the shared extractor (end passed through unchanged —
/// Google's exclusive end is already what we store). Timed emits the given
/// `dateTime`, plus a non-empty trimmed `start_time_zone` as `timeZone` on
/// both.
///
/// All-day without an extractable civil date on either side is
/// [`CalendarError::Invalid`] before any journal row or Google POST.
fn build_insert_times(
    input: &NewEventInput,
) -> Result<(serde_json::Value, serde_json::Value), CalendarError> {
    if input.is_all_day == Some(true) {
        let start = civil_date_from_patch_value(&input.start).ok_or_else(|| {
            CalendarError::Invalid(format!(
                "all-day event start is not a civil date: {}",
                input.start
            ))
        })?;
        let end = civil_date_from_patch_value(&input.end).ok_or_else(|| {
            CalendarError::Invalid(format!(
                "all-day event end is not a civil date: {}",
                input.end
            ))
        })?;
        return Ok((
            serde_json::json!({ "date": start }),
            serde_json::json!({ "date": end }),
        ));
    }

    let tz = input
        .start_time_zone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (start, end) = match tz {
        Some(zone) => (
            serde_json::json!({ "dateTime": input.start, "timeZone": zone }),
            serde_json::json!({ "dateTime": input.end, "timeZone": zone }),
        ),
        None => (
            serde_json::json!({ "dateTime": input.start }),
            serde_json::json!({ "dateTime": input.end }),
        ),
    };
    Ok((start, end))
}

/// Journaled `events.insert`: persist the outbound op before Google, reuse a
/// client-supplied event id, treat 409 as success via GET, and return the
/// V2 persisted local id (never a phantom).
///
/// The cache apply stamps the created row's leaf `category_id` from the
/// destination calendar's write-time context (`category_repo` → one
/// no-seed taxonomy load per create; a load failure only leaves the row
/// unclassified and never fails the write).
pub(crate) async fn create_event_with_journal(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    access: &GoogleAccess,
    user_id: &str,
    input: &NewEventInput,
    now_unix: i64,
    category_repo: &dyn TaskCategoryRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<CreateEventOutput, CalendarError> {
    let Some(cal) = calendars.get_by_id(&input.calendar_id).await? else {
        return Err(CalendarError::NotFound);
    };
    if cal.user_id != user_id {
        return Err(CalendarError::NotFound);
    }

    let minted_id = mint_google_event_id();
    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);

    // Validated before the journal row: an all-day create with a non-civil
    // start/end never reaches Google and leaves no pending operation.
    let (start, end) = build_insert_times(input)?;
    let mut payload = serde_json::json!({
        "id": minted_id,
        "summary": input.summary,
        "start": start,
        "end": end,
    });
    // Notes are the event's `description`; absent notes omit the key entirely
    // (never `"description": null`). `Some("")` is an explicit empty string.
    if let Some(description) = input.description.as_deref() {
        payload["description"] = serde_json::json!(description);
    }
    let shared = build_shared_properties(input, &minted_id);
    payload["extendedProperties"] = serde_json::json!({ "shared": shared });

    // Category color → Google event label: snap the caller's hex onto the 24
    // event-label palette, then resolve the label's id against the calendar's
    // CACHED `event_labels`. A cache miss or missing match fails before any
    // journal row or Google call. `colorId` is never sent.
    let url = match input.color_hex.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(color_hex) => {
            let snapped = snap_to_event_label_hex(color_hex)
                .map_err(|err| CalendarError::Invalid(err.to_string()))?;
            if cal.event_labels.is_empty() {
                return Err(CalendarError::Invalid(
                    "calendar event-label cache is empty".to_string(),
                ));
            }
            let labels: Vec<CachedEventLabel> = serde_json::from_str(&cal.event_labels)
                .map_err(|err| {
                    CalendarError::Invalid(format!("invalid calendar event-label cache: {err}"))
                })?;
            let label_id = labels
                .iter()
                .find(|label| label.background_color.eq_ignore_ascii_case(&snapped))
                .map(|label| label.id.clone())
                .ok_or_else(|| {
                    CalendarError::Invalid("no event label matches category color".to_string())
                })?;
            payload["eventLabelId"] = serde_json::json!(label_id);
            format!(
                "{GOOGLE_EVENTS_BASE_URL}/{}/events?eventLabelVersion=1",
                encode_path_segment(&cal.google_calendar_id)
            )
        }
        None => format!(
            "{GOOGLE_EVENTS_BASE_URL}/{}/events",
            encode_path_segment(&cal.google_calendar_id)
        ),
    };

    insert_with_journal(
        http,
        calendars,
        events,
        operations,
        access,
        &cal,
        &minted_id,
        &url,
        payload,
        &now_rfc3339,
        category_repo,
        notify,
    )
    .await
}

/// Journaled raw insert: caller supplies the full Google event payload and a
/// fixed client event id; this forces the id and `sanctuary_event_id` into the
/// body, preserving any other extended properties.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_raw_event_with_journal(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    access: &GoogleAccess,
    user_id: &str,
    calendar_id: &str,
    google_event_id: &str,
    mut payload: serde_json::Value,
    now_unix: i64,
    category_repo: &dyn TaskCategoryRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<CreateEventOutput, CalendarError> {
    let Some(cal) = calendars.get_by_id(calendar_id).await? else {
        return Err(CalendarError::NotFound);
    };
    if cal.user_id != user_id {
        return Err(CalendarError::NotFound);
    }

    force_raw_event_identity(&mut payload, google_event_id)?;
    let now_rfc3339 = unix_secs_to_rfc3339(now_unix);
    let url = format!(
        "{GOOGLE_EVENTS_BASE_URL}/{}/events",
        encode_path_segment(&cal.google_calendar_id)
    );
    insert_with_journal(
        http,
        calendars,
        events,
        operations,
        access,
        &cal,
        google_event_id,
        &url,
        payload,
        &now_rfc3339,
        category_repo,
        notify,
    )
    .await
}

fn force_raw_event_identity(
    payload: &mut serde_json::Value,
    google_event_id: &str,
) -> Result<(), CalendarError> {
    let Some(root) = payload.as_object_mut() else {
        return Err(CalendarError::Invalid(
            "event payload must be a JSON object".to_string(),
        ));
    };
    root.insert("id".to_string(), serde_json::json!(google_event_id));
    let ext = root
        .entry("extendedProperties")
        .or_insert_with(|| serde_json::json!({}));
    let Some(ext_obj) = ext.as_object_mut() else {
        return Err(CalendarError::Invalid(
            "extendedProperties must be a JSON object".to_string(),
        ));
    };
    let shared = ext_obj
        .entry("shared")
        .or_insert_with(|| serde_json::json!({}));
    let Some(shared_obj) = shared.as_object_mut() else {
        return Err(CalendarError::Invalid(
            "extendedProperties.shared must be a JSON object".to_string(),
        ));
    };
    shared_obj.insert(
        "sanctuary_event_id".to_string(),
        serde_json::json!(google_event_id),
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_with_journal(
    http: &dyn HttpClient,
    calendars: &dyn CalendarRepo,
    events: &dyn CalendarEventRepo,
    operations: &dyn CalendarEventOperationRepo,
    access: &GoogleAccess,
    cal: &GoogleCalendar,
    minted_id: &str,
    url: &str,
    payload: serde_json::Value,
    now_rfc3339: &str,
    category_repo: &dyn TaskCategoryRepo,
    notify: &dyn crate::realtime::RealtimeNotify,
) -> Result<CreateEventOutput, CalendarError> {
    let body =
        serde_json::to_vec(&payload).map_err(|err| CalendarError::InvalidResponse(err.to_string()))?;
    let fingerprint = payload_fingerprint(&body);
    let payload_json = String::from_utf8(body.clone()).map_err(|err| {
        CalendarError::InvalidResponse(format!("events.insert payload utf-8: {err}"))
    })?;

    let op_id = operations
        .insert(
            NewCalendarEventOperation {
                user_id: cal.user_id.clone(),
                calendar_id: cal.id.clone(),
                local_event_id: String::new(),
                google_event_id: minted_id.to_string(),
                verb: OP_VERB_INSERT.to_string(),
                payload_fingerprint: fingerprint,
                payload_json,
                status: OP_STATUS_PENDING.to_string(),
                google_etag: String::new(),
            },
            now_rfc3339,
        )
        .await?;

    let (status, response) = http.post_json(url, &access.access_token, &body).await?;

    let created = match status {
        s if (200..300).contains(&s) => parse_google_event(&response, "events.insert")?,
        409 => {
            // Duplicate client id: the prior insert landed. GET by minted id
            // — never mint a second id, never POST again.
            let get_url = format!(
                "{GOOGLE_EVENTS_BASE_URL}/{}/events/{}",
                encode_path_segment(&cal.google_calendar_id),
                encode_path_segment(minted_id)
            );
            let (get_status, get_body) = http
                .get_bearer_raw(&get_url, &access.access_token)
                .await?;
            if !(200..300).contains(&get_status) {
                let msg = format!(
                    "google events.insert returned 409; GET returned {get_status}"
                );
                let _ = operations
                    .update_status(&op_id, OP_STATUS_FAILED, &msg, now_rfc3339)
                    .await;
                return Err(CalendarError::GoogleApi(msg));
            }
            parse_google_event(&get_body, "events.get after 409")?
        }
        other => {
            let msg = format!("google events.insert returned {other}");
            let _ = operations
                .update_status(&op_id, OP_STATUS_FAILED, &msg, now_rfc3339)
                .await;
            return Err(CalendarError::GoogleApi(msg));
        }
    };

    let google_id = if created.id.is_empty() {
        minted_id.to_string()
    } else {
        created.id.clone()
    };
    let etag = created.etag.clone().unwrap_or_default();

    operations
        .update_progress(
            &op_id,
            OP_STATUS_GOOGLE_COMMITTED,
            &google_id,
            "",
            &etag,
            "",
            false,
            now_rfc3339,
        )
        .await?;

    // Write-time leaf category, loaded once per create. The taxonomy load is
    // best-effort: a failure only leaves the row unclassified (a later
    // reclassify job fills the gap) and never fails the write.
    let taxonomy = load_classify_taxonomy(category_repo, &cal.user_id)
        .await
        .ok();
    let ctx = match &taxonomy {
        Some(taxonomy) => taxonomy.event_ctx(&cal.google_calendar_id),
        // A failed load must not blank a good stamp.
        None => EventClassifyCtx::preserve(),
    };
    let new_event = map_cached_event(&created, &cal.id, now_rfc3339, &ctx);
    let local_id = match events.upsert(new_event.clone(), now_rfc3339).await {
        Ok(id) => id,
        Err(err) => {
            // Leave status google_committed — repair (slice 4) will finish.
            return Err(CalendarError::Repo(err));
        }
    };

    operations
        .update_progress(
            &op_id,
            OP_STATUS_CACHE_APPLIED,
            &google_id,
            &local_id,
            &etag,
            "",
            false,
            now_rfc3339,
        )
        .await?;

    // Best-effort dirty bump — do not fail a successful create.
    let _ = calendars.bump_dirty_requested(&cal.id, now_rfc3339).await;

    notify_after_cache_applied(notify, &cal.user_id, &cal.id).await;

    Ok(CreateEventOutput {
        event: row_from_new_event(new_event, local_id, now_rfc3339),
        source: "google".to_string(),
        cache_error: None,
    })
}

/// Notify open clients after a journaled write's local row is durable.
///
/// Do **not** move this onto [`crate::repo::CalendarEventRepo`]. `upsert` /
/// `delete_by_google_event_id` / batch upserts are also the replica walk; one
/// notify per row would storm the socket. Repair and restamp use that repo
/// too. Replica sync, the queue consumer, and the 15-minute fallback cron keep
/// their own single notify on publish. Do not enqueue `CALENDAR_SYNC` here —
/// the dirty bump is unchanged; the browser only re-reads D1.
///
/// Called only on a **success** tail (status `cache_applied`, after the
/// best-effort dirty bump): a failed Google call or a failed cache apply must
/// not hint a refetch that would still show the old row.
pub(crate) async fn notify_after_cache_applied(
    notify: &dyn crate::realtime::RealtimeNotify,
    user_id: &str,
    calendar_id: &str,
) {
    notify.calendar_changed(user_id, Some(calendar_id)).await;
}

pub(crate) fn parse_google_event(bytes: &[u8], context: &str) -> Result<GoogleEvent, CalendarError> {
    serde_json::from_slice(bytes)
        .map_err(|err| CalendarError::InvalidResponse(format!("{context} body: {err}")))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_id_is_sanc_plus_32_base32hex_chars() {
        let id = mint_google_event_id();
        assert_eq!(id.len(), 36, "sanc + 32 hex: {id}");
        assert!(id.starts_with("sanc"), "{id}");
        assert!(
            id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='v')),
            "only base32hex [0-9a-v]: {id}"
        );
    }

    #[test]
    fn fingerprint_is_deterministic_full_sha256_hex() {
        let a = payload_fingerprint(b"{\"summary\":\"hi\"}");
        let b = payload_fingerprint(b"{\"summary\":\"hi\"}");
        let c = payload_fingerprint(b"{\"summary\":\"bye\"}");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 64);
        assert!(
            a.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "lowercase hex: {a}"
        );
        let digest = Sha256::digest(b"{\"summary\":\"hi\"}");
        assert_eq!(a, hex_encode(&digest));
    }
}

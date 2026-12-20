use std::collections::HashMap;

use super::support::*;
use crate::calendar::journal::deterministic_google_event_id;
use crate::calendar::{
    build_copy_payload, materialize_window, run_materialize_recurring_cron, should_materialize,
    MAX_MATERIALIZE_PER_TICK,
};
use crate::realtime::RecordingNotify;
use crate::time::rfc3339_to_unix_secs;

fn instance_json(id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "recurringEventId": "master-1",
        "status": "confirmed",
        "eventType": "default",
        "creator": {"self": true},
        "summary": "Standup",
        "start": {"dateTime": "2026-08-24T09:00:00Z"},
        "end": {"dateTime": "2026-08-24T09:30:00Z"}
    })
}

// ──────────────────────────────────────────
// materialize_window
// ──────────────────────────────────────────

#[test]
fn materialize_window_kolkata_uses_local_midnight() {
    // 19:00Z is 00:30 IST on 2026-08-24.
    let now = rfc3339_to_unix_secs("2026-08-23T19:00:00Z").unwrap();
    let (start, end) = materialize_window(now, "Asia/Kolkata");
    assert_eq!(start, "2026-08-23T18:30:00Z");
    assert_eq!(end, "2026-08-26T18:30:00Z");
}

#[test]
fn materialize_window_new_york_is_dst_safe_across_spring_forward() {
    // 2026-03-08 springs forward at 02:00 EST -> 03:00 EDT.
    let now = rfc3339_to_unix_secs("2026-03-08T12:00:00Z").unwrap();
    let (start, end) = materialize_window(now, "America/New_York");
    assert_eq!(start, "2026-03-08T05:00:00Z", "midnight is EST (-05:00)");
    assert_eq!(end, "2026-03-11T04:00:00Z", "midnight is EDT (-04:00)");
}

#[test]
fn materialize_window_new_york_is_dst_safe_across_fall_back() {
    // 2026-11-01 falls back at 02:00 EDT -> 01:00 EST.
    let now = rfc3339_to_unix_secs("2026-11-01T12:00:00Z").unwrap();
    let (start, end) = materialize_window(now, "America/New_York");
    assert_eq!(start, "2026-11-01T04:00:00Z", "midnight is EDT (-04:00)");
    assert_eq!(end, "2026-11-04T05:00:00Z", "midnight is EST (-05:00)");
}

#[test]
fn materialize_window_empty_or_invalid_tz_falls_back_to_utc() {
    let (start, end) = materialize_window(NOW_UNIX, "");
    assert_eq!(start, "2023-11-14T00:00:00Z");
    assert_eq!(end, "2023-11-17T00:00:00Z");
    assert_eq!(materialize_window(NOW_UNIX, "bogus"), (start, end));
}

// ──────────────────────────────────────────
// should_materialize
// ──────────────────────────────────────────

#[test]
fn should_materialize_accepts_default_and_from_gmail_confirmed_instances() {
    let owner = "me@example.com";
    assert!(should_materialize(&instance_json("inst-1"), owner));

    let mut from_gmail = instance_json("inst-2");
    from_gmail["eventType"] = serde_json::json!("fromGmail");
    assert!(should_materialize(&from_gmail, owner));

    let mut absent_type = instance_json("inst-3");
    absent_type.as_object_mut().unwrap().remove("eventType");
    assert!(should_materialize(&absent_type, owner));

    // All-day instances are included.
    let mut all_day = instance_json("inst-4");
    all_day["start"] = serde_json::json!({"date": "2026-08-24"});
    all_day["end"] = serde_json::json!({"date": "2026-08-25"});
    assert!(should_materialize(&all_day, owner));
}

#[test]
fn should_materialize_rejects_missing_recurring_id_or_not_confirmed() {
    let owner = "me@example.com";
    let mut no_recurring = instance_json("inst-1");
    no_recurring.as_object_mut().unwrap().remove("recurringEventId");
    assert!(!should_materialize(&no_recurring, owner));

    let mut blank_recurring = instance_json("inst-1");
    blank_recurring["recurringEventId"] = serde_json::json!("   ");
    assert!(!should_materialize(&blank_recurring, owner));

    let mut cancelled = instance_json("inst-1");
    cancelled["status"] = serde_json::json!("cancelled");
    assert!(!should_materialize(&cancelled, owner));

    let mut tentative = instance_json("inst-1");
    tentative["status"] = serde_json::json!("tentative");
    assert!(!should_materialize(&tentative, owner));
}

#[test]
fn should_materialize_rejects_non_default_event_types() {
    for event_type in ["focusTime", "outOfOffice", "workingLocation"] {
        let mut item = instance_json("inst-1");
        item["eventType"] = serde_json::json!(event_type);
        assert!(!should_materialize(&item, "me@example.com"), "{event_type} rejected");
    }
}

#[test]
fn should_materialize_creator_rules() {
    let owner = "me@example.com";

    let mut non_self = instance_json("inst-1");
    non_self["creator"] = serde_json::json!({"self": false});
    assert!(!should_materialize(&non_self, owner));

    let mut absent_creator = instance_json("inst-1");
    absent_creator.as_object_mut().unwrap().remove("creator");
    assert!(should_materialize(&absent_creator, owner));

    let mut self_creator = instance_json("inst-1");
    self_creator["creator"] = serde_json::json!({"self": true, "email": "a@example.com"});
    assert!(should_materialize(&self_creator, owner));

    // Secondary-calendar instance: `self` is false/absent, creator email is the owner.
    let mut secondary = instance_json("inst-1");
    secondary["creator"] = serde_json::json!({"email": "Me@Example.com"});
    assert!(should_materialize(&secondary, "me@example.com"));

    let mut other_email = instance_json("inst-1");
    other_email["creator"] = serde_json::json!({"email": "other@example.com"});
    assert!(!should_materialize(&other_email, owner));

    let mut empty_owner = instance_json("inst-1");
    empty_owner["creator"] = serde_json::json!({"email": "me@example.com"});
    assert!(!should_materialize(&empty_owner, ""));

    let mut self_with_mismatch = instance_json("inst-1");
    self_with_mismatch["creator"] =
        serde_json::json!({"self": true, "email": "other@example.com"});
    assert!(should_materialize(&self_with_mismatch, owner));
}

// ──────────────────────────────────────────
// build_copy_payload
// ──────────────────────────────────────────

#[test]
fn build_copy_payload_keeps_allowed_keys_and_drops_forbidden_keys() {
    let item = serde_json::json!({
        "id": "inst-1",
        "recurringEventId": "master-1",
        "originalStartTime": {"dateTime": "2026-08-24T09:00:00Z"},
        "iCalUID": "uid-1",
        "etag": "\"e1\"",
        "eventType": "default",
        "status": "confirmed",
        "organizer": {"self": true},
        "creator": {"self": true},
        "summary": "Standup",
        "description": "Daily",
        "location": "Room 4",
        "start": {"dateTime": "2026-08-24T09:00:00Z", "timeZone": "UTC"},
        "end": {"dateTime": "2026-08-24T09:30:00Z", "timeZone": "UTC"},
        "attendees": [{"email": "a@example.com"}],
        "reminders": {"useDefault": false, "overrides": [{"method": "popup", "minutes": 10}]},
        "colorId": "7",
        "visibility": "private",
        "transparency": "opaque"
    });
    let payload = build_copy_payload(&item);
    let obj = payload.as_object().unwrap();
    for key in [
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
    ] {
        assert_eq!(obj.get(key), item.get(key), "kept {key}");
    }
    for key in [
        "id",
        "recurringEventId",
        "originalStartTime",
        "iCalUID",
        "etag",
        "eventType",
        "status",
        "organizer",
        "creator",
    ] {
        assert!(!obj.contains_key(key), "dropped {key}");
    }
}

#[test]
fn build_copy_payload_handles_extended_properties_and_nulls() {
    let item = serde_json::json!({
        "id": "inst-1",
        "summary": "Standup",
        "location": null,
        "start": {"date": "2026-08-24"},
        "end": {"date": "2026-08-25"},
        "extendedProperties": {
            "private": {"p": "1"},
            "shared": {
                "sanctuary_event_id": "inst-1",
                "sanctuary_task_id": "task-7",
                "keep": "yes"
            }
        }
    });
    let payload = build_copy_payload(&item);
    assert!(payload.get("location").is_none(), "null dropped");
    assert_eq!(
        payload["extendedProperties"]["private"],
        serde_json::json!({"p": "1"})
    );
    let shared = payload["extendedProperties"]["shared"].as_object().unwrap();
    assert!(!shared.contains_key("sanctuary_event_id"));
    assert_eq!(shared["sanctuary_task_id"], "task-7");
    assert_eq!(shared["keep"], "yes");
    assert_eq!(shared["sanctuary_materialized_from"], "inst-1");

    let bare = serde_json::json!({"id": "inst-2", "summary": "Bare"});
    let bare_payload = build_copy_payload(&bare);
    assert_eq!(
        bare_payload["extendedProperties"]["shared"]["sanctuary_materialized_from"],
        "inst-2"
    );
}

// ──────────────────────────────────────────
// run_materialize_recurring_cron
// ──────────────────────────────────────────

#[test]
fn materialize_happy_path_copies_self_recurring_and_cancels_instance() {
    let list = serde_json::json!({
        "items": [
            {
                "id": "inst-1",
                "recurringEventId": "master-1",
                "status": "confirmed",
                "eventType": "default",
                "creator": {"self": true},
                "summary": "Daily standup",
                "description": "sync",
                "start": {"dateTime": "2026-08-24T09:00:00+05:30", "timeZone": "Asia/Kolkata"},
                "end": {"dateTime": "2026-08-24T09:30:00+05:30", "timeZone": "Asia/Kolkata"},
                "extendedProperties": {
                    "private": {"p": "1"},
                    "shared": {"sanctuary_event_id": "inst-1", "keep": "yes"}
                },
                "iCalUID": "uid-1",
                "etag": "\"e1\"",
                "organizer": {"self": true}
            },
            {
                "id": "plain-1",
                "status": "confirmed",
                "summary": "One-off",
                "start": {"dateTime": "2026-08-24T11:00:00Z"},
                "end": {"dateTime": "2026-08-24T12:00:00Z"}
            },
            {
                "id": "other-1",
                "recurringEventId": "master-2",
                "status": "confirmed",
                "creator": {"self": false},
                "summary": "Not mine",
                "start": {"dateTime": "2026-08-24T13:00:00Z"},
                "end": {"dateTime": "2026-08-24T14:00:00Z"}
            }
        ]
    })
    .to_string();
    let http = FakeHttp::new(vec![
        (
            "/calendars/primary%40example.com/events/inst-1",
            200,
            r#"{"id":"inst-1","etag":"e-inst","status":"confirmed"}"#,
        ),
        (
            "/calendars/primary%40example.com/events?singleEvents=true",
            200,
            &list,
        ),
        (
            "/calendars/primary%40example.com/events",
            200,
            CREATED_JSON,
        ),
    ]);
    let mut cal = calendar("cal-1", "primary@example.com", true);
    cal.time_zone = "Asia/Kolkata".to_string();
    let calendars = FakeCalendarRepo::with(vec![cal]);
    let events = FakeEventRepo::new();
    let ops = FakeOperationRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();
    let now = rfc3339_to_unix_secs("2026-08-23T19:00:00Z").unwrap();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http, &calendars, &events, &ops, &tokens, &oauth, now, &NO_TAXONOMY, &notify,
    ));

    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.users, 1);
    assert_eq!(report.calendars, 1);
    assert_eq!(report.attempted, 1);
    assert_eq!(report.materialized, 1);

    let expected_id = deterministic_google_event_id("primary@example.com:inst-1");
    let posts = http.posts.lock().unwrap();
    assert_eq!(posts.len(), 1, "one insert POST: {posts:?}");
    assert!(posts[0].0.ends_with("/events"), "{}", posts[0].0);
    let body: serde_json::Value = serde_json::from_str(&posts[0].1).unwrap();
    assert_eq!(body["id"], expected_id);
    assert_eq!(body["summary"], "Daily standup");
    assert!(body.get("recurringEventId").is_none());
    assert!(body.get("iCalUID").is_none());
    assert_eq!(
        body["extendedProperties"]["shared"]["sanctuary_materialized_from"],
        "inst-1"
    );
    assert_eq!(
        body["extendedProperties"]["shared"]["sanctuary_event_id"],
        expected_id
    );
    assert_eq!(body["extendedProperties"]["shared"]["keep"], "yes");
    assert_eq!(body["extendedProperties"]["private"]["p"], "1");

    let patches = http.patches.lock().unwrap();
    assert_eq!(patches.len(), 1, "one cancel PATCH: {patches:?}");
    assert!(
        patches[0].0.contains("/events/inst-1"),
        "cancel targets instance id: {}",
        patches[0].0
    );
    let patch_body: serde_json::Value = serde_json::from_str(&patches[0].1).unwrap();
    assert_eq!(patch_body["status"], "cancelled");
    assert!(
        events.deleted.lock().unwrap().is_empty(),
        "instance has no local row; no empty-id local delete"
    );

    let gets = http.gets.lock().unwrap();
    let list_url = gets
        .iter()
        .find(|url| url.contains("singleEvents=true"))
        .expect("window list GET");
    let parsed = url::Url::parse(list_url).unwrap();
    let query: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    assert_eq!(
        query.get("timeMin").map(String::as_str),
        Some("2026-08-23T18:30:00Z")
    );
    assert_eq!(
        query.get("timeMax").map(String::as_str),
        Some("2026-08-26T18:30:00Z")
    );
}

#[test]
fn materialize_secondary_calendar_matches_creator_email_against_primary_owner() {
    let list = serde_json::json!({
        "items": [{
            "id": "inst-sec",
            "recurringEventId": "master-sec",
            "status": "confirmed",
            "eventType": "default",
            "creator": {"email": "me@example.com"},
            "summary": "Gym",
            "start": {"dateTime": "2026-08-24T07:00:00Z"},
            "end": {"dateTime": "2026-08-24T08:00:00Z"}
        }]
    })
    .to_string();
    let empty = r#"{"items":[]}"#;
    let http = FakeHttp::new(vec![
        (
            "/calendars/me%40example.com/events?singleEvents=true",
            200,
            empty,
        ),
        (
            "/calendars/cat%40group.calendar.google.com/events?singleEvents=true",
            200,
            &list,
        ),
        (
            "/calendars/cat%40group.calendar.google.com/events/inst-sec",
            200,
            r#"{"id":"inst-sec","etag":"e-inst","status":"confirmed"}"#,
        ),
        (
            "/calendars/cat%40group.calendar.google.com/events",
            200,
            CREATED_JSON,
        ),
    ]);
    let primary = calendar("cal-primary", "me@example.com", true);
    let mut secondary = calendar("cal-secondary", "cat@group.calendar.google.com", true);
    secondary.is_primary = false;
    secondary.access_role = "writer".to_string();
    let calendars = FakeCalendarRepo::with(vec![primary, secondary]);
    let events = FakeEventRepo::new();
    let ops = FakeOperationRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http, &calendars, &events, &ops, &tokens, &oauth, NOW_UNIX, &NO_TAXONOMY, &notify,
    ));

    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.calendars, 2);
    assert_eq!(report.attempted, 1);
    assert_eq!(report.materialized, 1);

    let expected_id = deterministic_google_event_id("cat@group.calendar.google.com:inst-sec");
    let posts = http.posts.lock().unwrap();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(
        posts[0].0.contains("cat%40group.calendar.google.com/events"),
        "insert on secondary calendar: {}",
        posts[0].0
    );
    let body: serde_json::Value = serde_json::from_str(&posts[0].1).unwrap();
    assert_eq!(body["id"], expected_id);

    let patches = http.patches.lock().unwrap();
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert!(
        patches[0]
            .0
            .contains("cat%40group.calendar.google.com/events/inst-sec"),
        "cancel on secondary calendar: {}",
        patches[0].0
    );
}

#[test]
fn materialize_follows_next_page_token() {
    let page1 = serde_json::json!({
        "items": [instance_json("inst-a")],
        "nextPageToken": "page-2"
    })
    .to_string();
    let page2 = serde_json::json!({
        "items": [instance_json("inst-b")]
    })
    .to_string();
    let http = FakeHttp::new(vec![
        (
            "/calendars/primary%40example.com/events/inst-",
            200,
            r#"{"id":"placeholder","etag":"e-inst","status":"confirmed"}"#,
        ),
        (
            "/calendars/primary%40example.com/events?singleEvents=true",
            200,
            &page1,
        ),
        (
            "/calendars/primary%40example.com/events",
            200,
            CREATED_JSON,
        ),
    ])
    .with_one_shots(vec![("pageToken=page-2", 200, &page2)]);
    let calendars = FakeCalendarRepo::with(vec![calendar("cal-1", "primary@example.com", true)]);
    let events = FakeEventRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http,
        &calendars,
        &events,
        &FakeOperationRepo::new(),
        &tokens,
        &oauth,
        NOW_UNIX,
        &NO_TAXONOMY,
        &notify,
    ));

    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.materialized, 2);
    let gets = http.gets.lock().unwrap();
    let list_gets: Vec<_> = gets
        .iter()
        .filter(|url| url.contains("singleEvents=true"))
        .collect();
    assert_eq!(list_gets.len(), 2, "{list_gets:?}");
    assert!(list_gets[1].contains("pageToken=page-2"), "{}", list_gets[1]);
    assert_eq!(http.posts.lock().unwrap().len(), 2);
    assert_eq!(http.patches.lock().unwrap().len(), 2);
}

#[test]
fn materialize_insert_failure_does_not_cancel_and_records_error() {
    let list = serde_json::json!({"items": [instance_json("inst-fail")]}).to_string();
    let http = FakeHttp::new(vec![
        (
            "/calendars/primary%40example.com/events?singleEvents=true",
            200,
            &list,
        ),
        (
            "/calendars/primary%40example.com/events",
            500,
            r#"{"error":"boom"}"#,
        ),
    ]);
    let calendars = FakeCalendarRepo::with(vec![calendar("cal-1", "primary@example.com", true)]);
    let events = FakeEventRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http,
        &calendars,
        &events,
        &FakeOperationRepo::new(),
        &tokens,
        &oauth,
        NOW_UNIX,
        &NO_TAXONOMY,
        &notify,
    ));

    assert_eq!(report.materialized, 0);
    assert!(
        report
            .errors
            .iter()
            .any(|err| err.contains("materialize insert failed")),
        "{:?}",
        report.errors
    );
    assert!(http.patches.lock().unwrap().is_empty(), "no cancel on insert error");
    let gets = http.gets.lock().unwrap();
    assert!(
        gets.iter().all(|url| !url.contains("/events/inst-fail")),
        "no instance GET after failed insert: {gets:?}"
    );
}

#[test]
fn materialize_list_failure_on_one_calendar_does_not_stop_another() {
    let good_list = serde_json::json!({"items": [instance_json("inst-good")]}).to_string();
    let http = FakeHttp::new(vec![
        (
            "/calendars/bad%40example.com/events",
            500,
            r#"{"error":"boom"}"#,
        ),
        (
            "/calendars/good%40example.com/events/inst-",
            200,
            r#"{"id":"placeholder","etag":"e-inst","status":"confirmed"}"#,
        ),
        (
            "/calendars/good%40example.com/events?singleEvents=true",
            200,
            &good_list,
        ),
        (
            "/calendars/good%40example.com/events",
            200,
            CREATED_JSON,
        ),
    ]);
    let bad = calendar("cal-bad", "bad@example.com", true);
    let good = calendar("cal-good", "good@example.com", true);
    let calendars = FakeCalendarRepo::with(vec![bad, good]);
    let events = FakeEventRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http,
        &calendars,
        &events,
        &FakeOperationRepo::new(),
        &tokens,
        &oauth,
        NOW_UNIX,
        &NO_TAXONOMY,
        &notify,
    ));

    assert_eq!(report.calendars, 2);
    assert_eq!(report.materialized, 1);
    assert!(
        report.errors.iter().any(|err| err.contains("cal-bad")),
        "{:?}",
        report.errors
    );
    assert_eq!(http.posts.lock().unwrap().len(), 1);
    assert!(
        http.posts.lock().unwrap()[0]
            .0
            .contains("good%40example.com"),
        "good calendar still materialized"
    );
}

#[test]
fn materialize_skips_reader_role_calendar_silently() {
    let http = FakeHttp::new(vec![]);
    let mut reader = calendar("cal-read", "read@example.com", true);
    reader.access_role = "reader".to_string();
    let calendars = FakeCalendarRepo::with(vec![reader]);
    let events = FakeEventRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http,
        &calendars,
        &events,
        &FakeOperationRepo::new(),
        &tokens,
        &oauth,
        NOW_UNIX,
        &NO_TAXONOMY,
        &notify,
    ));

    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.users, 0);
    assert_eq!(report.calendars, 0);
    assert_eq!(report.materialized, 0);
    assert!(http.gets.lock().unwrap().is_empty());
    assert!(http.posts.lock().unwrap().is_empty());
}

#[test]
fn materialize_respects_per_tick_cap() {
    let items: Vec<serde_json::Value> = (0..MAX_MATERIALIZE_PER_TICK + 1)
        .map(|i| instance_json(&format!("inst-{i}")))
        .collect();
    let list = serde_json::json!({"items": items}).to_string();
    let http = FakeHttp::new(vec![
        (
            "/calendars/primary%40example.com/events/inst-",
            200,
            r#"{"id":"placeholder","etag":"e-inst","status":"confirmed"}"#,
        ),
        (
            "/calendars/primary%40example.com/events?singleEvents=true",
            200,
            &list,
        ),
        (
            "/calendars/primary%40example.com/events",
            200,
            CREATED_JSON,
        ),
    ]);
    let calendars = FakeCalendarRepo::with(vec![calendar("cal-1", "primary@example.com", true)]);
    let events = FakeEventRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http,
        &calendars,
        &events,
        &FakeOperationRepo::new(),
        &tokens,
        &oauth,
        NOW_UNIX,
        &NO_TAXONOMY,
        &notify,
    ));

    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.attempted, MAX_MATERIALIZE_PER_TICK);
    assert_eq!(report.materialized, MAX_MATERIALIZE_PER_TICK);
    assert_eq!(
        http.posts.lock().unwrap().len(),
        MAX_MATERIALIZE_PER_TICK
    );
    assert_eq!(
        http.patches.lock().unwrap().len(),
        MAX_MATERIALIZE_PER_TICK
    );
    let gets = http.gets.lock().unwrap();
    assert!(
        !gets
            .iter()
            .any(|url| url.contains("/events/inst-25")),
        "26th instance left for next tick"
    );
}

#[test]
fn materialize_cap_counts_failed_insert_attempts() {
    let items: Vec<serde_json::Value> = (0..30)
        .map(|i| instance_json(&format!("inst-fail-{i}")))
        .collect();
    let list = serde_json::json!({"items": items}).to_string();
    let http = FakeHttp::new(vec![
        (
            "/calendars/primary%40example.com/events?singleEvents=true",
            200,
            &list,
        ),
        (
            "/calendars/primary%40example.com/events",
            500,
            r#"{"error":"boom"}"#,
        ),
    ]);
    let calendars = FakeCalendarRepo::with(vec![calendar("cal-1", "primary@example.com", true)]);
    let events = FakeEventRepo::new();
    let tokens = FakeTokenRepo::with(vec![fresh_token("u-1", "at-1")]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http,
        &calendars,
        &events,
        &FakeOperationRepo::new(),
        &tokens,
        &oauth,
        NOW_UNIX,
        &NO_TAXONOMY,
        &notify,
    ));

    assert_eq!(report.attempted, MAX_MATERIALIZE_PER_TICK);
    assert_eq!(report.materialized, 0);
    assert_eq!(http.posts.lock().unwrap().len(), MAX_MATERIALIZE_PER_TICK);
    assert!(http.patches.lock().unwrap().is_empty());
    assert_eq!(report.errors.len(), MAX_MATERIALIZE_PER_TICK);
}

#[test]
fn materialize_token_refresh_failure_skips_user_with_error() {
    let http = FakeHttp::new(vec![]);
    let calendars = FakeCalendarRepo::with(vec![calendar("cal-1", "primary@example.com", true)]);
    let events = FakeEventRepo::new();
    let tokens = FakeTokenRepo::with(vec![]);
    let oauth = oauth_config();
    let notify = RecordingNotify::new();

    let report = pollster::block_on(run_materialize_recurring_cron(
        &http,
        &calendars,
        &events,
        &FakeOperationRepo::new(),
        &tokens,
        &oauth,
        NOW_UNIX,
        &NO_TAXONOMY,
        &notify,
    ));

    assert_eq!(report.users, 1);
    assert_eq!(report.calendars, 0);
    assert_eq!(report.materialized, 0);
    assert!(
        report
            .errors
            .iter()
            .any(|err| err.contains("token refresh failed") && err.contains("u-1")),
        "{:?}",
        report.errors
    );
    assert!(http.gets.lock().unwrap().is_empty());
    assert!(http.posts.lock().unwrap().is_empty());
}

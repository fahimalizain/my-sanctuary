//! Fair overlap sharing, and the per-event distributed duration.
//!
//! Both the per-day digest ([`super::digest_days`]) and the per-event
//! `distributed_duration_seconds` write-back share overlapping time the same
//! way: every second of the union of the intervals is split evenly among the
//! intervals covering it, and any leftover second (the division remainder) goes
//! one each to the covering intervals with the smallest identity. There is
//! exactly one implementation — `share_intervals` — and `share_seconds` in
//! the digest is a thin adapter over it.
//!
//! [`distribute_event_durations`] is the event-level view: it shares **full**
//! event spans (no clipping at `now`, no midnight split, no synthetic sleep)
//! among the events that the digest would include, and credits every other
//! event with `0`.

use std::collections::BTreeMap;

use crate::time::rfc3339_to_unix_secs;

use super::{include_event, DigestEvent};

/// Seconds per interval after overlap sharing, in the input's order.
///
/// Each tuple is `(id, ord, start_unix, end_unix)`: the identity's id and a
/// stable creation order (two intervals of one event never share a slice, but
/// the order keeps the sort total). The port of `events.py`'s
/// `handle_overlapping_event_durations`, in integer seconds on absolute
/// instants:
///
/// * boundaries are every interval start and end;
/// * for each adjacent slice with `secs > 0`, the *active* intervals are those
///   covering it (`start <= slice_start && end >= slice_end`, the Python
///   predicate);
/// * `base = secs / n` goes to every active interval, and the `secs % n`
///   leftover seconds go one each to the active intervals with the smallest
///   identity (id, then ord).
///
/// The parts always sum to the union of the intervals, so nothing is created or
/// lost. A zero-length or inverted interval is never active on a positive
/// slice, so it contributes `0` and distorts nobody else's share.
pub(super) fn share_intervals(intervals: &[(String, usize, i64, i64)]) -> Vec<i64> {
    let mut out = vec![0_i64; intervals.len()];
    if intervals.is_empty() {
        return out;
    }
    let mut boundaries: Vec<i64> = Vec::with_capacity(intervals.len() * 2);
    for (_, _, start, end) in intervals {
        boundaries.push(*start);
        boundaries.push(*end);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut order: Vec<usize> = Vec::new();
    for window in boundaries.windows(2) {
        let (slice_start, slice_end) = (window[0], window[1]);
        let slice_secs = slice_end - slice_start;
        if slice_secs <= 0 {
            continue;
        }
        order.clear();
        for (index, interval) in intervals.iter().enumerate() {
            if interval.2 <= slice_start && interval.3 >= slice_end {
                order.push(index);
            }
        }
        if order.is_empty() {
            continue;
        }
        let active = order.len() as i64;
        let base = slice_secs / active;
        let remainder = slice_secs % active;
        order.sort_by(|&left, &right| {
            intervals[left]
                .0
                .cmp(&intervals[right].0)
                .then(intervals[left].1.cmp(&intervals[right].1))
        });
        for (rank, &index) in order.iter().enumerate() {
            out[index] += base + i64::from((rank as i64) < remainder);
        }
    }
    out
}

/// Every living event's full duration after fair sharing of overlapping time.
///
/// The result is keyed by event id and has an entry for **every** living
/// (`deleted == false`) input event; deleted rows are absent.
///
/// Events that [`include_event`] accepts are **participants**: they share their
/// overlapping time with each other, across calendars and users in the slice —
/// the caller passes exactly one user's events. A participant's value is the
/// sum of its fair shares over every overlap slice, so with no overlap it is
/// just its raw duration.
///
/// Every other living event keeps the digest's per-event credit: `0`. All-day,
/// cancelled, non-self-organized, recurring-master, and other `event_type` rows
/// contribute no time, and they do not reduce a participant's share. A living
/// event whose RFC 3339 instants do not both parse also gets `0`.
///
/// Spans are used whole: no clipping at `now`, no splitting at local midnights,
/// and no synthetic sleep intervals. A zero or inverted span yields `0`.
/// Output is deterministic (a [`BTreeMap`], and the remainder tie-break is the
/// event id).
pub fn distribute_event_durations(events: &[DigestEvent]) -> BTreeMap<String, i64> {
    // (id, parsed span, participates)
    let mut spans: Vec<(String, Option<(i64, i64)>, bool)> = Vec::with_capacity(events.len());
    for event in events {
        if event.deleted {
            continue;
        }
        let span = rfc3339_to_unix_secs(&event.start_rfc3339)
            .zip(rfc3339_to_unix_secs(&event.end_rfc3339));
        spans.push((event.id.clone(), span, include_event(event)));
    }

    // `ord` is the span's slot in `spans`, which keeps the tie-break total and
    // deterministic even if two events ever carried the same id.
    let mut participants: Vec<(String, usize, i64, i64)> = Vec::new();
    for (slot, (id, span, participates)) in spans.iter().enumerate() {
        if !*participates {
            continue;
        }
        let Some((start, end)) = span else {
            continue;
        };
        participants.push((id.clone(), slot, *start, *end));
    }
    let mut shared: Vec<i64> = vec![0; spans.len()];
    for (participant, seconds) in participants.iter().zip(share_intervals(&participants)) {
        shared[participant.1] = seconds;
    }

    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    for (slot, (id, _, _)) in spans.iter().enumerate() {
        out.insert(id.clone(), shared[slot]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::tests::support;
    use super::super::DigestEvent;
    use super::*;

    /// A self-organized, timed, non-recurring, confirmed UTC event.
    fn event(id: &str, start: &str, end: &str) -> DigestEvent {
        support::event(id, id, start, end, "UTC", None)
    }

    #[test]
    fn share_intervals_keeps_the_input_order() {
        // Two identical 101s intervals: base 50 each, one leftover second to
        // the smallest id (`a`), which is the *second* input.
        let intervals = vec![("b".to_string(), 0, 0, 101), ("a".to_string(), 0, 0, 101)];
        assert_eq!(share_intervals(&intervals), vec![50, 51]);
    }

    #[test]
    fn no_overlap_keeps_the_raw_durations() {
        let events = vec![
            event("a", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
            event("b", "2026-01-01T12:00:00Z", "2026-01-01T12:30:00Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("a"), Some(&3600));
        assert_eq!(out.get("b"), Some(&1800));
    }

    #[test]
    fn two_fully_overlapping_hours_split_evenly() {
        let events = vec![
            event("a", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
            event("b", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("a"), Some(&1800));
        assert_eq!(out.get("b"), Some(&1800));
    }

    #[test]
    fn partial_overlap_shares_only_the_common_hour() {
        // A 10:00–12:00, B 11:00–13:00: one hour alone each, one hour shared.
        let events = vec![
            event("a", "2026-01-01T10:00:00Z", "2026-01-01T12:00:00Z"),
            event("b", "2026-01-01T11:00:00Z", "2026-01-01T13:00:00Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("a"), Some(&5400));
        assert_eq!(out.get("b"), Some(&5400));
    }

    #[test]
    fn three_fully_overlapping_events_split_into_thirds() {
        let events = vec![
            event("a", "2026-01-01T10:00:00Z", "2026-01-01T10:30:00Z"),
            event("b", "2026-01-01T10:00:00Z", "2026-01-01T10:30:00Z"),
            event("c", "2026-01-01T10:00:00Z", "2026-01-01T10:30:00Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("a"), Some(&600));
        assert_eq!(out.get("b"), Some(&600));
        assert_eq!(out.get("c"), Some(&600));
    }

    #[test]
    fn the_remainder_goes_to_the_smallest_ids() {
        // A 100-second three-way overlap: 33 each, one second to `a`.
        let events = vec![
            event("c", "2026-01-01T10:00:00Z", "2026-01-01T10:01:40Z"),
            event("a", "2026-01-01T10:00:00Z", "2026-01-01T10:01:40Z"),
            event("b", "2026-01-01T10:00:00Z", "2026-01-01T10:01:40Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("a"), Some(&34));
        assert_eq!(out.get("b"), Some(&33));
        assert_eq!(out.get("c"), Some(&33));
    }

    #[test]
    fn touching_endpoints_do_not_share() {
        let events = vec![
            event("a", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
            event("b", "2026-01-01T11:00:00Z", "2026-01-01T12:00:00Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("a"), Some(&3600));
        assert_eq!(out.get("b"), Some(&3600));
    }

    #[test]
    fn a_long_event_shares_with_a_short_inner_event_across_date_boundaries() {
        // A spans 19 days; B is one hour six days in. B's hour is split, so A
        // gets its full span minus the half hour B takes, and B gets 1800s.
        let events = vec![
            event("a", "2026-01-01T00:00:00Z", "2026-01-20T00:00:00Z"),
            event("b", "2026-01-05T10:00:00Z", "2026-01-05T11:00:00Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("a"), Some(&(19 * 86_400 - 1_800)));
        assert_eq!(out.get("b"), Some(&1_800));
    }

    #[test]
    fn excluded_events_get_zero_and_share_nothing() {
        let mut all_day = event("all-day", "2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z");
        all_day.is_all_day = true;
        let mut guest = event("guest", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        guest.is_self_organized = false;
        let mut cancelled = event("cancelled", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        cancelled.status = "cancelled".to_string();
        let mut master = event("master", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        master.recurrence = "RRULE:FREQ=DAILY".to_string();
        let mut focus = event("focus", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        focus.event_type = "focusTime".to_string();
        let events = vec![
            event("participant", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
            all_day,
            guest,
            cancelled,
            master,
            focus,
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(
            out.get("participant"),
            Some(&3600),
            "an excluded overlap must not reduce a participant's share"
        );
        // Every living event still gets an entry, but non-participants are
        // credited with no digest time.
        assert_eq!(out.get("all-day"), Some(&0));
        assert_eq!(out.get("guest"), Some(&0));
        assert_eq!(out.get("cancelled"), Some(&0));
        assert_eq!(out.get("master"), Some(&0));
        assert_eq!(out.get("focus"), Some(&0));
        assert_eq!(out.len(), 6);
    }

    #[test]
    fn participants_share_across_different_calendars() {
        // Same user, two calendars: the spans still share.
        let mut work = event("work", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        work.category_id = Some("work".to_string());
        let mut personal = event("personal", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        personal.category_id = Some("personal".to_string());
        let events = vec![work, personal];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("work"), Some(&1800));
        assert_eq!(out.get("personal"), Some(&1800));
    }

    #[test]
    fn deleted_events_are_absent() {
        let mut deleted = event("gone", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        deleted.deleted = true;
        let events = vec![
            event("kept", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
            deleted,
        ];
        let out = distribute_event_durations(&events);
        assert!(!out.contains_key("gone"));
        assert_eq!(out.get("kept"), Some(&3600), "the deleted row shared nothing");
    }

    #[test]
    fn invalid_timestamps_get_zero() {
        let mut bad = event("bad", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z");
        bad.start_rfc3339 = "not a date".to_string();
        let out = distribute_event_durations(&[bad]);
        assert_eq!(out.get("bad"), Some(&0), "the living row still gets an entry");
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn zero_and_inverted_spans_produce_zero() {
        let events = vec![
            event("empty", "2026-01-01T10:00:00Z", "2026-01-01T10:00:00Z"),
            event("inverted", "2026-01-01T11:00:00Z", "2026-01-01T10:00:00Z"),
            event("real", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
        ];
        let out = distribute_event_durations(&events);
        assert_eq!(out.get("empty"), Some(&0));
        assert_eq!(out.get("inverted"), Some(&0));
        assert_eq!(
            out.get("real"),
            Some(&3600),
            "the degenerate participants leave the real one untouched"
        );
    }
}

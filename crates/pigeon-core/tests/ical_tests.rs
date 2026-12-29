use chrono::{Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::America::Los_Angeles;
use chrono_tz::America::New_York;
use chrono_tz::Asia::Seoul;
use chrono_tz::Tz;
use pigeon_core::ical::{
    AlarmTrigger, LayoutInputEvent, expand_calendar_series, expand_events_in_window,
    extract_conference_url, layout_overlapping_events, map_windows_tzid_to_iana, parse_icalendar,
    read_event_alarms, resolve_timezone, serialize_icalendar, should_apply_itip_update,
};
use pigeon_core::model::{
    AccountId, CalendarEvent, CalendarId, EventId, EventStatus, ItipMethod, RsvpStatus,
};
use proptest::prelude::*;

fn make_base_event(
    calendar_id: CalendarId,
    account_id: AccountId,
    uid: &str,
    start_utc: chrono::DateTime<Utc>,
    end_utc: chrono::DateTime<Utc>,
    tz: &str,
) -> CalendarEvent {
    CalendarEvent {
        id: EventId::new_v7(),
        calendar_id,
        account_id,
        remote_id_or_href: format!("remote-{uid}"),
        remote_etag: Some("\"etag-1\"".to_string()),
        ical_uid: uid.to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "Test Event".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc,
        end_utc,
        timezone_iana: tz.to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: None,
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        organizer_dtstamp_utc: None,
        self_rsvp: Some(RsvpStatus::Accepted),
        raw_ics_relpath: None,
    }
}

#[test]
fn parses_lossless_itip_request_with_attendees_conference_and_preserves_unknown_x_props() {
    let raw_ics = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "PRODID:-//Acme Corp//Calendar//EN\r\n",
        "METHOD:REQUEST\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:invite-987@acme.io\r\n",
        "SEQUENCE:2\r\n",
        "DTSTAMP:20260301T080000Z\r\n",
        "DTSTART;TZID=Korea Standard Time:20260310T100000\r\n",
        "DURATION:PT45M\r\n",
        "SUMMARY:Q2 Architecture Kickoff\r\n",
        "DESCRIPTION:Agenda attached. Join at https://meet.google.com/abc-defg-hij.\r\n",
        "LOCATION:Seoul HQ Room 4B\r\n",
        "ORGANIZER;CN=\"Alice Chen\":MAILTO:ALICE@acme.io\r\n",
        "ATTENDEE;CN=\"Mingeon\";PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:me@example.com\r\n",
        "ATTENDEE;CN=\"Bob\";PARTSTAT=TENTATIVE;RSVP=FALSE:MAILTO:bob@acme.io\r\n",
        "RRULE:FREQ=WEEKLY;COUNT=4\r\n",
        "RDATE;TZID=Korea Standard Time:20260312T100000\r\n",
        "EXDATE;TZID=Korea Standard Time:20260317T100000\r\n",
        "X-CUSTOM-VENDOR-TAG:preserve-me-123\r\n",
        "BEGIN:VALARM\r\n",
        "ACTION:DISPLAY\r\n",
        "TRIGGER:-PT10M\r\n",
        "DESCRIPTION:Reminder\r\n",
        "END:VALARM\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    );

    let doc = parse_icalendar(raw_ics).expect("valid iCalendar should parse");
    assert_eq!(doc.method, Some(ItipMethod::Request));
    assert_eq!(doc.events.len(), 1);

    let ev = &doc.events[0];
    assert_eq!(ev.uid, "invite-987@acme.io");
    assert_eq!(ev.sequence, 2);
    assert_eq!(
        ev.dtstamp_utc,
        Some(Utc.with_ymd_and_hms(2026, 3, 1, 8, 0, 0).unwrap())
    );
    assert_eq!(ev.summary, "Q2 Architecture Kickoff");
    assert_eq!(ev.location.as_deref(), Some("Seoul HQ Room 4B"));
    assert_eq!(
        ev.conference_url.as_deref(),
        Some("https://meet.google.com/abc-defg-hij")
    );
    assert_eq!(ev.timezone_iana, "Asia/Seoul");
    assert!(!ev.is_all_day);
    assert_eq!(
        ev.start_utc,
        Utc.with_ymd_and_hms(2026, 3, 10, 1, 0, 0).unwrap()
    );
    assert_eq!(
        ev.end_utc,
        Utc.with_ymd_and_hms(2026, 3, 10, 1, 45, 0).unwrap()
    );
    assert_eq!(ev.rrule.as_deref(), Some("FREQ=WEEKLY;COUNT=4"));
    assert_eq!(
        ev.rdates_utc,
        vec![Utc.with_ymd_and_hms(2026, 3, 12, 1, 0, 0).unwrap()]
    );
    assert_eq!(
        ev.exdates_utc,
        vec![Utc.with_ymd_and_hms(2026, 3, 17, 1, 0, 0).unwrap()]
    );

    let org = ev.organizer.as_ref().expect("organizer parsed");
    assert_eq!(org.email, "alice@acme.io");
    assert_eq!(org.name.as_deref(), Some("Alice Chen"));

    assert_eq!(ev.attendees.len(), 2);
    assert_eq!(ev.attendees[0].email, "me@example.com");
    assert_eq!(ev.attendees[0].display_name.as_deref(), Some("Mingeon"));
    assert_eq!(ev.attendees[0].partstat, RsvpStatus::NeedsAction);
    assert!(ev.attendees[0].rsvp_requested);
    assert_eq!(ev.attendees[1].email, "bob@acme.io");
    assert_eq!(ev.attendees[1].partstat, RsvpStatus::Tentative);
    assert!(!ev.attendees[1].rsvp_requested);

    let serialized = serialize_icalendar(&doc.raw_ical);
    assert!(serialized.contains("X-CUSTOM-VENDOR-TAG:preserve-me-123"));
    assert!(serialized.contains("BEGIN:VALARM"));
    assert!(serialized.contains("TRIGGER:-PT10M"));
}

#[test]
fn maps_windows_cldr_tzids_and_iana_names_accurately() {
    assert_eq!(
        map_windows_tzid_to_iana("Korea Standard Time"),
        Some("Asia/Seoul")
    );
    assert_eq!(
        map_windows_tzid_to_iana("Pacific Standard Time"),
        Some("America/Los_Angeles")
    );
    assert_eq!(
        map_windows_tzid_to_iana("Eastern Standard Time"),
        Some("America/New_York")
    );
    assert_eq!(
        map_windows_tzid_to_iana("W. Europe Standard Time"),
        Some("Europe/Berlin")
    );
    assert_eq!(
        map_windows_tzid_to_iana("Tokyo Standard Time"),
        Some("Asia/Tokyo")
    );
    assert_eq!(map_windows_tzid_to_iana("UTC"), Some("UTC"));

    assert_eq!(resolve_timezone("Korea Standard Time"), Some(Seoul));
    assert_eq!(
        resolve_timezone("\"Eastern Standard Time\""),
        Some(New_York)
    );
    assert_eq!(
        resolve_timezone("/mozilla.org/20050126_1/America/Los_Angeles"),
        Some(Los_Angeles)
    );
    assert_eq!(resolve_timezone("Asia/Seoul"), Some(Seoul));
}

#[test]
fn extracts_zoom_meet_and_teams_urls_from_conference_location_or_description() {
    assert_eq!(
        extract_conference_url(&[
            Some("https://us06web.zoom.us/j/81234567890?pwd=xyz"),
            Some("Conf Room 1"),
            None,
        ]),
        Some("https://us06web.zoom.us/j/81234567890?pwd=xyz".to_string())
    );
    assert_eq!(
        extract_conference_url(&[
            None,
            Some("Join Teams: <https://teams.microsoft.com/l/meetup-join/19%3ameeting_abc/0>"),
            None,
        ]),
        Some("https://teams.microsoft.com/l/meetup-join/19%3ameeting_abc/0".to_string())
    );
    assert_eq!(
        extract_conference_url(&[
            None,
            Some("Room 3A"),
            Some("Video call: (https://meet.google.com/xyz-uvwx-rst)."),
        ]),
        Some("https://meet.google.com/xyz-uvwx-rst".to_string())
    );
    assert_eq!(
        extract_conference_url(&[None, Some("Coffee Shop"), Some("No link here")]),
        None
    );
}

#[test]
fn rfc5546_sequence_and_dtstamp_ordering_accepts_same_sequence_newer_dtstamp() {
    let t1 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 5, 0).unwrap();

    assert!(should_apply_itip_update(1, Some(t2), 2, Some(t1)));
    assert!(!should_apply_itip_update(2, Some(t1), 1, Some(t2)));
    assert!(should_apply_itip_update(1, Some(t1), 1, Some(t2)));
    assert!(!should_apply_itip_update(1, Some(t2), 1, Some(t1)));
    assert!(should_apply_itip_update(1, Some(t1), 1, Some(t1)));
}

#[test]
fn expands_dst_crossing_rrule_with_rdate_and_exdate_preserving_local_wall_clock() {
    let cal_id = CalendarId::new_v7();
    let acc_id = AccountId::new_v7();

    // US Spring Forward in 2026 is Sunday March 8 at 02:00 EST -> 03:00 EDT.
    // Daily standup at 09:00 America/New_York starting Friday March 6:
    //   Mar 6 09:00 EST = 14:00 UTC
    //   Mar 7 09:00 EST = 14:00 UTC (excluded via EXDATE)
    //   Mar 8 09:00 EDT = 13:00 UTC
    //   Mar 9 09:00 EDT = 13:00 UTC
    //   Plus RDATE on Mar 8 15:00 EDT = 19:00 UTC.
    let start_ny = New_York.with_ymd_and_hms(2026, 3, 6, 9, 0, 0).unwrap();
    let end_ny = start_ny + Duration::minutes(30);
    let exdate_mar7 = New_York
        .with_ymd_and_hms(2026, 3, 7, 9, 0, 0)
        .unwrap()
        .with_timezone(&Utc);
    let rdate_mar8_pm = New_York
        .with_ymd_and_hms(2026, 3, 8, 15, 0, 0)
        .unwrap()
        .with_timezone(&Utc);

    let mut master = make_base_event(
        cal_id,
        acc_id,
        "dst-standup@acme.io",
        start_ny.with_timezone(&Utc),
        end_ny.with_timezone(&Utc),
        "America/New_York",
    );
    master.rrule = Some("FREQ=DAILY;COUNT=4".to_string());
    master.exdates_utc = vec![exdate_mar7];
    master.rdates_utc = vec![rdate_mar8_pm];

    let window_start = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
    let window_end = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();

    let occurrences =
        expand_calendar_series(&master, &[], window_start, window_end, New_York).expect("expand");

    assert_eq!(occurrences.len(), 4);
    assert_eq!(
        occurrences[0].occurrence_start,
        Utc.with_ymd_and_hms(2026, 3, 6, 14, 0, 0).unwrap()
    );
    assert_eq!(
        occurrences[1].occurrence_start,
        Utc.with_ymd_and_hms(2026, 3, 8, 13, 0, 0).unwrap()
    );
    assert_eq!(
        occurrences[2].occurrence_start,
        Utc.with_ymd_and_hms(2026, 3, 8, 19, 0, 0).unwrap()
    );
    assert_eq!(
        occurrences[3].occurrence_start,
        Utc.with_ymd_and_hms(2026, 3, 9, 13, 0, 0).unwrap()
    );

    // Every RRULE instance stays at 09:00 local America/New_York across DST.
    for idx in [0usize, 1, 3] {
        let local = occurrences[idx].occurrence_start.with_timezone(&New_York);
        assert_eq!(local.hour(), 9);
        assert_eq!(local.minute(), 0);
        assert_eq!(
            occurrences[idx].occurrence_end - occurrences[idx].occurrence_start,
            Duration::minutes(30)
        );
    }

    // Asia/Seoul (no DST) keeps constant UTC offset (+09:00).
    let seoul_start = Seoul.with_ymd_and_hms(2026, 3, 6, 9, 0, 0).unwrap();
    let mut seoul_master = make_base_event(
        cal_id,
        acc_id,
        "seoul-standup@acme.io",
        seoul_start.with_timezone(&Utc),
        (seoul_start + Duration::hours(1)).with_timezone(&Utc),
        "Asia/Seoul",
    );
    seoul_master.rrule = Some("FREQ=DAILY;COUNT=4".to_string());

    let seoul_occs = expand_calendar_series(&seoul_master, &[], window_start, window_end, Seoul)
        .expect("expand seoul");
    assert_eq!(seoul_occs.len(), 4);
    for occ in &seoul_occs {
        assert_eq!(occ.occurrence_start.hour(), 0);
        assert_eq!(occ.occurrence_start.with_timezone(&Seoul).hour(), 9);
    }
}

#[test]
fn detached_rescheduled_and_cancelled_exceptions_suppress_master_ghost_occurrences() {
    let cal_id = CalendarId::new_v7();
    let acc_id = AccountId::new_v7();

    // Weekly Monday 10:00 UTC for 4 weeks: Mar 2, Mar 9, Mar 16, Mar 23.
    let mar2 = Utc.with_ymd_and_hms(2026, 3, 2, 10, 0, 0).unwrap();
    let mar9 = Utc.with_ymd_and_hms(2026, 3, 9, 10, 0, 0).unwrap();
    let mar16 = Utc.with_ymd_and_hms(2026, 3, 16, 10, 0, 0).unwrap();
    let mar23 = Utc.with_ymd_and_hms(2026, 3, 23, 10, 0, 0).unwrap();

    let mut master = make_base_event(
        cal_id,
        acc_id,
        "weekly-sync@acme.io",
        mar2,
        mar2 + Duration::hours(1),
        "UTC",
    );
    master.rrule = Some("FREQ=WEEKLY;COUNT=4".to_string());

    // Detached exception 1: Mar 9 rescheduled to Mar 10 at 14:00 UTC.
    let rescheduled_start = Utc.with_ymd_and_hms(2026, 3, 10, 14, 0, 0).unwrap();
    let mut moved_exc = make_base_event(
        cal_id,
        acc_id,
        "weekly-sync@acme.io",
        rescheduled_start,
        rescheduled_start + Duration::hours(1),
        "UTC",
    );
    moved_exc.remote_id_or_href = "remote-weekly-sync_20260309T100000Z".to_string();
    moved_exc.recurrence_id_utc = Some(mar9);
    moved_exc.summary = "Moved Weekly Sync".to_string();

    // Detached exception 2: Mar 16 CANCELLED tombstone.
    let mut cancelled_exc = make_base_event(
        cal_id,
        acc_id,
        "weekly-sync@acme.io",
        mar16,
        mar16 + Duration::hours(1),
        "UTC",
    );
    cancelled_exc.remote_id_or_href = "remote-weekly-sync_20260316T100000Z".to_string();
    cancelled_exc.recurrence_id_utc = Some(mar16);
    cancelled_exc.status = EventStatus::Cancelled;

    let window_start = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
    let window_end = Utc.with_ymd_and_hms(2026, 3, 31, 0, 0, 0).unwrap();

    let all_events = vec![master.clone(), moved_exc.clone(), cancelled_exc];
    let occurrences =
        expand_events_in_window(&all_events, window_start, window_end, Tz::UTC).expect("expand");

    // Expected: Mar 2 (master), Mar 10 14:00 (moved_exc), Mar 23 (master).
    // Mar 9 master ghost MUST be suppressed; Mar 16 cancelled ghost MUST be suppressed.
    assert_eq!(occurrences.len(), 3);
    assert_eq!(occurrences[0].event_id, master.id);
    assert_eq!(occurrences[0].occurrence_start, mar2);

    assert_eq!(occurrences[1].event_id, moved_exc.id);
    assert_eq!(occurrences[1].occurrence_start, rescheduled_start);

    assert_eq!(occurrences[2].event_id, master.id);
    assert_eq!(occurrences[2].occurrence_start, mar23);
}

#[test]
fn floating_value_date_all_day_events_are_timezone_invariant() {
    let raw_ics = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:allday-holiday@acme.io\r\n",
        "DTSTART;VALUE=DATE:20260704\r\n",
        "DTEND;VALUE=DATE:20260705\r\n",
        "SUMMARY:Independence Day\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    );

    let doc = parse_icalendar(raw_ics).expect("parse all-day");
    let parsed = &doc.events[0];
    assert!(parsed.is_all_day);
    assert_eq!(
        parsed.all_day_start_date,
        Some(NaiveDate::from_ymd_opt(2026, 7, 4).unwrap())
    );
    assert_eq!(
        parsed.all_day_end_date,
        Some(NaiveDate::from_ymd_opt(2026, 7, 5).unwrap())
    );

    let cal_id = CalendarId::new_v7();
    let acc_id = AccountId::new_v7();
    let mut ev = make_base_event(
        cal_id,
        acc_id,
        &parsed.uid,
        parsed.start_utc,
        parsed.end_utc,
        "UTC",
    );
    ev.is_all_day = true;
    ev.all_day_start_date = parsed.all_day_start_date;
    ev.all_day_end_date = parsed.all_day_end_date;

    let window_start = Utc.with_ymd_and_hms(2026, 7, 1, 0, 0, 0).unwrap();
    let window_end = Utc.with_ymd_and_hms(2026, 7, 10, 0, 0, 0).unwrap();

    // Regardless of whether the user is in Los Angeles (UTC-7), UTC, or Seoul (UTC+9),
    // the occurrence must stay on local calendar date 2026-07-04..2026-07-05!
    for display_tz in [Los_Angeles, Tz::UTC, Seoul] {
        let occs = expand_calendar_series(&ev, &[], window_start, window_end, display_tz)
            .expect("expand all-day");
        assert_eq!(occs.len(), 1);
        assert!(occs[0].is_all_day);
        let local_start = occs[0].occurrence_start.with_timezone(&display_tz);
        let local_end = occs[0].occurrence_end.with_timezone(&display_tz);
        assert_eq!(
            (local_start.year(), local_start.month(), local_start.day()),
            (2026, 7, 4)
        );
        assert_eq!(local_start.hour(), 0);
        assert_eq!(
            (local_end.year(), local_end.month(), local_end.day()),
            (2026, 7, 5)
        );
        assert_eq!(local_end.hour(), 0);
    }
}

#[test]
fn sweep_line_layout_separates_touching_intervals_and_packs_overlaps() {
    let day_start = 0i64;
    let day_end = 86_400_000i64;
    let h = 3_600_000i64;

    let e1 = EventId::new_v7();
    let e2 = EventId::new_v7();
    let e3 = EventId::new_v7();
    let e4 = EventId::new_v7();

    let positioned = layout_overlapping_events(
        &[
            LayoutInputEvent {
                event_id: e1,
                start_ms: 9 * h,
                end_ms: 11 * h,
            },
            LayoutInputEvent {
                event_id: e2,
                start_ms: 10 * h,
                end_ms: 12 * h,
            },
            LayoutInputEvent {
                event_id: e3,
                start_ms: 11 * h,
                end_ms: 12 * h,
            },
            // Separate non-overlapping afternoon meeting touching nothing.
            LayoutInputEvent {
                event_id: e4,
                start_ms: 14 * h,
                end_ms: 15 * h,
            },
        ],
        day_start,
        day_end,
    );

    assert_eq!(positioned.len(), 4);
    let p1 = positioned.iter().find(|p| p.event_id == e1).unwrap();
    let p2 = positioned.iter().find(|p| p.event_id == e2).unwrap();
    let p3 = positioned.iter().find(|p| p.event_id == e3).unwrap();
    let p4 = positioned.iter().find(|p| p.event_id == e4).unwrap();

    // e1, e2, e3 form one connected cluster needing only 2 columns (e3 reuses e1's column at 11:00).
    assert_eq!(p1.cluster_index, p2.cluster_index);
    assert_eq!(p2.cluster_index, p3.cluster_index);
    assert_eq!(p1.total_columns, 2);
    assert_eq!(p2.total_columns, 2);
    assert_eq!(p3.total_columns, 2);
    assert_ne!(p1.column_index, p2.column_index);
    assert_ne!(p2.column_index, p3.column_index);
    assert_eq!(p3.column_index, p1.column_index);

    // e4 is in its own full-width cluster.
    assert_ne!(p4.cluster_index, p1.cluster_index);
    assert_eq!(p4.column_index, 0);
    assert_eq!(p4.total_columns, 1);
    assert!((p4.top_ratio - (14.0 / 24.0)).abs() < 1e-5);
    assert!((p4.height_ratio - (1.0 / 24.0)).abs() < 1e-5);
}

#[test]
fn recurring_all_day_series_across_dst_suppresses_cancelled_exception_and_stays_date_aligned() {
    let cal_id = CalendarId::new_v7();
    let acc_id = AccountId::new_v7();

    let start_date = NaiveDate::from_ymd_opt(2026, 3, 7).unwrap();
    let end_date = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
    let mut master = make_base_event(
        cal_id,
        acc_id,
        "allday-series@acme.io",
        start_date.and_hms_opt(0, 0, 0).unwrap().and_utc(),
        end_date.and_hms_opt(0, 0, 0).unwrap().and_utc(),
        "UTC",
    );
    master.is_all_day = true;
    master.all_day_start_date = Some(start_date);
    master.all_day_end_date = Some(end_date);
    master.rrule = Some("FREQ=DAILY;COUNT=4".to_string());

    // Cancel March 8 (DST spring-forward day in America/New_York).
    let mar8 = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
    let mut cancelled = make_base_event(
        cal_id,
        acc_id,
        "allday-series@acme.io",
        mar8.and_hms_opt(0, 0, 0).unwrap().and_utc(),
        NaiveDate::from_ymd_opt(2026, 3, 9)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc(),
        "UTC",
    );
    cancelled.is_all_day = true;
    cancelled.recurrence_id_utc = Some(mar8.and_hms_opt(0, 0, 0).unwrap().and_utc());
    cancelled.status = EventStatus::Cancelled;

    let window_start = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
    let window_end = Utc.with_ymd_and_hms(2026, 3, 20, 0, 0, 0).unwrap();

    let occs = expand_calendar_series(&master, &[cancelled], window_start, window_end, New_York)
        .expect("expand all-day series");

    let local_dates: Vec<NaiveDate> = occs
        .iter()
        .map(|o| o.occurrence_start.with_timezone(&New_York).date_naive())
        .collect();
    assert_eq!(
        local_dates,
        vec![
            NaiveDate::from_ymd_opt(2026, 3, 7).unwrap(),
            NaiveDate::from_ymd_opt(2026, 3, 9).unwrap(),
            NaiveDate::from_ymd_opt(2026, 3, 10).unwrap(),
        ]
    );
}

#[test]
fn fall_back_dst_and_floating_until_and_rdate_only_series_expand_accurately() {
    let cal_id = CalendarId::new_v7();
    let acc_id = AccountId::new_v7();

    // US Fall Back in 2026 is Sunday Nov 1 at 02:00 EDT -> 01:00 EST.
    // 10:00 America/New_York daily with a floating/non-Z UNTIL normalized to UTC.
    let oct31 = New_York.with_ymd_and_hms(2026, 10, 31, 10, 0, 0).unwrap();
    let mut master = make_base_event(
        cal_id,
        acc_id,
        "fallback-sync@acme.io",
        oct31.with_timezone(&Utc),
        (oct31 + Duration::minutes(45)).with_timezone(&Utc),
        "America/New_York",
    );
    master.rrule = Some("FREQ=DAILY;UNTIL=20261102T235959".to_string());

    let window_start = Utc.with_ymd_and_hms(2026, 10, 30, 0, 0, 0).unwrap();
    let window_end = Utc.with_ymd_and_hms(2026, 11, 5, 0, 0, 0).unwrap();

    let occs =
        expand_calendar_series(&master, &[], window_start, window_end, New_York).expect("expand");
    assert_eq!(occs.len(), 3);
    // Oct 31 10:00 EDT = 14:00 UTC; Nov 1 & Nov 2 10:00 EST = 15:00 UTC.
    assert_eq!(occs[0].occurrence_start.hour(), 14);
    assert_eq!(occs[1].occurrence_start.hour(), 15);
    assert_eq!(occs[2].occurrence_start.hour(), 15);
    for occ in &occs {
        assert_eq!(occ.occurrence_start.with_timezone(&New_York).hour(), 10);
    }

    // RDATE-only series (no RRULE) must still include DTSTART plus each RDATE.
    let r1 = Utc.with_ymd_and_hms(2026, 11, 1, 9, 0, 0).unwrap();
    let r2 = Utc.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap();
    let mut rdate_only = make_base_event(
        cal_id,
        acc_id,
        "rdate-only@acme.io",
        r1,
        r1 + Duration::hours(1),
        "UTC",
    );
    rdate_only.rdates_utc = vec![r2];

    let rdate_occs = expand_calendar_series(&rdate_only, &[], window_start, window_end, Tz::UTC)
        .expect("expand rdate-only");
    assert_eq!(rdate_occs.len(), 2);
    assert_eq!(rdate_occs[0].occurrence_start, r1);
    assert_eq!(rdate_occs[1].occurrence_start, r2);
}

#[test]
fn parses_custom_vtimezone_x_lic_location_and_conference_property() {
    let raw_ics = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "BEGIN:VTIMEZONE\r\n",
        "TZID:Custom-Seoul-TZ\r\n",
        "X-LIC-LOCATION:Asia/Seoul\r\n",
        "END:VTIMEZONE\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:vtz-conf@acme.io\r\n",
        "DTSTART;TZID=Custom-Seoul-TZ:20260401T140000\r\n",
        "DTEND;TZID=Custom-Seoul-TZ:20260401T150000\r\n",
        "CONFERENCE;VALUE=URI;FEATURE=VIDEO:https://video.internal.acme.io/room/42\r\n",
        "SUMMARY:Custom VTIMEZONE Event\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    );

    let doc = parse_icalendar(raw_ics).expect("parse custom vtimezone");
    assert_eq!(doc.events[0].timezone_iana, "Asia/Seoul");
    assert_eq!(
        doc.events[0].start_utc,
        Utc.with_ymd_and_hms(2026, 4, 1, 5, 0, 0).unwrap()
    );
    assert_eq!(
        doc.events[0].conference_url.as_deref(),
        Some("https://video.internal.acme.io/room/42")
    );
}

const ALARMS_ICS: &str = "BEGIN:VCALENDAR\r
VERSION:2.0\r
PRODID:-//Test//EN\r
BEGIN:VEVENT\r
UID:alarms@acme.io\r
DTSTAMP:20260401T000000Z\r
DTSTART;TZID=Asia/Seoul:20260401T140000\r
DTEND;TZID=Asia/Seoul:20260401T150000\r
RRULE:FREQ=DAILY;COUNT=5\r
SUMMARY:Review\r
BEGIN:VALARM\r
ACTION:DISPLAY\r
DESCRIPTION:Review\r
TRIGGER:-PT45M\r
END:VALARM\r
BEGIN:VALARM\r
ACTION:AUDIO\r
TRIGGER;RELATED=START:PT5M\r
END:VALARM\r
BEGIN:VALARM\r
ACTION:DISPLAY\r
DESCRIPTION:Wrap up\r
TRIGGER;RELATED=END:-PT10M\r
END:VALARM\r
BEGIN:VALARM\r
ACTION:DISPLAY\r
DESCRIPTION:Pack\r
TRIGGER;VALUE=DATE-TIME:20260331T230000Z\r
END:VALARM\r
BEGIN:VALARM\r
ACTION:EMAIL\r
SUMMARY:Review\r
DESCRIPTION:Review\r
ATTENDEE:mailto:me@acme.io\r
TRIGGER:-P1D\r
END:VALARM\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:alarms@acme.io\r
DTSTAMP:20260401T000000Z\r
RECURRENCE-ID;TZID=Asia/Seoul:20260403T140000\r
DTSTART;TZID=Asia/Seoul:20260403T160000\r
DTEND;TZID=Asia/Seoul:20260403T170000\r
SUMMARY:Review, later\r
END:VEVENT\r
END:VCALENDAR\r
";

#[test]
fn alarms_are_read_per_occurrence_and_email_alarms_are_left_to_the_server() {
    let alarms = read_event_alarms(ALARMS_ICS).expect("read alarms");
    let [series, moved] = alarms.as_slice() else {
        panic!("one entry for each VEVENT, got {alarms:?}");
    };

    assert_eq!(series.uid, "alarms@acme.io");
    assert_eq!(series.recurrence_id_utc, None);
    let start = Utc.with_ymd_and_hms(2026, 4, 1, 5, 0, 0).unwrap();
    let end = start + Duration::hours(1);
    let fires_at: Vec<_> = series
        .triggers
        .iter()
        .map(|trigger| trigger.fires_at(start, end))
        .collect();
    assert_eq!(
        fires_at,
        [
            start - Duration::minutes(45),
            start + Duration::minutes(5),
            end - Duration::minutes(10),
            Utc.with_ymd_and_hms(2026, 3, 31, 23, 0, 0).unwrap(),
        ]
    );
    assert!(matches!(series.triggers[3], AlarmTrigger::At(_)));

    assert_eq!(
        moved.recurrence_id_utc,
        Some(Utc.with_ymd_and_hms(2026, 4, 3, 5, 0, 0).unwrap())
    );
    assert!(moved.triggers.is_empty(), "the override has no alarm");
}

#[test]
fn overflowing_duration_and_alarm_trigger_never_panic() {
    let huge_timed_duration = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:huge-dur@evil.test\r
DTSTART:20260401T100000Z\r
DURATION:P140000000W\r
SUMMARY:Overflow\r
END:VEVENT\r
END:VCALENDAR\r
";
    assert!(parse_icalendar(huge_timed_duration).is_err());

    let huge_all_day_duration = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:huge-allday@evil.test\r
DTSTART;VALUE=DATE:20260401\r
DURATION:P140000000W\r
SUMMARY:Overflow All Day\r
END:VEVENT\r
END:VCALENDAR\r
";
    assert!(parse_icalendar(huge_all_day_duration).is_err());

    let huge_alarm_trigger = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:huge-alarm@evil.test\r
DTSTART:20260401T100000Z\r
DTEND:20260401T110000Z\r
SUMMARY:Alarm Overflow\r
BEGIN:VALARM\r
ACTION:DISPLAY\r
TRIGGER:-P140000000W\r
DESCRIPTION:Boom\r
END:VALARM\r
END:VEVENT\r
END:VCALENDAR\r
";
    let alarms = read_event_alarms(huge_alarm_trigger).expect("parse event with huge alarm");
    assert_eq!(alarms.len(), 1);
    assert!(
        alarms[0].triggers.is_empty(),
        "overflowing alarm trigger must be dropped"
    );

    let stripped = pigeon_core::ical::strip_valarms_from_ics(ALARMS_ICS);
    let stripped_alarms = read_event_alarms(&stripped).expect("parse stripped ics");
    assert!(
        stripped_alarms.iter().all(|a| a.triggers.is_empty()),
        "strip_valarms_from_ics must remove all VALARM blocks"
    );
}

#[test]
fn extreme_calendar_timestamps_and_negative_durations_are_rejected() {
    let extreme_duration = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:extreme-duration@evil.test\r
DTSTART:20260101T000000Z\r
DURATION:P95005782DT82799S\r
SUMMARY:Overflow Seoul\r
END:VEVENT\r
END:VCALENDAR\r
";
    assert!(
        parse_icalendar(extreme_duration).is_err(),
        "DTSTART + P95005782DT82799S must be rejected"
    );

    let negative_duration = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:neg-duration@evil.test\r
DTSTART:20260101T100000Z\r
DURATION:-PT1H\r
SUMMARY:Negative Duration\r
END:VEVENT\r
END:VCALENDAR\r
";
    assert!(
        parse_icalendar(negative_duration).is_err(),
        "negative VEVENT DURATION must be rejected"
    );

    let extreme_dtend = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:extreme-dtend@evil.test\r
DTSTART:20260101T000000Z\r
DTEND:99991231T235959Z\r
SUMMARY:Boundary End\r
END:VEVENT\r
END:VCALENDAR\r
";
    assert!(
        parse_icalendar(extreme_dtend).is_err(),
        "DTEND beyond safe calendar ceiling must be rejected"
    );

    let extreme_dtstart = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:extreme-dtstart@evil.test\r
DTSTART:00010101T000000Z\r
DTEND:00010101T010000Z\r
SUMMARY:Boundary Start\r
END:VEVENT\r
END:VCALENDAR\r
";
    assert!(
        parse_icalendar(extreme_dtstart).is_err(),
        "DTSTART below safe calendar floor must be rejected"
    );

    let extreme_rec_id = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:extreme-rec@evil.test\r
DTSTART:20260101T100000Z\r
DTEND:20260101T110000Z\r
RECURRENCE-ID:99991231T235959Z\r
SUMMARY:Boundary Recurrence ID\r
END:VEVENT\r
END:VCALENDAR\r
";
    assert!(
        parse_icalendar(extreme_rec_id).is_err(),
        "RECURRENCE-ID beyond safe calendar ceiling must be rejected"
    );
}

#[test]
fn strip_valarms_handles_parameterized_begin_and_end_lines() {
    let raw = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:param-alarm@evil.test\r
DTSTART:20260401T100000Z\r
DTEND:20260401T110000Z\r
SUMMARY:Parameterized Alarm\r
BEGIN;X=1:VALARM\r
ACTION:DISPLAY\r
TRIGGER:-PT5M\r
DESCRIPTION:Sneaky\r
END;X=1:VALARM\r
BEGIN;X=\"a:b\":VALARM\r
ACTION:AUDIO\r
TRIGGER:-PT1M\r
END;X=\"a:b\":VALARM\r
END:VEVENT\r
END:VCALENDAR\r
";
    let stripped = pigeon_core::ical::strip_valarms_from_ics(raw);
    assert!(
        !stripped.to_ascii_uppercase().contains("VALARM"),
        "parameterized VALARM markers must be stripped: {stripped}"
    );
    let alarms = read_event_alarms(&stripped).expect("parse stripped parameterized alarm ics");
    assert_eq!(alarms.len(), 1);
    assert!(alarms[0].triggers.is_empty());
}

#[test]
fn secondly_and_minutely_rrules_are_rejected_and_hourly_expansion_is_capped() {
    let account_id = AccountId::new_v7();
    let calendar_id = CalendarId::new_v7();
    let base_event = |rrule: &str, start: chrono::DateTime<Utc>| CalendarEvent {
        id: EventId::new_v7(),
        calendar_id,
        account_id,
        remote_id_or_href: String::new(),
        remote_etag: None,
        ical_uid: "rrule-dos@test".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "DoS".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::minutes(30),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: Some(rrule.to_string()),
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        organizer_dtstamp_utc: None,
        self_rsvp: None,
        raw_ics_relpath: None,
    };

    let win_start = Utc.with_ymd_and_hms(2026, 4, 1, 0, 0, 0).unwrap();
    let win_end = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap();

    for forbidden in ["FREQ=SECONDLY", "FREQ=MINUTELY;INTERVAL=1"] {
        let ev = base_event(forbidden, win_start);
        assert!(
            expand_calendar_series(&ev, &[], win_start, win_end, Tz::UTC).is_err(),
            "{forbidden} must be rejected"
        );
        let isolated = expand_events_in_window(&[ev], win_start, win_end, Tz::UTC)
            .expect("multi-series window expansion isolates invalid RRULE");
        assert!(isolated.is_empty());
    }

    let ancient_hourly = base_event(
        "FREQ=HOURLY",
        Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
    );
    let started = std::time::Instant::now();
    let occs = expand_events_in_window(&[ancient_hourly], win_start, win_end, Tz::UTC)
        .expect("bounded hourly expansion");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "hourly expansion from 1970 took {:?}",
        started.elapsed()
    );
    assert!(occs.len() <= 4_000);
}

#[test]
fn non_ascii_rrule_returns_validation_error_without_panicking() {
    let account_id = AccountId::new_v7();
    let calendar_id = CalendarId::new_v7();
    let start = Utc.with_ymd_and_hms(2026, 4, 1, 9, 0, 0).unwrap();
    let ev = CalendarEvent {
        id: EventId::new_v7(),
        calendar_id,
        account_id,
        remote_id_or_href: String::new(),
        remote_etag: None,
        ical_uid: "non-ascii-rrule@evil.test".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "Hangul BYDAY".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::hours(1),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: Some("FREQ=DAILY;BYDAY=한".to_string()),
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        organizer_dtstamp_utc: None,
        self_rsvp: None,
        raw_ics_relpath: None,
    };

    let err = expand_calendar_series(
        &ev,
        &[],
        start - Duration::days(1),
        start + Duration::days(7),
        Tz::UTC,
    )
    .expect_err("non-ASCII RRULE must return Err instead of panicking");
    assert!(matches!(
        err,
        pigeon_core::ical::IcalError::InvalidRecurrenceRule(_)
    ));

    let draft = pigeon_core::recurrence::EventDraft {
        summary: "Hangul BYDAY".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::hours(1),
        is_all_day: false,
        rrule: Some("RRULE:FREQ=DAILY;BYDAY=한".to_string()),
        guests: Vec::new(),
        timezone: Tz::UTC,
        self_address: pigeon_core::model::EmailAddress::new(None::<String>, "me@example.com"),
    };
    let series_err = pigeon_core::recurrence::EventSeries::new_event(
        pigeon_core::recurrence::NewEventIds {
            event_id: EventId::new_v7(),
            calendar_id,
            account_id,
        },
        &draft,
        start,
    )
    .expect_err("EventSeries::new_event must reject non-ASCII RRULE cleanly");
    assert!(matches!(
        series_err,
        pigeon_core::recurrence::SeriesError::Ical(
            pigeon_core::ical::IcalError::InvalidRecurrenceRule(_)
        )
    ));
}

#[test]
fn long_running_series_expand_fully_in_2026_window_including_ongoing_multiday() {
    let account_id = AccountId::new_v7();
    let calendar_id = CalendarId::new_v7();
    let make_ev =
        |uid: &str, start: chrono::DateTime<Utc>, dur: Duration, rrule: &str| CalendarEvent {
            id: EventId::new_v7(),
            calendar_id,
            account_id,
            remote_id_or_href: String::new(),
            remote_etag: None,
            ical_uid: uid.to_string(),
            recurrence_id_utc: None,
            sequence: 0,
            summary: uid.to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: start,
            end_utc: start + dur,
            timezone_iana: "UTC".to_string(),
            is_all_day: false,
            all_day_start_date: None,
            all_day_end_date: None,
            rrule: Some(rrule.to_string()),
            rdates_utc: Vec::new(),
            exdates_utc: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: None,
            organizer_dtstamp_utc: None,
            self_rsvp: None,
            raw_ics_relpath: None,
        };

    let win_start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let win_end = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();

    let daily_2013 = make_ev(
        "daily-2013@test",
        Utc.with_ymd_and_hms(2013, 1, 1, 9, 0, 0).unwrap(),
        Duration::hours(1),
        "FREQ=DAILY",
    );
    let occs = expand_events_in_window(&[daily_2013], win_start, win_end, Tz::UTC)
        .expect("daily since 2013");
    assert_eq!(occs.len(), 365, "daily since 2013 must have 365 in 2026");

    let weekdays_2010 = make_ev(
        "weekdays-2010@test",
        Utc.with_ymd_and_hms(2010, 1, 4, 9, 0, 0).unwrap(),
        Duration::hours(1),
        "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
    );
    let occs = expand_events_in_window(&[weekdays_2010], win_start, win_end, Tz::UTC)
        .expect("weekdays since 2010");
    assert_eq!(occs.len(), 261, "weekdays since 2010 must have 261 in 2026");

    let thrice_daily_2022 = make_ev(
        "3x-2022@test",
        Utc.with_ymd_and_hms(2022, 1, 1, 8, 0, 0).unwrap(),
        Duration::minutes(30),
        "FREQ=HOURLY;INTERVAL=8",
    );
    let occs = expand_events_in_window(&[thrice_daily_2022], win_start, win_end, Tz::UTC)
        .expect("3x daily since 2022");
    assert_eq!(
        occs.len(),
        1_095,
        "3x daily since 2022 must have 1095 in 2026"
    );

    // Multi-day event starting Dec 30, 2025 for 3 days overlaps 2026-01-01..2026-01-02.
    let multiday = make_ev(
        "multiday-2015@test",
        Utc.with_ymd_and_hms(2015, 12, 30, 12, 0, 0).unwrap(),
        Duration::days(3),
        "FREQ=YEARLY",
    );
    let overlap_occs = expand_events_in_window(
        &[multiday],
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        Utc.with_ymd_and_hms(2026, 1, 10, 0, 0, 0).unwrap(),
        Tz::UTC,
    )
    .expect("multiday overlap");
    assert_eq!(
        overlap_occs.len(),
        1,
        "ongoing multi-day occurrence starting before range_start must be included"
    );
    assert_eq!(
        overlap_occs[0].occurrence_start,
        Utc.with_ymd_and_hms(2025, 12, 30, 12, 0, 0).unwrap()
    );
}

#[test]
fn pathological_bysetpos_rrule_finishes_under_100ms() {
    let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let ev = CalendarEvent {
        id: EventId::new_v7(),
        calendar_id: CalendarId::new_v7(),
        account_id: AccountId::new_v7(),
        remote_id_or_href: String::new(),
        remote_etag: None,
        ical_uid: "bysetpos-dos@test".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "BySetPos DoS".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::minutes(30),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: Some("FREQ=HOURLY;BYMINUTE=0;BYSETPOS=20".to_string()),
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        organizer_dtstamp_utc: None,
        self_rsvp: None,
        raw_ics_relpath: None,
    };

    let t0 = std::time::Instant::now();
    let occs = expand_events_in_window(&[ev], start, start + Duration::days(365), Tz::UTC)
        .expect("bounded pathological bysetpos");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(100),
        "FREQ=HOURLY;BYMINUTE=0;BYSETPOS=20 took {elapsed:?} (expected < 100ms)"
    );
    assert!(occs.is_empty());
}

#[test]
fn invalid_rrule_series_is_isolated_from_valid_sibling_series() {
    let account_id = AccountId::new_v7();
    let calendar_id = CalendarId::new_v7();
    let start = Utc.with_ymd_and_hms(2026, 4, 1, 9, 0, 0).unwrap();
    let make_ev = |uid: &str, rrule: &str| CalendarEvent {
        id: EventId::new_v7(),
        calendar_id,
        account_id,
        remote_id_or_href: String::new(),
        remote_etag: None,
        ical_uid: uid.to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: uid.to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::hours(1),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: Some(rrule.to_string()),
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        organizer_dtstamp_utc: None,
        self_rsvp: None,
        raw_ics_relpath: None,
    };

    let events = vec![
        make_ev("bad-minutely@test", "FREQ=MINUTELY"),
        make_ev("bad-secondly@test", "FREQ=SECONDLY"),
        make_ev("bad-hangul@test", "FREQ=DAILY;BYDAY=한"),
        make_ev("bad-syntax@test", "NOT_A_VALID_RRULE"),
        make_ev("good-daily@test", "FREQ=DAILY"),
    ];

    let occs = expand_events_in_window(&events, start, start + Duration::days(7), Tz::UTC)
        .expect("sibling series must not fail entire calendar query");
    assert_eq!(occs.len(), 7);
    assert!(occs.iter().all(|o| o.ical_uid == "good-daily@test"));
}

#[test]
fn meeting_url_sanitizer_rejects_non_http_schemes_and_unc_paths() {
    use pigeon_core::ical::sanitize_meeting_url;

    assert_eq!(
        sanitize_meeting_url("https://meet.google.com/abc-defg-hij").as_deref(),
        Some("https://meet.google.com/abc-defg-hij")
    );
    assert_eq!(
        sanitize_meeting_url("http://localhost:8080/room").as_deref(),
        Some("http://localhost:8080/room")
    );
    for forbidden in [
        "file:///etc/passwd",
        r"\\attacker.example\share\payload.exe",
        "javascript:alert(1)",
        "ms-excel:ofe|u|https://evil.example/a.xlsx",
        "data:text/html,<script>alert(1)</script>",
        "   ",
    ] {
        assert_eq!(
            sanitize_meeting_url(forbidden),
            None,
            "{forbidden} must be rejected"
        );
    }
}

#[test]
fn daily_rrule_fast_forward_across_spring_forward_dst_gap_preserves_local_time() {
    use chrono::Timelike;

    let ny = Tz::America__New_York;
    let start_local = ny.with_ymd_and_hms(2015, 1, 1, 2, 30, 0).single().unwrap();
    let ev = CalendarEvent {
        id: EventId::new_v7(),
        calendar_id: CalendarId::new_v7(),
        account_id: AccountId::new_v7(),
        remote_id_or_href: String::new(),
        remote_etag: None,
        ical_uid: "daily-0230-ny@test".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "02:30 NY Daily".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start_local.with_timezone(&Utc),
        end_utc: (start_local + Duration::minutes(30)).with_timezone(&Utc),
        timezone_iana: "America/New_York".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: Some("FREQ=DAILY".to_string()),
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        organizer_dtstamp_utc: None,
        self_rsvp: None,
        raw_ics_relpath: None,
    };

    for start_day in 8..=13 {
        let win_start = Utc.with_ymd_and_hms(2026, 3, start_day, 0, 0, 0).unwrap();
        let win_end = win_start + Duration::days(5);
        let occs = expand_calendar_series(&ev, &[], win_start, win_end, ny)
            .expect("expand across DST transition");
        assert!(!occs.is_empty(), "start_day={start_day}");
        for occ in occs {
            let local = occ.occurrence_start.with_timezone(&ny);
            if local.date_naive() != chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap() {
                assert_eq!(
                    (local.hour(), local.minute()),
                    (2, 30),
                    "start_day={start_day}, date={} shifted to {}",
                    local.date_naive(),
                    local.time()
                );
            }
        }
    }
}

proptest! {
    #[test]
    fn proptest_sweep_line_overlapping_events_never_share_column(
        intervals in prop::collection::vec((0i64..1440i64, 1i64..240i64), 0..40)
    ) {
        let day_start = 0i64;
        let day_end = 1440 * 60_000i64;

        let inputs: Vec<LayoutInputEvent> = intervals
            .into_iter()
            .map(|(start_min, dur_min)| {
                let start_ms = start_min * 60_000;
                let end_ms = ((start_min + dur_min) * 60_000).min(day_end);
                LayoutInputEvent {
                    event_id: EventId::new_v7(),
                    start_ms,
                    end_ms,
                }
            })
            .filter(|ev| ev.end_ms > ev.start_ms)
            .collect();

        let positioned = layout_overlapping_events(&inputs, day_start, day_end);
        prop_assert_eq!(positioned.len(), inputs.len());

        for item in &positioned {
            prop_assert!(item.total_columns >= 1);
            prop_assert!(item.column_index < item.total_columns);
            prop_assert!(item.top_ratio >= 0.0 && item.top_ratio <= 1.0);
            prop_assert!(item.height_ratio > 0.0 && item.height_ratio <= 1.0);
            prop_assert!(item.top_ratio + item.height_ratio <= 1.0001);
        }

        for i in 0..positioned.len() {
            for j in (i + 1)..positioned.len() {
                let a = &positioned[i];
                let b = &positioned[j];
                let overlaps = a.start_ms < b.end_ms && b.start_ms < a.end_ms;
                if overlaps {
                    prop_assert_eq!(a.cluster_index, b.cluster_index);
                    prop_assert_ne!(a.column_index, b.column_index);
                    prop_assert_eq!(a.total_columns, b.total_columns);
                }
            }
        }
    }
}

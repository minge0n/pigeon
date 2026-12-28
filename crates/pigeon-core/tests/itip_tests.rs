use chrono::{DateTime, Duration, TimeZone, Utc};
use pigeon_core::ical::{ParsedIcalEvent, Tz, parse_icalendar};
use pigeon_core::itip::{
    AttendeeIdentitySet, ExistingEventState, GuestNotice, GuestNoticeKind, ImipReplyEmailRequest,
    ItipIngestAction, ItipReplyRequest, apply_itip_action_to_event, apply_series_change_to_ics,
    build_guest_notice_email, build_imip_reply_email, build_itip_reply, guest_notices,
    patch_ics_rsvp, process_inbound_itip, upsert_event_into_ics,
};
use pigeon_core::mime::parse_mime_message;
use pigeon_core::model::{
    AccountId, CalendarEvent, CalendarId, CalendarSeriesChange, EmailAddress, EventAttendee,
    EventId, EventStatus, ItipMethod, RecurrenceScope, RsvpStatus,
};
use pigeon_core::recurrence::{EventDraft, EventSeries, NewEventIds};
use unicode_normalization::UnicodeNormalization;

fn sample_rich_invite_ics() -> &'static str {
    concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "PRODID:-//Apple Inc.//macOS 15.0//EN\r\n",
        "CALSCALE:GREGORIAN\r\n",
        "METHOD:REQUEST\r\n",
        "BEGIN:VTIMEZONE\r\n",
        "TZID:Asia/Seoul\r\n",
        "BEGIN:STANDARD\r\n",
        "TZOFFSETFROM:+0900\r\n",
        "TZOFFSETTO:+0900\r\n",
        "TZNAME:KST\r\n",
        "DTSTART:19700101T000000\r\n",
        "END:STANDARD\r\n",
        "END:VTIMEZONE\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:q3-roadmap-2026@acme.io\r\n",
        "SEQUENCE:2\r\n",
        "DTSTAMP:20260401T090000Z\r\n",
        "DTSTART;TZID=Asia/Seoul:20260410T140000\r\n",
        "DTEND;TZID=Asia/Seoul:20260410T150000\r\n",
        "RRULE:FREQ=WEEKLY;COUNT=4\r\n",
        "SUMMARY:Q3 Architecture Review\r\n",
        "LOCATION:Seoul HQ 9F\r\n",
        "ORGANIZER;CN=\"Alice Organizer\":mailto:organizer@acme.io\r\n",
        "ATTENDEE;CN=\"Mingeon Work\";ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:MAILTO:Mingeon.Alias@Work.Example.COM\r\n",
        "ATTENDEE;CN=\"Bob Peer\";ROLE=REQ-PARTICIPANT;PARTSTAT=ACCEPTED;RSVP=TRUE:mailto:bob@acme.io\r\n",
        "ATTENDEE;CN=\"Carol Secret\";ROLE=OPT-PARTICIPANT;PARTSTAT=TENTATIVE;RSVP=TRUE:mailto:carol@secret.org\r\n",
        "X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\n",
        "X-MICROSOFT-CDO-BUSYSTATUS:BUSY\r\n",
        "X-CUSTOM-VENDOR:keep-intact-42\r\n",
        "BEGIN:VALARM\r\n",
        "ACTION:DISPLAY\r\n",
        "TRIGGER:-PT15M\r\n",
        "DESCRIPTION:Review deck before meeting\r\n",
        "END:VALARM\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    )
}

#[test]
fn lossless_rsvp_patch_preserves_x_props_valarm_vtimezone_and_exact_alias_uri() {
    let identity = AttendeeIdentitySet::new("me@example.com")
        .with_display_name(Some("Mingeon".to_string()))
        .with_aliases(["mingeon.alias@work.example.com"])
        .with_calendar_user_addresses(["mailto:caldav-user@example.com"]);
    let stamp = Utc.with_ymd_and_hms(2026, 4, 2, 12, 30, 0).unwrap();

    let patched = patch_ics_rsvp(
        sample_rich_invite_ics(),
        &identity,
        RecurrenceScope::EntireSeries,
        RsvpStatus::Accepted,
        Some("See you in 9F"),
        stamp,
        true,
    )
    .expect("patch lossless rsvp");

    assert_eq!(patched.uid, "q3-roadmap-2026@acme.io");
    assert_eq!(patched.sequence, 2);
    assert_eq!(
        patched.matched_attendee_uri,
        "MAILTO:Mingeon.Alias@Work.Example.COM"
    );

    // CalDAV resource strips METHOD:REQUEST per RFC 4791 §4.1 while preserving vendor/alarm/tz data.
    assert!(!patched.raw_ics.contains("METHOD:REQUEST"));
    assert!(
        patched
            .raw_ics
            .contains("X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC")
    );
    assert!(patched.raw_ics.contains("X-MICROSOFT-CDO-BUSYSTATUS:BUSY"));
    assert!(patched.raw_ics.contains("X-CUSTOM-VENDOR:keep-intact-42"));
    assert!(patched.raw_ics.contains("BEGIN:VALARM"));
    assert!(patched.raw_ics.contains("TRIGGER:-PT15M"));
    assert!(patched.raw_ics.contains("BEGIN:VTIMEZONE"));
    let unfolded_patched = patched.raw_ics.replace("\r\n ", "");
    assert!(unfolded_patched.contains("MAILTO:Mingeon.Alias@Work.Example.COM"));

    let reparsed = parse_icalendar(&patched.raw_ics).expect("reparse patched ics");
    assert_eq!(reparsed.events.len(), 1);
    let me = reparsed.events[0]
        .attendees
        .iter()
        .find(|a| a.email == "mingeon.alias@work.example.com")
        .expect("matched attendee exists");
    assert_eq!(me.partstat, RsvpStatus::Accepted);
    let bob = reparsed.events[0]
        .attendees
        .iter()
        .find(|a| a.email == "bob@acme.io")
        .expect("other attendee preserved in calendar resource");
    assert_eq!(bob.partstat, RsvpStatus::Accepted);
}

#[test]
fn single_occurrence_rsvp_patch_detaches_recurrence_id_exception_preserving_master_and_valarm() {
    let identity = AttendeeIdentitySet::new("me@example.com")
        .with_calendar_user_addresses(["mailto:mingeon.alias@work.example.com"]);
    let second_occurrence = Utc.with_ymd_and_hms(2026, 4, 17, 5, 0, 0).unwrap();
    let stamp = Utc.with_ymd_and_hms(2026, 4, 2, 14, 0, 0).unwrap();

    let patched = patch_ics_rsvp(
        sample_rich_invite_ics(),
        &identity,
        RecurrenceScope::SingleOccurrence {
            recurrence_id_utc: second_occurrence,
        },
        RsvpStatus::Declined,
        None,
        stamp,
        true,
    )
    .expect("patch single occurrence");

    let reparsed = parse_icalendar(&patched.raw_ics).expect("reparse");
    assert_eq!(reparsed.events.len(), 2);

    let master = reparsed
        .events
        .iter()
        .find(|e| e.recurrence_id_utc.is_none())
        .expect("master retained");
    let master_me = master
        .attendees
        .iter()
        .find(|a| a.email == "mingeon.alias@work.example.com")
        .expect("master attendee");
    assert_eq!(master_me.partstat, RsvpStatus::NeedsAction);

    let exc = reparsed
        .events
        .iter()
        .find(|e| e.recurrence_id_utc == Some(second_occurrence))
        .expect("detached exception created");
    assert_eq!(exc.start_utc, second_occurrence);
    assert_eq!(exc.end_utc, second_occurrence + Duration::hours(1));
    assert!(exc.rrule.is_none());
    let exc_me = exc
        .attendees
        .iter()
        .find(|a| a.email == "mingeon.alias@work.example.com")
        .expect("exception attendee");
    assert_eq!(exc_me.partstat, RsvpStatus::Declined);

    assert!(patched.raw_ics.contains("X-APPLE-TRAVEL-ADVISORY-BEHAVIOR"));
    assert!(patched.raw_ics.contains("BEGIN:VALARM"));
}

#[test]
fn upsert_event_into_ics_updates_fields_losslessly_without_dropping_vendor_props() {
    let cal_id = CalendarId::new_v7();
    let acc_id = AccountId::new_v7();
    let start = Utc.with_ymd_and_hms(2026, 4, 10, 6, 0, 0).unwrap();
    let end = start + Duration::minutes(90);
    let stamp = Utc.with_ymd_and_hms(2026, 4, 3, 10, 0, 0).unwrap();

    let updated_event = CalendarEvent {
        id: EventId::new_v7(),
        calendar_id: cal_id,
        account_id: acc_id,
        remote_id_or_href: "/cal/q3-roadmap.ics".to_string(),
        remote_etag: Some("\"etag-1\"".to_string()),
        ical_uid: "q3-roadmap-2026@acme.io".to_string(),
        recurrence_id_utc: None,
        sequence: 3,
        summary: "Q3 Architecture Review (Moved)".to_string(),
        description: "Updated agenda".to_string(),
        location: Some("Seoul HQ 12F".to_string()),
        conference_url: None,
        start_utc: start,
        end_utc: end,
        timezone_iana: "Asia/Seoul".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: Some("FREQ=WEEKLY;COUNT=4".to_string()),
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: Some(EmailAddress::new(
            Some("Alice Organizer"),
            "organizer@acme.io",
        )),
        organizer_dtstamp_utc: Some(stamp),
        self_rsvp: Some(RsvpStatus::Accepted),
        raw_ics_relpath: None,
    };

    let raw = upsert_event_into_ics(Some(sample_rich_invite_ics()), &updated_event, &[], stamp)
        .expect("lossless upsert");
    assert!(!raw.contains("METHOD:REQUEST"));
    assert!(raw.contains("X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC"));
    assert!(raw.contains("X-MICROSOFT-CDO-BUSYSTATUS:BUSY"));
    assert!(raw.contains("BEGIN:VALARM"));
    assert!(raw.contains("TRIGGER:-PT15M"));

    let reparsed = parse_icalendar(&raw).expect("reparse upserted");
    assert_eq!(reparsed.events[0].summary, "Q3 Architecture Review (Moved)");
    assert_eq!(reparsed.events[0].location.as_deref(), Some("Seoul HQ 12F"));
    assert_eq!(reparsed.events[0].sequence, 3);
    assert_eq!(reparsed.events[0].start_utc, start);
    assert_eq!(reparsed.events[0].end_utc, end);
}

#[test]
fn rfc5546_method_reply_strips_other_attendees_and_preserves_alias_uri_snapshot() {
    let identity = AttendeeIdentitySet::new("me@example.com")
        .with_display_name(Some("Mingeon".to_string()))
        .with_aliases(["mingeon.alias@work.example.com"]);
    let stamp = Utc.with_ymd_and_hms(2026, 4, 2, 12, 0, 0).unwrap();

    let reply = build_itip_reply(&ItipReplyRequest {
        source_ics: sample_rich_invite_ics(),
        identity: &identity,
        scope: RecurrenceScope::EntireSeries,
        response: RsvpStatus::Accepted,
        comment: Some("Looking forward to it"),
        dtstamp_utc: stamp,
        prodid: None,
    })
    .expect("build series reply");

    assert_eq!(reply.organizer.email, "organizer@acme.io");
    assert_eq!(
        reply.responding_attendee_uri,
        "MAILTO:Mingeon.Alias@Work.Example.COM"
    );
    assert_eq!(reply.uid, "q3-roadmap-2026@acme.io");
    assert_eq!(reply.sequence, 2);

    assert!(!reply.ics.contains("bob@acme.io"));
    assert!(!reply.ics.contains("carol@secret.org"));
    assert!(reply.ics.contains("METHOD:REPLY"));
    assert!(reply.ics.contains("PARTSTAT=ACCEPTED"));
    let unfolded_reply = reply.ics.replace("\r\n ", "");
    assert!(unfolded_reply.contains("MAILTO:Mingeon.Alias@Work.Example.COM"));

    insta::assert_snapshot!("rfc5546_reply_entire_series", reply.ics);
}

#[test]
fn rfc5546_single_occurrence_reply_preserves_recurrence_id_and_builds_rfc6047_mime_snapshot() {
    let identity = AttendeeIdentitySet::new("me@example.com")
        .with_calendar_user_addresses(["mailto:mingeon.alias@work.example.com"]);
    let second_occurrence = Utc.with_ymd_and_hms(2026, 4, 17, 5, 0, 0).unwrap();
    let stamp = Utc.with_ymd_and_hms(2026, 4, 2, 12, 15, 0).unwrap();

    let reply = build_itip_reply(&ItipReplyRequest {
        source_ics: sample_rich_invite_ics(),
        identity: &identity,
        scope: RecurrenceScope::SingleOccurrence {
            recurrence_id_utc: second_occurrence,
        },
        response: RsvpStatus::Tentative,
        comment: None,
        dtstamp_utc: stamp,
        prodid: None,
    })
    .expect("build single occurrence reply");

    assert!(!reply.ics.contains("bob@acme.io"));
    assert!(!reply.ics.contains("carol@secret.org"));
    assert!(reply.ics.contains("RECURRENCE-ID"));
    assert!(reply.ics.contains("PARTSTAT=TENTATIVE"));

    insta::assert_snapshot!("rfc5546_reply_single_occurrence", reply.ics);

    let email = build_imip_reply_email(&ImipReplyEmailRequest {
        reply: &reply,
        from: EmailAddress::new(Some("Mingeon"), "me@example.com"),
        response: RsvpStatus::Tentative,
        comment: None,
        in_reply_to: Some("<invite-1@acme.io>".to_string()),
        references: vec!["<invite-1@acme.io>".to_string()],
        message_id: Some("<reply-fixed-1@gpui-mail.example.com>".to_string()),
        date: stamp,
    })
    .expect("build rfc6047 imip email");

    assert_eq!(email.to[0].email, "organizer@acme.io");
    assert_eq!(email.subject, "Tentative: Q3 Architecture Review");
    assert_eq!(
        email.rfc_message_id,
        "<reply-fixed-1@gpui-mail.example.com>"
    );

    let raw_str = String::from_utf8(email.raw_rfc5322.clone()).expect("utf8 mime");
    let raw_lower = raw_str.to_ascii_lowercase();
    assert!(
        raw_lower.contains("content-type: text/calendar;")
            && (raw_lower.contains("method=\"reply\"") || raw_lower.contains("method=reply"))
            && (raw_lower.contains("charset=\"utf-8\"") || raw_lower.contains("charset=utf-8")),
        "expected RFC 6047 text/calendar; method=REPLY; charset=UTF-8 header in:\n{raw_str}"
    );
    assert!(raw_str.contains("invite.ics"));

    let parsed_mime = parse_mime_message(&email.raw_rfc5322).expect("parse generated imip mime");
    assert_eq!(parsed_mime.to[0].email, "organizer@acme.io");
    assert!(
        parsed_mime
            .text_plain
            .as_deref()
            .unwrap_or("")
            .contains("Tentative")
    );
    assert!(
        parsed_mime
            .calendar_parts
            .iter()
            .any(|p| p.method == Some(ItipMethod::Reply) && p.raw_ics.contains("RECURRENCE-ID"))
    );
    assert!(
        parsed_mime
            .attachments
            .iter()
            .any(|a| a.filename == "invite.ics" && a.is_calendar_invite)
    );
}

#[test]
fn inbound_itip_enforces_rfc5546_sequence_dtstamp_ordering_and_cancel_scopes() {
    let t1 = Utc.with_ymd_and_hms(2026, 4, 1, 10, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 4, 1, 10, 10, 0).unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 4, 1, 9, 50, 0).unwrap();
    let occ2 = Utc.with_ymd_and_hms(2026, 4, 17, 5, 0, 0).unwrap();
    let event_id = EventId::new_v7();

    let existing = vec![ExistingEventState {
        event_id: Some(event_id),
        uid: "sync-100@acme.io".to_string(),
        recurrence_id_utc: None,
        sequence: 2,
        // Revision 2 moved the event from 05:00 to 06:00.
        start_utc: Utc.with_ymd_and_hms(2026, 4, 10, 6, 0, 0).unwrap(),
        end_utc: Utc.with_ymd_and_hms(2026, 4, 10, 7, 0, 0).unwrap(),
        organizer_dtstamp_utc: Some(t1),
        status: EventStatus::Confirmed,
        attendees: vec![EventAttendee {
            event_id,
            email: "bob@acme.io".to_string(),
            display_name: Some("Bob".to_string()),
            is_organizer: false,
            is_self: false,
            partstat: RsvpStatus::Tentative,
            rsvp_requested: true,
            attendee_dtstamp_utc: Some(t1),
            comment: None,
        }],
    }];

    // 1. Stale SEQUENCE (1 < 2) REPLY is rejected even with newer DTSTAMP.
    let stale_seq_reply = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REPLY\r\n",
        "BEGIN:VEVENT\r\nUID:sync-100@acme.io\r\nSEQUENCE:1\r\nDTSTAMP:20260401T101000Z\r\n",
        "DTSTART:20260410T050000Z\r\nDTEND:20260410T060000Z\r\nSUMMARY:Sync\r\n",
        "ORGANIZER:mailto:org@acme.io\r\n",
        "ATTENDEE;PARTSTAT=ACCEPTED:mailto:bob@acme.io\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let actions = process_inbound_itip(stale_seq_reply, &existing).expect("process stale seq");
    assert!(matches!(
        actions.as_slice(),
        [ItipIngestAction::IgnoredStale { .. }]
    ));

    // A reply to revision 1 counts when that revision had the time the event has now.
    let same_time = stale_seq_reply
        .replace("T050000Z", "T060000Z")
        .replace("DTEND:20260410T060000Z", "DTEND:20260410T070000Z");
    let actions = process_inbound_itip(&same_time, &existing).expect("process reply");
    assert!(matches!(
        actions.as_slice(),
        [ItipIngestAction::UpdateAttendeePartstat { .. }]
    ));

    // 2. Same SEQUENCE (2 == 2) with OLDER DTSTAMP (t0 < t1) is rejected.
    let stale_ts_reply = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REPLY\r\n",
        "BEGIN:VEVENT\r\nUID:sync-100@acme.io\r\nSEQUENCE:2\r\nDTSTAMP:20260401T095000Z\r\n",
        "DTSTART:20260410T050000Z\r\nDTEND:20260410T060000Z\r\nSUMMARY:Sync\r\n",
        "ORGANIZER:mailto:org@acme.io\r\n",
        "ATTENDEE;PARTSTAT=DECLINED:mailto:bob@acme.io\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let actions = process_inbound_itip(stale_ts_reply, &existing).expect("process stale ts");
    assert!(matches!(
        actions.as_slice(),
        [ItipIngestAction::IgnoredStale { .. }]
    ));

    // 3. Same SEQUENCE (2 == 2) with NEWER DTSTAMP (t2 > t1) updates Bob's PARTSTAT!
    let newer_ts_reply = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REPLY\r\n",
        "BEGIN:VEVENT\r\nUID:sync-100@acme.io\r\nSEQUENCE:2\r\nDTSTAMP:20260401T101000Z\r\n",
        "DTSTART:20260410T050000Z\r\nDTEND:20260410T060000Z\r\nSUMMARY:Sync\r\n",
        "ORGANIZER:mailto:org@acme.io\r\n",
        "ATTENDEE;PARTSTAT=ACCEPTED:mailto:bob@acme.io\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let actions = process_inbound_itip(newer_ts_reply, &existing).expect("process newer ts");
    assert_eq!(actions.len(), 1);
    match &actions[0] {
        ItipIngestAction::UpdateAttendeePartstat {
            attendee_email,
            partstat,
            attendee_dtstamp_utc,
            ..
        } => {
            assert_eq!(attendee_email, "bob@acme.io");
            assert_eq!(*partstat, RsvpStatus::Accepted);
            assert_eq!(*attendee_dtstamp_utc, Some(t2));
        }
        other => panic!("expected UpdateAttendeePartstat, got {other:?}"),
    }

    // Applying the action mutates EventAttendee state cleanly.
    let mut ev = CalendarEvent {
        id: event_id,
        calendar_id: CalendarId::new_v7(),
        account_id: AccountId::new_v7(),
        remote_id_or_href: "/cal/sync-100.ics".to_string(),
        remote_etag: None,
        ical_uid: "sync-100@acme.io".to_string(),
        recurrence_id_utc: None,
        sequence: 2,
        summary: "Sync".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: Utc.with_ymd_and_hms(2026, 4, 10, 5, 0, 0).unwrap(),
        end_utc: Utc.with_ymd_and_hms(2026, 4, 10, 6, 0, 0).unwrap(),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: None,
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        organizer_dtstamp_utc: Some(t1),
        self_rsvp: None,
        raw_ics_relpath: None,
    };
    let mut attendees = existing[0].attendees.clone();
    assert!(apply_itip_action_to_event(
        &mut ev,
        &mut attendees,
        &actions[0]
    ));
    assert_eq!(attendees[0].partstat, RsvpStatus::Accepted);
    assert_eq!(attendees[0].attendee_dtstamp_utc, Some(t2));

    // 4. Higher SEQUENCE (3 > 2) REQUEST wins even if DTSTAMP is earlier than t1.
    let higher_seq_req = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\n",
        "BEGIN:VEVENT\r\nUID:sync-100@acme.io\r\nSEQUENCE:3\r\nDTSTAMP:20260401T095000Z\r\n",
        "DTSTART:20260410T070000Z\r\nDTEND:20260410T080000Z\r\nSUMMARY:Sync Rescheduled\r\n",
        "ORGANIZER:mailto:org@acme.io\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let req_actions = process_inbound_itip(higher_seq_req, &existing).expect("higher seq req");
    assert!(matches!(
        req_actions.as_slice(),
        [ItipIngestAction::UpsertRequest {
            sequence_advanced: true,
            ..
        }]
    ));

    // 5. METHOD:CANCEL for a single RECURRENCE-ID produces CancelOccurrence (leaves series intact).
    let cancel_single = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:CANCEL\r\n",
        "BEGIN:VEVENT\r\nUID:sync-100@acme.io\r\nSEQUENCE:3\r\nDTSTAMP:20260401T101000Z\r\n",
        "RECURRENCE-ID:20260417T050000Z\r\n",
        "DTSTART:20260417T050000Z\r\nDTEND:20260417T060000Z\r\nSUMMARY:Sync\r\n",
        "STATUS:CANCELLED\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let cancel_one = process_inbound_itip(cancel_single, &existing).expect("cancel single");
    match cancel_one.as_slice() {
        [
            ItipIngestAction::CancelOccurrence {
                recurrence_id_utc, ..
            },
        ] => {
            assert_eq!(*recurrence_id_utc, occ2);
        }
        other => panic!("expected CancelOccurrence, got {other:?}"),
    }

    // 6. METHOD:CANCEL without RECURRENCE-ID produces CancelSeries and marks event Cancelled.
    let cancel_all = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:CANCEL\r\n",
        "BEGIN:VEVENT\r\nUID:sync-100@acme.io\r\nSEQUENCE:3\r\nDTSTAMP:20260401T101000Z\r\n",
        "DTSTART:20260410T050000Z\r\nDTEND:20260410T060000Z\r\nSUMMARY:Sync\r\n",
        "STATUS:CANCELLED\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let cancel_series = process_inbound_itip(cancel_all, &existing).expect("cancel series");
    assert!(matches!(
        cancel_series.as_slice(),
        [ItipIngestAction::CancelSeries { sequence: 3, .. }]
    ));
    assert!(apply_itip_action_to_event(
        &mut ev,
        &mut attendees,
        &cancel_series[0]
    ));
    assert_eq!(ev.status, EventStatus::Cancelled);
    let _ = t0;
}

/// An organizer's calendar resource, edited the way the app edits it.
struct Organized {
    series: EventSeries,
    ics: String,
}

fn monday() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 4, 1, 0, 0).unwrap()
}

fn sent_at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 4, 20, 8, 30, 0).unwrap()
}

fn planning(guests: &[&str], rrule: Option<&str>) -> EventDraft {
    EventDraft {
        summary: "Planning".to_string(),
        description: "Bring numbers".to_string(),
        location: Some("Room 4".to_string()),
        conference_url: None,
        start_utc: monday(),
        end_utc: monday() + Duration::minutes(30),
        is_all_day: false,
        rrule: rrule.map(str::to_string),
        guests: guests
            .iter()
            .map(|email| EmailAddress::new(None::<String>, *email))
            .collect(),
        timezone: Tz::Asia__Seoul,
        self_address: EmailAddress::new(Some("Me"), "me@example.com"),
    }
}

impl Organized {
    fn create(draft: &EventDraft) -> (Self, Vec<GuestNotice>) {
        let ids = NewEventIds {
            event_id: EventId::new_v7(),
            calendar_id: CalendarId::new_v7(),
            account_id: AccountId::new_v7(),
        };
        let created = EventSeries::new_event(ids, draft, monday()).expect("valid draft");
        let mut organized = Self {
            series: EventSeries::default(),
            ics: String::new(),
        };
        let notices = organized.edit(|series| *series = created);
        (organized, notices)
    }

    fn edit(&mut self, change: impl FnOnce(&mut EventSeries)) -> Vec<GuestNotice> {
        let prior = self.series.clone().into_members();
        change(&mut self.series);
        self.save(CalendarSeriesChange {
            prior,
            pending: self.series.clone().into_members(),
        })
    }

    fn save(&mut self, change: CalendarSeriesChange) -> Vec<GuestNotice> {
        self.series = EventSeries::from_members(change.pending.clone());
        let identity = AttendeeIdentitySet::new("me@example.com");
        if change.pending.is_empty() {
            return guest_notices(&change, None, &identity, sent_at()).expect("notices");
        }
        self.ics =
            apply_series_change_to_ics(Some(&self.ics), &change, sent_at()).expect("save edit");
        guest_notices(&change, Some(&self.ics), &identity, sent_at()).expect("notices")
    }
}

fn recipients(notice: &GuestNotice) -> Vec<&str> {
    notice
        .recipients
        .iter()
        .map(|address| address.email.as_str())
        .collect()
}

fn only_event(notice: &GuestNotice, method: ItipMethod) -> ParsedIcalEvent {
    let mut parsed = parse_icalendar(&notice.ics).expect("valid iCalendar");
    assert_eq!(parsed.method, Some(method));
    assert_eq!(parsed.events.len(), 1, "{}", notice.ics);
    assert_eq!(parsed.events[0].dtstamp_utc, Some(sent_at()));
    parsed.events.remove(0)
}

fn partstat_of(event: &ParsedIcalEvent, email: &str) -> RsvpStatus {
    event
        .attendees
        .iter()
        .find(|attendee| attendee.email == email)
        .unwrap_or_else(|| panic!("{email} is not listed"))
        .partstat
}

#[test]
fn a_new_event_invites_every_guest_with_one_rfc6047_mail() {
    let (_, notices) = Organized::create(&planning(&["bob@acme.io", "carol@acme.io"], None));
    assert_eq!(notices.len(), 1);
    let invitation = &notices[0];
    assert_eq!(invitation.kind, GuestNoticeKind::Invitation);
    assert_eq!(recipients(invitation), ["bob@acme.io", "carol@acme.io"]);
    let event = only_event(invitation, ItipMethod::Request);
    assert_eq!(event.sequence, 0);
    assert_eq!(event.organizer.expect("organizer").email, "me@example.com");
    assert!(
        event
            .attendees
            .iter()
            .filter(|attendee| attendee.email != "me@example.com")
            .all(|guest| guest.rsvp_requested && guest.partstat == RsvpStatus::NeedsAction)
    );
    assert!(invitation.ics.contains("BEGIN:VTIMEZONE"));

    let email = build_guest_notice_email(
        invitation,
        &EmailAddress::new(Some("Me"), "me@example.com"),
        "<invite-1@pigeon.example.com>".to_string(),
        sent_at(),
    )
    .expect("build mail");
    let raw = String::from_utf8(email.raw_rfc5322.clone()).expect("ASCII mail");
    let raw = raw.to_ascii_lowercase();
    assert!(raw.contains("content-type: text/calendar;"));
    assert!(raw.contains("method=\"request\"") || raw.contains("method=request"));
    let mail = parse_mime_message(&email.raw_rfc5322).expect("parse mail");
    assert_eq!(mail.subject, "Invitation: Planning");
    assert_eq!(mail.to.len(), 2);
    assert_eq!(
        mail.rfc_message_id.as_deref(),
        Some("<invite-1@pigeon.example.com>")
    );
    let text = mail
        .text_plain
        .expect("text for people without a calendar app");
    assert!(
        text.contains("Monday, 4 May 2026, 10:00 to 10:30 (Asia/Seoul)"),
        "{text}"
    );
    assert!(text.contains("Room 4") && text.contains("Bring numbers"));
}

#[test]
fn an_update_asks_again_only_when_the_time_changed() {
    let guests = ["bob@acme.io"];
    let (mut organized, _) = Organized::create(&planning(&guests, None));
    organized.series = {
        let mut members = organized.series.clone().into_members();
        for attendee in &mut members[0].attendees {
            attendee.partstat = RsvpStatus::Accepted;
        }
        EventSeries::from_members(members)
    };
    organized.ics = organized
        .ics
        .replace("PARTSTAT=NEEDS-ACTION", "PARTSTAT=ACCEPTED");

    let mut renamed = planning(&guests, None);
    renamed.summary = "Planning, part 2".to_string();
    let notices = organized.edit(|series| {
        series
            .edit_series(None, &renamed, monday())
            .expect("rename");
    });
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].kind, GuestNoticeKind::Update);
    let event = only_event(&notices[0], ItipMethod::Request);
    assert_eq!((event.sequence, &event.summary), (1, &renamed.summary));
    assert_eq!(
        partstat_of(&event, "bob@acme.io"),
        RsvpStatus::Accepted,
        "a new title does not void an answer"
    );

    let mut later = renamed;
    later.start_utc += Duration::hours(2);
    later.end_utc += Duration::hours(2);
    let notices = organized.edit(|series| {
        series.edit_series(None, &later, monday()).expect("move");
    });
    let event = only_event(&notices[0], ItipMethod::Request);
    assert_eq!((event.sequence, event.start_utc), (2, later.start_utc));
    assert_eq!(partstat_of(&event, "bob@acme.io"), RsvpStatus::NeedsAction);
}

#[test]
fn a_request_keeps_vendor_data_but_not_the_alarms_or_the_server_bookkeeping() {
    let (mut organized, _) = Organized::create(&planning(&["bob@acme.io"], None));
    organized.ics = organized
        .ics
        .replace(
            "END:VEVENT",
            "X-VENDOR-ROOM:42\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\n\
             DESCRIPTION:Private note\r\nEND:VALARM\r\nEND:VEVENT",
        )
        .replace("ATTENDEE;", "ATTENDEE;SCHEDULE-STATUS=\"3.7\";");
    let mut moved = planning(&["bob@acme.io"], None);
    moved.end_utc += Duration::minutes(15);
    let notices = organized.edit(|series| {
        series.edit_series(None, &moved, monday()).expect("extend");
    });

    let request = &notices[0].ics;
    assert!(request.contains("X-VENDOR-ROOM:42"));
    assert!(!request.contains("VALARM") && !request.contains("Private note"));
    let vevent = request
        .split_once("BEGIN:VEVENT")
        .and_then(|(_, rest)| rest.split_once("END:VEVENT"))
        .expect("one VEVENT")
        .0;
    assert!(!vevent.contains("BEGIN:"), "nothing nested: {vevent}");
    assert!(!request.contains("SCHEDULE-STATUS"));
    for kept in ["X-VENDOR-ROOM:42", "Private note", "SCHEDULE-STATUS"] {
        assert!(organized.ics.contains(kept), "the resource keeps {kept}");
    }
}

#[test]
fn a_dropped_guest_gets_a_cancel_and_the_others_an_update() {
    let (mut organized, _) = Organized::create(&planning(&["bob@acme.io", "carol@acme.io"], None));
    let notices = organized.edit(|series| {
        series
            .edit_series(None, &planning(&["carol@acme.io"], None), monday())
            .expect("drop Bob");
    });
    assert_eq!(notices.len(), 2);
    let update = only_event(&notices[0], ItipMethod::Request);
    assert_eq!(recipients(&notices[0]), ["carol@acme.io"]);
    assert_eq!(update.sequence, 1);
    assert!(!notices[0].ics.contains("bob@acme.io"));

    assert_eq!(notices[1].kind, GuestNoticeKind::Removal);
    assert_eq!(recipients(&notices[1]), ["bob@acme.io"]);
    let removal = only_event(&notices[1], ItipMethod::Cancel);
    assert_eq!(removal.sequence, 1);
    assert!(!notices[1].ics.contains("carol@acme.io"));
    assert!(
        !notices[1].ics.contains("STATUS:"),
        "RFC 5546 3.2.5: the event itself is not cancelled"
    );

    let notices = organized.edit(|series| {
        series
            .edit_series(None, &planning(&[], None), monday())
            .expect("drop Carol");
    });
    assert_eq!(notices.len(), 1);
    assert_eq!(recipients(&notices[0]), ["carol@acme.io"]);
    let removal = only_event(&notices[0], ItipMethod::Cancel);
    assert_eq!(
        removal.organizer.expect("organizer").email,
        "me@example.com"
    );
}

#[test]
fn single_occurrences_are_changed_restored_and_cancelled_by_recurrence_id() {
    let daily = planning(&["bob@acme.io"], Some("FREQ=DAILY;COUNT=5"));
    let (mut organized, _) = Organized::create(&daily);
    let tuesday = monday() + Duration::days(1);
    let before = organized.series.clone().into_members();

    let mut moved = daily.clone();
    moved.start_utc = tuesday + Duration::hours(3);
    moved.end_utc = moved.start_utc + Duration::minutes(30);
    let notices = organized.edit(|series| {
        series
            .edit_occurrence(tuesday, &moved, monday())
            .expect("move Tuesday");
    });
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].kind, GuestNoticeKind::Update);
    let event = only_event(&notices[0], ItipMethod::Request);
    assert_eq!(event.recurrence_id_utc, Some(tuesday));
    assert_eq!(event.start_utc, moved.start_utc);
    assert_eq!((event.sequence, event.rrule), (1, None));

    let undone = organized.save(CalendarSeriesChange {
        prior: organized.series.clone().into_members(),
        pending: before,
    });
    assert_eq!(undone.len(), 1);
    let event = only_event(&undone[0], ItipMethod::Request);
    assert_eq!(event.recurrence_id_utc, Some(tuesday));
    assert_eq!(event.start_utc, tuesday, "back to the time of the series");
    assert_eq!(event.sequence, 2, "newer than what the guest has");

    let notices = organized.edit(|series| {
        series
            .remove_occurrence(tuesday, monday())
            .expect("skip Tuesday");
    });
    assert_eq!(notices.len(), 1, "no update of the whole series");
    assert_eq!(notices[0].kind, GuestNoticeKind::Cancellation);
    let event = only_event(&notices[0], ItipMethod::Cancel);
    assert_eq!(event.recurrence_id_utc, Some(tuesday));
    assert_eq!(event.status, EventStatus::Cancelled);
}

#[test]
fn a_deleted_series_cancels_all_of_it_once_with_the_highest_sequence() {
    let daily = planning(&["bob@acme.io"], Some("FREQ=DAILY;COUNT=5"));
    let (mut organized, _) = Organized::create(&daily);
    let tuesday = monday() + Duration::days(1);
    organized.edit(|series| {
        let mut moved = daily.clone();
        moved
            .guests
            .push(EmailAddress::new(None::<String>, "dan@acme.io"));
        moved.start_utc = tuesday;
        moved.end_utc = tuesday + Duration::hours(1);
        series
            .edit_occurrence(tuesday, &moved, monday())
            .expect("add Dan on Tuesday");
    });

    let notices = organized.edit(|series| *series = EventSeries::default());
    assert_eq!(notices.len(), 2);
    for notice in &notices {
        let event = only_event(notice, ItipMethod::Cancel);
        assert_eq!((event.sequence, event.status), (2, EventStatus::Cancelled));
        let expected = match recipients(notice).as_slice() {
            ["bob@acme.io"] => None,
            ["dan@acme.io"] => Some(tuesday),
            other => panic!("unexpected recipients {other:?}"),
        };
        assert_eq!(event.recurrence_id_utc, expected);
    }
}

#[test]
fn only_the_organizer_writes_to_guests() {
    let mut elsewhere = planning(&["bob@acme.io"], None);
    elsewhere.self_address = EmailAddress::new(None::<String>, "someone.else@acme.io");
    let (mut organized, notices) = Organized::create(&elsewhere);
    assert!(notices.is_empty());
    assert!(
        organized
            .edit(|series| *series = EventSeries::default())
            .is_empty()
    );
    let (_, alone) = Organized::create(&planning(&[], None));
    assert!(alone.is_empty());
}

fn contains_nfd_hangul_jamo(text: &str) -> bool {
    text.chars().any(|c| ('\u{1100}'..='\u{11FF}').contains(&c))
}

#[test]
fn outgoing_ics_itip_and_imip_normalize_nfd_hangul_to_nfc_before_line_folding() {
    let nfd = |s: &str| -> String { s.nfd().collect() };
    let long_summary_nfc =
        "2026년 사업계획서 최종 검토 회의 - 전사 분기 목표 및 예산 배분 확정 논의";
    let description_nfc = "2026년 사업계획서 주요 안건을 논의합니다.\n세부 자료를 지참해 주세요.";
    let location_nfc = "서울 본사 9층 대회의실";
    let organizer_name_nfc = "김민건";
    let guest_name_nfc = "이수진";
    let comment_nfc = "참석 가능합니다. 2026년 사업계획서 확인했습니다.";

    let cal_id = CalendarId::new_v7();
    let acc_id = AccountId::new_v7();
    let start = Utc.with_ymd_and_hms(2026, 12, 29, 5, 0, 0).unwrap();
    let end = start + Duration::hours(1);
    let stamp = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();

    let event = CalendarEvent {
        id: EventId::new_v7(),
        calendar_id: cal_id,
        account_id: acc_id,
        remote_id_or_href: "/cal/nfc-test.ics".to_string(),
        remote_etag: None,
        ical_uid: "nfc-calendar-test@acme.io".to_string(),
        recurrence_id_utc: None,
        sequence: 1,
        summary: nfd(long_summary_nfc),
        description: nfd(description_nfc),
        location: Some(nfd(location_nfc)),
        conference_url: None,
        start_utc: start,
        end_utc: end,
        timezone_iana: "Asia/Seoul".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: None,
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: Some(EmailAddress::new(
            Some(nfd(organizer_name_nfc)),
            "min@acme.io",
        )),
        organizer_dtstamp_utc: Some(stamp),
        self_rsvp: Some(RsvpStatus::Accepted),
        raw_ics_relpath: None,
    };
    let attendees = vec![EventAttendee {
        event_id: event.id,
        email: "sujin@acme.io".to_string(),
        display_name: Some(nfd(guest_name_nfc)),
        is_organizer: false,
        is_self: false,
        partstat: RsvpStatus::NeedsAction,
        rsvp_requested: true,
        attendee_dtstamp_utc: None,
        comment: None,
    }];

    let upserted_ics =
        upsert_event_into_ics(None, &event, &attendees, stamp).expect("upsert event to ics");
    assert!(!contains_nfd_hangul_jamo(&upserted_ics), "{upserted_ics}");
    let parsed_upserted = parse_icalendar(&upserted_ics).expect("reparse upserted ics");
    let ev = &parsed_upserted.events[0];
    assert_eq!(ev.summary, long_summary_nfc);
    assert_eq!(ev.description, description_nfc);
    assert_eq!(ev.location.as_deref(), Some(location_nfc));
    assert_eq!(
        ev.organizer.as_ref().and_then(|o| o.name.as_deref()),
        Some(organizer_name_nfc)
    );
    assert_eq!(
        ev.attendees[0].display_name.as_deref(),
        Some(guest_name_nfc)
    );

    let change = CalendarSeriesChange {
        prior: Vec::new(),
        pending: vec![pigeon_core::model::CalendarSeriesMember {
            event: event.clone(),
            attendees: attendees.clone(),
        }],
    };
    let saved_ics =
        apply_series_change_to_ics(None, &change, stamp).expect("apply series change to ics");
    assert!(!contains_nfd_hangul_jamo(&saved_ics), "{saved_ics}");

    let organizer_identity =
        AttendeeIdentitySet::new("min@acme.io").with_display_name(Some(nfd(organizer_name_nfc)));
    let notices =
        guest_notices(&change, Some(&saved_ics), &organizer_identity, stamp).expect("notices");
    assert_eq!(notices.len(), 1);
    assert!(!contains_nfd_hangul_jamo(&notices[0].ics));
    assert_eq!(
        notices[0].recipients[0].name.as_deref(),
        Some(guest_name_nfc)
    );

    let notice_email = build_guest_notice_email(
        &notices[0],
        &EmailAddress::new(Some(nfd(organizer_name_nfc)), "min@acme.io"),
        "<notice-nfc@acme.io>".to_string(),
        stamp,
    )
    .expect("build guest notice email");
    assert!(!contains_nfd_hangul_jamo(&notice_email.subject));
    assert!(!contains_nfd_hangul_jamo(&notice_email.text_plain));
    assert!(notice_email.subject.contains("2026년 사업계획서"));
    assert!(notice_email.text_plain.contains(location_nfc));

    let parsed_notice_mime =
        parse_mime_message(&notice_email.raw_rfc5322).expect("parse notice mime");
    assert!(!contains_nfd_hangul_jamo(&parsed_notice_mime.subject));
    assert_eq!(
        parsed_notice_mime.from[0].name.as_deref(),
        Some(organizer_name_nfc)
    );
    assert_eq!(
        parsed_notice_mime.to[0].name.as_deref(),
        Some(guest_name_nfc)
    );
    assert!(!contains_nfd_hangul_jamo(
        parsed_notice_mime.text_plain.as_deref().unwrap()
    ));
    assert!(!contains_nfd_hangul_jamo(
        &parsed_notice_mime.calendar_parts[0].raw_ics
    ));
    let invite_attachment = parsed_notice_mime
        .attachments
        .iter()
        .find(|a| a.filename == "invite.ics")
        .expect("invite.ics attachment");
    let attached_ics = std::str::from_utf8(&invite_attachment.bytes).expect("utf8 ics");
    assert!(!contains_nfd_hangul_jamo(attached_ics));

    let raw_nfd_invite = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:nfd-reply@acme.io\r\nSEQUENCE:1\r\nDTSTAMP:20261228T090000Z\r\nDTSTART:20261229T050000Z\r\nDTEND:20261229T060000Z\r\nSUMMARY:{}\r\nORGANIZER;CN=\"{}\":mailto:min@acme.io\r\nATTENDEE;CN=\"{}\";PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:sujin@acme.io\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        nfd(long_summary_nfc),
        nfd(organizer_name_nfc),
        nfd(guest_name_nfc),
    );
    let guest_identity =
        AttendeeIdentitySet::new("sujin@acme.io").with_display_name(Some(nfd(guest_name_nfc)));
    let reply = build_itip_reply(&ItipReplyRequest {
        source_ics: &raw_nfd_invite,
        identity: &guest_identity,
        scope: RecurrenceScope::EntireSeries,
        response: RsvpStatus::Accepted,
        comment: Some(&nfd(comment_nfc)),
        dtstamp_utc: stamp,
        prodid: None,
    })
    .expect("build itip reply");

    assert_eq!(reply.summary, long_summary_nfc);
    assert_eq!(reply.organizer.name.as_deref(), Some(organizer_name_nfc));
    assert!(!contains_nfd_hangul_jamo(&reply.ics), "{}", reply.ics);

    let reply_email = build_imip_reply_email(&ImipReplyEmailRequest {
        reply: &reply,
        from: EmailAddress::new(Some(nfd(guest_name_nfc)), "sujin@acme.io"),
        response: RsvpStatus::Accepted,
        comment: Some(&nfd(comment_nfc)),
        in_reply_to: None,
        references: Vec::new(),
        message_id: Some("<reply-nfc@acme.io>".to_string()),
        date: stamp,
    })
    .expect("build imip reply email");

    assert!(!contains_nfd_hangul_jamo(&reply_email.subject));
    assert!(!contains_nfd_hangul_jamo(&reply_email.text_plain));
    assert!(reply_email.subject.contains("2026년 사업계획서"));
    assert!(reply_email.text_plain.contains(comment_nfc));

    let parsed_reply_mime = parse_mime_message(&reply_email.raw_rfc5322).expect("parse reply mime");
    assert!(!contains_nfd_hangul_jamo(&parsed_reply_mime.subject));
    assert_eq!(
        parsed_reply_mime.from[0].name.as_deref(),
        Some(guest_name_nfc)
    );
    assert_eq!(
        parsed_reply_mime.to[0].name.as_deref(),
        Some(organizer_name_nfc)
    );
    assert!(!contains_nfd_hangul_jamo(
        &parsed_reply_mime.calendar_parts[0].raw_ics
    ));
}

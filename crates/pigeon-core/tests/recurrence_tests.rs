use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use pigeon_core::ical::{Tz, expand_events_in_window, parse_icalendar};
use pigeon_core::itip::apply_series_change_to_ics;
use pigeon_core::model::{
    AccountId, CalendarEvent, CalendarId, CalendarSeriesChange, CalendarSeriesMember, EmailAddress,
    EventId, EventStatus, RsvpStatus,
};
use pigeon_core::recurrence::{
    EventDraft, EventSeries, NewEventIds, OccurrenceWindow, SeriesError,
};

const NEW_YORK: Tz = Tz::America__New_York;

fn local(tz: Tz, date: (i32, u32, u32), time: (u32, u32)) -> DateTime<Utc> {
    tz.with_ymd_and_hms(date.0, date.1, date.2, time.0, time.1, 0)
        .single()
        .expect("unambiguous local time")
        .with_timezone(&Utc)
}

fn midnight(year: i32, month: u32, day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, 0, 0, 0)
        .single()
        .expect("valid date")
}

fn now() -> DateTime<Utc> {
    midnight(2026, 1, 1)
}

fn draft(start: DateTime<Utc>, minutes: i64, rrule: Option<&str>, timezone: Tz) -> EventDraft {
    EventDraft {
        summary: "Standup".to_string(),
        description: "Daily sync".to_string(),
        location: Some("Room 4".to_string()),
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::minutes(minutes),
        is_all_day: false,
        rrule: rrule.map(str::to_string),
        guests: Vec::new(),
        timezone,
        self_address: EmailAddress::new(Some("Me"), "me@example.com"),
    }
}

fn series(draft: &EventDraft) -> EventSeries {
    let ids = NewEventIds {
        event_id: EventId::new_v7(),
        calendar_id: CalendarId::new_v7(),
        account_id: AccountId::new_v7(),
    };
    EventSeries::new_event(ids, draft, now()).expect("valid draft")
}

/// The draft the editor opens with for one occurrence.
fn opened(series: &EventSeries, recurrence_id: DateTime<Utc>, timezone: Tz) -> EventDraft {
    let shown = series
        .occurrence(Some(recurrence_id))
        .expect("occurrence exists")
        .event;
    let rrule = series
        .members()
        .next()
        .and_then(|master| master.event.rrule.clone());
    EventDraft {
        summary: shown.summary,
        description: shown.description,
        location: shown.location,
        conference_url: shown.conference_url,
        start_utc: shown.start_utc,
        end_utc: shown.end_utc,
        is_all_day: shown.is_all_day,
        rrule,
        guests: Vec::new(),
        timezone,
        self_address: EmailAddress::new(Some("Me"), "me@example.com"),
    }
}

fn moved(mut draft: EventDraft, by: Duration) -> EventDraft {
    draft.start_utc += by;
    draft.end_utc += by;
    draft
}

fn window(tz: Tz) -> OccurrenceWindow {
    OccurrenceWindow {
        start: midnight(2025, 6, 1),
        end: midnight(2027, 6, 1),
        display_tz: tz,
    }
}

fn starts(series: &EventSeries, tz: Tz, count: usize) -> Vec<String> {
    series
        .occurrences(&window(tz))
        .expect("series expands")
        .into_iter()
        .take(count)
        .map(|occurrence| {
            occurrence
                .occurrence_start
                .with_timezone(&tz)
                .format("%a %m-%d %H:%M")
                .to_string()
        })
        .collect()
}

fn master(series: &EventSeries) -> CalendarEvent {
    series
        .members()
        .next()
        .expect("series has a master")
        .event
        .clone()
}

#[test]
fn editing_one_occurrence_leaves_its_siblings_alone() {
    let first = local(NEW_YORK, (2026, 3, 2), (9, 0));
    let mut series = series(&draft(first, 30, Some("FREQ=DAILY;COUNT=4"), NEW_YORK));
    let second = first + Duration::days(1);
    let mut edit = moved(opened(&series, second, NEW_YORK), Duration::hours(5));
    edit.summary = "Standup (late)".to_string();
    series
        .edit_occurrence(second, &edit, now())
        .expect("edit one occurrence");

    assert_eq!(
        starts(&series, NEW_YORK, 9),
        [
            "Mon 03-02 09:00",
            "Tue 03-03 14:00",
            "Wed 03-04 09:00",
            "Thu 03-05 09:00"
        ]
    );
    let summaries: Vec<String> = series
        .members()
        .map(|member| member.event.summary.clone())
        .collect();
    assert_eq!(summaries, ["Standup", "Standup (late)"]);

    series
        .edit_occurrence(second, &moved(edit, Duration::hours(1)), now())
        .expect("edit the same occurrence again");
    assert_eq!(
        series.members().count(),
        2,
        "the override is updated in place"
    );
    assert_eq!(starts(&series, NEW_YORK, 9)[1], "Tue 03-03 15:00");
}

#[test]
fn removing_occurrences_excludes_only_those_dates() {
    let first = local(NEW_YORK, (2026, 3, 2), (9, 0));
    let mut series = series(&draft(first, 30, Some("FREQ=DAILY;COUNT=3"), NEW_YORK));
    let second = first + Duration::days(1);
    let edit = moved(opened(&series, second, NEW_YORK), Duration::hours(5));
    series.edit_occurrence(second, &edit, now()).expect("edit");
    series.remove_occurrence(second, now()).expect("remove");

    assert_eq!(
        starts(&series, NEW_YORK, 9),
        ["Mon 03-02 09:00", "Wed 03-04 09:00"]
    );
    assert_eq!(master(&series).exdates_utc, [second]);
    assert_eq!(series.members().count(), 1, "the detached override is gone");
    assert!(matches!(
        series.remove_occurrence(second, now()),
        Err(SeriesError::OccurrenceNotFound)
    ));

    series
        .remove_occurrence(first, now())
        .expect("remove first");
    series
        .remove_occurrence(first + Duration::days(2), now())
        .expect("remove last");
    assert!(
        series.is_empty(),
        "a series without occurrences is a deleted event"
    );
}

#[test]
fn moving_the_series_from_a_summer_occurrence_keeps_the_winter_start_date() {
    let january = local(NEW_YORK, (2026, 1, 5), (9, 0));
    let mut series = series(&draft(january, 30, Some("FREQ=WEEKLY"), NEW_YORK));
    let july = local(NEW_YORK, (2026, 7, 6), (9, 0));
    let mut edit = moved(opened(&series, july, NEW_YORK), Duration::minutes(90));
    edit.end_utc += Duration::minutes(15);
    series
        .edit_series(Some(july), &edit, now())
        .expect("move series");

    let moved_master = master(&series);
    assert_eq!(
        moved_master.start_utc,
        local(NEW_YORK, (2026, 1, 5), (10, 30))
    );
    assert_eq!(
        moved_master.end_utc,
        local(NEW_YORK, (2026, 1, 5), (11, 15))
    );
    let all = series.occurrences(&window(NEW_YORK)).expect("expand");
    assert!(all.iter().all(|occurrence| {
        occurrence
            .occurrence_start
            .with_timezone(&NEW_YORK)
            .format("%a %H:%M")
            .to_string()
            == "Mon 10:30"
    }));
}

#[test]
fn moving_the_series_to_another_day_moves_its_weekdays() {
    let monday = local(NEW_YORK, (2026, 3, 2), (9, 0));
    let mut weekly = series(&draft(
        monday,
        30,
        Some("FREQ=WEEKLY;BYDAY=MO,WE;UNTIL=20260311T140000Z"),
        NEW_YORK,
    ));
    let wednesday = local(NEW_YORK, (2026, 3, 11), (9, 0));
    let edit = moved(opened(&weekly, wednesday, NEW_YORK), Duration::days(1));
    weekly
        .edit_series(Some(wednesday), &edit, now())
        .expect("move by a day");
    assert_eq!(
        starts(&weekly, NEW_YORK, 9),
        [
            "Tue 03-03 09:00",
            "Thu 03-05 09:00",
            "Tue 03-10 09:00",
            "Thu 03-12 09:00"
        ],
        "UNTIL moves too, so no occurrence is lost"
    );

    let mut biweekly = series(&draft(
        monday,
        30,
        Some("FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,SU"),
        NEW_YORK,
    ));
    let edit = moved(opened(&biweekly, monday, NEW_YORK), Duration::days(1));
    biweekly
        .edit_series(Some(monday), &edit, now())
        .expect("move by a day");
    assert_eq!(
        starts(&biweekly, NEW_YORK, 4),
        [
            "Tue 03-03 09:00",
            "Mon 03-09 09:00",
            "Tue 03-17 09:00",
            "Mon 03-23 09:00"
        ],
        "Sunday becomes the Monday right after it"
    );
}

#[test]
fn second_monday_becomes_second_tuesday_with_its_exceptions() {
    let january = local(NEW_YORK, (2026, 1, 12), (9, 0));
    let mut series = series(&draft(
        january,
        60,
        Some("FREQ=MONTHLY;BYDAY=2MO"),
        NEW_YORK,
    ));
    let september = local(NEW_YORK, (2026, 9, 14), (9, 0));
    series
        .remove_occurrence(september, now())
        .expect("skip September");

    let february = local(NEW_YORK, (2026, 2, 9), (9, 0));
    let edit = moved(opened(&series, february, NEW_YORK), Duration::days(1));
    series
        .edit_series(Some(february), &edit, now())
        .expect("move to Tuesday");

    let all = starts(&series, NEW_YORK, 9);
    assert_eq!(all[..2], ["Tue 01-13 09:00", "Tue 02-10 09:00"]);
    assert_eq!(
        all[7..],
        ["Tue 08-11 09:00", "Tue 10-13 09:00"],
        "September stays skipped"
    );
}

#[test]
fn a_rule_that_cannot_follow_the_move_is_refused() {
    let friday = local(NEW_YORK, (2026, 1, 30), (9, 0));
    let rule = "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1";
    let mut series = series(&draft(friday, 60, Some(rule), NEW_YORK));
    let before = series.clone();
    let edit = moved(opened(&series, friday, NEW_YORK), Duration::days(-1));
    assert!(matches!(
        series.clone().edit_series(Some(friday), &edit, now()),
        Err(SeriesError::UnsupportedShift)
    ));

    let later = moved(opened(&before, friday, NEW_YORK), Duration::hours(1));
    series
        .edit_series(Some(friday), &later, now())
        .expect("the time of day can still change");
    assert_eq!(master(&series).rrule.as_deref(), Some(rule));
}

#[test]
fn customized_occurrences_keep_what_the_user_customized() {
    let first = local(NEW_YORK, (2026, 3, 9), (9, 0));
    let mut series = series(&draft(first, 30, Some("FREQ=DAILY;COUNT=4"), NEW_YORK));
    let day = |offset| first + Duration::days(offset);

    let mut renamed = opened(&series, day(1), NEW_YORK);
    renamed.summary = "Demo day".to_string();
    series
        .edit_occurrence(day(1), &renamed, now())
        .expect("rename one");
    let rescheduled = moved(opened(&series, day(2), NEW_YORK), Duration::hours(6));
    series
        .edit_occurrence(day(2), &rescheduled, now())
        .expect("move one");

    let mut edit = moved(opened(&series, day(3), NEW_YORK), Duration::hours(1));
    edit.summary = "Sync".to_string();
    series
        .edit_series(Some(day(3)), &edit, now())
        .expect("edit all");

    assert_eq!(
        starts(&series, NEW_YORK, 9),
        [
            "Mon 03-09 10:00",
            "Tue 03-10 10:00",
            "Wed 03-11 15:00",
            "Thu 03-12 10:00"
        ]
    );
    let summary = |recurrence_id: DateTime<Utc>| {
        series
            .occurrence(Some(recurrence_id + Duration::hours(1)))
            .expect("occurrence")
            .event
            .summary
    };
    assert_eq!(summary(day(1)), "Demo day");
    assert_eq!(summary(day(2)), "Sync");
}

#[test]
fn editing_all_events_from_a_customized_occurrence_applies_only_what_changed() {
    let first = local(NEW_YORK, (2026, 3, 9), (9, 0));
    let mut series = series(&draft(first, 30, Some("FREQ=DAILY;COUNT=3"), NEW_YORK));
    let second = first + Duration::days(1);
    let mut custom = moved(opened(&series, second, NEW_YORK), Duration::hours(4));
    custom.summary = "Demo day".to_string();
    series
        .edit_occurrence(second, &custom, now())
        .expect("customize");

    let mut edit = opened(&series, second, NEW_YORK);
    edit.location = Some("Room 9".to_string());
    series
        .edit_series(Some(second), &edit, now())
        .expect("edit all");

    assert_eq!(master(&series).summary, "Standup");
    assert_eq!(master(&series).location.as_deref(), Some("Room 9"));
    assert_eq!(
        starts(&series, NEW_YORK, 9),
        ["Mon 03-09 09:00", "Tue 03-10 13:00", "Wed 03-11 09:00"]
    );
}

#[test]
fn a_series_can_become_all_day_and_timed_again() {
    let seoul = Tz::Asia__Seoul;
    let first = local(seoul, (2026, 3, 2), (8, 0));
    let mut series = series(&draft(
        first,
        30,
        Some("FREQ=WEEKLY;BYDAY=MO;UNTIL=20260322T230000Z"),
        seoul,
    ));
    let second = first + Duration::weeks(1);
    series.remove_occurrence(second, now()).expect("skip one");

    let third = first + Duration::weeks(2);
    let mut all_day = opened(&series, third, seoul);
    all_day.is_all_day = true;
    all_day.start_utc = midnight(2026, 3, 16);
    all_day.end_utc = midnight(2026, 3, 18);
    series
        .edit_series(Some(third), &all_day, now())
        .expect("to all day");
    assert_eq!(
        starts(&series, seoul, 9),
        ["Mon 03-02 00:00", "Mon 03-16 00:00", "Mon 03-23 00:00"]
    );
    assert_eq!(
        master(&series).all_day_end_date,
        NaiveDate::from_ymd_opt(2026, 3, 4)
    );

    let mut timed = opened(&series, midnight(2026, 3, 16), seoul);
    timed.is_all_day = false;
    timed.start_utc = local(seoul, (2026, 3, 16), (19, 0));
    timed.end_utc = local(seoul, (2026, 3, 16), (20, 0));
    series
        .edit_series(Some(midnight(2026, 3, 16)), &timed, now())
        .expect("back to timed");
    assert_eq!(
        starts(&series, seoul, 9),
        ["Mon 03-02 19:00", "Mon 03-16 19:00", "Mon 03-23 19:00"]
    );
}

#[test]
fn changing_the_rule_drops_exceptions_that_no_longer_fit() {
    let monday = local(NEW_YORK, (2026, 3, 9), (9, 0));
    let mut series = series(&draft(monday, 30, Some("FREQ=DAILY"), NEW_YORK));
    let day = |offset| monday + Duration::days(offset);
    for offset in [1, 7] {
        let edit = moved(opened(&series, day(offset), NEW_YORK), Duration::hours(2));
        series
            .edit_occurrence(day(offset), &edit, now())
            .expect("edit");
    }
    let mut weekly = opened(&series, day(3), NEW_YORK);
    weekly.rrule = Some("FREQ=WEEKLY".to_string());
    series
        .edit_series(Some(day(3)), &weekly, now())
        .expect("weekly");
    assert_eq!(
        starts(&series, NEW_YORK, 3),
        ["Mon 03-09 09:00", "Mon 03-16 11:00", "Mon 03-23 09:00"]
    );

    let mut single = opened(&series, day(14), NEW_YORK);
    single.rrule = None;
    series
        .edit_series(Some(day(14)), &single, now())
        .expect("stop repeating");
    assert_eq!(
        starts(&series, NEW_YORK, 9),
        ["Mon 03-23 09:00"],
        "the event the user was looking at is the one that stays"
    );
}

#[test]
fn utc_events_take_the_local_zone_when_they_start_repeating() {
    let start = local(NEW_YORK, (2026, 3, 2), (9, 0));
    let mut series = series(&draft(start, 30, None, Tz::UTC));
    let mut edit = opened(&series, start, NEW_YORK);
    edit.rrule = Some("FREQ=WEEKLY;COUNT=2".to_string());
    series
        .edit_series(None, &edit, now())
        .expect("repeat weekly");
    assert_eq!(
        starts(&series, NEW_YORK, 9),
        ["Mon 03-02 09:00", "Mon 03-09 09:00"],
        "9:00 stays 9:00 after the March 8 clock change"
    );
}

#[test]
fn guests_make_the_account_the_organizer() {
    let start = local(NEW_YORK, (2026, 3, 2), (9, 0));
    let mut with_guest = draft(start, 30, None, NEW_YORK);
    with_guest.guests = vec![EmailAddress::new(Some("Jisu"), "Jisu@Example.com")];
    let mut series = series(&with_guest);
    let member = series.members().next().expect("master").clone();
    assert_eq!(
        member.event.organizer.map(|o| o.email),
        Some("me@example.com".to_string())
    );
    let roles: Vec<_> = member
        .attendees
        .iter()
        .map(|a| (a.email.as_str(), a.is_organizer, a.partstat))
        .collect();
    assert_eq!(
        roles,
        [
            ("me@example.com", true, RsvpStatus::Accepted),
            ("jisu@example.com", false, RsvpStatus::NeedsAction),
        ]
    );

    series
        .edit_series(None, &draft(start, 30, None, NEW_YORK), now())
        .expect("remove the guest");
    let member = series.members().next().expect("master");
    assert!(member.attendees.is_empty() && member.event.organizer.is_none());
}

const RESOURCE: &str = concat!(
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Example//EN\r\n",
    "BEGIN:VTIMEZONE\r\nTZID:Eastern Standard Time\r\n",
    "BEGIN:STANDARD\r\nDTSTART:16011104T020000\r\nRRULE:FREQ=YEARLY;BYDAY=1SU;BYMONTH=11\r\n",
    "TZOFFSETFROM:-0400\r\nTZOFFSETTO:-0500\r\nEND:STANDARD\r\n",
    "BEGIN:DAYLIGHT\r\nDTSTART:16010311T020000\r\nRRULE:FREQ=YEARLY;BYDAY=2SU;BYMONTH=3\r\n",
    "TZOFFSETFROM:-0500\r\nTZOFFSETTO:-0400\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\n",
    "BEGIN:VEVENT\r\nUID:standup@acme.dev\r\nSEQUENCE:3\r\nSUMMARY:Standup\r\n",
    "DTSTART;TZID=Eastern Standard Time:20260302T090000\r\n",
    "DTEND;TZID=Eastern Standard Time:20260302T093000\r\n",
    "RRULE:FREQ=DAILY;COUNT=5\r\nX-ROOM-CODE:4F-12\r\n",
    "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\n",
    "END:VEVENT\r\nEND:VCALENDAR\r\n",
);

fn members_of(raw: &str, known: &[CalendarSeriesMember]) -> Vec<CalendarSeriesMember> {
    let ids = NewEventIds {
        event_id: EventId::new_v7(),
        calendar_id: known
            .first()
            .map_or_else(CalendarId::new_v7, |m| m.event.calendar_id),
        account_id: known
            .first()
            .map_or_else(AccountId::new_v7, |m| m.event.account_id),
    };
    parse_icalendar(raw)
        .expect("valid resource")
        .events
        .into_iter()
        .map(|parsed| CalendarSeriesMember {
            event: CalendarEvent {
                id: known
                    .iter()
                    .find(|member| member.event.recurrence_id_utc == parsed.recurrence_id_utc)
                    .map_or_else(EventId::new_v7, |member| member.event.id),
                calendar_id: ids.calendar_id,
                account_id: ids.account_id,
                remote_id_or_href: "/cal/standup.ics".to_string(),
                remote_etag: None,
                ical_uid: parsed.uid,
                recurrence_id_utc: parsed.recurrence_id_utc,
                sequence: parsed.sequence,
                summary: parsed.summary,
                description: parsed.description,
                location: parsed.location,
                conference_url: parsed.conference_url,
                start_utc: parsed.start_utc,
                end_utc: parsed.end_utc,
                timezone_iana: parsed.timezone_iana,
                is_all_day: parsed.is_all_day,
                all_day_start_date: parsed.all_day_start_date,
                all_day_end_date: parsed.all_day_end_date,
                rrule: parsed.rrule,
                rdates_utc: parsed.rdates_utc,
                exdates_utc: parsed.exdates_utc,
                status: EventStatus::Confirmed,
                organizer: parsed.organizer,
                organizer_dtstamp_utc: parsed.dtstamp_utc,
                self_rsvp: None,
                raw_ics_relpath: None,
            },
            attendees: Vec::new(),
        })
        .collect()
}

fn expansion(members: &[CalendarSeriesMember]) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let events: Vec<CalendarEvent> = members.iter().map(|member| member.event.clone()).collect();
    let window = window(NEW_YORK);
    expand_events_in_window(&events, window.start, window.end, window.display_tz)
        .expect("expand")
        .into_iter()
        .map(|occurrence| (occurrence.occurrence_start, occurrence.occurrence_end))
        .collect()
}

/// Applies `edit` to the model and to the resource, and checks that both agree.
fn edit_resource(
    raw: &str,
    prior: Vec<CalendarSeriesMember>,
    edit: impl FnOnce(&mut EventSeries),
) -> (String, Vec<CalendarSeriesMember>) {
    let mut series = EventSeries::from_members(prior.clone());
    edit(&mut series);
    let change = CalendarSeriesChange {
        prior,
        pending: series.into_members(),
    };
    let patched = apply_series_change_to_ics(Some(raw), &change, now()).expect("patch resource");
    let reread = members_of(&patched, &change.pending);
    assert_eq!(expansion(&reread), expansion(&change.pending), "{patched}");
    (patched, change.pending)
}

fn has_line(raw: &str, line: &str) -> bool {
    raw.lines().any(|written| written.replace('"', "") == line)
}

#[test]
fn single_occurrence_edits_reach_the_resource_losslessly() {
    let prior = members_of(RESOURCE, &[]);
    let day = |offset| local(NEW_YORK, (2026, 3, 2), (9, 0)) + Duration::days(offset);

    let (deleted, members) = edit_resource(RESOURCE, prior, |series| {
        series.remove_occurrence(day(1), now()).expect("delete one")
    });
    assert!(has_line(
        &deleted,
        "EXDATE;TZID=Eastern Standard Time:20260303T090000"
    ));
    assert!(has_line(&deleted, "SEQUENCE:4"));

    let (moved_one, members) = edit_resource(&deleted, members, |series| {
        let edit = moved(opened(series, day(2), NEW_YORK), Duration::hours(3));
        series
            .edit_occurrence(day(2), &edit, now())
            .expect("move one");
    });
    assert!(has_line(
        &moved_one,
        "RECURRENCE-ID;TZID=Eastern Standard Time:20260304T090000"
    ));
    assert!(has_line(
        &moved_one,
        "DTSTART;TZID=Eastern Standard Time:20260304T120000"
    ));
    assert_eq!(moved_one.matches("X-ROOM-CODE:4F-12").count(), 2);
    assert_eq!(moved_one.matches("BEGIN:VALARM").count(), 2);
    assert_eq!(moved_one.matches("BEGIN:VTIMEZONE").count(), 1);

    let (moved_all, members) = edit_resource(&moved_one, members, |series| {
        let mut edit = moved(opened(series, day(3), NEW_YORK), Duration::hours(1));
        edit.summary = "Sync".to_string();
        series
            .edit_series(Some(day(3)), &edit, now())
            .expect("move all");
    });
    assert!(has_line(
        &moved_all,
        "DTSTART;TZID=Eastern Standard Time:20260302T100000"
    ));
    assert!(has_line(
        &moved_all,
        "EXDATE;TZID=Eastern Standard Time:20260303T100000"
    ));
    assert!(has_line(
        &moved_all,
        "RECURRENCE-ID;TZID=Eastern Standard Time:20260304T100000"
    ));
    assert_eq!(moved_all.matches("EXDATE").count(), 1);
    assert_eq!(moved_all.matches("SUMMARY:Sync").count(), 2);

    let (deleted_override, _) = edit_resource(&moved_all, members, |series| {
        let recurrence_id = day(2) + Duration::hours(1);
        series
            .remove_occurrence(recurrence_id, now())
            .expect("delete the moved one")
    });
    assert_eq!(deleted_override.matches("BEGIN:VEVENT").count(), 1);
}

#[test]
fn a_new_repeating_event_carries_its_time_zone() {
    let start = local(NEW_YORK, (2026, 3, 2), (9, 0));
    let series = series(&draft(start, 30, Some("FREQ=WEEKLY"), NEW_YORK));
    let change = CalendarSeriesChange {
        prior: Vec::new(),
        pending: series.into_members(),
    };
    let raw = apply_series_change_to_ics(None, &change, now()).expect("serialize");
    assert!(raw.contains("DTSTART;TZID=America/New_York:20260302T090000\r\n"));
    assert!(raw.contains("RRULE:FREQ=WEEKLY\r\n"));
    assert!(raw.contains("BEGIN:VTIMEZONE\r\nTZID:America/New_York\r\n"));
    assert_eq!(
        expansion(&members_of(&raw, &change.pending)),
        expansion(&change.pending)
    );
}

#[test]
fn a_local_edit_merges_with_edits_made_on_another_device() {
    let prior = members_of(RESOURCE, &[]);
    let day = |offset| local(NEW_YORK, (2026, 3, 2), (9, 0)) + Duration::days(offset);
    let (from_phone, phone_members) = edit_resource(RESOURCE, prior.clone(), |series| {
        series
            .remove_occurrence(day(4), now())
            .expect("phone deletes Friday");
        let mut renamed = opened(series, day(0), NEW_YORK);
        renamed.summary = "Standup (new name)".to_string();
        series
            .edit_series(Some(day(0)), &renamed, now())
            .expect("phone renames");
        let edit = moved(opened(series, day(3), NEW_YORK), Duration::hours(2));
        series
            .edit_occurrence(day(3), &edit, now())
            .expect("phone moves Thursday");
    });

    let mut here = EventSeries::from_members(prior.clone());
    here.remove_occurrence(day(1), now())
        .expect("Mac deletes Tuesday");
    let change = CalendarSeriesChange {
        prior,
        pending: here.into_members(),
    };

    let merged = change.rebase(phone_members.clone());
    let sent = apply_series_change_to_ics(Some(&from_phone), &change, now()).expect("patch");
    let reread = members_of(&sent, &merged);
    for state in [&merged, &reread] {
        let shown = EventSeries::from_members(state.clone());
        assert_eq!(
            starts(&shown, NEW_YORK, 9),
            ["Mon 03-02 09:00", "Wed 03-04 09:00", "Thu 03-05 11:00"]
        );
        assert_eq!(master(&shown).summary, "Standup (new name)");
    }

    let undone = change.inverse().rebase(merged);
    assert_eq!(expansion(&undone), expansion(&phone_members));
}

//! Both backends have to agree on what a calendar edit does.

mod support;

use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use gpui::TestAppContext;
use pigeon_core::ical::AlarmTrigger;
use pigeon_core::model::{
    Account, AccountId, AccountSettings, Calendar, CalendarCapabilities, CalendarId,
    ProviderCapabilities, ProviderKind, RecurrenceScope, SyncCursor,
};
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::{CalendarSyncBatch, PimStore, StoreConfig};
use pigeon_ui::{
    CalendarEventCardVm, CalendarEventUpsertRequest, CalendarUndoReceipt, InMemoryDemoBackend,
    MailUiBackend, SqliteMailUiBackend,
};
use support::{Mailbox, ics_time};

/// Runs `check` against the demo backend and against a real store.
fn on_both_backends(check: impl Fn(&dyn MailUiBackend)) {
    check(&InMemoryDemoBackend::seeded());
    on_sqlite_backend(|backend| check(backend));
}

fn on_sqlite_backend(check: impl Fn(&SqliteMailUiBackend)) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _entered = runtime.enter();
    let dir = tempfile::tempdir().expect("tempdir");
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");
    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "me@example.com".to_string(),
            display_name: "Me".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("account");
    let calendars = ["work", "home"].map(|name| Calendar {
        id: CalendarId::new_v7(),
        account_id,
        remote_id_or_href: format!("/calendars/me/{name}/"),
        display_name: name.to_string(),
        color_hex: 0x3b82f6,
        timezone_iana: "UTC".to_string(),
        is_primary: name == "work",
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: None,
    });
    store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: calendars.to_vec(),
                ..CalendarSyncBatch::default()
            },
        )
        .expect("calendars");
    check(&SqliteMailUiBackend::new(store, runtime.handle().clone()));
}

/// 10:00 local time, some days from today.
fn morning(backend: &dyn MailUiBackend, days: i64) -> DateTime<Utc> {
    let tz = backend.display_timezone();
    let date = Utc::now().with_timezone(&tz).date_naive() + Duration::days(days);
    let time = NaiveTime::from_hms_opt(10, 0, 0).expect("valid time");
    tz.from_local_datetime(&date.and_time(time))
        .earliest()
        .expect("valid local time")
        .with_timezone(&Utc)
}

fn daily(backend: &dyn MailUiBackend) -> CalendarEventUpsertRequest {
    let calendar = backend.calendars().remove(0);
    let start = morning(backend, 1);
    CalendarEventUpsertRequest {
        account_id: calendar.account_id,
        calendar_id: calendar.id,
        existing: None,
        scope: RecurrenceScope::EntireSeries,
        summary: "Series".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::hours(1),
        is_all_day: false,
        rrule: Some("FREQ=DAILY".to_string()),
        guests: Vec::new(),
    }
}

fn save(backend: &dyn MailUiBackend, request: CalendarEventUpsertRequest) -> CalendarUndoReceipt {
    backend.upsert_calendar_event(request).expect("save event")
}

/// The occurrences of "Series" in the five days from tomorrow, plus one slack day.
fn listed(backend: &dyn MailUiBackend, from_day: i64) -> Vec<CalendarEventCardVm> {
    let start = morning(backend, from_day) - Duration::hours(2);
    backend
        .list_calendar_occurrences(start, start + Duration::days(5), true)
        .into_iter()
        .filter(|event| event.summary.starts_with("Series"))
        .collect()
}

fn edit_of(
    card: &CalendarEventCardVm,
    base: &CalendarEventUpsertRequest,
    scope: RecurrenceScope,
) -> CalendarEventUpsertRequest {
    CalendarEventUpsertRequest {
        existing: Some(card.event_ref()),
        scope,
        start_utc: card.start_utc,
        end_utc: card.end_utc,
        ..base.clone()
    }
}

#[test]
fn one_occurrence_changes_alone_and_undo_restores_it() {
    on_both_backends(|backend| {
        let base = daily(backend);
        save(backend, base.clone());
        let before = listed(backend, 1);
        assert_eq!(before.len(), 5);
        assert!(before.iter().all(|event| event.is_recurring));

        let second = before[1].clone();
        let recurrence_id_utc = second.recurrence_id_utc.expect("part of a series");
        let only_this = RecurrenceScope::SingleOccurrence { recurrence_id_utc };
        let mut edit = edit_of(&second, &base, only_this);
        edit.summary = "Series, moved".to_string();
        edit.start_utc += Duration::hours(3);
        edit.end_utc += Duration::hours(3);
        let receipt = save(backend, edit);

        let after = listed(backend, 1);
        let starts: Vec<_> = after.iter().map(|event| event.start_utc).collect();
        let mut expected: Vec<_> = before.iter().map(|event| event.start_utc).collect();
        expected[1] += Duration::hours(3);
        assert_eq!(starts, expected);
        assert_eq!(after[1].summary, "Series, moved");
        assert_eq!(after[1].recurrence_id_utc, Some(recurrence_id_utc));
        assert_eq!(after[1].rrule_text.as_deref(), Some("FREQ=DAILY"));

        backend
            .delete_calendar_event(&after[1].event_ref(), only_this)
            .expect("delete the moved occurrence");
        assert_eq!(listed(backend, 1).len(), 4);

        let deleted = backend
            .delete_calendar_event(&after[0].event_ref(), RecurrenceScope::EntireSeries)
            .expect("delete the series");
        assert!(listed(backend, 1).is_empty());
        backend.undo_calendar_change(&deleted).expect("undo delete");
        assert_eq!(listed(backend, 1).len(), 4);

        backend
            .undo_calendar_change(&receipt)
            .expect("undo the first edit too");
        assert!(
            listed(backend, 1)
                .iter()
                .all(|event| event.summary == "Series")
        );
    });
}

#[test]
fn the_series_moves_from_a_later_occurrence_and_keeps_its_first_day() {
    on_both_backends(|backend| {
        let base = daily(backend);
        save(backend, base.clone());
        let later = listed(backend, 1)[3].clone();
        let mut edit = edit_of(&later, &base, RecurrenceScope::EntireSeries);
        edit.start_utc += Duration::minutes(90);
        edit.end_utc += Duration::minutes(120);
        save(backend, edit);

        let after = listed(backend, 1);
        assert_eq!(after.len(), 5, "no occurrence is lost");
        assert_eq!(after[0].start_utc, base.start_utc + Duration::minutes(90));
        assert!(
            after
                .iter()
                .all(|event| event.end_utc - event.start_utc == Duration::minutes(90))
        );
    });
}

#[test]
fn an_edit_from_one_occurrence_on_leaves_the_earlier_ones_alone() {
    on_both_backends(|backend| {
        let base = CalendarEventUpsertRequest {
            rrule: Some("FREQ=DAILY;COUNT=5".to_string()),
            ..daily(backend)
        };
        save(backend, base.clone());
        let days = |events: &[CalendarEventCardVm]| -> Vec<(String, DateTime<Utc>)> {
            events
                .iter()
                .map(|event| (event.summary.clone(), event.start_utc))
                .collect()
        };
        let all = listed(backend, 1);
        let fourth = all[3].clone();
        let only_this = RecurrenceScope::SingleOccurrence {
            recurrence_id_utc: fourth.recurrence_id_utc.expect("part of a series"),
        };
        backend
            .delete_calendar_event(&fourth.event_ref(), only_this)
            .expect("remove one day");
        let before = listed(backend, 1);

        let second = before[1].clone();
        let mut edit = edit_of(&second, &base, RecurrenceScope::EntireSeries);
        edit.summary = "Series, later".to_string();
        edit.start_utc += Duration::hours(2);
        edit.end_utc += Duration::hours(2);
        let receipt = backend.change_following_events(edit).expect("change");
        let later = |index: usize| {
            let moved = all[index].start_utc + Duration::hours(2);
            ("Series, later".to_string(), moved)
        };
        assert_eq!(
            days(&listed(backend, 1)),
            [
                ("Series".to_string(), all[0].start_utc),
                later(1),
                later(2),
                later(4)
            ],
            "the removed day stays removed, and the series still ends after five days"
        );
        assert!(listed(backend, 6).is_empty());
        backend.undo_calendar_change(&receipt).expect("undo");
        assert_eq!(days(&listed(backend, 1)), days(&before));

        let ended = backend
            .delete_following_events(&second.event_ref())
            .expect("delete the rest");
        assert_eq!(days(&listed(backend, 1)), days(&before[..1]));
        backend.undo_calendar_change(&ended).expect("undo");
        assert_eq!(days(&listed(backend, 1)), days(&before));

        backend
            .delete_following_events(&before[0].event_ref())
            .expect("delete from the first on");
        assert!(listed(backend, 1).is_empty(), "that is the whole series");
    });
}

#[test]
fn an_event_moves_to_another_calendar_and_back() {
    on_both_backends(|backend| {
        let base = daily(backend);
        save(backend, base.clone());
        let target = backend.calendars().remove(1);
        let card = listed(backend, 1)[0].clone();
        let mut edit = edit_of(&card, &base, RecurrenceScope::EntireSeries);
        edit.account_id = target.account_id;
        edit.calendar_id = target.id;
        let receipt = save(backend, edit);

        let calendars_of = |events: Vec<CalendarEventCardVm>| {
            events
                .into_iter()
                .map(|event| event.calendar_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(calendars_of(listed(backend, 1)), vec![target.id; 5]);
        backend.undo_calendar_change(&receipt).expect("undo");
        assert_eq!(calendars_of(listed(backend, 1)), vec![base.calendar_id; 5]);
    });
}

#[test]
fn repeating_events_show_up_years_ahead_and_far_back() {
    on_both_backends(|backend| {
        let mut base = daily(backend);
        base.start_utc = morning(backend, -400);
        base.end_utc = base.start_utc + Duration::hours(1);
        save(backend, base);
        for day in [-300, 1, 900] {
            assert_eq!(listed(backend, day).len(), 5, "five days from day {day}");
        }
    });
}

#[test]
fn an_event_that_ends_before_it_starts_is_refused() {
    on_both_backends(|backend| {
        let mut request = daily(backend);
        request.end_utc = request.start_utc - Duration::minutes(5);
        assert!(backend.upsert_calendar_event(request).is_err());
        assert!(listed(backend, 1).is_empty());
    });
}

#[test]
fn a_calendar_that_becomes_read_only_takes_no_more_changes() {
    on_sqlite_backend(|backend| {
        let base = daily(backend);
        save(backend, base.clone());
        let before = listed(backend, 1);
        let store = backend.store();
        let mut calendar = store
            .get_calendar(base.calendar_id)
            .expect("read calendar")
            .expect("exists");
        calendar.is_writable = false;
        store
            .apply_calendar_sync_batch(
                base.account_id,
                CalendarSyncBatch {
                    calendars: vec![calendar],
                    ..CalendarSyncBatch::default()
                },
            )
            .expect("the owner takes the write access away");
        let queued = || {
            store
                .list_pending_calendar_outbox(base.account_id)
                .expect("outbox")
                .len()
        };
        let already_queued = queued();

        let card = listed(backend, 1).remove(0);
        assert!(!card.is_writable);
        let mut renamed = edit_of(&card, &base, RecurrenceScope::EntireSeries);
        renamed.summary = "Series, renamed".to_string();
        let mut moved = renamed.clone();
        moved.calendar_id = backend.calendars().remove(1).id;
        for refused in [
            backend.upsert_calendar_event(base.clone()),
            backend.upsert_calendar_event(renamed),
            backend.upsert_calendar_event(moved),
            backend.delete_calendar_event(&card.event_ref(), RecurrenceScope::EntireSeries),
        ] {
            let message = refused.expect_err("refused").message().to_string();
            assert!(message.contains("can view this calendar"), "{message}");
        }
        assert_eq!(queued(), already_queued);
        let starts = |events: &[CalendarEventCardVm]| -> Vec<_> {
            events
                .iter()
                .map(|event| (event.summary.clone(), event.start_utc))
                .collect()
        };
        assert_eq!(starts(&listed(backend, 1)), starts(&before));
    });
}

#[gpui::test]
fn each_occurrence_brings_the_alarms_of_its_calendar_file(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let backend = mailbox.backend(cx);
    let calendar_id = mailbox.add_calendar();
    let start = morning(backend.as_ref(), 1);
    let lines = [
        format!("DTSTART:{}", ics_time(start)),
        format!("DTEND:{}", ics_time(start + Duration::hours(1))),
        "RRULE:FREQ=DAILY;COUNT=3".to_string(),
        "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT45M\r\nEND:VALARM".to_string(),
        "BEGIN:VALARM\r\nACTION:AUDIO\r\nTRIGGER;RELATED=END:-PT5M\r\nEND:VALARM".to_string(),
        "BEGIN:VALARM\r\nACTION:EMAIL\r\nTRIGGER:-P1D\r\nEND:VALARM".to_string(),
    ];
    let event_id = mailbox.add_event(calendar_id, "Series", &lines);
    let file = || {
        let event = mailbox
            .store
            .get_calendar_event(event_id)
            .expect("read event")
            .expect("exists");
        let relpath = event.raw_ics_relpath.expect("a stored file");
        mailbox
            .store
            .blobs()
            .read_ics(&relpath, None)
            .expect("read")
    };
    let as_synced = file();
    let alarms = || {
        let listed =
            backend.list_occurrence_alarms(start - Duration::days(1), start + Duration::days(5));
        listed
            .into_iter()
            .map(|occurrence| (occurrence.event.start_utc, occurrence.alarms))
            .collect::<Vec<_>>()
    };
    let own_alarms = vec![
        AlarmTrigger::FromStart(Duration::minutes(-45)),
        AlarmTrigger::FromEnd(Duration::minutes(-5)),
    ];
    let expected = [0, 1, 2].map(|day| (start + Duration::days(day), own_alarms.clone()));
    assert_eq!(alarms(), expected);

    let second = listed(backend.as_ref(), 1)[1].clone();
    let recurrence_id_utc = second.recurrence_id_utc.expect("part of a series");
    let only_this = RecurrenceScope::SingleOccurrence { recurrence_id_utc };
    let mut edit = edit_of(&second, &daily(backend.as_ref()), only_this);
    edit.start_utc += Duration::hours(3);
    edit.end_utc += Duration::hours(3);
    save(backend.as_ref(), edit);
    let mut moved = expected;
    moved[1].0 += Duration::hours(3);
    assert_eq!(alarms(), moved, "an occurrence that moves keeps its alarms");
    assert_eq!(file(), as_synced, "reading and moving leave the file alone");
}

#[test]
fn calendar_day_indicators_cover_recurring_multiday_and_cap_three_visible_colors() {
    on_sqlite_backend(|backend| {
        let account_id = backend.accounts()[0].id;
        let base_colors = [0x3b82f6u32, 0x10b981, 0xf59e0b, 0x8b5cf6, 0xef4444];
        let extra_cals: Vec<Calendar> = base_colors
            .iter()
            .enumerate()
            .map(|(idx, &color_hex)| Calendar {
                id: CalendarId::new_v7(),
                account_id,
                remote_id_or_href: format!("/calendars/ind-{idx}/"),
                display_name: format!("Cal {idx}"),
                color_hex,
                timezone_iana: "Asia/Seoul".to_string(),
                is_primary: false,
                is_writable: true,
                is_visible: idx < 4,
                sync_token_or_ctag: None,
            })
            .collect();
        backend
            .store()
            .apply_calendar_sync_batch(
                account_id,
                CalendarSyncBatch {
                    calendars: extra_cals.clone(),
                    ..CalendarSyncBatch::default()
                },
            )
            .expect("seed calendars");

        let tz = backend.display_timezone();
        let day0 = (Utc::now().with_timezone(&tz) + Duration::days(3)).date_naive();
        let all_day_start = day0.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
        let all_day_end = (day0 + Duration::days(3))
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc();

        // 3-day all-day span on calendar 0 (day0..=day2)
        save(
            backend,
            CalendarEventUpsertRequest {
                account_id,
                calendar_id: extra_cals[0].id,
                existing: None,
                scope: RecurrenceScope::EntireSeries,
                summary: "Offsite".to_string(),
                description: String::new(),
                location: None,
                conference_url: None,
                start_utc: all_day_start,
                end_utc: all_day_end,
                is_all_day: true,
                rrule: None,
                guests: Vec::new(),
            },
        );

        // Recurring 2-day event on calendar 1 (day1 and day2)
        let (day1_start, _) = pigeon_core::ical::local_day_bounds(day0 + Duration::days(1), tz);
        save(
            backend,
            CalendarEventUpsertRequest {
                account_id,
                calendar_id: extra_cals[1].id,
                existing: None,
                scope: RecurrenceScope::EntireSeries,
                summary: "Daily standup".to_string(),
                description: String::new(),
                location: None,
                conference_url: None,
                start_utc: day1_start + Duration::hours(10),
                end_utc: day1_start + Duration::hours(11),
                is_all_day: false,
                rrule: Some("FREQ=DAILY;COUNT=2".to_string()),
                guests: Vec::new(),
            },
        );

        // Extra visible calendars (2, 3) + hidden calendar (4) on day1
        for cal in &extra_cals[2..] {
            save(
                backend,
                CalendarEventUpsertRequest {
                    account_id,
                    calendar_id: cal.id,
                    existing: None,
                    scope: RecurrenceScope::EntireSeries,
                    summary: format!("Event {}", cal.display_name),
                    description: String::new(),
                    location: None,
                    conference_url: None,
                    start_utc: day1_start + Duration::hours(14),
                    end_utc: day1_start + Duration::hours(15),
                    is_all_day: false,
                    rrule: None,
                    guests: Vec::new(),
                },
            );
        }

        let indicators = backend.calendar_day_indicators(day0, day0 + Duration::days(4));
        assert_eq!(indicators.get(&day0), Some(&vec![base_colors[0]]));
        let day1_colors = indicators
            .get(&(day0 + Duration::days(1)))
            .expect("day1 has indicators");
        assert_eq!(day1_colors.len(), 3, "capped at 3 distinct colors");
        assert!(
            !day1_colors.contains(&base_colors[4]),
            "hidden calendar color must not appear"
        );
        let day2_colors = indicators
            .get(&(day0 + Duration::days(2)))
            .expect("day2 has span + recurrence");
        assert!(day2_colors.contains(&base_colors[0]));
        assert!(day2_colors.contains(&base_colors[1]));
        assert!(!indicators.contains_key(&(day0 + Duration::days(3))));
    });
}

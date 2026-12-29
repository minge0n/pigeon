use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use chrono::{DateTime, Duration, TimeZone, Utc};
use pigeon_core::ical::Tz;
use pigeon_core::model::{
    Account, AccountId, AccountSettings, Calendar, CalendarCapabilities, CalendarEvent, CalendarId,
    CalendarOutboxMutation, CalendarOutboxOp, CalendarSeriesMember, EmailAddress, EventId,
    EventStatus, ProviderCapabilities, ProviderKind, SyncCursor,
};
use pigeon_core::recurrence::{
    EventDraft, EventSeries, NewEventIds, OccurrenceWindow, SeriesError,
};
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::{
    CalendarRangeQuery, CalendarSeriesKey, CalendarSeriesReceipt, CalendarSyncBatch,
    IngestCalendarEvent, PimStore, StoreConfig, StoreError,
};

const HREF: &str = "/calendars/me/work/standup.ics";

struct Fixture {
    _dir: tempfile::TempDir,
    store: PimStore,
    key: CalendarSeriesKey,
}

fn first_start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 4, 10, 0, 0)
        .single()
        .expect("valid time")
}

fn day(offset: i64) -> DateTime<Utc> {
    first_start() + Duration::days(offset)
}

fn window() -> OccurrenceWindow {
    OccurrenceWindow {
        start: day(-7),
        end: day(30),
        display_tz: Tz::UTC,
    }
}

fn draft(start: DateTime<Utc>) -> EventDraft {
    EventDraft {
        summary: "Standup".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::minutes(30),
        is_all_day: false,
        rrule: Some("FREQ=DAILY;COUNT=4".to_string()),
        guests: Vec::new(),
        timezone: Tz::UTC,
        self_address: EmailAddress::new(Some("Me"), "me@example.com"),
    }
}

impl Fixture {
    /// A store with one daily event, created here and not sent yet.
    fn with_unsent_event() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PimStore::open(
            StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
            Arc::new(MemoryCredentialVault::default()),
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
                created_at: first_start(),
            })
            .expect("account");
        let calendar_id = CalendarId::new_v7();
        store
            .apply_calendar_sync_batch(
                account_id,
                CalendarSyncBatch {
                    calendars: vec![Calendar {
                        id: calendar_id,
                        account_id,
                        remote_id_or_href: "/calendars/me/work/".to_string(),
                        display_name: "Work".to_string(),
                        color_hex: 0x3b82f6,
                        timezone_iana: "UTC".to_string(),
                        is_primary: true,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: None,
                    }],
                    ..CalendarSyncBatch::default()
                },
            )
            .expect("calendar");
        let ids = NewEventIds {
            event_id: EventId::new_v7(),
            calendar_id,
            account_id,
        };
        let created = EventSeries::new_event(ids, &draft(day(0)), day(0)).expect("draft");
        let key = CalendarSeriesKey {
            account_id,
            calendar_id,
            ical_uid: created
                .members()
                .next()
                .expect("master")
                .event
                .ical_uid
                .clone(),
        };
        store
            .change_calendar_series(key.clone(), window(), move |_| Ok(created))
            .expect("create");
        Self {
            _dir: dir,
            store,
            key,
        }
    }

    /// The same event after the server accepted it.
    fn with_synced_event() -> Self {
        let fixture = Self::with_unsent_event();
        let creation = fixture.claim();
        fixture.accept(&creation, "\"v1\"");
        fixture
    }

    fn edit(
        &self,
        change: impl FnOnce(&mut EventSeries) -> Result<(), SeriesError> + Send + 'static,
    ) -> CalendarSeriesReceipt {
        self.store
            .change_calendar_series(self.key.clone(), window(), move |mut series| {
                change(&mut series)?;
                Ok(series)
            })
            .expect("edit series")
    }

    fn skip(&self, recurrence_id: DateTime<Utc>) -> CalendarSeriesReceipt {
        self.edit(move |series| series.remove_occurrence(recurrence_id, day(0)))
    }

    fn move_one(&self, recurrence_id: DateTime<Utc>, by: Duration) -> CalendarSeriesReceipt {
        self.edit(move |series| {
            series.edit_occurrence(recurrence_id, &draft(recurrence_id + by), day(0))
        })
    }

    fn delete(&self) -> CalendarSeriesReceipt {
        self.edit(|series| {
            *series = EventSeries::default();
            Ok(())
        })
    }

    fn undo(&self, receipt: &CalendarSeriesReceipt) {
        self.store
            .undo_calendar_series_change(receipt, window())
            .expect("undo");
    }

    fn claim(&self) -> CalendarOutboxMutation {
        self.store
            .claim_next_calendar_mutation(self.key.account_id, day(0))
            .expect("claim")
            .expect("an edit is queued")
    }

    fn accept(&self, mutation: &CalendarOutboxMutation, etag: &str) {
        let (href, etag) = match mutation.op {
            CalendarOutboxOp::DeleteEvent { .. } => (HREF, None),
            _ => (HREF, Some(etag.to_string())),
        };
        self.store
            .complete_calendar_mutation_with_receipt(mutation.id, Some(href.to_string()), etag)
            .expect("complete");
    }

    fn pending(&self) -> usize {
        self.store
            .list_pending_calendar_outbox(self.key.account_id)
            .expect("outbox")
            .len()
    }

    fn members(&self) -> Vec<CalendarSeriesMember> {
        self.store
            .calendar_series(self.key.calendar_id, &self.key.ical_uid)
            .expect("read series")
            .into_members()
    }

    fn starts(&self) -> Vec<DateTime<Utc>> {
        self.store
            .list_calendar_occurrences(&CalendarRangeQuery {
                window_start: window().start,
                window_end: window().end,
                visible_only: true,
            })
            .expect("occurrences")
            .into_iter()
            .map(|occurrence| occurrence.occurrence_start)
            .collect()
    }

    /// What a sync writes when the server still holds `members`.
    fn sync(&self, members: Vec<CalendarSeriesMember>, etag: &str, is_full: bool) {
        let occurrences = EventSeries::from_members(members.clone())
            .occurrences(&window())
            .expect("expand");
        let items: Vec<IngestCalendarEvent> = members
            .into_iter()
            .map(|mut member| {
                member.event.remote_etag = Some(etag.to_string());
                IngestCalendarEvent {
                    occurrences: occurrences
                        .iter()
                        .filter(|occurrence| occurrence.event_id == member.event.id)
                        .cloned()
                        .collect(),
                    event: member.event,
                    attendees: member.attendees,
                }
            })
            .collect();
        let (account_id, calendar_id) = (self.key.account_id, self.key.calendar_id);
        if is_full {
            self.store
                .replace_calendar_events_for_full_resync(account_id, calendar_id, items, None)
                .expect("full sync");
        } else {
            self.store
                .apply_calendar_sync_batch(
                    account_id,
                    CalendarSyncBatch {
                        upserted_events: items,
                        ..CalendarSyncBatch::default()
                    },
                )
                .expect("delta sync");
        }
    }
}

#[test]
fn undoing_an_unsent_edit_restores_the_series_and_sends_nothing() {
    let fixture = Fixture::with_synced_event();
    let before = fixture.members();

    let skipped = fixture.skip(day(1));
    let moved = fixture.move_one(day(2), Duration::hours(3));
    assert_eq!(
        fixture.starts(),
        [day(0), day(2) + Duration::hours(3), day(3)]
    );
    assert_eq!(fixture.pending(), 2);

    fixture.undo(&moved);
    fixture.undo(&skipped);
    assert_eq!(fixture.members(), before);
    assert_eq!(fixture.starts(), [day(0), day(1), day(2), day(3)]);
    assert_eq!(fixture.pending(), 0);
}

#[test]
fn undoing_a_sent_edit_queues_the_opposite_edit() {
    let fixture = Fixture::with_synced_event();
    let moved = fixture.move_one(day(2), Duration::hours(3));
    fixture.accept(&fixture.claim(), "\"v2\"");
    fixture.skip(day(0));

    fixture.undo(&moved);
    assert_eq!(
        fixture.starts(),
        [day(1), day(2), day(3)],
        "the later edit survives"
    );
    let skip = fixture.claim();
    fixture.accept(&skip, "\"v3\"");
    let compensation = fixture.claim();
    let CalendarOutboxOp::UpsertEvent {
        change: Some(change),
        ..
    } = &compensation.op
    else {
        panic!("undo is an edit of the same resource");
    };
    let removed: Vec<_> = change.removals().collect();
    assert_eq!(removed.len(), 1, "the override goes away again");
    assert!(
        change.pending[0].event.sequence > removed[0].event.sequence,
        "a later change of that day has to be newer than the override was"
    );
}

#[test]
fn a_sync_of_the_old_resource_does_not_undo_queued_edits() {
    for is_full in [false, true] {
        let fixture = Fixture::with_synced_event();
        let on_server = fixture.members();
        fixture.skip(day(1));
        fixture.move_one(day(2), Duration::hours(3));
        let expected = fixture.starts();

        let mut renamed = on_server;
        renamed[0].event.summary = "Daily sync".to_string();
        fixture.sync(renamed, "\"v9\"", is_full);
        assert_eq!(fixture.starts(), expected, "full sync: {is_full}");
        let members = fixture.members();
        assert_eq!(members[0].event.summary, "Daily sync");
        assert!(
            members
                .iter()
                .all(|member| member.event.remote_etag.as_deref() == Some("\"v9\"")),
            "the next upload builds on the version just fetched"
        );
    }
}

#[test]
fn a_full_sync_keeps_an_event_that_was_never_sent() {
    let fixture = Fixture::with_unsent_event();
    fixture.sync(Vec::new(), "\"v1\"", true);
    assert_eq!(fixture.starts(), [day(0), day(1), day(2), day(3)]);
}

#[test]
fn a_refused_edit_leaves_the_edits_queued_after_it() {
    let fixture = Fixture::with_synced_event();
    fixture.edit(|series| {
        series.edit_series(Some(day(0)), &draft(day(0) + Duration::hours(1)), day(0))
    });
    fixture.edit(|series| {
        let mut renamed = draft(day(0) + Duration::hours(1));
        renamed.summary = "Daily sync".to_string();
        series.edit_series(Some(day(0) + Duration::hours(1)), &renamed, day(0))
    });

    let refused = fixture.claim();
    fixture
        .store
        .rollback_calendar_mutation(refused.id, "403 Forbidden")
        .expect("roll back the move");
    assert_eq!(fixture.starts(), [day(0), day(1), day(2), day(3)]);
    assert_eq!(fixture.members()[0].event.summary, "Daily sync");

    let also_refused = fixture.claim();
    fixture
        .store
        .rollback_calendar_mutation(also_refused.id, "403 Forbidden")
        .expect("roll back the rename");
    assert_eq!(fixture.starts(), [day(0), day(1), day(2), day(3)]);
    assert_eq!(fixture.members()[0].event.summary, "Standup");
}

#[test]
fn a_refused_new_event_takes_its_later_edits_with_it() {
    let fixture = Fixture::with_unsent_event();
    fixture.skip(day(1));
    let creation = fixture.claim();
    fixture
        .store
        .rollback_calendar_mutation(creation.id, "403 Forbidden")
        .expect("roll back the creation");
    assert!(fixture.members().is_empty());
    assert_eq!(fixture.pending(), 0);
}

#[test]
fn deleting_an_unsent_event_needs_no_server() {
    let fixture = Fixture::with_unsent_event();
    let deleted = fixture.delete();
    assert_eq!(deleted.mutation_id, None);
    assert_eq!(fixture.pending(), 0);
    assert!(fixture.members().is_empty());

    fixture.undo(&deleted);
    assert_eq!(fixture.starts(), [day(0), day(1), day(2), day(3)]);
    assert_eq!(
        fixture.pending(),
        1,
        "the restored event still has to be sent"
    );
}

#[test]
fn deleting_while_the_event_is_being_created_targets_the_created_resource() {
    let fixture = Fixture::with_unsent_event();
    let creation = fixture.claim();
    fixture.delete();
    fixture.accept(&creation, "\"v1\"");

    let deletion = fixture.claim();
    let CalendarOutboxOp::DeleteEvent {
        remote_id_or_href,
        expected_etag,
        ..
    } = &deletion.op
    else {
        panic!("a deletion is queued");
    };
    assert_eq!(remote_id_or_href, HREF);
    assert_eq!(expected_etag.as_deref(), Some("\"v1\""));
    assert!(fixture.starts().is_empty());
}

#[test]
fn undoing_a_deletion_creates_the_event_again() {
    for undo_before_the_server_answers in [true, false] {
        let fixture = Fixture::with_synced_event();
        fixture.skip(day(1));
        fixture.accept(&fixture.claim(), "\"v2\"");

        let deleted = fixture.delete();
        assert!(fixture.starts().is_empty());
        let deletion = fixture.claim();
        if undo_before_the_server_answers {
            fixture.undo(&deleted);
            fixture.accept(&deletion, "");
        } else {
            fixture.accept(&deletion, "");
            assert!(fixture.members().is_empty());
            fixture.undo(&deleted);
        }

        assert_eq!(fixture.starts(), [day(0), day(2), day(3)]);
        assert_eq!(
            fixture.members()[0].event.remote_id_or_href,
            "",
            "the old resource is gone, so the event is uploaded as a new one"
        );
        assert_eq!(fixture.pending(), 1);
        let deleted_sequence = deleted.change.prior[0].event.sequence;
        assert_eq!(
            fixture.members()[0].event.sequence,
            deleted_sequence + 2,
            "newer than the cancellation, which took the next number"
        );
    }
}

#[test]
fn a_move_into_a_read_only_calendar_changes_nothing() {
    let fixture = Fixture::with_synced_event();
    let before = fixture.members();
    let holidays = Calendar {
        id: CalendarId::new_v7(),
        account_id: fixture.key.account_id,
        remote_id_or_href: "/calendars/me/holidays/".to_string(),
        display_name: "Holidays".to_string(),
        color_hex: 0x3b82f6,
        timezone_iana: "UTC".to_string(),
        is_primary: false,
        is_writable: false,
        is_visible: true,
        sync_token_or_ctag: None,
    };
    let target = CalendarSeriesKey {
        calendar_id: holidays.id,
        ..fixture.key.clone()
    };
    fixture
        .store
        .apply_calendar_sync_batch(
            fixture.key.account_id,
            CalendarSyncBatch {
                calendars: vec![holidays],
                ..CalendarSyncBatch::default()
            },
        )
        .expect("a calendar to look at");

    let moved = fixture
        .store
        .move_calendar_series(fixture.key.clone(), target, window(), Ok);
    assert!(matches!(moved, Err(StoreError::ReadOnlyCalendar)));
    assert_eq!(fixture.members(), before);
    assert_eq!(fixture.pending(), 0);
}

#[test]
fn an_edit_of_a_missing_occurrence_changes_nothing() {
    let fixture = Fixture::with_synced_event();
    let before = fixture.members();
    let result =
        fixture
            .store
            .change_calendar_series(fixture.key.clone(), window(), |mut series| {
                series.remove_occurrence(day(99), day(0))?;
                Ok(series)
            });
    assert!(matches!(
        result,
        Err(StoreError::Series(SeriesError::OccurrenceNotFound))
    ));
    assert_eq!(fixture.members(), before);
    assert_eq!(fixture.pending(), 0);
}

#[test]
fn occurrences_come_into_range_as_time_passes() {
    let fixture = Fixture::with_synced_event();
    fixture.edit(|series| {
        let mut endless = draft(day(0));
        endless.rrule = Some("FREQ=WEEKLY".to_string());
        series.edit_series(Some(day(0)), &endless, day(0))
    });
    let ids = NewEventIds {
        event_id: EventId::new_v7(),
        calendar_id: fixture.key.calendar_id,
        account_id: fixture.key.account_id,
    };
    let mut conference = draft(day(350));
    conference.rrule = None;
    let conference = EventSeries::new_event(ids, &conference, day(0)).expect("draft");
    fixture.sync(conference.into_members(), "\"v1\"", false);

    let later = OccurrenceWindow {
        start: day(300),
        end: day(365),
        ..window()
    };
    let count_in = |window: &OccurrenceWindow| {
        fixture
            .store
            .list_calendar_occurrences(&CalendarRangeQuery {
                window_start: window.start,
                window_end: window.end,
                visible_only: true,
            })
            .expect("occurrences")
            .len()
    };
    let already_there = count_in(&window());
    assert_eq!(count_in(&later), 0);
    let sliding = OccurrenceWindow {
        start: day(0),
        ..later
    };
    for _ in 0..2 {
        fixture.store.extend_occurrences(sliding).expect("extend");
        assert_eq!(count_in(&later), 10 + 1, "weekly events and the conference");
        assert_eq!(count_in(&window()), already_there);
    }

    fixture.delete();
    let after_a_year = OccurrenceWindow {
        end: day(700),
        ..sliding
    };
    fixture
        .store
        .extend_occurrences(after_a_year)
        .expect("extend");
    assert_eq!(count_in(&after_a_year), 1, "a deleted series stays deleted");
}

#[test]
fn rollback_after_deleted_calendar_clears_outbox_without_fk_error() {
    let fixture = Fixture::with_synced_event();
    fixture.edit(|series| {
        let mut updated = draft(day(0));
        updated.summary = "Offline Edit Before Calendar Deletion".to_string();
        series.edit_series(Some(day(0)), &updated, day(0))
    });
    assert_eq!(fixture.pending(), 1);

    let conn =
        rusqlite::Connection::open(fixture._dir.path().join("pim.sqlite3")).expect("open db");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("fk on");
    conn.execute(
        "DELETE FROM calendars WHERE id = ?1",
        [fixture.key.calendar_id.to_string()],
    )
    .expect("delete calendar directly");
    drop(conn);

    let orphaned = fixture.claim();
    fixture
        .store
        .rollback_calendar_mutation(orphaned.id, "calendar not found")
        .expect("rollback must not fail with FOREIGN KEY constraint failed");

    assert_eq!(fixture.pending(), 0);
}

#[test]
fn sync_account_calendars_empty_list_preserves_existing_calendars_and_outbox() {
    let fixture = Fixture::with_unsent_event();
    let kept = fixture
        .store
        .sync_account_calendars(fixture.key.account_id, Vec::new())
        .expect("empty calendar sync");

    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].id, fixture.key.calendar_id);
    assert_eq!(fixture.pending(), 1);
}

#[test]
fn migrate_account_to_google_api_purges_outbox_for_deleted_calendars_only() {
    let fixture = Fixture::with_unsent_event();
    let account_id = fixture.key.account_id;
    let keep_cal_id = CalendarId::new_v7();
    let virtual_cal_id = CalendarId::new_v7();

    fixture
        .store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: vec![
                    Calendar {
                        id: keep_cal_id,
                        account_id,
                        remote_id_or_href: "/caldav/v2/me%40example.com/events".to_string(),
                        display_name: "Primary".to_string(),
                        color_hex: 0x4285f4,
                        timezone_iana: "UTC".to_string(),
                        is_primary: true,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: Some("ctag-1".to_string()),
                    },
                    Calendar {
                        id: virtual_cal_id,
                        account_id,
                        remote_id_or_href: "/caldav/v2/contacts%40virtual/events".to_string(),
                        display_name: "Virtual Contacts".to_string(),
                        color_hex: 0x0f9d58,
                        timezone_iana: "UTC".to_string(),
                        is_primary: false,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: Some("ctag-2".to_string()),
                    },
                ],
                ..CalendarSyncBatch::default()
            },
        )
        .expect("seed caldav calendars");

    for (cal_id, summary) in [
        (keep_cal_id, "Keep Event"),
        (virtual_cal_id, "Virtual Event"),
    ] {
        let mut event_draft = draft(day(1));
        event_draft.summary = summary.to_string();
        event_draft.rrule = None;
        let ids = NewEventIds {
            event_id: EventId::new_v7(),
            calendar_id: cal_id,
            account_id,
        };
        let created = EventSeries::new_event(ids, &event_draft, day(0)).expect("draft");
        let key = CalendarSeriesKey {
            account_id,
            calendar_id: cal_id,
            ical_uid: created
                .members()
                .next()
                .expect("master")
                .event
                .ical_uid
                .clone(),
        };
        fixture
            .store
            .change_calendar_series(key, window(), move |_| Ok(created))
            .expect("queue event");
    }

    fixture
        .store
        .migrate_account_to_google_api(account_id)
        .expect("migrate account");

    let remaining_cals = fixture
        .store
        .list_calendars(Some(account_id))
        .expect("list calendars");
    assert!(remaining_cals.iter().all(|c| c.id != virtual_cal_id));
    assert!(
        remaining_cals
            .iter()
            .any(|c| c.id == keep_cal_id && c.remote_id_or_href == "me@example.com")
    );

    let pending = fixture
        .store
        .list_pending_calendar_outbox(account_id)
        .expect("pending outbox");
    assert!(pending.iter().all(|m| match &m.op {
        CalendarOutboxOp::UpsertEvent { calendar_id, .. }
        | CalendarOutboxOp::DeleteEvent { calendar_id, .. }
        | CalendarOutboxOp::RespondToInvite { calendar_id, .. } => *calendar_id != virtual_cal_id,
    }));
    assert!(pending.iter().any(|m| match &m.op {
        CalendarOutboxOp::UpsertEvent { calendar_id, .. } => *calendar_id == keep_cal_id,
        _ => false,
    }));
}

#[test]
fn concurrent_extend_occurrences_never_resurrects_moved_or_deleted_occurrences() {
    let fixture = Fixture::with_synced_event();
    let extend_window = OccurrenceWindow {
        start: day(-7),
        end: day(120),
        display_tz: Tz::UTC,
    };
    let done = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let store = fixture.store.clone();
        let done = Arc::clone(&done);
        workers.push(thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                store
                    .extend_occurrences(extend_window)
                    .expect("extend_occurrences");
            }
        }));
    }

    let expected_edited = [day(0), day(1) + Duration::hours(3), day(3)];
    let expected_original = [day(0), day(1), day(2), day(3)];

    for _ in 0..30 {
        let moved = fixture.move_one(day(1), Duration::hours(3));
        let skipped = fixture.skip(day(2));
        thread::yield_now();
        assert_eq!(fixture.starts(), expected_edited);
        fixture.undo(&skipped);
        fixture.undo(&moved);
        thread::yield_now();
        assert_eq!(fixture.starts(), expected_original);
    }

    fixture.move_one(day(1), Duration::hours(3));
    fixture.skip(day(2));
    done.store(true, Ordering::Relaxed);
    for worker in workers {
        worker.join().expect("extender thread");
    }
    assert_eq!(fixture.starts(), expected_edited);
}

#[test]
fn daily_since_2010_returns_all_365_occurrences_inside_and_outside_horizon() {
    let fixture = Fixture::with_unsent_event();
    let start_2010 = Utc.with_ymd_and_hms(2010, 1, 1, 9, 0, 0).unwrap();
    let horizon_2026 = OccurrenceWindow {
        start: Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        end: Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };

    let draft = EventDraft {
        summary: "Daily Since 2010".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start_2010,
        end_utc: start_2010 + Duration::hours(1),
        is_all_day: false,
        rrule: Some("FREQ=DAILY".to_string()),
        guests: Vec::new(),
        timezone: Tz::UTC,
        self_address: EmailAddress::new(None::<String>, "me@example.com"),
    };
    let created = EventSeries::new_event(
        NewEventIds {
            event_id: EventId::new_v7(),
            calendar_id: fixture.key.calendar_id,
            account_id: fixture.key.account_id,
        },
        &draft,
        start_2010,
    )
    .expect("create daily since 2010");
    let uid = created.members().next().unwrap().event.ical_uid.clone();

    fixture
        .store
        .change_calendar_series(
            CalendarSeriesKey {
                account_id: fixture.key.account_id,
                calendar_id: fixture.key.calendar_id,
                ical_uid: uid.clone(),
            },
            horizon_2026,
            move |_| Ok(created),
        )
        .expect("store daily since 2010");

    let in_horizon: Vec<_> = fixture
        .store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start: horizon_2026.start,
            window_end: horizon_2026.end,
            visible_only: true,
        })
        .expect("list occurrences in 2026")
        .into_iter()
        .filter(|occ| occ.ical_uid == uid)
        .collect();
    assert_eq!(
        in_horizon.len(),
        365,
        "pre-materialized 2026 horizon must contain all 365 daily occurrences"
    );

    // Querying outside the pre-materialized horizon (2027) via stored events must also yield 365.
    let stored_events = fixture
        .store
        .list_calendar_events(fixture.key.calendar_id)
        .expect("list events");
    let out_of_horizon: Vec<_> = pigeon_core::ical::expand_events_in_window(
        &stored_events,
        Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
        Utc.with_ymd_and_hms(2028, 1, 1, 0, 0, 0).unwrap(),
        Tz::UTC,
    )
    .expect("expand 2027 outside horizon")
    .into_iter()
    .filter(|occ| occ.ical_uid == uid)
    .collect();
    assert_eq!(
        out_of_horizon.len(),
        365,
        "outside-horizon 2027 expansion must also return all 365 daily occurrences"
    );

    // And extend_occurrences into 2027 populates the store table too.
    fixture
        .store
        .extend_occurrences(OccurrenceWindow {
            start: Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2028, 1, 1, 0, 0, 0).unwrap(),
            display_tz: Tz::UTC,
        })
        .expect("extend into 2027");
    let extended_2027: Vec<_> = fixture
        .store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start: Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
            window_end: Utc.with_ymd_and_hms(2028, 1, 1, 0, 0, 0).unwrap(),
            visible_only: true,
        })
        .expect("list extended 2027")
        .into_iter()
        .filter(|occ| occ.ical_uid == uid)
        .collect();
    assert_eq!(extended_2027.len(), 365);
}

#[test]
fn local_edit_on_long_running_series_with_old_cancelled_exception_preserves_2026_occurrences() {
    let fixture = Fixture::with_unsent_event();
    let horizon_2026 = OccurrenceWindow {
        start: Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        end: Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };

    let cases = [
        (
            "daily-2013-old-exc@test",
            Utc.with_ymd_and_hms(2013, 1, 1, 9, 0, 0).unwrap(),
            Duration::hours(1),
            "FREQ=DAILY",
            Utc.with_ymd_and_hms(2013, 1, 8, 9, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 6, 15, 9, 0, 0).unwrap(),
            365usize,
        ),
        (
            "weekdays-2010-old-exc@test",
            Utc.with_ymd_and_hms(2010, 1, 4, 9, 0, 0).unwrap(),
            Duration::hours(1),
            "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
            Utc.with_ymd_and_hms(2010, 1, 11, 9, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 6, 15, 9, 0, 0).unwrap(),
            261usize,
        ),
        (
            "hourly-8-2022-old-exc@test",
            Utc.with_ymd_and_hms(2022, 1, 1, 8, 0, 0).unwrap(),
            Duration::minutes(30),
            "FREQ=HOURLY;INTERVAL=8",
            Utc.with_ymd_and_hms(2022, 1, 8, 8, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 6, 15, 8, 0, 0).unwrap(),
            1_095usize,
        ),
    ];

    for (uid, start_utc, dur, rrule, old_cancelled_start, edit_slot, expected_2026) in cases {
        let master = CalendarEvent {
            id: EventId::new_v7(),
            calendar_id: fixture.key.calendar_id,
            account_id: fixture.key.account_id,
            remote_id_or_href: format!("/calendars/me/work/{uid}.ics"),
            remote_etag: Some("\"etag-1\"".to_string()),
            ical_uid: uid.to_string(),
            recurrence_id_utc: None,
            sequence: 0,
            summary: uid.to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc,
            end_utc: start_utc + dur,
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
        let old_cancelled = CalendarEvent {
            id: EventId::new_v7(),
            recurrence_id_utc: Some(old_cancelled_start),
            start_utc: old_cancelled_start,
            end_utc: old_cancelled_start + dur,
            rrule: None,
            status: EventStatus::Cancelled,
            ..master.clone()
        };

        let key = CalendarSeriesKey {
            account_id: fixture.key.account_id,
            calendar_id: fixture.key.calendar_id,
            ical_uid: uid.to_string(),
        };
        let seeded = EventSeries::from_members(vec![
            CalendarSeriesMember {
                event: master,
                attendees: Vec::new(),
            },
            CalendarSeriesMember {
                event: old_cancelled,
                attendees: Vec::new(),
            },
        ]);
        fixture
            .store
            .change_calendar_series(key.clone(), horizon_2026, move |_| Ok(seeded))
            .expect("seed long-running series with old cancelled exception");

        let moved_start = edit_slot + Duration::hours(2);
        let edit_draft = EventDraft {
            summary: format!("{uid} moved"),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: moved_start,
            end_utc: moved_start + dur,
            is_all_day: false,
            rrule: None,
            guests: Vec::new(),
            timezone: Tz::UTC,
            self_address: EmailAddress::new(None::<String>, "me@example.com"),
        };
        fixture
            .store
            .change_calendar_series(key, horizon_2026, move |mut series| {
                series.edit_occurrence(edit_slot, &edit_draft, edit_slot)?;
                Ok(series)
            })
            .expect("local edit on 2026 occurrence");

        let in_2026: Vec<_> = fixture
            .store
            .list_calendar_occurrences(&CalendarRangeQuery {
                window_start: horizon_2026.start,
                window_end: horizon_2026.end,
                visible_only: true,
            })
            .expect("list 2026 occurrences")
            .into_iter()
            .filter(|occ| occ.ical_uid == uid)
            .collect();
        assert_eq!(
            in_2026.len(),
            expected_2026,
            "{uid}: expected {expected_2026} occurrences in 2026 after local edit, got {}",
            in_2026.len()
        );
        assert!(
            in_2026.iter().all(|occ| occ.occurrence_start != edit_slot),
            "{uid}: original slot must be replaced by moved override"
        );
        assert_eq!(
            in_2026
                .iter()
                .filter(|occ| occ.occurrence_start == moved_start)
                .count(),
            1,
            "{uid}: moved override must appear exactly once"
        );

        let old_slot_rows: Vec<_> = fixture
            .store
            .list_calendar_occurrences(&CalendarRangeQuery {
                window_start: old_cancelled_start - Duration::days(1),
                window_end: old_cancelled_start + Duration::days(1),
                visible_only: true,
            })
            .expect("list around old cancelled exception")
            .into_iter()
            .filter(|occ| occ.ical_uid == uid)
            .collect();
        assert!(
            old_slot_rows.is_empty(),
            "{uid}: cancelled exception must never emit an occurrence row"
        );
    }
}

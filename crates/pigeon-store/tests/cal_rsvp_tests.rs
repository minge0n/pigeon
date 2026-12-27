use std::sync::Arc;
use std::time::Instant;

use chrono::{Duration, TimeZone, Utc};
use pigeon_core::ical::expand_events_in_window;
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, Calendar, CalendarCapabilities,
    CalendarEvent, CalendarId, CalendarOccurrence, CalendarSeriesMember, Collection, CollectionId,
    CollectionKind, EmailAddress, EventAttendee, EventId, EventStatus, InviteLink, ItipMethod,
    Message, MessageId, MutationId, OutboxStatus, ProviderCapabilities, ProviderKind,
    RecurrenceScope, RsvpStatus, SystemRole, ThreadId,
};
use pigeon_core::recurrence::{EventSeries, OccurrenceWindow};
use pigeon_store::cal_queries::{CalendarRangeQuery, ConflictQuery, explain_calendar_range_plan};
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::outbox::CalendarRsvpRequest;
use pigeon_store::writer::{
    CalendarSyncBatch, IngestCalendarEvent, IngestMessage, MailSyncBatch, PimStore, StoreConfig,
};
use pigeon_store::{CalendarSeriesKey, InviteKey, InviteRevision, MailedAnswer, SendHoldRequest};
use rusqlite::params;
use tempfile::tempdir;

fn make_store() -> (tempfile::TempDir, PimStore) {
    let dir = tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("cal.sqlite"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");
    (dir, store)
}

fn seed_account(store: &PimStore, email: &str) -> (AccountId, CollectionId) {
    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: email.to_string(),
            display_name: email.to_string(),
            accent_color_hex: 0x0078D4,
            mail_sync_cursor: Default::default(),
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc.timestamp_millis_opt(1_700_000_000_000).unwrap(),
        })
        .expect("upsert account");

    store
        .upsert_collection(&Collection {
            id: inbox_id,
            account_id,
            remote_id: "INBOX".to_string(),
            display_name: "Inbox".to_string(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(SystemRole::Inbox),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert inbox");

    (account_id, inbox_id)
}

fn sample_calendar(account_id: AccountId, remote_id: &str) -> Calendar {
    Calendar {
        id: CalendarId::new_v7(),
        account_id,
        remote_id_or_href: remote_id.to_string(),
        display_name: format!("Cal {remote_id}"),
        color_hex: 0x0078D4,
        timezone_iana: "Asia/Seoul".to_string(),
        is_primary: remote_id == "primary",
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: Some("tok-1".to_string()),
    }
}

fn sample_event(
    account_id: AccountId,
    calendar_id: CalendarId,
    remote_id: &str,
    uid: &str,
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
) -> CalendarEvent {
    CalendarEvent {
        id: EventId::new_v7(),
        calendar_id,
        account_id,
        remote_id_or_href: remote_id.to_string(),
        remote_etag: Some("\"etag-v1\"".to_string()),
        ical_uid: uid.to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: format!("Event {remote_id}"),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: end,
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: None,
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: Some(EmailAddress::new(Some("Alice"), "alice@acme.io")),
        organizer_dtstamp_utc: Some(start),
        self_rsvp: Some(RsvpStatus::NeedsAction),
        raw_ics_relpath: None,
    }
}

#[test]
fn full_resync_replaces_stale_events_while_preserving_pending_rsvp_overlays() {
    let (_dir, store) = make_store();
    let (acc, _inbox) = seed_account(&store, "me@example.com");
    let cal = sample_calendar(acc, "primary");
    let t0 = Utc.with_ymd_and_hms(2026, 4, 1, 10, 0, 0).unwrap();

    let keep_ev = sample_event(
        acc,
        cal.id,
        "ev-keep",
        "uid-keep@acme.io",
        t0,
        t0 + Duration::hours(1),
    );
    let stale_ev = sample_event(
        acc,
        cal.id,
        "ev-stale",
        "uid-stale@acme.io",
        t0 + Duration::hours(2),
        t0 + Duration::hours(3),
    );

    let to_ingest = |ev: &CalendarEvent| IngestCalendarEvent {
        event: ev.clone(),
        attendees: vec![EventAttendee {
            event_id: ev.id,
            email: "me@example.com".to_string(),
            display_name: Some("Me".to_string()),
            is_organizer: false,
            is_self: true,
            partstat: ev.self_rsvp.unwrap_or(RsvpStatus::NeedsAction),
            rsvp_requested: true,
            attendee_dtstamp_utc: Some(t0),
            comment: None,
        }],
        occurrences: vec![CalendarOccurrence {
            event_id: ev.id,
            calendar_id: ev.calendar_id,
            account_id: ev.account_id,
            ical_uid: ev.ical_uid.clone(),
            occurrence_start: ev.start_utc,
            occurrence_end: ev.end_utc,
            is_all_day: false,
            self_rsvp_status: ev.self_rsvp,
        }],
    };

    store
        .apply_calendar_sync_batch(
            acc,
            CalendarSyncBatch {
                calendars: vec![cal.clone()],
                upserted_events: vec![to_ingest(&keep_ev), to_ingest(&stale_ev)],
                ..Default::default()
            },
        )
        .expect("seed calendar");

    // Enqueue optimistic Accepted RSVP for keep_ev before 410 Gone full resync hits.
    store
        .enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id: acc,
            calendar_id: cal.id,
            event_id: keep_ev.id,
            ical_uid: keep_ev.ical_uid.clone(),
            sequence: 0,
            scope: RecurrenceScope::EntireSeries,
            response: RsvpStatus::Accepted,
            comment: None,
            source_message_id: None,
        })
        .expect("enqueue rsvp");

    // Full 410 Gone replacement: server returns only keep_ev (still NeedsAction) + fresh_ev; stale_ev is gone.
    let fresh_ev = sample_event(
        acc,
        cal.id,
        "ev-fresh",
        "uid-fresh@acme.io",
        t0 + Duration::hours(4),
        t0 + Duration::hours(5),
    );
    store
        .replace_calendar_events_for_full_resync(
            acc,
            cal.id,
            vec![to_ingest(&keep_ev), to_ingest(&fresh_ev)],
            Some("tok-resynced-2".to_string()),
        )
        .expect("full resync");

    let events = store.list_calendar_events(cal.id).expect("list events");
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e.remote_id_or_href != "ev-stale"));

    let reloaded_keep = events
        .iter()
        .find(|e| e.ical_uid == "uid-keep@acme.io")
        .expect("keep_ev present");
    assert_eq!(
        reloaded_keep.self_rsvp,
        Some(RsvpStatus::Accepted),
        "pending RSVP outbox overlay must survive 410 Gone resync"
    );

    let reloaded_cal = store
        .get_calendar(cal.id)
        .expect("get cal")
        .expect("exists");
    assert_eq!(
        reloaded_cal.sync_token_or_ctag.as_deref(),
        Some("tok-resynced-2")
    );
}

#[test]
fn invite_links_correlate_with_calendar_events_and_update_thread_rsvp_flags() {
    let (_dir, store) = make_store();
    let (acc, inbox) = seed_account(&store, "me@example.com");
    let cal = sample_calendar(acc, "primary");
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let t0 = Utc.with_ymd_and_hms(2026, 4, 2, 14, 0, 0).unwrap();

    store
        .apply_mail_sync_batch(
            acc,
            MailSyncBatch {
                upserted_messages: vec![IngestMessage {
                    message: Message {
                        id: mid,
                        thread_id: tid,
                        account_id: acc,
                        remote_id: "gm-inv-1".to_string(),
                        rfc_message_id: Some("<inv-1@acme.io>".to_string()),
                        header_fingerprint: "fp-inv-1".to_string(),
                        orphaned_at: None,
                        in_reply_to: None,
                        references: Vec::new(),
                        from: vec![EmailAddress::new(Some("Alice"), "alice@acme.io")],
                        to: vec![EmailAddress::new(Some("Me"), "me@example.com")],
                        cc: Vec::new(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: "Invitation: Design Review".to_string(),
                        novel_snippet: "Join us".to_string(),
                        plain_search_text: "Join us".to_string(),
                        sent_at: t0,
                        received_at: t0,
                        is_unread: true,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: BodyCacheState::BodyCached,
                        sanitized_html_relpath: None,
                        quoted_html_relpath: None,
                        raw_eml_relpath: None,
                    },
                    remote_thread_id: Some("gt-inv-1".to_string()),
                    collection_ids: vec![(inbox, None)],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("ingest email");

    let mut ev = sample_event(
        acc,
        cal.id,
        "gcal-inv-1",
        "uid-design@acme.io",
        t0,
        t0 + Duration::hours(1),
    );
    ev.self_rsvp = Some(RsvpStatus::Tentative);
    store
        .apply_calendar_sync_batch(
            acc,
            CalendarSyncBatch {
                calendars: vec![cal],
                upserted_events: vec![IngestCalendarEvent {
                    event: ev.clone(),
                    attendees: Vec::new(),
                    occurrences: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("seed calendar event");

    let link = InviteLink {
        message_id: mid,
        thread_id: tid,
        account_id: acc,
        itip_method: ItipMethod::Request,
        ical_uid: "uid-design@acme.io".to_string(),
        recurrence_id_utc: None,
        sequence: 1,
        snapshot_start: t0,
        snapshot_end: t0 + Duration::hours(1),
        snapshot_summary: "Design Review".to_string(),
        organizer_email: Some("alice@acme.io".to_string()),
        raw_invite_ics_relpath: "acc/ics/ab/design.ics".to_string(),
    };
    let touched = store
        .upsert_invite_links_and_correlate_threads(acc, &[link])
        .expect("correlate invite link");
    assert_eq!(touched, vec![tid]);

    let summary = store
        .get_thread_summary(tid)
        .expect("summary")
        .expect("exists");
    assert!(summary.has_calendar_invite);
    assert_eq!(summary.invite_rsvp_status, Some(RsvpStatus::Tentative));

    // Calendar sync updates RSVP to Accepted -> synced back to correlated thread!
    ev.self_rsvp = Some(RsvpStatus::Accepted);
    store
        .apply_calendar_sync_batch(
            acc,
            CalendarSyncBatch {
                upserted_events: vec![IngestCalendarEvent {
                    event: ev,
                    attendees: Vec::new(),
                    occurrences: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("sync the new answer");
    let updated = store
        .sync_threads_rsvp_for_ical_uid(acc, "uid-design@acme.io")
        .expect("sync thread rsvp");
    assert_eq!(updated, vec![tid]);

    let summary_after = store
        .get_thread_summary(tid)
        .expect("summary")
        .expect("exists");
    assert_eq!(summary_after.invite_rsvp_status, Some(RsvpStatus::Accepted));
}

#[test]
fn series_occurrence_rebuild_and_local_event_outbox_receipt_work_end_to_end() {
    let (_dir, store) = make_store();
    let (acc, _inbox) = seed_account(&store, "me@example.com");
    let cal = sample_calendar(acc, "primary");
    let t0 = Utc.with_ymd_and_hms(2026, 5, 4, 10, 0, 0).unwrap();

    let mut master = sample_event(
        acc,
        cal.id,
        "master-1",
        "uid-rec@acme.io",
        t0,
        t0 + Duration::hours(1),
    );
    master.rrule = Some("FREQ=WEEKLY;COUNT=3".to_string());

    let window_start = t0 - Duration::days(1);
    let window_end = t0 + Duration::days(30);
    let initial_occs = expand_events_in_window(
        std::slice::from_ref(&master),
        window_start,
        window_end,
        pigeon_core::ical::Tz::UTC,
    )
    .expect("expand initial");
    assert_eq!(initial_occs.len(), 3);

    store
        .apply_calendar_sync_batch(
            acc,
            CalendarSyncBatch {
                calendars: vec![cal.clone()],
                upserted_events: vec![IngestCalendarEvent {
                    event: master.clone(),
                    attendees: Vec::new(),
                    occurrences: initial_occs,
                }],
                ..Default::default()
            },
        )
        .expect("seed master");

    // Now a cancelled exception arrives for week 2 -> rebuild series occurrences atomically.
    let week2 = t0 + Duration::days(7);
    let mut cancelled_exc = sample_event(
        acc,
        cal.id,
        "master-1_20260511T100000Z",
        "uid-rec@acme.io",
        week2,
        week2 + Duration::hours(1),
    );
    cancelled_exc.recurrence_id_utc = Some(week2);
    cancelled_exc.status = EventStatus::Cancelled;

    let rebuilt = expand_events_in_window(
        &[master.clone(), cancelled_exc.clone()],
        window_start,
        window_end,
        pigeon_core::ical::Tz::UTC,
    )
    .expect("re-expand");
    assert_eq!(rebuilt.len(), 2);

    store
        .apply_calendar_sync_batch(
            acc,
            CalendarSyncBatch {
                upserted_events: vec![IngestCalendarEvent {
                    event: cancelled_exc,
                    attendees: Vec::new(),
                    occurrences: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("insert tombstone");

    store
        .replace_series_occurrences(acc, cal.id, "uid-rec@acme.io", vec![(master.id, rebuilt)])
        .expect("replace series occurrences");

    let stored_occs = store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start,
            window_end,
            visible_only: true,
        })
        .expect("query occs");
    assert_eq!(stored_occs.len(), 2);
    assert!(stored_occs.iter().all(|o| o.occurrence_start != week2));

    // Local event create -> outbox -> claim -> complete with remote id & ETag.
    let local_ev = sample_event(
        acc,
        cal.id,
        "",
        "uid-local-new@acme.io",
        t0 + Duration::hours(3),
        t0 + Duration::hours(4),
    );
    let key = CalendarSeriesKey {
        account_id: acc,
        calendar_id: cal.id,
        ical_uid: local_ev.ical_uid.clone(),
    };
    let window = OccurrenceWindow {
        start: window_start,
        end: window_end,
        display_tz: pigeon_core::ical::Tz::UTC,
    };
    let created = local_ev.clone();
    let receipt = store
        .change_calendar_series(key, window, move |_| {
            Ok(EventSeries::from_members(vec![CalendarSeriesMember {
                event: created,
                attendees: Vec::new(),
            }]))
        })
        .expect("create event");
    let claimed = store
        .claim_next_calendar_mutation(acc, Utc::now())
        .expect("claim")
        .expect("present");
    assert_eq!(Some(claimed.id), receipt.mutation_id);
    assert_eq!(claimed.status, OutboxStatus::InFlight);

    store
        .complete_calendar_mutation_with_receipt(
            claimed.id,
            Some("gcal-created-99".to_string()),
            Some("\"etag-created\"".to_string()),
        )
        .expect("complete with receipt");

    let persisted = store
        .get_calendar_event(local_ev.id)
        .expect("get")
        .expect("exists");
    assert_eq!(persisted.remote_id_or_href, "gcal-created-99");
    assert_eq!(persisted.remote_etag.as_deref(), Some("\"etag-created\""));
}

#[test]
fn cross_account_conflict_query_across_30k_occurrences_uses_bounded_and_long_span_indexes() {
    let (_dir, store) = make_store();
    let (acc1, _) = seed_account(&store, "work@acme.io");
    let (acc2, _) = seed_account(&store, "personal@gmail.com");
    let cal1 = CalendarId::new_v7();
    let cal2 = CalendarId::new_v7();
    let base_ms: i64 = 1_750_000_000_000;

    store
        .writer()
        .transact(move |tx| {
            tx.execute(
                "INSERT INTO calendars (id, account_id, remote_id_or_href, display_name, color_hex, timezone_iana, is_primary, is_writable, is_visible)
                 VALUES (?1, ?2, 'primary', 'Work', 1, 'UTC', 1, 1, 1)",
                params![cal1.to_string(), acc1.to_string()],
            )?;
            tx.execute(
                "INSERT INTO calendars (id, account_id, remote_id_or_href, display_name, color_hex, timezone_iana, is_primary, is_writable, is_visible)
                 VALUES (?1, ?2, 'primary', 'Personal', 2, 'UTC', 1, 1, 1)",
                params![cal2.to_string(), acc2.to_string()],
            )?;

            let ev1 = EventId::new_v7().to_string();
            let ev2 = EventId::new_v7().to_string();
            tx.execute(
                "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, summary, start_ms, end_ms, timezone_iana)
                 VALUES (?1, ?2, ?3, 'r1', 'uid-work', 'Work Standup', ?4, ?5, 'UTC')",
                params![ev1, cal1.to_string(), acc1.to_string(), base_ms, base_ms + 1_800_000],
            )?;
            tx.execute(
                "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, summary, start_ms, end_ms, timezone_iana)
                 VALUES (?1, ?2, ?3, 'r2', 'uid-trip', 'Personal Trip', ?4, ?5, 'UTC')",
                params![ev2, cal2.to_string(), acc2.to_string(), base_ms, base_ms + 3 * 86_400_000],
            )?;

            let mut stmt = tx.prepare(
                "INSERT INTO calendar_occurrences (
                    event_id, calendar_id, account_id, ical_uid,
                    occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 'accepted')",
            )?;
            for i in 0..30_000i64 {
                let s = base_ms + i * 1_200_000;
                stmt.execute(params![ev1, cal1.to_string(), acc1.to_string(), "uid-work", s, s + 1_800_000])?;
            }
            // Add a cross-account 4-day trip spanning across day +365.
            let trip_start = base_ms + 363 * 86_400_000;
            let trip_end = base_ms + 367 * 86_400_000;
            stmt.execute(params![ev2, cal2.to_string(), acc2.to_string(), "uid-trip", trip_start, trip_end])?;
            tx.execute_batch("ANALYZE;")?;
            Ok(((), Vec::new()))
        })
        .expect("seed 30k occurrences");

    let target_start = Utc
        .timestamp_millis_opt(base_ms + 365 * 86_400_000)
        .unwrap();
    let target_end = target_start + Duration::hours(1);

    let plan = store
        .read_pool()
        .with_conn(|c| explain_calendar_range_plan(c, target_start, target_end))
        .expect("explain");
    let joined = plan.join("\n");
    assert!(joined.contains("idx_occurrences_time_window"));
    assert!(joined.contains("idx_occurrences_long_span"));
    assert!(!joined.contains("TEMP B-TREE"));

    let conflicts = store
        .find_calendar_conflicts(&ConflictQuery {
            window_start: target_start,
            window_end: target_end,
            exclude_ical_uid: None,
            exclude_declined: true,
            visible_only: true,
        })
        .expect("find conflicts");
    assert!(
        conflicts
            .iter()
            .any(|c| c.occurrence.ical_uid == "uid-trip")
    );
    assert!(
        conflicts
            .iter()
            .any(|c| c.occurrence.ical_uid == "uid-work")
    );

    let bench_start = Instant::now();
    for _ in 0..40 {
        let _ = store
            .find_calendar_conflicts(&ConflictQuery {
                window_start: target_start,
                window_end: target_end,
                exclude_ical_uid: None,
                exclude_declined: true,
                visible_only: true,
            })
            .expect("bench conflicts");
    }
    let avg_us = bench_start.elapsed().as_micros() / 40;
    let max_us = if cfg!(debug_assertions) { 5_000 } else { 300 };
    assert!(
        avg_us < max_us,
        "30k cross-account conflict query took {avg_us}us/op (limit {max_us}us)"
    );
}

/// A conversation with an emailed invitation, on an account without a calendar.
struct MailedInvite {
    _dir: tempfile::TempDir,
    store: PimStore,
    thread_id: ThreadId,
    key: InviteKey,
}

impl MailedInvite {
    fn receive() -> Self {
        let (dir, store) = make_store();
        let (account_id, inbox) = seed_account(&store, "me@example.com");
        let (thread_id, message_id) = (ThreadId::new_v7(), MessageId::new_v7());
        let sent_at = Utc.with_ymd_and_hms(2026, 4, 2, 14, 0, 0).unwrap();
        let link = InviteLink {
            message_id,
            thread_id,
            account_id,
            itip_method: ItipMethod::Request,
            ical_uid: "demo@acme.io".to_string(),
            recurrence_id_utc: None,
            sequence: 1,
            snapshot_start: sent_at,
            snapshot_end: sent_at + Duration::hours(1),
            snapshot_summary: "Demo".to_string(),
            organizer_email: Some("alice@acme.io".to_string()),
            raw_invite_ics_relpath: "acc/ics/ab/demo.ics".to_string(),
        };
        let key = InviteKey::of(&link);
        let threads = store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![IngestMessage {
                        message: Message {
                            id: message_id,
                            thread_id,
                            account_id,
                            remote_id: "demo".to_string(),
                            rfc_message_id: Some("<demo@acme.io>".to_string()),
                            header_fingerprint: "demo".to_string(),
                            orphaned_at: None,
                            in_reply_to: None,
                            references: Vec::new(),
                            from: vec![EmailAddress::new(Some("Alice"), "alice@acme.io")],
                            to: vec![EmailAddress::new(Some("Me"), "me@example.com")],
                            cc: Vec::new(),
                            bcc: Vec::new(),
                            reply_to: Vec::new(),
                            subject: "Demo".to_string(),
                            novel_snippet: String::new(),
                            plain_search_text: String::new(),
                            sent_at,
                            received_at: sent_at,
                            is_unread: true,
                            is_starred: false,
                            is_draft: false,
                            is_optimistic_send: false,
                            body_cache_state: BodyCacheState::BodyCached,
                            sanitized_html_relpath: None,
                            quoted_html_relpath: None,
                            raw_eml_relpath: None,
                        },
                        remote_thread_id: None,
                        collection_ids: vec![(inbox, None)],
                        attachments: Vec::new(),
                        invite_links: vec![link],
                    }],
                    ..Default::default()
                },
            )
            .expect("receive the invitation");
        let invite = Self {
            _dir: dir,
            store,
            thread_id: threads[0],
            key,
        };
        invite.hear(1, 0, false);
        invite
    }

    /// A message of the organizer, `minute` minutes after the first one.
    fn hear(&self, sequence: i32, minute: i64, is_cancelled: bool) {
        let first = Utc.with_ymd_and_hms(2026, 4, 2, 14, 0, 0).unwrap();
        self.store
            .record_invite_revisions(vec![InviteRevision {
                key: self.key.clone(),
                sequence,
                dtstamp_utc: Some(first + Duration::minutes(minute)),
                is_cancelled,
            }])
            .expect("follow the organizer");
    }

    fn answer(&self, response: RsvpStatus, minute: i64) -> MutationId {
        let now = Utc.with_ymd_and_hms(2026, 4, 3, 9, 0, 0).unwrap() + Duration::minutes(minute);
        let answer = MailedAnswer {
            key: self.key.clone(),
            sequence: 1,
            response,
            replied_at: now,
        };
        let reply = SendHoldRequest {
            account_id: self.key.account_id,
            thread_id: None,
            from: EmailAddress::new(Some("Me"), "me@example.com"),
            to: vec![EmailAddress::new(Some("Alice"), "alice@acme.io")],
            subject: "Reply".to_string(),
            snippet: String::new(),
            rfc_message_id: format!("<reply-{minute}@example.com>"),
            raw_eml_relpath: "acc/eml/ab/reply.eml".to_string(),
            associated_remote_draft_id: None,
            hold_duration_secs: 0,
            now,
        };
        self.store
            .mail_invite_answer(answer, reply)
            .expect("answer")
            .mutation_id
    }

    fn refuse(&self, reply: MutationId) {
        self.store
            .rollback_mail_mutation_returning_threads(reply, "550 no such user".to_string())
            .expect("the server refuses the reply");
    }

    /// The answer in the list of conversations and in the open one.
    fn shown(&self) -> (Option<RsvpStatus>, Option<RsvpStatus>) {
        let thread = self
            .store
            .get_thread_summary(self.thread_id)
            .expect("summary")
            .expect("exists");
        let status = self.store.invite_status(&self.key).expect("status");
        (thread.invite_rsvp_status, status.rsvp)
    }
}

#[test]
fn a_reply_that_cannot_be_sent_brings_the_previous_answer_back() {
    let invite = MailedInvite::receive();
    let first = invite.answer(RsvpStatus::Accepted, 0);
    let second = invite.answer(RsvpStatus::Declined, 1);
    assert_eq!(
        invite.shown(),
        (Some(RsvpStatus::Declined), Some(RsvpStatus::Declined))
    );

    invite.refuse(second);
    assert_eq!(
        invite.shown(),
        (Some(RsvpStatus::Accepted), Some(RsvpStatus::Accepted))
    );
    invite.refuse(first);
    assert_eq!(invite.shown(), (Some(RsvpStatus::NeedsAction), None));
}

#[test]
fn a_late_refusal_does_not_touch_a_newer_answer() {
    let invite = MailedInvite::receive();
    let first = invite.answer(RsvpStatus::Accepted, 0);
    invite.answer(RsvpStatus::Declined, 1);
    invite.refuse(first);
    assert_eq!(
        invite.shown(),
        (Some(RsvpStatus::Declined), Some(RsvpStatus::Declined))
    );
}

#[test]
fn sequence_and_dtstamp_order_what_the_organizer_said() {
    let is_cancelled = |invite: &MailedInvite| {
        invite
            .store
            .invite_status(&invite.key)
            .expect("status")
            .is_cancelled
    };
    let invite = MailedInvite::receive();
    invite.answer(RsvpStatus::Accepted, 0);

    invite.hear(1, 5, false);
    assert_eq!(
        invite.shown().1,
        Some(RsvpStatus::Accepted),
        "the same revision again asks for nothing"
    );
    invite.hear(2, 10, true);
    assert!(is_cancelled(&invite));
    invite.hear(2, 9, false);
    assert!(
        is_cancelled(&invite),
        "an older message of the same revision"
    );
    invite.hear(3, 20, false);
    assert!(!is_cancelled(&invite));
    assert_eq!(invite.shown(), (Some(RsvpStatus::NeedsAction), None));
}

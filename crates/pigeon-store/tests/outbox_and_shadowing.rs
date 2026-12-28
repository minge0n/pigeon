use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, Calendar, CalendarCapabilities,
    CalendarEvent, CalendarId, CalendarOccurrence, Collection, CollectionId, CollectionKind,
    DirtyEvent, EmailAddress, EventAttendee, EventId, EventStatus, Message, MessageId, OutboxOp,
    OutboxStatus, ProviderCapabilities, ProviderKind, RecurrenceScope, RsvpStatus, SystemRole,
    ThreadId,
};
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::mail_queries::FolderScope;
use pigeon_store::outbox::{CalendarRsvpRequest, DraftSaveRequest, SendHoldRequest};
use pigeon_store::search::parse_search_query;
use pigeon_store::writer::{
    CalendarSyncBatch, IngestCalendarEvent, IngestMessage, MailSyncBatch, MessageCollectionDelta,
    PimStore, StoreConfig,
};
use tempfile::tempdir;

fn make_store() -> (tempfile::TempDir, PimStore) {
    let dir = tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("pim.sqlite"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");
    (dir, store)
}

fn seed_account_and_inbox(store: &PimStore) -> (AccountId, CollectionId, CollectionId) {
    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let archive_id = CollectionId::new_v7();

    let account = Account {
        id: account_id,
        provider: ProviderKind::ImapSmtpCalDav,
        primary_email: format!("user-{account_id}@example.com"),
        display_name: "Test User".to_string(),
        accent_color_hex: 0x0078D4,
        mail_sync_cursor: Default::default(),
        mail_capabilities: ProviderCapabilities::imap_smtp_default(),
        cal_capabilities: CalendarCapabilities::caldav_default(),
        settings: AccountSettings::default(),
        created_at: Utc.timestamp_millis_opt(1_700_000_000_000).unwrap(),
    };
    store.upsert_account(&account).expect("upsert account");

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

    store
        .upsert_collection(&Collection {
            id: archive_id,
            account_id,
            remote_id: "ARCHIVE".to_string(),
            display_name: "Archive".to_string(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(SystemRole::Archive),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert archive");

    (account_id, inbox_id, archive_id)
}

fn make_ingest_message(
    account_id: AccountId,
    thread_id: ThreadId,
    remote_id: &str,
    subject: &str,
    snippet: &str,
    sent_ms: i64,
    collection_ids: Vec<CollectionId>,
) -> IngestMessage {
    let ts = Utc.timestamp_millis_opt(sent_ms).unwrap();
    IngestMessage {
        message: Message {
            id: MessageId::new_v7(),
            thread_id,
            account_id,
            remote_id: remote_id.to_string(),
            rfc_message_id: Some(format!("<{remote_id}@example.com>")),
            header_fingerprint: format!("fp-{remote_id}"),
            orphaned_at: None,
            in_reply_to: None,
            references: Vec::new(),
            from: vec![EmailAddress::new(Some("Alice"), "alice@example.com")],
            to: vec![EmailAddress::new(Some("User"), "user@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: subject.to_string(),
            novel_snippet: snippet.to_string(),
            plain_search_text: snippet.to_string(),
            sent_at: ts,
            received_at: ts,
            is_unread: true,
            is_starred: false,
            is_draft: false,
            is_optimistic_send: false,
            body_cache_state: BodyCacheState::BodyCached,
            sanitized_html_relpath: None,
            quoted_html_relpath: None,
            raw_eml_relpath: None,
        },
        remote_thread_id: Some(format!("rt-{thread_id}")),
        collection_ids: collection_ids.into_iter().map(|c| (c, None)).collect(),
        attachments: Vec::new(),
        invite_links: Vec::new(),
    }
}

#[test]
fn outbox_mutation_seq_shadows_stale_remote_sync_deltas() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let thread_id = ThreadId::new_v7();

    let msg = make_ingest_message(
        account_id,
        thread_id,
        "gm-1",
        "Quarterly Plan",
        "Please review",
        1_700_000_010_000,
        vec![inbox_id],
    );
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![msg.clone()],
                ..Default::default()
            },
        )
        .expect("initial sync");

    let t = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(t.in_inbox);
    assert!(!t.is_done_archived);

    // User marks Done optimistically; mutation sits in outbox_mutations as Queued.
    let outcome = store
        .mark_done_archive(account_id, thread_id)
        .expect("mark done");
    assert!(!outcome.coalesced);

    let t = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(!t.in_inbox);
    assert!(t.is_done_archived);

    // Stale remote delta arrives claiming the message is still in INBOX!
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![msg],
                collection_updates: vec![MessageCollectionDelta {
                    remote_id: "gm-1".to_string(),
                    add_collection_ids: vec![inbox_id],
                    remove_collection_ids: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("stale sync");

    // Shadowing MUST preserve optimistic Done state!
    let t = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(
        !t.in_inbox,
        "stale delta must not resurrect thread into inbox"
    );
    assert!(t.is_done_archived, "stale delta must preserve Done state");

    // Once connector completes the mutation, future sync deltas apply normally.
    let claimed = store
        .claim_next_mail_mutation(account_id, Utc::now())
        .expect("claim")
        .expect("has queued mutation");
    assert_eq!(claimed.id, outcome.mutation_id);
    assert_eq!(claimed.status, OutboxStatus::InFlight);
    store
        .complete_mail_mutation(claimed.id)
        .expect("complete mutation");

    assert!(
        store
            .list_pending_mail_outbox(account_id)
            .expect("list")
            .is_empty()
    );
}

#[test]
fn rapid_active_done_active_toggles_coalesce_in_place() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let thread_id = ThreadId::new_v7();

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    thread_id,
                    "gm-coalesce",
                    "Toggle Test",
                    "Body",
                    1_700_000_020_000,
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest");

    let first = store
        .mark_done_archive(account_id, thread_id)
        .expect("mark done");
    assert!(!first.cancelled_opposite);
    assert_eq!(
        store
            .list_pending_mail_outbox(account_id)
            .expect("list")
            .len(),
        1
    );

    // Opposite toggle before dispatch cancels the queued mutation cleanly!
    let second = store
        .reopen_to_inbox(account_id, thread_id)
        .expect("reopen");
    assert!(second.coalesced);
    assert!(second.cancelled_opposite);
    assert!(
        store
            .list_pending_mail_outbox(account_id)
            .expect("list")
            .is_empty(),
        "Active -> Done -> Active before dispatch should leave zero queued mutations"
    );

    let t = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(t.in_inbox);
    assert!(!t.is_done_archived);
}

#[test]
fn rollback_restores_undo_snapshot_and_broadcasts_dirty_event() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let thread_id = ThreadId::new_v7();
    let dirty_rx = store.subscribe_dirty();

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    thread_id,
                    "gm-rb",
                    "Rollback Test",
                    "Body",
                    1_700_000_030_000,
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest");

    let outcome = store
        .mark_done_archive(account_id, thread_id)
        .expect("mark done");
    let t = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(!t.in_inbox && t.is_done_archived);

    // Drain prior dirty events.
    while dirty_rx.try_recv().is_ok() {}

    store
        .rollback_mutation(outcome.mutation_id, "HTTP 403 insufficient scope")
        .expect("rollback");

    let restored = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(restored.in_inbox);
    assert!(!restored.is_done_archived);

    let mut saw_rollback_event = false;
    while let Ok(evt) = dirty_rx.try_recv() {
        if let DirtyEvent::MutationRolledBack {
            mutation_id,
            reason,
            ..
        } = evt
        {
            assert_eq!(mutation_id, outcome.mutation_id);
            assert!(reason.contains("403"));
            saw_rollback_event = true;
        }
    }
    assert!(
        saw_rollback_event,
        "must broadcast DirtyEvent::MutationRolledBack"
    );
}

#[test]
fn undo_send_hold_cancel_flush_and_snooze_wake_work_end_to_end() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let now = Utc.timestamp_millis_opt(1_700_001_000_000).unwrap();

    // 1. Undo-Send hold & cancel before expiry
    let send_req_1 = SendHoldRequest {
        account_id,
        thread_id: None,
        from: EmailAddress::new(Some("Me"), "me@example.com"),
        to: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
        subject: "Cancel me".to_string(),
        snippet: "Oops typo".to_string(),
        rfc_message_id: "<cancel-1@gpui-mail.test>".to_string(),
        raw_eml_relpath: "acc/eml/00/cancel.eml.zst".to_string(),
        associated_remote_draft_id: None,
        hold_duration_secs: 15,
        now,
    };
    let hold_1 = store
        .enqueue_send_with_hold(send_req_1)
        .expect("enqueue hold 1");
    assert!(
        store
            .claim_next_mail_mutation(account_id, now)
            .expect("claim")
            .is_none(),
        "pending_hold must not be claimed before hold expires"
    );
    assert!(
        store
            .cancel_undo_send(hold_1.mutation_id)
            .expect("cancel hold 1"),
        "cancel before flush must succeed"
    );
    assert!(
        store
            .list_pending_mail_outbox(account_id)
            .expect("list")
            .is_empty()
    );

    // 2. Undo-Send hold & flush when due
    let send_req_2 = SendHoldRequest {
        account_id,
        thread_id: None,
        from: EmailAddress::new(Some("Me"), "me@example.com"),
        to: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
        subject: "Deliver me".to_string(),
        snippet: "Looks good".to_string(),
        rfc_message_id: "<deliver-2@gpui-mail.test>".to_string(),
        raw_eml_relpath: "acc/eml/00/deliver.eml.zst".to_string(),
        associated_remote_draft_id: None,
        hold_duration_secs: 10,
        now,
    };
    let hold_2 = store
        .enqueue_send_with_hold(send_req_2)
        .expect("enqueue hold 2");
    assert!(
        store
            .flush_due_holds(now + Duration::seconds(5))
            .expect("too early")
            .is_empty()
    );
    let flushed = store
        .flush_due_holds(now + Duration::seconds(11))
        .expect("due");
    assert_eq!(flushed, vec![hold_2.mutation_id]);
    assert!(
        !store
            .cancel_undo_send(hold_2.mutation_id)
            .expect("cancel after flush"),
        "cannot cancel after promoted to queued"
    );

    let claimed = store
        .claim_next_mail_mutation(account_id, now + Duration::seconds(12))
        .expect("claim")
        .expect("promoted send");
    assert!(matches!(claimed.op, OutboxOp::SendMessage { .. }));
    store
        .mark_send_smtp_transmitted(claimed.id)
        .expect("mark smtp transmitted");

    // Simulate crash recovery while SendMessage is in_flight.
    let recovery = store
        .recover_outbox_on_startup(now + Duration::seconds(20))
        .expect("startup recovery");
    assert_eq!(recovery.interrupted_in_flight_sends.len(), 1);
    if let OutboxOp::SendMessage {
        smtp_transmitted, ..
    } = &recovery.interrupted_in_flight_sends[0].op
    {
        assert!(*smtp_transmitted);
    } else {
        panic!("expected SendMessage");
    }

    // 3. Snooze & wake_due_snoozes
    let snooze_tid = ThreadId::new_v7();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    snooze_tid,
                    "gm-snooze",
                    "Remind me later",
                    "Check tomorrow",
                    now.timestamp_millis(),
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest snooze thread");

    let wake_at = now + Duration::hours(2);
    store
        .snooze_thread(account_id, snooze_tid, wake_at, vec![inbox_id], now)
        .expect("snooze");
    let snoozed = store
        .get_thread_summary(snooze_tid)
        .expect("get")
        .expect("exists");
    assert!(!snoozed.in_inbox);
    assert_eq!(snoozed.snoozed_until, Some(wake_at));

    assert!(
        store
            .wake_due_snoozes(now + Duration::hours(1))
            .expect("not yet due")
            .is_empty()
    );
    let woken = store.wake_due_snoozes(wake_at).expect("due wake");
    assert_eq!(woken, vec![snooze_tid]);

    let awake = store
        .get_thread_summary(snooze_tid)
        .expect("get")
        .expect("exists");
    assert!(awake.in_inbox);
    assert_eq!(awake.snoozed_until, None);
}

#[test]
fn calendar_rsvp_outbox_shadows_stale_calendar_sync() {
    let (_dir, store) = make_store();
    let (account_id, _inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let calendar_id = CalendarId::new_v7();
    let event_id = EventId::new_v7();
    let start = Utc.timestamp_millis_opt(1_700_005_000_000).unwrap();
    let end = start + Duration::hours(1);

    let calendar = Calendar {
        id: calendar_id,
        account_id,
        remote_id_or_href: "primary".to_string(),
        display_name: "Primary".to_string(),
        color_hex: 0x0078D4,
        timezone_iana: "Asia/Seoul".to_string(),
        is_primary: true,
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: None,
    };

    let event = CalendarEvent {
        id: event_id,
        calendar_id,
        account_id,
        remote_id_or_href: "gcal-ev-1".to_string(),
        remote_etag: Some("\"etag-1\"".to_string()),
        ical_uid: "uid-sync-1@example.com".to_string(),
        recurrence_id_utc: None,
        sequence: 1,
        summary: "Architecture Review".to_string(),
        description: String::new(),
        location: None,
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
        organizer: Some(EmailAddress::new(Some("Alice"), "alice@example.com")),
        organizer_dtstamp_utc: Some(start),
        self_rsvp: Some(RsvpStatus::NeedsAction),
        raw_ics_relpath: None,
    };

    let attendee = EventAttendee {
        event_id,
        email: "me@example.com".to_string(),
        display_name: Some("Me".to_string()),
        is_organizer: false,
        is_self: true,
        partstat: RsvpStatus::NeedsAction,
        rsvp_requested: true,
        attendee_dtstamp_utc: Some(start),
        comment: None,
    };

    let occ = CalendarOccurrence {
        event_id,
        calendar_id,
        account_id,
        ical_uid: event.ical_uid.clone(),
        occurrence_start: start,
        occurrence_end: end,
        is_all_day: false,
        self_rsvp_status: Some(RsvpStatus::NeedsAction),
    };

    store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: vec![calendar],
                upserted_events: vec![IngestCalendarEvent {
                    event: event.clone(),
                    attendees: vec![attendee.clone()],
                    occurrences: vec![occ.clone()],
                }],
                ..Default::default()
            },
        )
        .expect("initial calendar sync");

    let rsvp = store
        .enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id,
            calendar_id,
            event_id,
            ical_uid: event.ical_uid.clone(),
            sequence: event.sequence,
            scope: RecurrenceScope::EntireSeries,
            response: RsvpStatus::Accepted,
            comment: None,
            source_message_id: None,
        })
        .expect("enqueue rsvp");

    // Stale sync arrives saying self_rsvp is still NeedsAction.
    store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                upserted_events: vec![IngestCalendarEvent {
                    event,
                    attendees: vec![attendee],
                    occurrences: vec![occ],
                }],
                ..Default::default()
            },
        )
        .expect("stale calendar sync");

    let loaded = store
        .get_calendar_event(event_id)
        .expect("get event")
        .expect("exists");
    assert_eq!(
        loaded.self_rsvp,
        Some(RsvpStatus::Accepted),
        "pending calendar_outbox RSVP must shadow stale sync"
    );

    // Rollback restores NeedsAction cleanly.
    store
        .rollback_calendar_mutation(rsvp.mutation_id, "412 Precondition Failed")
        .expect("rollback rsvp");
    let rolled_back = store
        .get_calendar_event(event_id)
        .expect("get event")
        .expect("exists");
    assert_eq!(rolled_back.self_rsvp, Some(RsvpStatus::NeedsAction));
}

#[test]
fn star_unread_trash_mute_and_retry_backoff_respect_schedule() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let thread_id = ThreadId::new_v7();
    let now = Utc.timestamp_millis_opt(1_700_002_000_000).unwrap();

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    thread_id,
                    "gm-flags",
                    "Flags Test",
                    "Body",
                    now.timestamp_millis(),
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest");

    store
        .set_starred(account_id, thread_id, true)
        .expect("star");
    store
        .set_unread(account_id, thread_id, false)
        .expect("read");
    store
        .mute_thread(account_id, thread_id, true)
        .expect("mute");

    let t = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(t.is_starred);
    assert_eq!(t.unread_count, 0);
    assert!(t.is_muted);

    // Claim first queued mutation, fail with backoff, verify it cannot be reclaimed before retry_at.
    let claimed = store
        .claim_next_mail_mutation(account_id, now)
        .expect("claim")
        .expect("has mutation");
    let retry_at = now + Duration::seconds(30);
    store
        .fail_mail_mutation_with_backoff(claimed.id, "429 rate limited", retry_at)
        .expect("backoff");

    // Claim remaining mutation (set_unread) and complete it.
    let second = store
        .claim_next_mail_mutation(account_id, now)
        .expect("claim second")
        .expect("second mutation");
    store
        .complete_mail_mutation(second.id)
        .expect("complete second");

    assert!(
        store
            .claim_next_mail_mutation(account_id, now + Duration::seconds(10))
            .expect("before retry")
            .is_none(),
        "backoff mutation must not be claimed before next_retry_at"
    );

    let reclaimed = store
        .claim_next_mail_mutation(account_id, retry_at)
        .expect("at retry")
        .expect("reclaimed");
    assert_eq!(reclaimed.id, claimed.id);
    assert_eq!(reclaimed.attempts, 2);
    store
        .complete_mail_mutation(reclaimed.id)
        .expect("complete");

    store.move_to_trash(account_id, thread_id).expect("trash");
    let trashed = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(trashed.in_trash_only);
    assert!(!trashed.in_inbox);
    assert!(!trashed.is_done_archived);

    let wake_at = now + Duration::hours(1);
    store
        .snooze_thread(account_id, thread_id, wake_at, vec![inbox_id], now)
        .expect("snooze");
    let scheduled = store
        .list_scheduled_snoozes(Some(account_id))
        .expect("list snoozes");
    assert_eq!(scheduled.len(), 1);
    assert_eq!(scheduled[0].thread_id, thread_id);
}

#[test]
fn clear_local_sync_cache_refuses_when_mail_or_calendar_outbox_has_pending_changes() {
    use pigeon_core::model::SyncCursor;

    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let thread_id = ThreadId::new_v7();
    let now = Utc.timestamp_millis_opt(1_700_003_000_000).unwrap();

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    thread_id,
                    "gm-cache-guard",
                    "Pending Guard",
                    "Keep me",
                    now.timestamp_millis(),
                    vec![inbox_id],
                )],
                updated_cursor: Some(SyncCursor::Gmail {
                    history_id: Some("42".to_string()),
                    backfill_page_token: None,
                }),
                ..Default::default()
            },
        )
        .expect("ingest");

    let blob_ref = store
        .blobs()
        .write_raw_eml(account_id, b"Subject: Pending Guard\r\n\r\nKeep me")
        .expect("write raw eml");
    assert!(store.blobs().read_raw_eml(&blob_ref.relpath, None).is_ok());

    let send_receipt = store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id,
            thread_id: None,
            from: EmailAddress::new(Some("Me"), "a@example.com"),
            to: vec![EmailAddress::new(None::<String>, "b@example.com")],
            subject: "Unsent".to_string(),
            snippet: "Body".to_string(),
            rfc_message_id: "<guard-1@pigeon.test>".to_string(),
            raw_eml_relpath: blob_ref.relpath.clone(),
            associated_remote_draft_id: None,
            hold_duration_secs: 10,
            now,
        })
        .expect("enqueue send hold");

    let err = store
        .clear_local_sync_cache()
        .expect_err("must refuse cache clear while mail send is pending");
    assert!(
        matches!(err, pigeon_store::StoreError::InvalidState(ref msg) if msg.contains("pending changes")),
        "unexpected error: {err:?}"
    );
    assert!(store.get_thread_summary(thread_id).unwrap().is_some());
    assert!(store.blobs().read_raw_eml(&blob_ref.relpath, None).is_ok());
    assert_eq!(
        store
            .get_account(account_id)
            .unwrap()
            .unwrap()
            .mail_sync_cursor,
        SyncCursor::Gmail {
            history_id: Some("42".to_string()),
            backfill_page_token: None,
        }
    );

    store
        .cancel_undo_send(send_receipt.mutation_id)
        .expect("cancel held send");

    let calendar_id = CalendarId::new_v7();
    let event_id = EventId::new_v7();
    let cal = Calendar {
        id: calendar_id,
        account_id,
        remote_id_or_href: "/cal/work/".to_string(),
        display_name: "Work".to_string(),
        color_hex: 0x2563EB,
        timezone_iana: "UTC".to_string(),
        is_primary: true,
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: None,
    };
    let event = CalendarEvent {
        id: event_id,
        calendar_id,
        account_id,
        remote_id_or_href: "/cal/work/ev-guard.ics".to_string(),
        remote_etag: Some("\"e1\"".to_string()),
        ical_uid: "uid-guard@example.com".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "Guard Sync".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: now,
        end_utc: now + Duration::hours(1),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: None,
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: Some(EmailAddress::new(None::<String>, "org@example.com")),
        organizer_dtstamp_utc: Some(now),
        self_rsvp: Some(RsvpStatus::NeedsAction),
        raw_ics_relpath: None,
    };
    let occ = CalendarOccurrence {
        event_id,
        calendar_id,
        account_id,
        ical_uid: event.ical_uid.clone(),
        occurrence_start: now,
        occurrence_end: now + Duration::hours(1),
        is_all_day: false,
        self_rsvp_status: Some(RsvpStatus::NeedsAction),
    };
    store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: vec![cal],
                upserted_events: vec![IngestCalendarEvent {
                    event: event.clone(),
                    attendees: vec![],
                    occurrences: vec![occ],
                }],
                ..Default::default()
            },
        )
        .expect("seed calendar");

    let rsvp = store
        .enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id,
            calendar_id,
            event_id,
            ical_uid: event.ical_uid.clone(),
            sequence: 0,
            scope: RecurrenceScope::EntireSeries,
            response: RsvpStatus::Accepted,
            comment: None,
            source_message_id: None,
        })
        .expect("enqueue calendar rsvp");

    let err = store
        .clear_local_sync_cache()
        .expect_err("must refuse cache clear while calendar outbox has pending changes");
    assert!(
        matches!(err, pigeon_store::StoreError::InvalidState(ref msg) if msg.contains("pending changes")),
        "unexpected error: {err:?}"
    );
    assert!(store.get_calendar_event(event_id).unwrap().is_some());
    assert_eq!(
        store
            .list_pending_calendar_outbox(account_id)
            .unwrap()
            .len(),
        1
    );

    store
        .rollback_calendar_mutation(rsvp.mutation_id, "412 Precondition Failed")
        .expect("mark calendar mutation failed_permanent");

    let cleared_accounts = store
        .clear_local_sync_cache()
        .expect("cache clear succeeds once no pending changes remain");
    assert_eq!(cleared_accounts, vec![account_id]);
    assert!(store.get_thread_summary(thread_id).unwrap().is_none());
    assert!(store.get_calendar_event(event_id).unwrap().is_none());
    assert_eq!(store.blobs().total_bytes(), 0);
}

fn upsert_role_collection(
    store: &PimStore,
    account_id: AccountId,
    remote_id: &str,
    display_name: &str,
    role: SystemRole,
) -> CollectionId {
    let id = CollectionId::new_v7();
    store
        .upsert_collection(&Collection {
            id,
            account_id,
            remote_id: remote_id.to_string(),
            display_name: display_name.to_string(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(role),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert role collection");
    id
}

#[test]
fn standalone_draft_move_to_trash_updates_drafts_trash_search_and_counts() {
    let (_dir, store) = make_store();
    let (account_id, _inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let drafts_id =
        upsert_role_collection(&store, account_id, "Drafts", "Drafts", SystemRole::Drafts);
    let trash_id = upsert_role_collection(&store, account_id, "Trash", "Trash", SystemRole::Trash);
    let _spam_id = upsert_role_collection(&store, account_id, "Spam", "Spam", SystemRole::Spam);
    let now = Utc.timestamp_millis_opt(1_700_004_000_000).unwrap();

    let draft_blob = store
        .blobs()
        .write_raw_eml(account_id, b"Subject: Standalone Draft\r\n\r\nHello draft")
        .expect("write draft blob");
    let saved = store
        .save_draft(DraftSaveRequest {
            account_id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some("Me"), "me@example.com"),
            to: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Standalone Draft".to_string(),
            snippet: "Hello draft".to_string(),
            raw_eml_relpath: draft_blob.relpath,
            now,
        })
        .expect("save draft");

    assert_eq!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
            .expect("unified drafts")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![saved.thread_id]
    );
    assert_eq!(
        store
            .list_folder_threads(
                FolderScope::Collection(drafts_id),
                Some(account_id),
                20,
                None
            )
            .expect("account drafts")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![saved.thread_id]
    );
    assert_eq!(
        store
            .search_threads(&parse_search_query("in:drafts"), 20)
            .expect("search in:drafts")
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![saved.thread_id]
    );
    let before = store.count_mailbox_folders().expect("counts before trash");
    assert_eq!(before.drafts, 1);
    assert_eq!(before.trash, 0);
    let summary_before = store
        .get_thread_summary(saved.thread_id)
        .expect("summary")
        .expect("exists");
    assert!(!summary_before.in_inbox);
    assert!(!summary_before.is_done_archived);
    assert!(!summary_before.in_trash_only);

    store
        .move_to_trash(account_id, saved.thread_id)
        .expect("trash standalone draft");

    assert!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
            .expect("unified drafts after trash")
            .items
            .is_empty()
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Collection(drafts_id),
                Some(account_id),
                20,
                None
            )
            .expect("account drafts after trash")
            .items
            .is_empty()
    );
    assert!(
        store
            .search_threads(&parse_search_query("in:drafts"), 20)
            .expect("search in:drafts after trash")
            .is_empty()
    );
    let after = store.count_mailbox_folders().expect("counts after trash");
    assert_eq!(after.drafts, 0);
    assert_eq!(after.trash, 1);
    let summary_after = store
        .get_thread_summary(saved.thread_id)
        .expect("summary")
        .expect("exists");
    assert!(summary_after.in_trash_only);
    assert!(!summary_after.in_inbox);
    assert!(!summary_after.is_done_archived);
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Trash, None, 20, None)
            .expect("trash list")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![saved.thread_id]
    );
    assert_eq!(
        store
            .list_folder_threads(
                FolderScope::Collection(trash_id),
                Some(account_id),
                20,
                None
            )
            .expect("account trash list")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![saved.thread_id]
    );
    assert_eq!(
        store
            .search_threads(&parse_search_query("in:trash"), 20)
            .expect("search in:trash")
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![saved.thread_id]
    );

    let spam_blob = store
        .blobs()
        .write_raw_eml(account_id, b"Subject: Spam Draft\r\n\r\nJunk draft")
        .expect("write spam draft blob");
    let spam_saved = store
        .save_draft(DraftSaveRequest {
            account_id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some("Me"), "me@example.com"),
            to: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Spam Draft".to_string(),
            snippet: "Junk draft".to_string(),
            raw_eml_relpath: spam_blob.relpath,
            now: now + Duration::seconds(1),
        })
        .expect("save spam draft");
    store
        .set_thread_spam(account_id, spam_saved.thread_id, true)
        .expect("mark draft spam");
    let spam_counts = store.count_mailbox_folders().expect("counts after spam");
    assert_eq!(spam_counts.drafts, 0);
    assert_eq!(spam_counts.spam, 1);
    assert!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
            .expect("drafts after spam")
            .items
            .is_empty()
    );
}

#[test]
fn reply_draft_moves_to_trash_with_inbox_thread_for_store_imap_and_graph() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let drafts_id =
        upsert_role_collection(&store, account_id, "Drafts", "Drafts", SystemRole::Drafts);
    let _trash_id = upsert_role_collection(&store, account_id, "Trash", "Trash", SystemRole::Trash);
    let now_ms = 1_700_005_000_000;

    let imap_thread_id = ThreadId::new_v7();
    let mut imap_inbox = make_ingest_message(
        account_id,
        imap_thread_id,
        "INBOX:10",
        "Project Update",
        "Incoming body",
        now_ms,
        vec![inbox_id],
    );
    imap_inbox.collection_ids = vec![(inbox_id, Some(10))];

    let mut imap_reply_draft = make_ingest_message(
        account_id,
        imap_thread_id,
        "Drafts:20",
        "Re: Project Update",
        "WIP reply",
        now_ms + 1_000,
        vec![drafts_id],
    );
    imap_reply_draft.message.is_draft = true;
    imap_reply_draft.message.is_unread = false;
    imap_reply_draft.collection_ids = vec![(drafts_id, Some(20))];

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![imap_inbox, imap_reply_draft],
                ..Default::default()
            },
        )
        .expect("ingest imap inbox + reply draft");

    let before = store.count_mailbox_folders().expect("counts before trash");
    assert_eq!(before.active_inbox, 1);
    assert_eq!(before.drafts, 1);
    assert_eq!(before.trash, 0);

    store
        .move_to_trash(account_id, imap_thread_id)
        .expect("trash imap thread");
    let after = store.count_mailbox_folders().expect("counts after trash");
    assert_eq!(after.active_inbox, 0);
    assert_eq!(after.drafts, 0);
    assert_eq!(after.trash, 1);
    assert!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
            .expect("drafts")
            .items
            .is_empty()
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Collection(drafts_id),
                Some(account_id),
                20,
                None
            )
            .expect("account drafts")
            .items
            .is_empty()
    );
    assert!(
        store
            .get_thread_summary(imap_thread_id)
            .expect("summary")
            .expect("exists")
            .in_trash_only
    );

    let copies = store
        .copies_for_op(&OutboxOp::TrashThreads {
            thread_ids: vec![imap_thread_id],
        })
        .expect("imap copies for trash");
    let mut flat_copies: Vec<(String, u32)> = copies
        .into_iter()
        .flat_map(|fc| {
            fc.copies
                .into_iter()
                .map(move |c| (fc.collection_remote_id.clone(), c.uid))
        })
        .collect();
    flat_copies.sort();
    assert_eq!(
        flat_copies,
        vec![("Drafts".to_string(), 20), ("INBOX".to_string(), 10)]
    );

    let graph_thread_id = ThreadId::new_v7();
    let graph_inbox = make_ingest_message(
        account_id,
        graph_thread_id,
        "graph-inbox-1",
        "Graph Thread",
        "Incoming graph body",
        now_ms + 2_000,
        vec![inbox_id],
    );
    let mut graph_draft = make_ingest_message(
        account_id,
        graph_thread_id,
        "graph-draft-1",
        "Re: Graph Thread",
        "Draft reply on Graph",
        now_ms + 3_000,
        vec![drafts_id],
    );
    graph_draft.message.is_draft = true;
    graph_draft.message.is_unread = false;

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![graph_inbox, graph_draft],
                ..Default::default()
            },
        )
        .expect("ingest graph inbox + reply draft");

    let graph_trash = store
        .move_to_trash(account_id, graph_thread_id)
        .expect("trash graph thread");
    let mut trash_remote_ids = store
        .message_remote_ids_for_mutation(graph_trash.mutation_id)
        .expect("graph trash remote ids");
    trash_remote_ids.sort();
    assert_eq!(
        trash_remote_ids,
        vec!["graph-draft-1".to_string(), "graph-inbox-1".to_string()]
    );

    let graph_delete = store
        .delete_thread_forever(account_id, graph_thread_id)
        .expect("delete graph thread forever");
    let mut delete_remote_ids = store
        .message_remote_ids_for_mutation(graph_delete.mutation_id)
        .expect("graph delete remote ids");
    delete_remote_ids.sort();
    assert_eq!(
        delete_remote_ids,
        vec!["graph-draft-1".to_string(), "graph-inbox-1".to_string()]
    );
}

#[test]
fn unfiled_local_draft_trashed_before_drafts_collection_exists_and_rollback_restores() {
    let (_dir, store) = make_store();
    let (account_id, _inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let _trash_id = upsert_role_collection(&store, account_id, "Trash", "Trash", SystemRole::Trash);
    let now = Utc.timestamp_millis_opt(1_700_006_000_000).unwrap();

    let draft_blob = store
        .blobs()
        .write_raw_eml(account_id, b"Subject: Unfiled Draft\r\n\r\nLocal only")
        .expect("write blob");
    let saved = store
        .save_draft(DraftSaveRequest {
            account_id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some("Me"), "me@example.com"),
            to: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Unfiled Draft".to_string(),
            snippet: "Local only".to_string(),
            raw_eml_relpath: draft_blob.relpath,
            now,
        })
        .expect("save unfiled draft");

    let before = store.count_mailbox_folders().expect("counts before");
    assert_eq!(before.drafts, 1);
    assert_eq!(before.trash, 0);
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
            .expect("unified drafts")
            .items
            .len(),
        1
    );

    let trash_outcome = store
        .move_to_trash(account_id, saved.thread_id)
        .expect("trash unfiled draft");
    let after = store.count_mailbox_folders().expect("counts after");
    assert_eq!(after.drafts, 0);
    assert_eq!(after.trash, 1);
    assert!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
            .expect("drafts empty")
            .items
            .is_empty()
    );
    assert!(
        store
            .search_threads(&parse_search_query("in:drafts"), 20)
            .expect("in:drafts empty")
            .is_empty()
    );
    assert!(
        store
            .get_thread_summary(saved.thread_id)
            .expect("summary")
            .expect("exists")
            .in_trash_only
    );
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Trash, None, 20, None)
            .expect("trash list")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![saved.thread_id]
    );

    store
        .rollback_mutation(trash_outcome.mutation_id, "server rejected trash")
        .expect("rollback trash");
    let restored = store.count_mailbox_folders().expect("counts restored");
    assert_eq!(restored.drafts, 1);
    assert_eq!(restored.trash, 0);
    assert!(
        !store
            .get_thread_summary(saved.thread_id)
            .expect("summary")
            .expect("exists")
            .in_trash_only
    );
}

#[test]
fn untrash_restores_standalone_and_mixed_drafts_to_drafts_and_includes_spam_targets() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let trash_id = upsert_role_collection(&store, account_id, "Trash", "Trash", SystemRole::Trash);
    let spam_id = upsert_role_collection(&store, account_id, "Spam", "Spam", SystemRole::Spam);
    let now = Utc.timestamp_millis_opt(1_700_007_000_000).unwrap();
    let now_ms = now.timestamp_millis();

    let unfiled_blob = store
        .blobs()
        .write_raw_eml(account_id, b"Subject: Unfiled Untrash\r\n\r\nLocal only")
        .expect("write blob");
    let unfiled = store
        .save_draft(DraftSaveRequest {
            account_id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some("Me"), "me@example.com"),
            to: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Unfiled Untrash".to_string(),
            snippet: "Local only".to_string(),
            raw_eml_relpath: unfiled_blob.relpath,
            now,
        })
        .expect("save unfiled draft");
    let trash_unfiled = store
        .move_to_trash(account_id, unfiled.thread_id)
        .expect("trash unfiled draft");
    store
        .complete_mail_mutation(trash_unfiled.mutation_id)
        .expect("complete trash");
    assert_eq!(store.count_mailbox_folders().expect("counts").drafts, 0);
    assert_eq!(store.count_mailbox_folders().expect("counts").trash, 1);

    let untrash_unfiled = store
        .untrash_thread(account_id, unfiled.thread_id, false)
        .expect("untrash unfiled draft without Drafts collection");
    let unfiled_summary = store
        .get_thread_summary(unfiled.thread_id)
        .expect("summary")
        .expect("unfiled draft must not be orphaned");
    assert!(!unfiled_summary.in_inbox);
    assert!(!unfiled_summary.in_trash_only);
    assert!(!unfiled_summary.is_done_archived);
    let counts = store.count_mailbox_folders().expect("counts after untrash");
    assert_eq!(counts.drafts, 1);
    assert_eq!(counts.trash, 0);
    assert_eq!(counts.active_inbox, 0);
    store
        .complete_mail_mutation(untrash_unfiled.mutation_id)
        .expect("complete untrash");

    let drafts_id =
        upsert_role_collection(&store, account_id, "Drafts", "Drafts", SystemRole::Drafts);

    let mixed_tid = ThreadId::new_v7();
    let received = make_ingest_message(
        account_id,
        mixed_tid,
        "graph-mixed-inbox-1",
        "Mixed Thread",
        "Incoming message",
        now_ms + 1_000,
        vec![inbox_id],
    );
    let mut reply_draft = make_ingest_message(
        account_id,
        mixed_tid,
        "graph-mixed-draft-1",
        "Re: Mixed Thread",
        "Reply draft body",
        now_ms + 2_000,
        vec![drafts_id],
    );
    reply_draft.message.is_draft = true;
    reply_draft.message.is_unread = false;
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![received, reply_draft],
                ..Default::default()
            },
        )
        .expect("ingest mixed thread");

    let mixed_trash = store
        .move_to_trash(account_id, mixed_tid)
        .expect("trash mixed");
    store
        .complete_mail_mutation(mixed_trash.mutation_id)
        .expect("complete mixed trash");
    assert!(
        store
            .get_thread_summary(mixed_tid)
            .expect("summary")
            .expect("exists")
            .in_trash_only
    );

    let mixed_untrash = store
        .untrash_thread(account_id, mixed_tid, true)
        .expect("untrash mixed");
    let untrash_targets = store
        .mutation_target_messages(mixed_untrash.mutation_id)
        .expect("untrash targets");
    assert!(
        untrash_targets
            .iter()
            .any(|m| { m.remote_id == "graph-mixed-inbox-1" && !m.is_draft })
    );
    assert!(
        untrash_targets
            .iter()
            .any(|m| { m.remote_id == "graph-mixed-draft-1" && m.is_draft })
    );
    let mixed_summary = store
        .get_thread_summary(mixed_tid)
        .expect("summary")
        .expect("exists");
    assert!(mixed_summary.in_inbox);
    assert!(!mixed_summary.in_trash_only);
    assert_eq!(
        store
            .list_folder_threads(
                FolderScope::Collection(drafts_id),
                Some(account_id),
                20,
                None
            )
            .expect("drafts folder")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![mixed_tid, unfiled.thread_id]
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Collection(trash_id),
                Some(account_id),
                20,
                None
            )
            .expect("trash empty")
            .items
            .is_empty()
    );
    store
        .complete_mail_mutation(mixed_untrash.mutation_id)
        .expect("complete mixed untrash");

    let mixed_spam = store
        .set_thread_spam(account_id, mixed_tid, true)
        .expect("spam mixed");
    let spam_targets = store
        .mutation_target_messages(mixed_spam.mutation_id)
        .expect("spam targets");
    assert!(
        spam_targets
            .iter()
            .any(|m| { m.remote_id == "graph-mixed-inbox-1" && !m.is_draft })
    );
    assert!(
        spam_targets
            .iter()
            .any(|m| { m.remote_id == "graph-mixed-draft-1" && m.is_draft })
    );
    store
        .complete_mail_mutation(mixed_spam.mutation_id)
        .expect("complete spam");
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Collection(spam_id), Some(account_id), 20, None)
            .expect("spam folder")
            .items
            .len(),
        1
    );

    let mixed_unspam = store
        .set_thread_spam(account_id, mixed_tid, false)
        .expect("unspam mixed");
    let unspam_targets = store
        .mutation_target_messages(mixed_unspam.mutation_id)
        .expect("unspam targets");
    assert!(
        unspam_targets
            .iter()
            .any(|m| { m.remote_id == "graph-mixed-inbox-1" && !m.is_draft })
    );
    assert!(
        unspam_targets
            .iter()
            .any(|m| { m.remote_id == "graph-mixed-draft-1" && m.is_draft })
    );
    let restored_mixed = store
        .get_thread_summary(mixed_tid)
        .expect("summary")
        .expect("exists");
    assert!(restored_mixed.in_inbox);
    assert!(!restored_mixed.in_trash_only);
}

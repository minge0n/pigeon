use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState, Calendar,
    CalendarCapabilities, CalendarEvent, CalendarId, CalendarOccurrence, Collection, CollectionId,
    CollectionKind, DirtyEvent, EmailAddress, EventAttendee, EventId, EventStatus, InboxFilterMode,
    Message, MessageId, OutboxOp, OutboxStatus, ProviderCapabilities, ProviderKind,
    RecurrenceScope, RsvpStatus, SyncCursor, SystemRole, ThreadId,
};
use pigeon_store::CopyFlags;
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::mail_queries::{FolderScope, ThreadListQuery};
use pigeon_store::outbox::{CalendarRsvpRequest, DraftSaveRequest, SendHoldRequest};
use pigeon_store::search::parse_search_query;
use pigeon_store::writer::{
    CalendarSyncBatch, IngestCalendarEvent, IngestMessage, LocatedCopy, MailSyncBatch,
    MessageCollectionDelta, PimStore, StoreConfig,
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

#[test]
fn split_conversation_mutations_scope_to_pre_mutation_folders_and_untrash_preserves_sent() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, archive_id) = seed_account_and_inbox(&store);
    let sent_id = upsert_role_collection(&store, account_id, "Sent", "Sent", SystemRole::Sent);
    let drafts_id =
        upsert_role_collection(&store, account_id, "Drafts", "Drafts", SystemRole::Drafts);
    let trash_id = upsert_role_collection(&store, account_id, "Trash", "Trash", SystemRole::Trash);
    let spam_id = upsert_role_collection(&store, account_id, "Spam", "Spam", SystemRole::Spam);
    let now_ms = 1_700_008_000_000;

    // 1. Split conversation: Trash + Inbox + Archive.
    let split_tid = ThreadId::new_v7();
    let trash_msg = make_ingest_message(
        account_id,
        split_tid,
        "split-trash-1",
        "Split Thread",
        "Old trashed copy",
        now_ms,
        vec![trash_id],
    );
    let inbox_msg = make_ingest_message(
        account_id,
        split_tid,
        "split-inbox-1",
        "Re: Split Thread",
        "New inbox reply",
        now_ms + 1_000,
        vec![inbox_id],
    );
    let archive_msg = make_ingest_message(
        account_id,
        split_tid,
        "split-archive-1",
        "Re: Split Thread",
        "Archived message",
        now_ms + 2_000,
        vec![archive_id],
    );
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![trash_msg, inbox_msg, archive_msg],
                ..Default::default()
            },
        )
        .expect("ingest split thread");

    let archive_out = store
        .mark_done_archive(account_id, split_tid)
        .expect("archive split");
    assert_eq!(
        store
            .message_remote_ids_for_mutation(archive_out.mutation_id)
            .expect("archive targets"),
        vec!["split-inbox-1".to_string()]
    );
    store
        .complete_mail_mutation_with_receipt(archive_out.mutation_id, Default::default())
        .expect("complete archive");

    let reopen_out = store
        .reopen_to_inbox(account_id, split_tid)
        .expect("reopen split");
    let mut reopen_ids = store
        .message_remote_ids_for_mutation(reopen_out.mutation_id)
        .expect("reopen targets");
    reopen_ids.sort();
    assert_eq!(
        reopen_ids,
        vec!["split-archive-1".to_string(), "split-inbox-1".to_string()]
    );
    store
        .complete_mail_mutation_with_receipt(reopen_out.mutation_id, Default::default())
        .expect("complete reopen");

    let delete_out = store
        .delete_thread_forever(account_id, split_tid)
        .expect("delete forever from split");
    assert_eq!(
        store
            .message_remote_ids_for_mutation(delete_out.mutation_id)
            .expect("delete targets"),
        vec!["split-trash-1".to_string()]
    );
    store
        .complete_mail_mutation(delete_out.mutation_id)
        .expect("complete delete");
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Collection(inbox_id), None, 20, None)
            .expect("inbox still has split thread")
            .items
            .len(),
        1
    );

    // 2. Spam + Inbox split thread -> DeleteForever targets ONLY Spam.
    let spam_split_tid = ThreadId::new_v7();
    let spam_msg = make_ingest_message(
        account_id,
        spam_split_tid,
        "split-spam-1",
        "Spam Split",
        "Spam message",
        now_ms + 3_000,
        vec![spam_id],
    );
    let spam_inbox_msg = make_ingest_message(
        account_id,
        spam_split_tid,
        "split-spam-inbox-1",
        "Re: Spam Split",
        "Inbox reply",
        now_ms + 4_000,
        vec![inbox_id],
    );
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![spam_msg, spam_inbox_msg],
                ..Default::default()
            },
        )
        .expect("ingest spam split");
    let del_spam_out = store
        .delete_thread_forever(account_id, spam_split_tid)
        .expect("delete spam split");
    assert_eq!(
        store
            .message_remote_ids_for_mutation(del_spam_out.mutation_id)
            .expect("spam delete targets"),
        vec!["split-spam-1".to_string()]
    );
    store
        .complete_mail_mutation(del_spam_out.mutation_id)
        .expect("complete spam delete");

    // 3. Sent message + follow-up Draft -> Trash -> Untrash(false) restores Sent + Drafts.
    let account_email = store
        .get_account(account_id)
        .expect("get account")
        .expect("account exists")
        .primary_email;
    let sent_draft_tid = ThreadId::new_v7();
    let mut sent_msg = make_ingest_message(
        account_id,
        sent_draft_tid,
        "sent-orig-1",
        "Outbound Proposal",
        "Sent body",
        now_ms + 5_000,
        vec![sent_id],
    );
    sent_msg.message.from = vec![EmailAddress::new(Some("Me"), account_email.clone())];
    sent_msg.message.to = vec![EmailAddress::new(Some("Bob"), "bob@example.com")];
    sent_msg.message.is_unread = false;
    let mut followup_draft = make_ingest_message(
        account_id,
        sent_draft_tid,
        "sent-draft-1",
        "Re: Outbound Proposal",
        "Follow-up draft",
        now_ms + 6_000,
        vec![drafts_id],
    );
    followup_draft.message.from = vec![EmailAddress::new(Some("Me"), account_email)];
    followup_draft.message.is_draft = true;
    followup_draft.message.is_unread = false;
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![sent_msg, followup_draft],
                ..Default::default()
            },
        )
        .expect("ingest sent + draft");

    let trash_sent = store
        .move_to_trash(account_id, sent_draft_tid)
        .expect("trash sent+draft");
    store
        .complete_mail_mutation(trash_sent.mutation_id)
        .expect("complete trash sent+draft");
    assert!(
        store
            .list_folder_threads(FolderScope::Collection(sent_id), None, 20, None)
            .expect("sent empty after trash")
            .items
            .is_empty()
    );

    let untrash_sent = store
        .untrash_thread(account_id, sent_draft_tid, false)
        .expect("untrash sent+draft");
    let untrash_targets = store
        .mutation_target_messages(untrash_sent.mutation_id)
        .expect("untrash targets");
    assert!(
        untrash_targets
            .iter()
            .any(|t| t.remote_id == "sent-orig-1" && !t.is_draft && t.is_sent),
        "sent message must be flagged is_sent: {untrash_targets:?}"
    );
    assert!(
        untrash_targets
            .iter()
            .any(|t| t.remote_id == "sent-draft-1" && t.is_draft && !t.is_sent),
        "draft must be flagged is_draft: {untrash_targets:?}"
    );
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Collection(sent_id), None, 20, None)
            .expect("sent restored")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![sent_draft_tid]
    );
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Collection(drafts_id), None, 20, None)
            .expect("drafts restored")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![sent_draft_tid]
    );
    assert!(
        store
            .list_folder_threads(FolderScope::Collection(archive_id), None, 20, None)
            .expect("archive must not receive sent message")
            .items
            .is_empty()
    );
}

#[test]
fn delete_forever_after_thread_merge_never_targets_merged_inbox_message() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let trash_id = CollectionId::new_v7();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                collections: vec![Collection {
                    id: trash_id,
                    account_id,
                    remote_id: "Trash".to_string(),
                    display_name: "Trash".to_string(),
                    kind: CollectionKind::ImapFolder,
                    system_role: Some(SystemRole::Trash),
                    unread_threads: 0,
                    total_threads: 0,
                    imap_uid_validity: None,
                    imap_uid_next: None,
                    imap_highest_modseq: None,
                    imap_min_synced_uid: None,
                    path: Default::default(),
                }],
                ..Default::default()
            },
        )
        .expect("seed trash");

    let now_ms = Utc::now().timestamp_millis();
    let thread_a = ThreadId::new_v7();
    let thread_b = ThreadId::new_v7();

    let mut trashed_msg = make_ingest_message(
        account_id,
        thread_a,
        "msg-trash-a",
        "Trashed Topic Alpha",
        "Trashed body",
        now_ms,
        vec![trash_id],
    );
    trashed_msg.message.rfc_message_id = Some("<trash-a@example.com>".to_string());
    trashed_msg.remote_thread_id = None;
    trashed_msg.collection_ids = vec![(trash_id, Some(10))];

    let mut inbox_msg = make_ingest_message(
        account_id,
        thread_b,
        "msg-inbox-b",
        "Active Topic Beta",
        "Active inbox body",
        now_ms + 1_000,
        vec![inbox_id],
    );
    inbox_msg.message.rfc_message_id = Some("<inbox-b@example.com>".to_string());
    inbox_msg.remote_thread_id = None;
    inbox_msg.collection_ids = vec![(inbox_id, Some(20))];

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![trashed_msg, inbox_msg],
                ..Default::default()
            },
        )
        .expect("ingest disjoint threads");

    let thread_a_id = store
        .list_folder_threads(FolderScope::Collection(trash_id), None, 20, None)
        .expect("trash list")
        .items[0]
        .id;
    let thread_b_id = store
        .list_folder_threads(FolderScope::Collection(inbox_id), None, 20, None)
        .expect("inbox list")
        .items[0]
        .id;
    assert_ne!(thread_a_id, thread_b_id);

    let delete_out = store
        .delete_thread_forever(account_id, thread_a_id)
        .expect("queue delete forever on thread A");

    // Merge thread A into thread B before the outbox flushes.
    store
        .merge_threads(account_id, thread_b_id, vec![thread_a_id])
        .expect("merge thread A into thread B");

    // IMAP server copies for the mutation must still target ONLY Trash uid 10, never INBOX uid 20.
    let copies = store
        .copies_for_mutation(delete_out.mutation_id)
        .expect("copies for delete after merge");
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].collection_remote_id, "Trash");
    assert_eq!(
        copies[0].copies.iter().map(|c| c.uid).collect::<Vec<_>>(),
        vec![10]
    );

    // If the trashed copy vanishes before flush, DeleteThreadsForever must fail closed (never target INBOX).
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                vanished_copies: vec![(trash_id, 10)],
                ..Default::default()
            },
        )
        .expect("vanish trashed copy");
    assert!(
        store
            .copies_for_mutation(delete_out.mutation_id)
            .expect("copies after trash vanish")
            .is_empty(),
        "vanished trashed message must not cause DeleteForever to fall back to merged INBOX copy"
    );

    // Same invariant for server-assigned remote IDs (Graph/Gmail) via JWZ bridge merge:
    let graph_trash_tid = ThreadId::new_v7();
    let graph_inbox_tid = ThreadId::new_v7();
    let mut g_trash = make_ingest_message(
        account_id,
        graph_trash_tid,
        "graph-trash-1",
        "Bridge Alpha",
        "Trashed copy",
        now_ms + 2_000,
        vec![trash_id],
    );
    g_trash.message.rfc_message_id = Some("<bridge-a@example.com>".to_string());
    g_trash.remote_thread_id = None;
    let mut g_inbox = make_ingest_message(
        account_id,
        graph_inbox_tid,
        "graph-inbox-1",
        "Bridge Beta",
        "Live inbox copy",
        now_ms + 3_000,
        vec![inbox_id],
    );
    g_inbox.message.rfc_message_id = Some("<bridge-b@example.com>".to_string());
    g_inbox.remote_thread_id = None;
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![g_trash, g_inbox],
                ..Default::default()
            },
        )
        .expect("ingest graph bridge threads");

    let g_trash_actual_tid = store
        .list_folder_threads(FolderScope::Collection(trash_id), None, 20, None)
        .expect("graph trash thread")
        .items
        .into_iter()
        .find(|t| t.subject == "Bridge Alpha")
        .expect("found bridge trash thread")
        .id;

    let g_delete_out = store
        .delete_thread_forever(account_id, g_trash_actual_tid)
        .expect("queue delete forever on graph trash thread");

    let mut bridge = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "graph-bridge-1",
        "Re: Bridge Thread",
        "Bridging reply in inbox",
        now_ms + 4_000,
        vec![inbox_id],
    );
    bridge.message.rfc_message_id = Some("<bridge-c@example.com>".to_string());
    bridge.message.in_reply_to = Some("<bridge-b@example.com>".to_string());
    bridge.message.references = vec![
        "<bridge-a@example.com>".to_string(),
        "<bridge-b@example.com>".to_string(),
    ];
    bridge.remote_thread_id = None;
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![bridge],
                deleted_remote_ids: vec!["graph-trash-1".to_string()],
                ..Default::default()
            },
        )
        .expect("bridge merge and delete trashed message");

    assert!(
        store
            .mutation_target_messages(g_delete_out.mutation_id)
            .expect("target messages after bridge merge")
            .is_empty(),
        "DeleteThreadsForever after merge must never target merged inbox messages"
    );
    assert!(
        store
            .message_remote_ids_for_mutation(g_delete_out.mutation_id)
            .expect("remote ids after bridge merge")
            .is_empty()
    );
}

#[test]
fn pending_overlays_stay_snapshot_scoped_across_refreshes_replies_and_coalescing() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let make_role_col = |remote: &str, role: SystemRole| {
        let id = CollectionId::new_v7();
        store
            .upsert_collection(&Collection {
                id,
                account_id,
                remote_id: remote.to_string(),
                display_name: remote.to_string(),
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
            .expect("upsert collection");
        id
    };
    let trash_id = make_role_col("Trash", SystemRole::Trash);
    let sent_id = make_role_col("Sent", SystemRole::Sent);
    let all_mail_id = make_role_col("ALLMAIL", SystemRole::AllMail);
    let base_ms = 1_760_000_000_000i64;

    let msg_folders_and_orphan = |tid: ThreadId| -> Vec<(String, Vec<String>, bool)> {
        store
            .read_pool()
            .with_conn(|c| {
                let mut stmt = c.prepare(
                    "SELECT m.remote_id,
                            COALESCE((
                                SELECT group_concat(col.remote_id, '+')
                                FROM message_collections mc
                                JOIN collections col ON col.id = mc.collection_id
                                WHERE mc.message_id = m.id
                                ORDER BY col.remote_id
                            ), ''),
                            m.orphaned_at_ms IS NOT NULL
                     FROM messages m
                     WHERE m.thread_id = ?1
                     ORDER BY m.sent_at_ms ASC",
                )?;
                let rows = stmt
                    .query_map([tid.to_string()], |r| {
                        let remote_id: String = r.get(0)?;
                        let joined: String = r.get(1)?;
                        let orphaned: bool = r.get(2)?;
                        let mut cols: Vec<String> = joined
                            .split('+')
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect();
                        cols.sort();
                        Ok((remote_id, cols, orphaned))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .expect("inspect thread messages")
    };

    // 1. Split Trash + Inbox with pending DeleteForever: new Inbox reply stays live and visible.
    let split_del_tid = ThreadId::new_v7();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![
                    make_ingest_message(
                        account_id,
                        split_del_tid,
                        "s1-inbox",
                        "Split Delete",
                        "M1 inbox",
                        base_ms,
                        vec![inbox_id],
                    ),
                    make_ingest_message(
                        account_id,
                        split_del_tid,
                        "s1-trash",
                        "Split Delete",
                        "M2 trash",
                        base_ms + 1,
                        vec![trash_id],
                    ),
                ],
                ..Default::default()
            },
        )
        .expect("ingest split delete");
    let del_out = store
        .delete_thread_forever(account_id, split_del_tid)
        .expect("queue delete forever");
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    split_del_tid,
                    "s1-reply",
                    "Split Delete",
                    "M3 reply",
                    base_ms + 2,
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest reply while delete pending");
    assert_eq!(
        store
            .message_remote_ids_for_mutation(del_out.mutation_id)
            .expect("delete targets"),
        vec!["s1-trash".to_string()]
    );
    assert_eq!(
        msg_folders_and_orphan(split_del_tid),
        vec![
            ("s1-inbox".to_string(), vec!["INBOX".to_string()], false),
            ("s1-trash".to_string(), vec![], true),
            ("s1-reply".to_string(), vec!["INBOX".to_string()], false),
        ]
    );
    store
        .complete_mail_mutation_with_receipt(
            del_out.mutation_id,
            pigeon_core::model::MutationReceipt {
                deleted_remote_ids: vec!["s1-trash".to_string()],
                ..Default::default()
            },
        )
        .expect("complete delete");
    assert_eq!(
        msg_folders_and_orphan(split_del_tid),
        vec![
            ("s1-inbox".to_string(), vec!["INBOX".to_string()], false),
            ("s1-reply".to_string(), vec!["INBOX".to_string()], false),
        ]
    );

    // 2. Gmail-style labels (Trash + Inbox/AllMail): MarkRead completing before DeleteForever never strips INBOX.
    let gmail_split_tid = ThreadId::new_v7();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![
                    make_ingest_message(
                        account_id,
                        gmail_split_tid,
                        "gm-del-1",
                        "Gmail Split",
                        "Trashed",
                        base_ms + 10,
                        vec![trash_id],
                    ),
                    make_ingest_message(
                        account_id,
                        gmail_split_tid,
                        "gm-live-2",
                        "Gmail Split",
                        "Live inbox",
                        base_ms + 11,
                        vec![inbox_id, all_mail_id],
                    ),
                ],
                ..Default::default()
            },
        )
        .expect("ingest gmail split");
    let read_out = store
        .set_unread(account_id, gmail_split_tid, false)
        .expect("mark read");
    let gmail_del_out = store
        .delete_thread_forever(account_id, gmail_split_tid)
        .expect("queue gmail delete forever");
    store
        .complete_mail_mutation_with_receipt(read_out.mutation_id, Default::default())
        .expect("complete mark read first");
    assert_eq!(
        msg_folders_and_orphan(gmail_split_tid),
        vec![
            ("gm-del-1".to_string(), vec![], true),
            (
                "gm-live-2".to_string(),
                vec!["ALLMAIL".to_string(), "INBOX".to_string()],
                false,
            ),
        ]
    );
    store
        .complete_mail_mutation_with_receipt(
            gmail_del_out.mutation_id,
            pigeon_core::model::MutationReceipt {
                deleted_remote_ids: vec!["gm-del-1".to_string()],
                ..Default::default()
            },
        )
        .expect("complete gmail delete");
    assert_eq!(
        store
            .purge_expired_soft_orphans(Utc::now() + Duration::days(8))
            .expect("purge"),
        0
    );
    assert!(
        store
            .get_thread_summary(gmail_split_tid)
            .expect("summary")
            .expect("thread exists")
            .in_inbox
    );

    // 3. Inbox + Sent with pending Trash: unrelated refresh and Untrash never shift Sent into Trash.
    let sent_trash_tid = ThreadId::new_v7();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![
                    make_ingest_message(
                        account_id,
                        sent_trash_tid,
                        "st-inbox",
                        "Inbox Plus Sent",
                        "Received",
                        base_ms + 20,
                        vec![inbox_id],
                    ),
                    make_ingest_message(
                        account_id,
                        sent_trash_tid,
                        "st-sent",
                        "Inbox Plus Sent",
                        "Sent copy",
                        base_ms + 21,
                        vec![sent_id],
                    ),
                ],
                ..Default::default()
            },
        )
        .expect("ingest inbox + sent");
    let trash_out = store
        .move_to_trash(account_id, sent_trash_tid)
        .expect("queue trash");
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    sent_trash_tid,
                    "st-sent",
                    "Inbox Plus Sent",
                    "Sent copy",
                    base_ms + 21,
                    vec![sent_id],
                )],
                ..Default::default()
            },
        )
        .expect("unrelated sent refresh while trash pending");
    assert_eq!(
        msg_folders_and_orphan(sent_trash_tid),
        vec![
            ("st-inbox".to_string(), vec!["Trash".to_string()], false),
            ("st-sent".to_string(), vec!["Sent".to_string()], false),
        ]
    );
    let untrash_out = store
        .untrash_thread(account_id, sent_trash_tid, true)
        .expect("queue untrash while trash pending");
    assert_eq!(
        store
            .message_remote_ids_for_mutation(trash_out.mutation_id)
            .expect("trash targets"),
        vec!["st-inbox".to_string()]
    );
    assert_eq!(
        store
            .message_remote_ids_for_mutation(untrash_out.mutation_id)
            .expect("untrash targets"),
        vec!["st-inbox".to_string()]
    );
    store
        .complete_mail_mutation(trash_out.mutation_id)
        .expect("complete trash");
    store
        .complete_mail_mutation(untrash_out.mutation_id)
        .expect("complete untrash");
    assert_eq!(
        msg_folders_and_orphan(sent_trash_tid),
        vec![
            ("st-inbox".to_string(), vec!["INBOX".to_string()], false),
            ("st-sent".to_string(), vec!["Sent".to_string()], false),
        ]
    );

    // 4. Archive pending when a new Inbox reply arrives: reply stays visible in Inbox.
    let arch_reply_tid = ThreadId::new_v7();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    arch_reply_tid,
                    "ar-1",
                    "Archive Race",
                    "Original",
                    base_ms + 30,
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest archive thread");
    let arch_out = store
        .mark_done_archive(account_id, arch_reply_tid)
        .expect("queue archive");
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    arch_reply_tid,
                    "ar-2",
                    "Archive Race",
                    "Fresh reply",
                    base_ms + 31,
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest reply while archive pending");
    assert_eq!(
        store
            .message_remote_ids_for_mutation(arch_out.mutation_id)
            .expect("archive targets"),
        vec!["ar-1".to_string()]
    );
    assert_eq!(
        msg_folders_and_orphan(arch_reply_tid),
        vec![
            ("ar-1".to_string(), vec!["ARCHIVE".to_string()], false),
            ("ar-2".to_string(), vec!["INBOX".to_string()], false),
        ]
    );
    store
        .complete_mail_mutation(arch_out.mutation_id)
        .expect("complete archive");
    let arch_summary = store
        .get_thread_summary(arch_reply_tid)
        .expect("summary")
        .expect("exists");
    assert!(arch_summary.in_inbox && !arch_summary.is_done_archived);

    // 5. Muted thread: Archive + MarkRead + muted reply -> coalesce merges UndoSnapshots.
    let muted_tid = ThreadId::new_v7();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![make_ingest_message(
                    account_id,
                    muted_tid,
                    "mu-1",
                    "Muted Coalesce",
                    "First",
                    base_ms + 40,
                    vec![inbox_id],
                )],
                ..Default::default()
            },
        )
        .expect("ingest muted thread");
    store
        .mute_thread(account_id, muted_tid, true)
        .expect("mute");
    store
        .mark_done_archive(account_id, muted_tid)
        .expect("archive muted");
    store
        .set_unread(account_id, muted_tid, false)
        .expect("intervening mark read");
    let mut muted_reply = make_ingest_message(
        account_id,
        muted_tid,
        "mu-2",
        "Muted Coalesce",
        "Muted group reply",
        base_ms + 41,
        vec![inbox_id],
    );
    muted_reply.message.to = vec![EmailAddress::new(Some("Team"), "team@example.com")];
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![muted_reply],
                ..Default::default()
            },
        )
        .expect("ingest muted reply");
    let coalesced = store
        .coalesce_pending_mail_mutations(account_id)
        .expect("coalesce pending mutations");
    assert_eq!(coalesced, 1);
    let done_mutation = store
        .list_pending_mail_outbox(account_id)
        .expect("list pending")
        .into_iter()
        .find(|m| matches!(m.op, OutboxOp::SetThreadsDone { is_done: true, .. }))
        .expect("remaining SetThreadsDone");
    let mut targets = store
        .message_remote_ids_for_mutation(done_mutation.id)
        .expect("coalesced targets");
    targets.sort();
    assert_eq!(targets, vec!["mu-1".to_string(), "mu-2".to_string()]);
}

#[test]
fn archive_undo_preserves_soft_orphans_and_snooze_wake_respects_folders() {
    let base_ms = 1_760_000_000_000i64;

    // 1. Graph/label soft-orphaned message stays orphaned after Archive -> Undo.
    {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
        let tid = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![
                        make_ingest_message(
                            account_id,
                            tid,
                            "or-live",
                            "Orphan Guard",
                            "Live",
                            base_ms,
                            vec![inbox_id],
                        ),
                        make_ingest_message(
                            account_id,
                            tid,
                            "or-gone",
                            "Orphan Guard",
                            "Deleted elsewhere",
                            base_ms + 1,
                            vec![inbox_id],
                        ),
                    ],
                    ..Default::default()
                },
            )
            .expect("ingest");
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    collection_updates: vec![MessageCollectionDelta {
                        remote_id: "or-gone".to_string(),
                        add_collection_ids: vec![],
                        remove_collection_ids: vec![inbox_id],
                    }],
                    ..Default::default()
                },
            )
            .expect("soft orphan remote delete");
        store.mark_done_archive(account_id, tid).expect("archive");
        store.reopen_to_inbox(account_id, tid).expect("undo");
        assert_eq!(
            store
                .get_thread_detail(tid)
                .expect("detail")
                .expect("exists")
                .messages
                .len(),
            1
        );
        assert_eq!(
            store
                .purge_expired_soft_orphans(Utc::now() + Duration::days(30))
                .expect("purge"),
            1
        );
    }

    // 2. IMAP vanished copy (soft orphan) stays orphaned after Archive -> Undo.
    {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
        let mut m1 = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "imap-1",
            "IMAP Orphan",
            "Live",
            base_ms,
            vec![],
        );
        m1.collection_ids = vec![(inbox_id, Some(1))];
        m1.remote_thread_id = None;
        let mut m2 = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "imap-2",
            "Re: IMAP Orphan",
            "Vanished elsewhere",
            base_ms + 1,
            vec![],
        );
        m2.collection_ids = vec![(inbox_id, Some(2))];
        m2.remote_thread_id = None;
        m2.message.in_reply_to = m1.message.rfc_message_id.clone();
        m2.message.references = vec![m1.message.rfc_message_id.clone().expect("rfc id")];
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![m1, m2],
                    ..Default::default()
                },
            )
            .expect("ingest imap");
        let tid = store
            .list_folder_threads(FolderScope::Collection(inbox_id), None, 20, None)
            .expect("list")
            .items[0]
            .id;
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    vanished_copies: vec![(inbox_id, 2)],
                    ..Default::default()
                },
            )
            .expect("vanish copy");
        store.mark_done_archive(account_id, tid).expect("archive");
        store.reopen_to_inbox(account_id, tid).expect("undo");
        assert_eq!(
            store
                .get_thread_detail(tid)
                .expect("detail")
                .expect("exists")
                .messages
                .len(),
            1
        );
        assert_eq!(
            store
                .purge_expired_soft_orphans(Utc::now() + Duration::days(30))
                .expect("purge"),
            1
        );
    }

    // 3. Single-folder Inbox @removed while Archive is pending never orphans mid-2 or strips it
    //    from pending Undo, whereas confirmed 404 via receipt.deleted_remote_ids soft-orphans mid-2
    //    and strips it from queued Undo snapshots; offline Archive cancel + Inbox @removed also
    //    soft-orphans via the empty-collection rule.
    {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
        let tid = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![
                        make_ingest_message(
                            account_id,
                            tid,
                            "mid-1",
                            "Mid-flight Delete",
                            "Keep",
                            base_ms,
                            vec![inbox_id],
                        ),
                        make_ingest_message(
                            account_id,
                            tid,
                            "mid-2",
                            "Mid-flight Delete",
                            "Deleted while archived",
                            base_ms + 1,
                            vec![inbox_id],
                        ),
                    ],
                    ..Default::default()
                },
            )
            .expect("ingest");
        let arch_out = store.mark_done_archive(account_id, tid).expect("archive");
        store
            .mark_mail_mutation_in_flight(arch_out.mutation_id)
            .expect("mark archive in-flight");
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    collection_updates: vec![MessageCollectionDelta {
                        remote_id: "mid-2".to_string(),
                        add_collection_ids: vec![],
                        remove_collection_ids: vec![inbox_id],
                    }],
                    ..Default::default()
                },
            )
            .expect("inbox-only @removed delta while archive pending");
        assert_eq!(
            store
                .get_thread_detail(tid)
                .expect("detail")
                .expect("exists")
                .messages
                .len(),
            2,
            "single-folder Inbox @removed while Archive is pending must not orphan mid-2"
        );
        let undo_out = store
            .reopen_to_inbox(account_id, tid)
            .expect("queue undo behind in-flight archive");
        assert_eq!(
            store
                .message_remote_ids_for_mutation(undo_out.mutation_id)
                .expect("undo targets before 404")
                .len(),
            2
        );
        store
            .complete_mail_mutation_with_receipt(
                arch_out.mutation_id,
                pigeon_core::model::MutationReceipt {
                    deleted_remote_ids: vec!["mid-2".to_string()],
                    ..Default::default()
                },
            )
            .expect("complete archive with 404 deleted_remote_ids");
        assert_eq!(
            store
                .message_remote_ids_for_mutation(undo_out.mutation_id)
                .expect("undo targets after 404 strips mid-2"),
            vec!["mid-1".to_string()]
        );
        store
            .complete_mail_mutation(undo_out.mutation_id)
            .expect("complete undo");
        assert_eq!(
            store
                .get_thread_detail(tid)
                .expect("detail after undo")
                .expect("exists")
                .messages
                .len(),
            1
        );
        assert_eq!(
            store
                .purge_expired_soft_orphans(Utc::now() + Duration::days(30))
                .expect("purge"),
            1
        );

        // Offline cancel before Archive drains: Inbox @removed leaves 0 collections and soft-orphans.
        let tid_cancel = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![
                        make_ingest_message(
                            account_id,
                            tid_cancel,
                            "can-1",
                            "Offline Cancel Delete",
                            "Keep",
                            base_ms + 10,
                            vec![inbox_id],
                        ),
                        make_ingest_message(
                            account_id,
                            tid_cancel,
                            "can-2",
                            "Offline Cancel Delete",
                            "Deleted elsewhere",
                            base_ms + 11,
                            vec![inbox_id],
                        ),
                    ],
                    ..Default::default()
                },
            )
            .expect("ingest cancel case");
        store
            .mark_done_archive(account_id, tid_cancel)
            .expect("queue archive");
        let undo_cancel = store
            .reopen_to_inbox(account_id, tid_cancel)
            .expect("cancel archive offline");
        assert!(undo_cancel.cancelled_opposite);
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    collection_updates: vec![MessageCollectionDelta {
                        remote_id: "can-2".to_string(),
                        add_collection_ids: vec![],
                        remove_collection_ids: vec![inbox_id],
                    }],
                    ..Default::default()
                },
            )
            .expect("inbox @removed after archive cancelled");
        assert_eq!(
            store
                .get_thread_detail(tid_cancel)
                .expect("detail cancel")
                .expect("exists")
                .messages
                .len(),
            1
        );
    }

    // 4. Waking a snoozed Archive thread shows it in Inbox immediately while pending and after completion.
    {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, archive_id) = seed_account_and_inbox(&store);
        let tid = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![make_ingest_message(
                        account_id,
                        tid,
                        "snz-arch-1",
                        "Archived Snooze",
                        "Body",
                        base_ms,
                        vec![archive_id],
                    )],
                    ..Default::default()
                },
            )
            .expect("ingest archived");
        store
            .snooze_thread(
                account_id,
                tid,
                Utc::now() - Duration::minutes(1),
                vec![inbox_id],
                Utc::now(),
            )
            .expect("snooze");
        let woken = store.wake_due_snoozes(Utc::now()).expect("wake");
        assert_eq!(woken, vec![tid]);

        let pending_summary = store
            .get_thread_summary(tid)
            .expect("summary")
            .expect("exists");
        assert!(
            pending_summary.in_inbox && !pending_summary.is_done_archived,
            "woken archived snooze must show in Inbox immediately while pending"
        );
        let pending = store.list_pending_mail_outbox(account_id).expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(
            store
                .message_remote_ids_for_mutation(pending[0].id)
                .expect("targets"),
            vec!["snz-arch-1".to_string()]
        );
        store
            .complete_mail_mutation_with_receipt(pending[0].id, Default::default())
            .expect("complete wake");
        let completed_summary = store
            .get_thread_summary(tid)
            .expect("summary")
            .expect("exists");
        assert!(completed_summary.in_inbox && !completed_summary.is_done_archived);
    }

    // 5. Waking or unsnoozing Sent-only or custom-folder threads never strips them from their folder or moves them to Inbox.
    for role in [Some(SystemRole::Sent), None] {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
        let col_id = CollectionId::new_v7();
        store
            .upsert_collection(&Collection {
                id: col_id,
                account_id,
                remote_id: if role.is_some() { "Sent" } else { "Projects" }.to_string(),
                display_name: if role.is_some() { "Sent" } else { "Projects" }.to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert folder");
        let tid = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![make_ingest_message(
                        account_id,
                        tid,
                        "snz-1",
                        "Follow Up",
                        "Body",
                        base_ms,
                        vec![col_id],
                    )],
                    ..Default::default()
                },
            )
            .expect("ingest");

        for restore in [vec![col_id], vec![], vec![inbox_id]] {
            store
                .snooze_thread(
                    account_id,
                    tid,
                    Utc::now() + Duration::hours(1),
                    restore.clone(),
                    Utc::now(),
                )
                .expect("snooze");
            store.unsnooze_thread(account_id, tid).expect("unsnooze");
            assert!(
                store
                    .list_pending_mail_outbox(account_id)
                    .expect("pending")
                    .is_empty(),
                "unsnooze for role {role:?} (restore={restore:?}) must not queue Reopen to Inbox"
            );
            let summary = store
                .get_thread_summary(tid)
                .expect("summary")
                .expect("exists");
            assert!(!summary.in_inbox && summary.snoozed_until.is_none());
            assert_eq!(
                store
                    .list_folder_threads(FolderScope::Collection(col_id), None, 20, None)
                    .expect("folder list")
                    .items
                    .len(),
                1
            );

            store
                .snooze_thread(
                    account_id,
                    tid,
                    Utc::now() - Duration::minutes(1),
                    restore,
                    Utc::now(),
                )
                .expect("snooze due");
            let woken = store.wake_due_snoozes(Utc::now()).expect("wake");
            assert_eq!(woken, vec![tid]);
            assert!(
                store
                    .list_pending_mail_outbox(account_id)
                    .expect("pending after wake")
                    .is_empty(),
                "waking role {role:?} must not strip Sent or custom folder mail into Inbox"
            );
            let summary = store
                .get_thread_summary(tid)
                .expect("summary after wake")
                .expect("exists");
            assert!(!summary.in_inbox && summary.snoozed_until.is_none());
            assert_eq!(
                store
                    .list_folder_threads(FolderScope::Collection(col_id), None, 20, None)
                    .expect("folder list after wake")
                    .items
                    .len(),
                1
            );
        }
    }

    // 6. Woken snooze from Trash-only must NOT pull Trash mail into Inbox.
    {
        let (_dir, store) = make_store();
        let (account_id, _inbox_id, _archive_id) = seed_account_and_inbox(&store);
        let trash_id = CollectionId::new_v7();
        store
            .upsert_collection(&Collection {
                id: trash_id,
                account_id,
                remote_id: "Trash".to_string(),
                display_name: "Trash".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(SystemRole::Trash),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert trash");
        let tid = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![make_ingest_message(
                        account_id,
                        tid,
                        "snz-trash",
                        "Trashed Thread",
                        "Body",
                        base_ms,
                        vec![trash_id],
                    )],
                    ..Default::default()
                },
            )
            .expect("ingest trash");
        store
            .snooze_thread(
                account_id,
                tid,
                Utc::now() - Duration::minutes(1),
                vec![],
                Utc::now(),
            )
            .expect("snooze");
        store.wake_due_snoozes(Utc::now()).expect("wake");
        let summary = store
            .get_thread_summary(tid)
            .expect("summary")
            .expect("exists");
        assert!(!summary.in_inbox && summary.in_trash_only);
    }
}

#[test]
fn imap_copies_for_mutation_excludes_new_replies_and_coalesced_archive_captures_reopened_messages()
{
    let base_ms = 1_761_000_000_000i64;

    // 1. IMAP copies_for_mutation scopes Trash to UndoSnapshot so a reply arriving while Trash is
    //    pending is excluded from the queued IMAP Trash copy set.
    {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, _archive_id) = seed_account_and_inbox(&store);
        let trash_id = CollectionId::new_v7();
        store
            .upsert_collection(&Collection {
                id: trash_id,
                account_id,
                remote_id: "Trash".to_string(),
                display_name: "Trash".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(SystemRole::Trash),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert trash");

        let mut m1 = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "imap-tr-1",
            "Thread With Reply",
            "Original",
            base_ms,
            vec![],
        );
        m1.collection_ids = vec![(inbox_id, Some(10))];
        m1.remote_thread_id = None;
        let orig_rfc_id = m1.message.rfc_message_id.clone().expect("rfc id");
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![m1],
                    ..Default::default()
                },
            )
            .expect("ingest m1");
        let tid = store
            .list_folder_threads(FolderScope::Collection(inbox_id), None, 20, None)
            .expect("list")
            .items[0]
            .id;

        let trash_outcome = store.move_to_trash(account_id, tid).expect("queue trash");

        let mut m2 = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "imap-tr-2",
            "Re: Thread With Reply",
            "Brand new reply",
            base_ms + 1_000,
            vec![],
        );
        m2.collection_ids = vec![(inbox_id, Some(11))];
        m2.remote_thread_id = None;
        m2.message.in_reply_to = Some(orig_rfc_id.clone());
        m2.message.references = vec![orig_rfc_id];
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![m2],
                    ..Default::default()
                },
            )
            .expect("ingest reply while trash pending");

        let copies = store
            .copies_for_mutation(trash_outcome.mutation_id)
            .expect("copies for trash");
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].collection_remote_id, "INBOX");
        let uids: Vec<u32> = copies[0].copies.iter().map(|copy| copy.uid).collect();
        assert_eq!(
            uids,
            vec![10],
            "new reply UID 11 arriving while Trash is pending must not be included"
        );
    }

    // 2. Coalesced Archive updates UndoSnapshot when an already-known archived message returns to
    //    Inbox between two pending Archive ops (both direct coalescing and across intervening MarkRead).
    for with_intervening_read in [false, true] {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, archive_id) = seed_account_and_inbox(&store);
        let tid = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![
                        make_ingest_message(
                            account_id,
                            tid,
                            "coal-1",
                            "Returned To Inbox",
                            "In inbox initially",
                            base_ms,
                            vec![inbox_id],
                        ),
                        make_ingest_message(
                            account_id,
                            tid,
                            "coal-2",
                            "Returned To Inbox",
                            "Archived initially",
                            base_ms + 1,
                            vec![archive_id],
                        ),
                    ],
                    ..Default::default()
                },
            )
            .expect("ingest");

        store
            .mark_done_archive(account_id, tid)
            .expect("first archive");
        if with_intervening_read {
            store
                .set_unread(account_id, tid, false)
                .expect("intervening mark read");
        }

        // Another device moves coal-2 from Archive back to Inbox.
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    collection_updates: vec![MessageCollectionDelta {
                        remote_id: "coal-2".to_string(),
                        add_collection_ids: vec![inbox_id],
                        remove_collection_ids: vec![archive_id],
                    }],
                    ..Default::default()
                },
            )
            .expect("remote reopen of coal-2");

        store
            .mark_done_archive(account_id, tid)
            .expect("second archive");
        if with_intervening_read {
            let removed = store
                .coalesce_pending_mail_mutations(account_id)
                .expect("coalesce");
            assert_eq!(removed, 1);
        }

        let archive_mut = store
            .list_pending_mail_outbox(account_id)
            .expect("pending")
            .into_iter()
            .find(|m| matches!(m.op, OutboxOp::SetThreadsDone { is_done: true, .. }))
            .expect("pending archive");
        let mut targets = store
            .message_remote_ids_for_mutation(archive_mut.id)
            .expect("targets");
        targets.sort();
        assert_eq!(
            targets,
            vec!["coal-1".to_string(), "coal-2".to_string()],
            "coalesced Archive (intervening_read={with_intervening_read}) must archive both coal-1 and coal-2"
        );
    }

    // 3. unsnooze_thread respects non-Inbox restore_collections even on an archived thread.
    {
        let (_dir, store) = make_store();
        let (account_id, inbox_id, archive_id) = seed_account_and_inbox(&store);
        let custom_id = CollectionId::new_v7();
        store
            .upsert_collection(&Collection {
                id: custom_id,
                account_id,
                remote_id: "Projects".to_string(),
                display_name: "Projects".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: None,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert custom");
        let tid = ThreadId::new_v7();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![make_ingest_message(
                        account_id,
                        tid,
                        "snz-rc-1",
                        "Restore Collections Guard",
                        "Archived",
                        base_ms,
                        vec![archive_id],
                    )],
                    ..Default::default()
                },
            )
            .expect("ingest");

        store
            .snooze_thread(
                account_id,
                tid,
                Utc::now() + Duration::hours(1),
                vec![custom_id],
                Utc::now(),
            )
            .expect("snooze with non-inbox restore_collections");
        store.unsnooze_thread(account_id, tid).expect("unsnooze");
        assert!(
            store
                .list_pending_mail_outbox(account_id)
                .expect("pending")
                .is_empty(),
            "unsnooze with non-Inbox restore_collections must not queue Reopen"
        );

        store
            .snooze_thread(
                account_id,
                tid,
                Utc::now() + Duration::hours(1),
                vec![inbox_id],
                Utc::now(),
            )
            .expect("snooze with inbox restore_collections");
        store.unsnooze_thread(account_id, tid).expect("unsnooze");
        let pending = store.list_pending_mail_outbox(account_id).expect("pending");
        assert_eq!(pending.len(), 1);
        assert!(matches!(
            pending[0].op,
            OutboxOp::SetThreadsDone { is_done: false, .. }
        ));
    }

    // 4. IMAP copies_for_mutation evaluates non-Delete scope against live copies for snapshot
    //    MessageIds (handling auto-created Archive and Trash folders), while Delete stays fail-closed.
    {
        let (_dir, store) = make_store();
        let account_id = AccountId::new_v7();
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: "me@example.com".to_string(),
                display_name: "Me".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: Default::default(),
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("upsert account");
        let inbox_id = CollectionId::new_v7();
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

        let mut m1 = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "imap-auto-1",
            "Auto Folder Chain",
            "Original",
            base_ms + 50,
            vec![],
        );
        m1.collection_ids = vec![(inbox_id, Some(20))];
        m1.remote_thread_id = None;
        let orig_rfc = m1.message.rfc_message_id.clone().expect("rfc id");
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![m1],
                    ..Default::default()
                },
            )
            .expect("ingest m1");
        let tid = store
            .list_folder_threads(FolderScope::Collection(inbox_id), None, 20, None)
            .expect("list")
            .items[0]
            .id;

        // No Archive or Trash folder exists yet: queue Done then Trash.
        let done_out = store.mark_done_archive(account_id, tid).expect("done");
        let trash_out = store.move_to_trash(account_id, tid).expect("trash");

        // Done completes by auto-creating Archive and moving UID 20 -> Archive UID 1.
        store
            .complete_mail_mutation_with_receipt(
                done_out.mutation_id,
                pigeon_core::model::MutationReceipt {
                    created_collections: vec![pigeon_core::model::RemoteCollection {
                        remote_id: "Archive".to_string(),
                        display_name: "Archive".to_string(),
                        kind: CollectionKind::ImapFolder,
                        system_role: Some(SystemRole::Archive),
                        path: Default::default(),
                    }],
                    moves: vec![pigeon_core::model::FolderMove {
                        source_remote_id: "INBOX".to_string(),
                        target_remote_id: "Archive".to_string(),
                        target_uid_validity: None,
                        uids: vec![pigeon_core::model::MovedUid {
                            source: 20,
                            target: Some(1),
                        }],
                    }],
                    ..Default::default()
                },
            )
            .expect("complete done with auto-created Archive");

        // A brand-new reply arrives in INBOX before Trash runs.
        let mut reply = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "imap-auto-2",
            "Re: Auto Folder Chain",
            "New reply",
            base_ms + 51,
            vec![],
        );
        reply.collection_ids = vec![(inbox_id, Some(21))];
        reply.remote_thread_id = None;
        reply.message.in_reply_to = Some(orig_rfc.clone());
        reply.message.references = vec![orig_rfc];
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![reply],
                    ..Default::default()
                },
            )
            .expect("ingest reply");

        let trash_copies = store
            .copies_for_mutation(trash_out.mutation_id)
            .expect("copies for trash");
        assert_eq!(trash_copies.len(), 1);
        assert_eq!(trash_copies[0].collection_remote_id, "Archive");
        let trash_uids: Vec<u32> = trash_copies[0].copies.iter().map(|c| c.uid).collect();
        assert_eq!(
            trash_uids,
            vec![1],
            "Trash after auto-created Archive must target m1 in Archive and exclude new reply UID 21"
        );
    }
}

#[test]
fn startup_self_healing_merges_split_threads_isolates_spam_and_is_idempotent() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blobs_dir = dir.path().join("blobs");

    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let all_mail_id = CollectionId::new_v7();
    let spam_id = CollectionId::new_v7();

    let sr_t1 = ThreadId::new_v7();
    let sr_t2 = ThreadId::new_v7();
    let long_t1 = ThreadId::new_v7();
    let long_t2 = ThreadId::new_v7();
    let spam_tid = ThreadId::new_v7();
    let mkt_t1 = ThreadId::new_v7();
    let mkt_t2 = ThreadId::new_v7();

    {
        let store = PimStore::open(
            StoreConfig::new(&db_path, &blobs_dir),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("open initial store");
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::GoogleApi,
                primary_email: "alice@example.test".to_string(),
                display_name: "Alice".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::google_api_default(),
                cal_capabilities: CalendarCapabilities::google_api_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("upsert account");
        for (id, remote_id, name, role) in [
            (inbox_id, "INBOX", "Inbox", Some(SystemRole::Inbox)),
            (
                all_mail_id,
                "ALL_MAIL",
                "All Mail",
                Some(SystemRole::AllMail),
            ),
            (spam_id, "SPAM", "Spam", Some(SystemRole::Spam)),
        ] {
            store
                .upsert_collection(&Collection {
                    id,
                    account_id,
                    remote_id: remote_id.to_string(),
                    display_name: name.to_string(),
                    kind: CollectionKind::GmailLabel,
                    system_role: role,
                    unread_threads: 0,
                    total_threads: 0,
                    imap_uid_validity: None,
                    imap_uid_next: None,
                    imap_highest_modseq: None,
                    imap_min_synced_uid: None,
                    path: Default::default(),
                })
                .expect("upsert collection");
        }
        store.shutdown().expect("shutdown initial store");
    }

    // Plant pre-existing SCHEMA_VERSION = 5 split threads directly on disk.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw sqlite open");
        let version: i32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("schema version");
        assert_eq!(version, 5);

        let aid = account_id.to_string();
        let insert_thread = |tid: ThreadId,
                             rtid: Option<&str>,
                             subj: &str,
                             pinned: i64,
                             in_inbox: i64,
                             last_ms: i64| {
            conn.execute(
                "INSERT INTO threads (
                    id, account_id, remote_thread_id, subject, normalized_subject, snippet,
                    participants_json, message_count, unread_count, in_inbox, is_done_archived,
                    in_trash_only, is_pinned, is_starred, is_muted, has_attachments,
                    has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, '', '[]', 1, 0, ?6, 0, ?7, ?8, 0, 0, 0, 0, NULL, NULL, ?9
                 )",
                rusqlite::params![
                    tid.to_string(),
                    &aid,
                    rtid,
                    subj,
                    subj.to_ascii_lowercase(),
                    in_inbox,
                    i64::from(in_inbox == 0),
                    pinned,
                    last_ms,
                ],
            )
            .expect("insert thread");
        };

        let insert_msg = |tid: ThreadId,
                          remote_id: &str,
                          rfc_mid: Option<&str>,
                          in_reply_to: Option<&str>,
                          refs_json: &str,
                          subj: &str,
                          sent_ms: i64,
                          cols: &[CollectionId]|
         -> MessageId {
            let mid = MessageId::new_v7();
            let mid_s = mid.to_string();
            conn.execute(
                "INSERT INTO messages (
                    id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
                    orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
                    cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
                    plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
                    is_draft, is_optimistic_send, body_cache_state, sanitized_html_relpath,
                    quoted_html_relpath, raw_eml_relpath
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8,
                    '[{\"name\":null,\"email\":\"bob@example.test\"}]',
                    '[{\"name\":null,\"email\":\"alice@example.test\"}]',
                    '[]', '[]', '[]', ?9, ?9, ?9, ?10, ?10, 0, 0, 0, 0, 2, NULL, NULL, NULL
                 )",
                rusqlite::params![
                    &mid_s,
                    tid.to_string(),
                    &aid,
                    remote_id,
                    rfc_mid,
                    format!("fp-{remote_id}"),
                    in_reply_to,
                    refs_json,
                    subj,
                    sent_ms,
                ],
            )
            .expect("insert message");
            for col in cols {
                conn.execute(
                    "INSERT INTO message_collections (message_id, collection_id) VALUES (?1, ?2)",
                    rusqlite::params![&mid_s, col.to_string()],
                )
                .expect("insert membership");
            }
            mid
        };

        let base = 1_750_000_000_000i64;

        // 1. Subject-rename [1] + [8] split (should merge into 9).
        insert_thread(sr_t1, Some("gt-sr-old"), "Original Contract", 0, 1, base);
        insert_thread(
            sr_t2,
            Some("gt-sr-new"),
            "Renamed Contract",
            0,
            1,
            base + 8_000,
        );
        insert_msg(
            sr_t1,
            "gm-sr-1",
            Some("<SR-1@counsel.test>"),
            None,
            "[]",
            "Original Contract",
            base,
            &[inbox_id, all_mail_id],
        );
        for i in 2..=9i64 {
            let prev = format!("<sr-{}@counsel.test>", i - 1);
            let refs =
                serde_json::to_string(&vec!["<sr-1@counsel.test>".to_string(), prev.clone()])
                    .expect("refs json");
            insert_msg(
                sr_t2,
                &format!("gm-sr-{i}"),
                Some(&format!("<sr-{i}@counsel.test>")),
                Some(&prev),
                &refs,
                "Renamed Contract",
                base + (i - 1) * 1_000,
                &[inbox_id, all_mail_id],
            );
        }

        // 2. Interleaved [6] + [9] split (should merge into 15 in chronological order, keeping pin + attachment).
        insert_thread(
            long_t1,
            Some("gt-long-a"),
            "Cloud Support #42",
            0,
            1,
            base + 100_000,
        );
        insert_thread(
            long_t2,
            Some("gt-long-b"),
            "Cloud Support #42",
            1,
            1,
            base + 114_000,
        );
        let mut att_msg_id = None;
        for i in 1..=15i64 {
            let target_tid = if i <= 2 || (8..=11).contains(&i) {
                long_t1
            } else {
                long_t2
            };
            let prev = (i > 1).then(|| format!("<long-{}@cloud.test>", i - 1));
            let refs = if i == 1 {
                "[]".to_string()
            } else {
                serde_json::to_string(&vec![
                    "<long-1@cloud.test>".to_string(),
                    prev.clone().unwrap(),
                ])
                .expect("refs")
            };
            let mid = insert_msg(
                target_tid,
                &format!("gm-long-{i}"),
                Some(&format!("<long-{i}@cloud.test>")),
                prev.as_deref(),
                &refs,
                "Cloud Support #42",
                base + 100_000 + (i - 1) * 1_000,
                &[inbox_id, all_mail_id],
            );
            if i == 5 {
                att_msg_id = Some(mid);
            }
        }
        conn.execute(
            "INSERT INTO attachments (
                id, message_id, thread_id, remote_part_id, filename, mime_type,
                byte_size, content_id, is_inline, is_calendar_invite, sha256_hex, local_cache_relpath
             ) VALUES (?1, ?2, ?3, 'p1', 'logs.txt', 'text/plain', 42, NULL, 0, 0, NULL, NULL)",
            rusqlite::params![
                pigeon_core::model::AttachmentId::new_v7().to_string(),
                att_msg_id.expect("att msg").to_string(),
                long_t2.to_string(),
            ],
        )
        .expect("insert attachment");

        // 3. Spam-only phishing message forging In-Reply-To into the Inbox conversation.
        insert_thread(
            spam_tid,
            Some("gt-spam-forged"),
            "Urgent Wire",
            0,
            0,
            base + 20_000,
        );
        insert_msg(
            spam_tid,
            "gm-phish",
            Some("<phish-1@evil.test>"),
            Some("<sr-9@counsel.test>"),
            "[\"<sr-1@counsel.test>\",\"<sr-9@counsel.test>\"]",
            "Urgent Wire",
            base + 20_000,
            &[spam_id],
        );
        // Legacy poisoned thread_references row pointing to spam thread.
        conn.execute(
            "INSERT INTO thread_references (account_id, rfc_message_id, thread_id)
             VALUES (?1, '<phish-1@evil.test>', ?2)",
            rusqlite::params![&aid, spam_tid.to_string()],
        )
        .expect("insert legacy spam ref");

        // 4. Two unrelated marketing emails with empty / invalid references.
        insert_thread(mkt_t1, None, "Weekly Promo A", 0, 1, base + 30_000);
        insert_msg(
            mkt_t1,
            "gm-mkt-1",
            None,
            Some("<>"),
            "[\"\", \"   \", \"<>\"]",
            "Weekly Promo A",
            base + 30_000,
            &[inbox_id, all_mail_id],
        );
        insert_thread(mkt_t2, None, "Weekly Promo B", 0, 1, base + 31_000);
        insert_msg(
            mkt_t2,
            "gm-mkt-2",
            None,
            Some("   "),
            "[]",
            "Weekly Promo B",
            base + 31_000,
            &[inbox_id, all_mail_id],
        );
    }

    // First PimStore::open must automatically heal both splits while isolating spam & unrelated mail.
    let healed_sr_tid;
    let healed_long_tid;
    {
        let store = PimStore::open(
            StoreConfig::new(&db_path, &blobs_dir),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("open healed store");

        let inbox = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 50,
                cursor: None,
            })
            .expect("list inbox");
        assert_eq!(
            inbox.items.len(),
            4,
            "expected 4 active inbox threads (9-msg contract, 15-msg cloud, 2 marketing), got {:?}",
            inbox
                .items
                .iter()
                .map(|t| (&t.subject, t.message_count))
                .collect::<Vec<_>>()
        );

        let sr_summary = inbox
            .items
            .iter()
            .find(|t| t.message_count == 9)
            .expect("merged 9-message subject-rename thread");
        healed_sr_tid = sr_summary.id;
        assert_eq!(sr_summary.remote_thread_id.as_deref(), Some("gt-sr-new"));
        let sr_detail = store
            .get_thread_detail(healed_sr_tid)
            .expect("sr detail")
            .expect("exists");
        let sr_rids: Vec<&str> = sr_detail
            .messages
            .iter()
            .map(|m| m.remote_id.as_str())
            .collect();
        assert_eq!(
            sr_rids,
            vec![
                "gm-sr-1", "gm-sr-2", "gm-sr-3", "gm-sr-4", "gm-sr-5", "gm-sr-6", "gm-sr-7",
                "gm-sr-8", "gm-sr-9"
            ]
        );

        let long_summary = inbox
            .items
            .iter()
            .find(|t| t.message_count == 15)
            .expect("merged 15-message interleaved thread");
        healed_long_tid = long_summary.id;
        assert!(
            long_summary.is_pinned,
            "pin flag must survive startup merge"
        );
        assert!(
            long_summary.has_attachments,
            "attachments must reparent to canonical thread"
        );
        let long_detail = store
            .get_thread_detail(healed_long_tid)
            .expect("long detail")
            .expect("exists");
        let long_rids: Vec<String> = long_detail
            .messages
            .iter()
            .map(|m| m.remote_id.clone())
            .collect();
        let expected_long: Vec<String> = (1..=15).map(|i| format!("gm-long-{i}")).collect();
        assert_eq!(long_rids, expected_long);

        let spam = store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Spam),
                Some(account_id),
                20,
                None,
            )
            .expect("spam list");
        assert_eq!(spam.items.len(), 1);
        assert_eq!(spam.items[0].id, spam_tid);
        assert_eq!(spam.items[0].message_count, 1);

        store.shutdown().expect("shutdown healed store");
    }

    // Verify SCHEMA_VERSION stays 5 and poisoned spam ref was removed.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw check");
        let version: i32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, 5);
        let spam_ref_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM thread_references WHERE rfc_message_id = '<phish-1@evil.test>'",
                [],
                |r| r.get(0),
            )
            .expect("spam ref count");
        assert_eq!(spam_ref_count, 0);
    }

    // Second PimStore::open must be a pure no-op (zero changes, identical ThreadIds).
    let db_mtime_before = std::fs::metadata(&db_path)
        .expect("meta before")
        .modified()
        .expect("mtime before");
    {
        let store = PimStore::open(
            StoreConfig::new(&db_path, &blobs_dir),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("reopen store");
        assert_eq!(
            store
                .get_thread_summary(healed_sr_tid)
                .expect("sr")
                .expect("exists")
                .message_count,
            9
        );
        assert_eq!(
            store
                .get_thread_summary(healed_long_tid)
                .expect("long")
                .expect("exists")
                .message_count,
            15
        );
        store.shutdown().expect("shutdown second open");
    }
    let db_mtime_after = std::fs::metadata(&db_path)
        .expect("meta after")
        .modified()
        .expect("mtime after");
    assert_eq!(
        db_mtime_before, db_mtime_after,
        "second PimStore::open on clean DB must perform zero table writes"
    );
}

#[test]
fn hydrating_middle_messages_of_multi_subthread_conversation_never_splits_or_downgrades() {
    let (_dir, store) = make_store();
    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::GoogleApi,
            primary_email: "alice@example.test".to_string(),
            display_name: "Alice".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::google_api_default(),
            cal_capabilities: CalendarCapabilities::google_api_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");

    let inbox_id = CollectionId::new_v7();
    let all_mail_id = CollectionId::new_v7();
    let spam_id = CollectionId::new_v7();
    for (id, remote_id, name, role) in [
        (inbox_id, "INBOX", "Inbox", Some(SystemRole::Inbox)),
        (
            all_mail_id,
            "ALL_MAIL",
            "All Mail",
            Some(SystemRole::AllMail),
        ),
        (spam_id, "SPAM", "Spam", Some(SystemRole::Spam)),
    ] {
        store
            .upsert_collection(&Collection {
                id,
                account_id,
                remote_id: remote_id.to_string(),
                display_name: name.to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert collection");
    }

    let base_ms = 1_760_000_000_000i64;
    let mut initial_items = Vec::new();
    for i in 1..=15i64 {
        let rtid = if i <= 2 {
            "gt-sub-a"
        } else if (11..=14).contains(&i) {
            "gt-sub-c"
        } else {
            "gt-sub-b"
        };
        let mut ingest = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            &format!("gm-mid-{i}"),
            "Support Case #15",
            &format!("Snippet {i}"),
            base_ms + i * 1_000,
            vec![inbox_id, all_mail_id],
        );
        ingest.remote_thread_id = Some(rtid.to_string());
        ingest.message.rfc_message_id = Some(format!("<mid-{i}@case.test>"));
        if i > 1 {
            ingest.message.in_reply_to = Some(format!("<mid-{}@case.test>", i - 1));
            ingest.message.references = vec![
                "<mid-1@case.test>".to_string(),
                format!("<mid-{}@case.test>", i - 1),
            ];
        }
        if (3..=7).contains(&i) {
            ingest.message.body_cache_state = BodyCacheState::HeadersOnly;
            ingest.message.plain_search_text = format!("Header snippet {i}");
            ingest.message.sanitized_html_relpath = None;
            ingest.message.raw_eml_relpath = None;
        } else {
            ingest.message.body_cache_state = BodyCacheState::BodyCached;
            ingest.message.plain_search_text = format!("Full cached body text for message {i}");
            ingest.message.sanitized_html_relpath = Some(format!("rendered/mid-{i}.ast.json"));
            ingest.message.raw_eml_relpath = Some(format!("eml/mid-{i}.eml.zst"));
        }
        initial_items.push(ingest);
    }

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: initial_items,
                ..Default::default()
            },
        )
        .expect("initial ingest");

    let inbox_before = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox before");
    assert_eq!(inbox_before.items.len(), 1);
    let unified_tid = inbox_before.items[0].id;
    assert_eq!(inbox_before.items[0].message_count, 15);

    // Hydrate middle messages #3..#7 to BodyCached (with fresh ThreadId::new_v7 like store_adapter)
    // AND re-upsert already-BodyCached #8..#14 as HeadersOnly (like threads.get).
    let mut reupsert_items = Vec::new();
    for i in 3..=7i64 {
        let mut hydrated = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            &format!("gm-mid-{i}"),
            "Support Case #15",
            &format!("Hydrated snippet {i}"),
            base_ms + i * 1_000,
            vec![inbox_id, all_mail_id],
        );
        hydrated.remote_thread_id = Some("gt-sub-b".to_string());
        hydrated.message.rfc_message_id = Some(format!("<mid-{i}@case.test>"));
        hydrated.message.in_reply_to = Some(format!("<mid-{}@case.test>", i - 1));
        hydrated.message.references = vec![
            "<mid-1@case.test>".to_string(),
            format!("<mid-{}@case.test>", i - 1),
        ];
        hydrated.message.body_cache_state = BodyCacheState::BodyCached;
        hydrated.message.plain_search_text = format!("Hydrated full body {i}");
        hydrated.message.sanitized_html_relpath = Some(format!("rendered/mid-{i}.ast.json"));
        hydrated.message.raw_eml_relpath = Some(format!("eml/mid-{i}.eml.zst"));
        reupsert_items.push(hydrated);
    }
    for i in 8..=14i64 {
        let mut header_only = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            &format!("gm-mid-{i}"),
            "Support Case #15",
            &format!("Short header snippet {i}"),
            base_ms + i * 1_000,
            vec![inbox_id, all_mail_id],
        );
        header_only.remote_thread_id =
            Some(if i >= 11 { "gt-sub-c" } else { "gt-sub-b" }.to_string());
        header_only.message.rfc_message_id = Some(format!("<mid-{i}@case.test>"));
        header_only.message.in_reply_to = Some(format!("<mid-{}@case.test>", i - 1));
        header_only.message.references = vec![
            "<mid-1@case.test>".to_string(),
            format!("<mid-{}@case.test>", i - 1),
        ];
        header_only.message.body_cache_state = BodyCacheState::HeadersOnly;
        header_only.message.plain_search_text = format!("Short header snippet {i}");
        header_only.message.sanitized_html_relpath = None;
        header_only.message.raw_eml_relpath = None;
        reupsert_items.push(header_only);
    }

    // Also ingest a spam-only forged In-Reply-To message targeting #15.
    let mut forged_spam = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-forged-spam",
        "Re: Support Case #15",
        "Phishing",
        base_ms + 20_000,
        vec![spam_id],
    );
    forged_spam.remote_thread_id = Some("gt-sub-b".to_string());
    forged_spam.message.rfc_message_id = Some("<forged@evil.test>".to_string());
    forged_spam.message.in_reply_to = Some("<mid-15@case.test>".to_string());
    forged_spam.message.references = vec![
        "<mid-1@case.test>".to_string(),
        "<mid-15@case.test>".to_string(),
    ];
    reupsert_items.push(forged_spam);

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: reupsert_items,
                ..Default::default()
            },
        )
        .expect("hydration and header-only re-upsert");

    let inbox_after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox after");
    assert_eq!(
        inbox_after.items.len(),
        1,
        "hydrating middle messages must never tear the 15-message conversation apart"
    );
    assert_eq!(inbox_after.items[0].id, unified_tid);
    assert_eq!(inbox_after.items[0].message_count, 15);

    let detail = store
        .get_thread_detail(unified_tid)
        .expect("detail")
        .expect("exists");
    assert_eq!(detail.messages.len(), 15);
    for (idx, msg) in detail.messages.iter().enumerate() {
        let num = idx + 1;
        assert_eq!(msg.remote_id, format!("gm-mid-{num}"));
        assert_eq!(
            msg.body_cache_state,
            BodyCacheState::BodyCached,
            "message #{num} must be BodyCached and never downgraded"
        );
        assert_eq!(
            msg.raw_eml_relpath.as_deref(),
            Some(format!("eml/mid-{num}.eml.zst").as_str())
        );
        if (8..=14).contains(&num) {
            assert_eq!(
                msg.plain_search_text,
                format!("Full cached body text for message {num}"),
                "HeadersOnly re-upsert must never overwrite full plain_search_text on message #{num}"
            );
        }
    }

    let spam = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Spam),
            Some(account_id),
            20,
            None,
        )
        .expect("spam");
    assert_eq!(spam.items.len(), 1);
    assert_ne!(spam.items[0].id, unified_tid);
    assert_eq!(spam.items[0].message_count, 1);
}

#[test]
fn reused_static_message_id_never_merges_unrelated_emails_while_out_of_order_reply_merges() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blobs_dir = dir.path().join("blobs");

    let account_id = AccountId::new_v7();
    let imap_account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let all_mail_id = CollectionId::new_v7();
    let imap_inbox_id = CollectionId::new_v7();

    {
        let store = PimStore::open(
            StoreConfig::new(&db_path, &blobs_dir),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("open store");
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::GoogleApi,
                primary_email: "alice@example.test".to_string(),
                display_name: "Alice".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::google_api_default(),
                cal_capabilities: CalendarCapabilities::google_api_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("upsert google account");
        store
            .upsert_account(&Account {
                id: imap_account_id,
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: "alice-imap@example.test".to_string(),
                display_name: "Alice IMAP".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("upsert imap account");

        for (id, aid, remote_id, name, kind, role) in [
            (
                inbox_id,
                account_id,
                "INBOX",
                "Inbox",
                CollectionKind::GmailLabel,
                Some(SystemRole::Inbox),
            ),
            (
                all_mail_id,
                account_id,
                "ALL_MAIL",
                "All Mail",
                CollectionKind::GmailLabel,
                Some(SystemRole::AllMail),
            ),
            (
                imap_inbox_id,
                imap_account_id,
                "INBOX",
                "Inbox",
                CollectionKind::ImapFolder,
                Some(SystemRole::Inbox),
            ),
        ] {
            store
                .upsert_collection(&Collection {
                    id,
                    account_id: aid,
                    remote_id: remote_id.to_string(),
                    display_name: name.to_string(),
                    kind,
                    system_role: role,
                    unread_threads: 0,
                    total_threads: 0,
                    imap_uid_validity: (kind == CollectionKind::ImapFolder).then_some(1),
                    imap_uid_next: None,
                    imap_highest_modseq: None,
                    imap_min_synced_uid: None,
                    path: Default::default(),
                })
                .expect("upsert collection");
        }

        let base_ms = 1_765_000_000_000i64;
        let static_mid = "<static-template@crosscert.example>";
        let subjects = [
            "Certificate renewal notice",
            "Bank certificate offer",
            "Tax invoice issued",
            "Security notice March",
            "Electronic signature receipt",
        ];

        // 1. Live GoogleApi sync: 5 unrelated emails reusing the exact same static Message-ID.
        let mut live_items = Vec::new();
        for (idx, subj) in subjects.iter().enumerate() {
            let mut m = make_ingest_message(
                account_id,
                ThreadId::new_v7(),
                &format!("gm-cc-{idx}"),
                subj,
                subj,
                base_ms + (idx as i64) * 86_400_000,
                vec![inbox_id, all_mail_id],
            );
            m.remote_thread_id = Some(format!("gt-cc-{idx}"));
            m.message.rfc_message_id = Some(static_mid.to_string());
            live_items.push(m);
        }

        // Out-of-order legitimate reply: child #15 arrives BEFORE parent #1.
        let mut child = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "gm-ooo-15",
            "Re: Deal Closing",
            "Latest reply",
            base_ms + 500_000,
            vec![inbox_id, all_mail_id],
        );
        child.remote_thread_id = Some("gt-ooo-child".to_string());
        child.message.rfc_message_id = Some("<ooo-15@deal.test>".to_string());
        child.message.in_reply_to = Some("<ooo-1@deal.test>".to_string());
        child.message.references = vec!["<ooo-1@deal.test>".to_string()];
        live_items.push(child);

        let mut parent = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "gm-ooo-1",
            "Deal Closing",
            "Original message",
            base_ms + 400_000,
            vec![inbox_id, all_mail_id],
        );
        parent.remote_thread_id = Some("gt-ooo-parent".to_string());
        parent.message.rfc_message_id = Some("<ooo-1@deal.test>".to_string());
        live_items.push(parent);

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: live_items,
                    ..Default::default()
                },
            )
            .expect("apply live batch");

        let gmail_inbox = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 50,
                cursor: None,
            })
            .expect("list gmail inbox");
        assert_eq!(
            gmail_inbox.items.len(),
            6,
            "5 unrelated Crosscert emails must remain 5 separate threads plus 1 merged out-of-order thread"
        );
        let ooo_thread = gmail_inbox
            .items
            .iter()
            .find(|t| t.message_count == 2)
            .expect("out-of-order child-before-parent must merge into 1 thread");
        let ooo_detail = store
            .get_thread_detail(ooo_thread.id)
            .expect("ooo detail")
            .expect("exists");
        let ooo_rids: Vec<&str> = ooo_detail
            .messages
            .iter()
            .map(|m| m.remote_id.as_str())
            .collect();
        assert_eq!(ooo_rids, vec!["gm-ooo-1", "gm-ooo-15"]);

        // 2. Live IMAP sync: 5 unrelated emails with UIDs 1..=5 sharing the same static Message-ID.
        let mut imap_items = Vec::new();
        for (idx, subj) in subjects.iter().enumerate() {
            let mut m = make_ingest_message(
                imap_account_id,
                ThreadId::new_v7(),
                &format!("imap-cc-{idx}"),
                subj,
                subj,
                base_ms + (idx as i64) * 86_400_000,
                vec![],
            );
            m.collection_ids = vec![(imap_inbox_id, Some((idx + 1) as u32))];
            m.message.rfc_message_id = Some(static_mid.to_string());
            imap_items.push(m);
        }
        store
            .apply_mail_sync_batch(
                imap_account_id,
                MailSyncBatch {
                    upserted_messages: imap_items,
                    ..Default::default()
                },
            )
            .expect("apply imap batch");
        let imap_inbox = store
            .list_threads(&ThreadListQuery {
                account_id: Some(imap_account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 50,
                cursor: None,
            })
            .expect("list imap inbox");
        assert_eq!(
            imap_inbox.items.len(),
            5,
            "IMAP static Message-ID collisions must stay in 5 separate threads"
        );

        store.shutdown().expect("shutdown before restart");
    }

    // Plant a stale poisoned thread_references row for the static ID on disk before restart.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        let any_tid: String = conn
            .query_row(
                "SELECT id FROM threads WHERE account_id = ?1 LIMIT 1",
                [account_id.to_string()],
                |r| r.get(0),
            )
            .expect("any tid");
        conn.execute(
            "INSERT OR REPLACE INTO thread_references (account_id, rfc_message_id, thread_id)
             VALUES (?1, '<static-template@crosscert.example>', ?2)",
            rusqlite::params![account_id.to_string(), any_tid],
        )
        .expect("poison static ref");
    }

    // 3. Startup self-heal on PimStore::open must keep all 5 Crosscert emails separate and purge the collided ref.
    {
        let store = PimStore::open(
            StoreConfig::new(&db_path, &blobs_dir),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("reopen store");
        let gmail_inbox = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 50,
                cursor: None,
            })
            .expect("list gmail inbox after restart");
        assert_eq!(gmail_inbox.items.len(), 6);
        assert_eq!(
            gmail_inbox
                .items
                .iter()
                .filter(|t| t.message_count == 1)
                .count(),
            5
        );
        store.shutdown().expect("shutdown after restart");
    }

    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw verify");
        let static_ref_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM thread_references WHERE rfc_message_id = '<static-template@crosscert.example>'",
                [],
                |r| r.get(0),
            )
            .expect("static ref count");
        assert_eq!(
            static_ref_count, 0,
            "collided static Message-ID must never stay indexed in thread_references"
        );
    }
}

#[test]
fn spam_with_user_label_stays_isolated_and_unspam_preserves_remote_thread_id_and_rejoins() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blobs_dir = dir.path().join("blobs");

    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let all_mail_id = CollectionId::new_v7();
    let spam_id = CollectionId::new_v7();
    let user_label_id = CollectionId::new_v7();

    let store = PimStore::open(
        StoreConfig::new(&db_path, &blobs_dir),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::GoogleApi,
            primary_email: "alice@example.test".to_string(),
            display_name: "Alice".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::google_api_default(),
            cal_capabilities: CalendarCapabilities::google_api_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");

    for (id, remote_id, name, role) in [
        (inbox_id, "INBOX", "Inbox", Some(SystemRole::Inbox)),
        (
            all_mail_id,
            "ALL_MAIL",
            "All Mail",
            Some(SystemRole::AllMail),
        ),
        (spam_id, "SPAM", "Spam", Some(SystemRole::Spam)),
        (user_label_id, "Label_1", "Client", None),
    ] {
        store
            .upsert_collection(&Collection {
                id,
                account_id,
                remote_id: remote_id.to_string(),
                display_name: name.to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert collection");
    }

    let base_ms = 1_766_000_000_000i64;
    let mut legit = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-legit-1",
        "Quarterly Report",
        "Here is Q4",
        base_ms,
        vec![inbox_id, all_mail_id],
    );
    legit.remote_thread_id = Some("gt-legit".to_string());
    legit.message.rfc_message_id = Some("<legit-1@corp.test>".to_string());

    // Forged phishing email carrying SPAM + a user filter label Label_1.
    let mut forged_labeled_spam = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-phish-labeled",
        "Re: Quarterly Report",
        "Click here to reset password",
        base_ms + 10_000,
        vec![spam_id, user_label_id],
    );
    forged_labeled_spam.remote_thread_id = Some("gt-forged-spam".to_string());
    forged_labeled_spam.message.rfc_message_id = Some("<phish-labeled@evil.test>".to_string());
    forged_labeled_spam.message.in_reply_to = Some("<legit-1@corp.test>".to_string());
    forged_labeled_spam.message.references = vec!["<legit-1@corp.test>".to_string()];

    // A standalone false-positive spam email (will be un-spammed via upserted_messages with remote_thread_id=None).
    let mut standalone_spam = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-fp-standalone",
        "Newsletter Welcome",
        "Welcome aboard",
        base_ms + 20_000,
        vec![spam_id],
    );
    standalone_spam.remote_thread_id = Some("gt-fp-standalone".to_string());
    standalone_spam.message.rfc_message_id = Some("<fp-standalone@news.test>".to_string());

    // A false-positive reply in Spam that belongs to gt-legit (will be un-spammed via collection_updates).
    let mut reply_in_spam = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-fp-reply",
        "Re: Quarterly Report",
        "Looks great",
        base_ms + 30_000,
        vec![spam_id],
    );
    reply_in_spam.remote_thread_id = Some("gt-fp-reply".to_string());
    reply_in_spam.message.rfc_message_id = Some("<fp-reply@corp.test>".to_string());
    reply_in_spam.message.in_reply_to = Some("<legit-1@corp.test>".to_string());

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![legit, forged_labeled_spam, standalone_spam, reply_in_spam],
                ..Default::default()
            },
        )
        .expect("initial ingest");

    let inbox_before = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox before");
    assert_eq!(inbox_before.items.len(), 1);
    let legit_tid = inbox_before.items[0].id;
    assert_eq!(inbox_before.items[0].message_count, 1);
    assert_eq!(
        inbox_before.items[0].remote_thread_id.as_deref(),
        Some("gt-legit"),
        "SPAM + Label_1 phishing must never merge into Inbox or overwrite remote_thread_id"
    );

    // Un-spam gm-fp-standalone via upserted_messages with remote_thread_id = None -> must preserve gt-fp-standalone.
    let mut unspammed_standalone = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-fp-standalone",
        "Newsletter Welcome",
        "Welcome aboard",
        base_ms + 20_000,
        vec![inbox_id, all_mail_id],
    );
    unspammed_standalone.remote_thread_id = None;
    unspammed_standalone.message.rfc_message_id = Some("<fp-standalone@news.test>".to_string());

    // Un-spam gm-fp-reply via collection_updates (Gmail Web history delta path) -> must rejoin legit_tid immediately.
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![unspammed_standalone],
                collection_updates: vec![pigeon_store::MessageCollectionDelta {
                    remote_id: "gm-fp-reply".to_string(),
                    add_collection_ids: vec![inbox_id, all_mail_id],
                    remove_collection_ids: vec![spam_id],
                }],
                ..Default::default()
            },
        )
        .expect("unspam batch");

    let inbox_after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox after unspam");
    assert_eq!(inbox_after.items.len(), 2);

    let rejoined_legit = inbox_after
        .items
        .iter()
        .find(|t| t.id == legit_tid)
        .expect("legit thread");
    assert_eq!(
        rejoined_legit.message_count, 2,
        "un-spammed reply must rejoin its conversation immediately without restart"
    );

    let standalone_summary = inbox_after
        .items
        .iter()
        .find(|t| t.id != legit_tid)
        .expect("standalone unspammed thread");
    assert_eq!(
        standalone_summary.remote_thread_id.as_deref(),
        Some("gt-fp-standalone"),
        "un-spammed thread must keep its remote_thread_id instead of becoming NULL"
    );

    // Restarting must keep SPAM + Label_1 isolated as well.
    store.shutdown().expect("shutdown");
    let reopened = PimStore::open(
        StoreConfig::new(&db_path, &blobs_dir),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("reopen");
    let inbox_reopened = reopened
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox reopened");
    assert_eq!(inbox_reopened.items.len(), 2);
    assert_eq!(
        reopened
            .get_thread_summary(legit_tid)
            .expect("legit summary")
            .expect("exists")
            .message_count,
        2
    );
    let spam_reopened = reopened
        .list_folder_threads(
            FolderScope::Role(SystemRole::Spam),
            Some(account_id),
            20,
            None,
        )
        .expect("spam reopened");
    assert_eq!(spam_reopened.items.len(), 1);
    assert_eq!(spam_reopened.items[0].message_count, 1);
}

#[test]
fn thread_merge_ranks_active_snooze_above_completed_or_cancelled_snooze() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blobs_dir = dir.path().join("blobs");

    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let all_mail_id = CollectionId::new_v7();

    let case_a_primary = ThreadId::new_v7();
    let case_a_secondary = ThreadId::new_v7();
    let case_b_primary = ThreadId::new_v7();
    let case_b_secondary = ThreadId::new_v7();

    {
        let store = PimStore::open(
            StoreConfig::new(&db_path, &blobs_dir),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("open initial");
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::GoogleApi,
                primary_email: "alice@example.test".to_string(),
                display_name: "Alice".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::google_api_default(),
                cal_capabilities: CalendarCapabilities::google_api_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("upsert account");
        for (id, remote_id, name, role) in [
            (inbox_id, "INBOX", "Inbox", Some(SystemRole::Inbox)),
            (
                all_mail_id,
                "ALL_MAIL",
                "All Mail",
                Some(SystemRole::AllMail),
            ),
        ] {
            store
                .upsert_collection(&Collection {
                    id,
                    account_id,
                    remote_id: remote_id.to_string(),
                    display_name: name.to_string(),
                    kind: CollectionKind::GmailLabel,
                    system_role: role,
                    unread_threads: 0,
                    total_threads: 0,
                    imap_uid_validity: None,
                    imap_uid_next: None,
                    imap_highest_modseq: None,
                    imap_min_synced_uid: None,
                    path: Default::default(),
                })
                .expect("upsert collection");
        }
        store.shutdown().expect("shutdown initial");
    }

    let base = 1_767_000_000_000i64;
    let active_wake_a = base + 90_000_000;
    let completed_wake_a = base + 10_000_000;
    let waking_wake_b = base + 80_000_000;
    let cancelled_wake_b = base + 5_000_000;

    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        let aid = account_id.to_string();
        let insert_pair = |tid: ThreadId,
                           remote_id: &str,
                           rfc_mid: &str,
                           in_reply_to: Option<&str>,
                           sent_ms: i64,
                           snooze_state: &str,
                           wake_ms: i64,
                           restore_json: &str| {
            conn.execute(
                "INSERT INTO threads (
                    id, account_id, remote_thread_id, subject, normalized_subject, snippet,
                    participants_json, message_count, unread_count, in_inbox, is_done_archived,
                    in_trash_only, is_pinned, is_starred, is_muted, has_attachments,
                    has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms
                 ) VALUES (
                    ?1, ?2, NULL, 'Snooze Merge', 'snooze merge', '', '[]', 1, 0, 1, 0,
                    0, 0, 0, 0, 0, 0, NULL, NULL, ?3
                 )",
                rusqlite::params![tid.to_string(), &aid, sent_ms],
            )
            .expect("insert thread");
            let mid = MessageId::new_v7().to_string();
            conn.execute(
                "INSERT INTO messages (
                    id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
                    orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
                    cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
                    plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
                    is_draft, is_optimistic_send, body_cache_state, sanitized_html_relpath,
                    quoted_html_relpath, raw_eml_relpath
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, '[]',
                    '[{\"name\":null,\"email\":\"bob@example.test\"}]',
                    '[{\"name\":null,\"email\":\"alice@example.test\"}]',
                    '[]', '[]', '[]', 'Snooze Merge', '', '', ?8, ?8, 0, 0, 0, 0, 2, NULL, NULL, NULL
                 )",
                rusqlite::params![
                    &mid,
                    tid.to_string(),
                    &aid,
                    remote_id,
                    rfc_mid,
                    format!("fp-{remote_id}"),
                    in_reply_to,
                    sent_ms,
                ],
            )
            .expect("insert msg");
            conn.execute(
                "INSERT INTO message_collections (message_id, collection_id) VALUES (?1, ?2)",
                rusqlite::params![&mid, all_mail_id.to_string()],
            )
            .expect("insert membership");
            conn.execute(
                "INSERT INTO snooze_entries (
                    thread_id, account_id, snoozed_at_ms, wake_at_ms,
                    restore_collections_json, synced_collection_id, state
                 ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                rusqlite::params![
                    tid.to_string(),
                    &aid,
                    base,
                    wake_ms,
                    restore_json,
                    snooze_state,
                ],
            )
            .expect("insert snooze");
        };

        // Case A: primary has Completed (earlier wake), secondary has Scheduled (later wake).
        insert_pair(
            case_a_primary,
            "gm-sa-1",
            "<sa-1@snooze.test>",
            None,
            base,
            "completed",
            completed_wake_a,
            "[]",
        );
        insert_pair(
            case_a_secondary,
            "gm-sa-2",
            "<sa-2@snooze.test>",
            Some("<sa-1@snooze.test>"),
            base + 1_000,
            "scheduled",
            active_wake_a,
            &format!("[\"{inbox_id}\"]"),
        );

        // Case B: primary has Waking (later wake), secondary has Cancelled (earlier wake).
        insert_pair(
            case_b_primary,
            "gm-sb-1",
            "<sb-1@snooze.test>",
            None,
            base + 10_000,
            "waking",
            waking_wake_b,
            &format!("[\"{inbox_id}\"]"),
        );
        insert_pair(
            case_b_secondary,
            "gm-sb-2",
            "<sb-2@snooze.test>",
            Some("<sb-1@snooze.test>"),
            base + 11_000,
            "cancelled",
            cancelled_wake_b,
            "[]",
        );
    }

    let store = PimStore::open(
        StoreConfig::new(&db_path, &blobs_dir),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("reopen to trigger merge");
    store.shutdown().expect("shutdown merged");

    let conn = rusqlite::Connection::open(&db_path).expect("verify sqlite");
    let (state_a, wake_a, restore_a): (String, i64, String) = conn
        .query_row(
            "SELECT state, wake_at_ms, restore_collections_json FROM snooze_entries WHERE thread_id = ?1",
            [case_a_primary.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("case A snooze row");
    assert_eq!(state_a, "scheduled");
    assert_eq!(wake_a, active_wake_a);
    assert_eq!(restore_a, format!("[\"{inbox_id}\"]"));

    let (state_b, wake_b, restore_b): (String, i64, String) = conn
        .query_row(
            "SELECT state, wake_at_ms, restore_collections_json FROM snooze_entries WHERE thread_id = ?1",
            [case_b_primary.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("case B snooze row");
    assert_eq!(state_b, "waking");
    assert_eq!(wake_b, waking_wake_b);
    assert_eq!(restore_b, format!("[\"{inbox_id}\"]"));
}

#[test]
fn draft_optimistic_send_and_attachment_metadata_normalize_nfd_hangul_to_nfc() {
    use unicode_normalization::UnicodeNormalization as _;

    let nfd = |s: &str| -> String { s.nfd().collect() };
    let has_nfd_jamo = |s: &str| s.chars().any(|c| ('\u{1100}'..='\u{11FF}').contains(&c));

    let (_dir, store) = make_store();
    let (account_id, _inbox_id, _archive_id) = seed_account_and_inbox(&store);
    let _drafts_id =
        upsert_role_collection(&store, account_id, "Drafts", "Drafts", SystemRole::Drafts);
    let _sent_id = upsert_role_collection(&store, account_id, "Sent", "Sent", SystemRole::Sent);
    let now = Utc.timestamp_millis_opt(1_700_005_000_000).unwrap();

    let subject_nfc = "2026년 사업계획서";
    let snippet_nfc = "첨부한 자료 검토 부탁드립니다.";
    let from_nfc = "김민건";
    let to_nfc = "이수진";
    let cc_nfc = "박영희";
    let bcc_nfc = "최지훈";
    let filename_nfc = "2026년_사업계획서.pdf";

    let saved = store
        .save_draft(DraftSaveRequest {
            account_id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some(nfd(from_nfc)), "min@example.com"),
            to: vec![EmailAddress::new(Some(nfd(to_nfc)), "sujin@example.com")],
            cc: vec![EmailAddress::new(Some(nfd(cc_nfc)), "younghee@example.com")],
            bcc: vec![EmailAddress::new(Some(nfd(bcc_nfc)), "jihoon@example.com")],
            subject: nfd(subject_nfc),
            snippet: nfd(snippet_nfc),
            raw_eml_relpath: "acc/eml/00/draft-nfc.eml.zst".to_string(),
            now,
        })
        .expect("save nfd draft");

    store
        .replace_message_attachments(
            saved.draft_message_id,
            vec![AttachmentMeta {
                id: AttachmentId::new_v7(),
                message_id: saved.draft_message_id,
                thread_id: saved.thread_id,
                remote_part_id: "1".to_string(),
                filename: nfd(filename_nfc),
                mime_type: "application/pdf".to_string(),
                byte_size: 128,
                content_id: None,
                is_inline: false,
                is_calendar_invite: false,
                sha256_hex: None,
                local_cache_relpath: None,
            }],
        )
        .expect("replace message attachments");

    let draft_detail = store
        .get_thread_detail(saved.thread_id)
        .expect("query draft detail")
        .expect("draft thread exists");
    assert_eq!(draft_detail.thread.subject, subject_nfc);
    assert_eq!(draft_detail.thread.snippet, snippet_nfc);
    assert_eq!(
        draft_detail.thread.participants_preview[0].name.as_deref(),
        Some(from_nfc)
    );
    assert_eq!(
        draft_detail.thread.participants_preview[1].name.as_deref(),
        Some(to_nfc)
    );
    let draft_msg = &draft_detail.messages[0];
    assert_eq!(draft_msg.subject, subject_nfc);
    assert_eq!(draft_msg.novel_snippet, snippet_nfc);
    assert_eq!(draft_msg.from[0].name.as_deref(), Some(from_nfc));
    assert_eq!(draft_msg.to[0].name.as_deref(), Some(to_nfc));
    assert_eq!(draft_msg.cc[0].name.as_deref(), Some(cc_nfc));
    assert_eq!(draft_msg.bcc[0].name.as_deref(), Some(bcc_nfc));
    assert_eq!(draft_detail.attachments[0].filename, filename_nfc);
    assert!(!has_nfd_jamo(&draft_detail.attachments[0].filename));

    store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id,
            thread_id: None,
            from: EmailAddress::new(Some(nfd(from_nfc)), "min@example.com"),
            to: vec![EmailAddress::new(Some(nfd(to_nfc)), "sujin@example.com")],
            subject: nfd(subject_nfc),
            snippet: nfd(snippet_nfc),
            rfc_message_id: "<opt-nfc@example.com>".to_string(),
            raw_eml_relpath: "acc/eml/00/opt-nfc.eml.zst".to_string(),
            associated_remote_draft_id: None,
            hold_duration_secs: 10,
            now: now + Duration::seconds(1),
        })
        .expect("enqueue nfd optimistic send");

    let sent_threads = store
        .list_folder_threads(FolderScope::Role(SystemRole::Sent), None, 10, None)
        .expect("list sent threads");
    assert_eq!(sent_threads.items.len(), 1);
    let sent_summary = &sent_threads.items[0];
    assert_eq!(sent_summary.subject, subject_nfc);
    assert_eq!(sent_summary.snippet, snippet_nfc);
    assert_eq!(
        sent_summary.participants_preview[0].name.as_deref(),
        Some(from_nfc)
    );
    assert_eq!(
        sent_summary.participants_preview[1].name.as_deref(),
        Some(to_nfc)
    );
    assert!(!has_nfd_jamo(&sent_summary.subject));
    assert!(!has_nfd_jamo(&sent_summary.snippet));
}

#[test]
fn local_not_spam_and_imap_junk_to_inbox_rejoin_parent_thread_immediately() {
    let (_dir, store) = make_store();
    let gmail_account = AccountId::new_v7();
    let imap_account = AccountId::new_v7();

    store
        .upsert_account(&Account {
            id: gmail_account,
            provider: ProviderKind::GoogleApi,
            primary_email: "alice@example.test".to_string(),
            display_name: "Alice".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::google_api_default(),
            cal_capabilities: CalendarCapabilities::google_api_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert gmail account");
    store
        .upsert_account(&Account {
            id: imap_account,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "alice-imap@example.test".to_string(),
            display_name: "Alice IMAP".to_string(),
            accent_color_hex: 0x10b981,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert imap account");

    let gm_inbox = CollectionId::new_v7();
    let gm_all = CollectionId::new_v7();
    let gm_spam = CollectionId::new_v7();
    let imap_inbox = CollectionId::new_v7();
    let imap_junk = CollectionId::new_v7();
    for (id, aid, remote_id, name, kind, role) in [
        (
            gm_inbox,
            gmail_account,
            "INBOX",
            "Inbox",
            CollectionKind::GmailLabel,
            Some(SystemRole::Inbox),
        ),
        (
            gm_all,
            gmail_account,
            "ALL_MAIL",
            "All Mail",
            CollectionKind::GmailLabel,
            Some(SystemRole::AllMail),
        ),
        (
            gm_spam,
            gmail_account,
            "SPAM",
            "Spam",
            CollectionKind::GmailLabel,
            Some(SystemRole::Spam),
        ),
        (
            imap_inbox,
            imap_account,
            "INBOX",
            "Inbox",
            CollectionKind::ImapFolder,
            Some(SystemRole::Inbox),
        ),
        (
            imap_junk,
            imap_account,
            "Junk",
            "Junk",
            CollectionKind::ImapFolder,
            Some(SystemRole::Spam),
        ),
    ] {
        store
            .upsert_collection(&Collection {
                id,
                account_id: aid,
                remote_id: remote_id.to_string(),
                display_name: name.to_string(),
                kind,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: (kind == CollectionKind::ImapFolder).then_some(1),
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert collection");
    }

    let base_ms = 1_766_000_000_000i64;

    // 1. Gmail local "Not Spam": reply rejoins parent immediately before server delta arrives,
    //    and outbox mutation stays scoped to the unspammed reply only.
    let mut gm_parent = make_ingest_message(
        gmail_account,
        ThreadId::new_v7(),
        "gm-ns-parent",
        "Contract Review",
        "Original contract",
        base_ms,
        vec![gm_inbox, gm_all],
    );
    gm_parent.remote_thread_id = Some("gt-ns-1".to_string());
    gm_parent.message.rfc_message_id = Some("<ns-parent@example.test>".to_string());

    let mut gm_reply = make_ingest_message(
        gmail_account,
        ThreadId::new_v7(),
        "gm-ns-reply",
        "Re: Contract Review",
        "False-positive spam reply",
        base_ms + 5_000,
        vec![gm_spam],
    );
    gm_reply.remote_thread_id = Some("gt-ns-1".to_string());
    gm_reply.message.rfc_message_id = Some("<ns-reply@example.test>".to_string());
    gm_reply.message.in_reply_to = Some("<ns-parent@example.test>".to_string());
    gm_reply.message.references = vec!["<ns-parent@example.test>".to_string()];

    store
        .apply_mail_sync_batch(
            gmail_account,
            MailSyncBatch {
                upserted_messages: vec![gm_parent, gm_reply],
                ..Default::default()
            },
        )
        .expect("seed gmail parent and spam reply");

    let gm_spam_before = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Spam),
            Some(gmail_account),
            20,
            None,
        )
        .expect("list gmail spam");
    assert_eq!(gm_spam_before.items.len(), 1);
    let gm_spam_tid = gm_spam_before.items[0].id;

    let outcome = store
        .set_thread_spam(gmail_account, gm_spam_tid, false)
        .expect("local Not Spam");

    let gm_inbox_after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(gmail_account),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("list gmail inbox");
    assert_eq!(
        gm_inbox_after.items.len(),
        1,
        "local Not Spam must immediately rejoin the reply into its parent thread"
    );
    assert_eq!(gm_inbox_after.items[0].message_count, 2);
    assert_eq!(
        gm_inbox_after.items[0].remote_thread_id.as_deref(),
        Some("gt-ns-1")
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Spam),
                Some(gmail_account),
                20,
                None,
            )
            .expect("spam empty")
            .items
            .is_empty()
    );
    let targets = store
        .mutation_target_messages(outcome.mutation_id)
        .expect("mutation targets");
    let target_rids: Vec<&str> = targets.iter().map(|t| t.remote_id.as_str()).collect();
    assert_eq!(
        target_rids,
        vec!["gm-ns-reply"],
        "Not Spam outbox op must remain scoped to the spam reply only"
    );

    // Server echo arrives via collection_updates after local optimistic move: thread stays unified.
    store
        .apply_mail_sync_batch(
            gmail_account,
            MailSyncBatch {
                collection_updates: vec![MessageCollectionDelta {
                    remote_id: "gm-ns-reply".to_string(),
                    add_collection_ids: vec![gm_inbox, gm_all],
                    remove_collection_ids: vec![gm_spam],
                }],
                ..Default::default()
            },
        )
        .expect("apply server echo");
    let gm_inbox_echo = store
        .list_threads(&ThreadListQuery {
            account_id: Some(gmail_account),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox after echo");
    assert_eq!(gm_inbox_echo.items.len(), 1);
    assert_eq!(gm_inbox_echo.items[0].message_count, 2);

    // 2. IMAP remote Junk -> INBOX split across two sync batches (INBOX located first, then
    //    Junk vanished — matching IMAP sync_rank order) rejoins immediately without restart.
    let mut imap_parent = make_ingest_message(
        imap_account,
        ThreadId::new_v7(),
        "imap-ns-parent",
        "Vendor Quote",
        "Initial quote",
        base_ms,
        vec![],
    );
    imap_parent.remote_thread_id = None;
    imap_parent.collection_ids = vec![(imap_inbox, Some(10))];
    imap_parent.message.rfc_message_id = Some("<imap-ns-parent@example.test>".to_string());

    let mut imap_reply = make_ingest_message(
        imap_account,
        ThreadId::new_v7(),
        "imap-ns-reply",
        "Re: Vendor Quote",
        "Reply stuck in Junk",
        base_ms + 5_000,
        vec![],
    );
    imap_reply.remote_thread_id = None;
    imap_reply.collection_ids = vec![(imap_junk, Some(20))];
    imap_reply.message.rfc_message_id = Some("<imap-ns-reply@example.test>".to_string());
    imap_reply.message.in_reply_to = Some("<imap-ns-parent@example.test>".to_string());
    imap_reply.message.references = vec!["<imap-ns-parent@example.test>".to_string()];
    let imap_reply_mid = imap_reply.message.id;

    store
        .apply_mail_sync_batch(
            imap_account,
            MailSyncBatch {
                upserted_messages: vec![imap_parent, imap_reply],
                ..Default::default()
            },
        )
        .expect("seed imap parent and junk reply");

    // Batch A: INBOX sync locates the moved copy before Junk sync learns the old UID vanished.
    store
        .apply_mail_sync_batch(
            imap_account,
            MailSyncBatch {
                located_copies: vec![LocatedCopy {
                    message_id: imap_reply_mid,
                    collection_id: imap_inbox,
                    uid: 11,
                    flags: CopyFlags {
                        is_unread: false,
                        is_starred: false,
                    },
                }],
                ..Default::default()
            },
        )
        .expect("locate copy in INBOX");

    // Batch B: Junk sync reports UID 20 vanished -> message leaves Spam and rejoins parent.
    store
        .apply_mail_sync_batch(
            imap_account,
            MailSyncBatch {
                vanished_copies: vec![(imap_junk, 20)],
                ..Default::default()
            },
        )
        .expect("vanish old Junk copy");

    let imap_inbox_after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(imap_account),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("list imap inbox");
    assert_eq!(
        imap_inbox_after.items.len(),
        1,
        "IMAP Junk -> INBOX must immediately rejoin reply into parent thread"
    );
    assert_eq!(imap_inbox_after.items[0].message_count, 2);

    // 3. IMAP remote Junk -> INBOX in reverse order (Junk vanished first -> soft-orphaned, then
    //    INBOX located on a later sync) also rejoins immediately.
    let mut imap_parent_b = make_ingest_message(
        imap_account,
        ThreadId::new_v7(),
        "imap-ns-parent-b",
        "Shipping Update",
        "Package sent",
        base_ms + 20_000,
        vec![],
    );
    imap_parent_b.remote_thread_id = None;
    imap_parent_b.collection_ids = vec![(imap_inbox, Some(30))];
    imap_parent_b.message.rfc_message_id = Some("<imap-ns-parent-b@example.test>".to_string());

    let mut imap_reply_b = make_ingest_message(
        imap_account,
        ThreadId::new_v7(),
        "imap-ns-reply-b",
        "Re: Shipping Update",
        "Delivered note",
        base_ms + 25_000,
        vec![],
    );
    imap_reply_b.remote_thread_id = None;
    imap_reply_b.collection_ids = vec![(imap_junk, Some(40))];
    imap_reply_b.message.rfc_message_id = Some("<imap-ns-reply-b@example.test>".to_string());
    imap_reply_b.message.in_reply_to = Some("<imap-ns-parent-b@example.test>".to_string());
    imap_reply_b.message.references = vec!["<imap-ns-parent-b@example.test>".to_string()];
    let imap_reply_b_mid = imap_reply_b.message.id;

    store
        .apply_mail_sync_batch(
            imap_account,
            MailSyncBatch {
                upserted_messages: vec![imap_parent_b, imap_reply_b],
                ..Default::default()
            },
        )
        .expect("seed second imap pair");

    store
        .apply_mail_sync_batch(
            imap_account,
            MailSyncBatch {
                vanished_copies: vec![(imap_junk, 40)],
                ..Default::default()
            },
        )
        .expect("vanish Junk copy first");
    store
        .apply_mail_sync_batch(
            imap_account,
            MailSyncBatch {
                located_copies: vec![LocatedCopy {
                    message_id: imap_reply_b_mid,
                    collection_id: imap_inbox,
                    uid: 31,
                    flags: CopyFlags {
                        is_unread: false,
                        is_starred: false,
                    },
                }],
                ..Default::default()
            },
        )
        .expect("locate in INBOX second");

    let imap_inbox_final = store
        .list_threads(&ThreadListQuery {
            account_id: Some(imap_account),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("list imap inbox final");
    assert_eq!(imap_inbox_final.items.len(), 2);
    assert!(
        imap_inbox_final.items.iter().all(|t| t.message_count == 2),
        "both IMAP Junk -> INBOX orders must rejoin their parent threads"
    );
}

#[test]
fn not_spam_undo_restores_isolated_spam_thread_across_timestamp_orders_and_sync_states() {
    let base_ms = 1_766_100_000_000i64;

    for spam_is_older in [false, true] {
        for wait_for_send in [false, true] {
            let (_dir, store) = make_store();
            let account_id = AccountId::new_v7();
            store
                .upsert_account(&Account {
                    id: account_id,
                    provider: ProviderKind::ImapSmtpCalDav,
                    primary_email: "alice@example.test".to_string(),
                    display_name: "Alice".to_string(),
                    accent_color_hex: 0x3b82f6,
                    mail_sync_cursor: SyncCursor::None,
                    mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                    cal_capabilities: CalendarCapabilities::caldav_default(),
                    settings: AccountSettings::default(),
                    created_at: Utc::now(),
                })
                .expect("upsert account");

            let inbox_id = CollectionId::new_v7();
            let spam_id = CollectionId::new_v7();
            for (id, remote_id, name, role) in [
                (inbox_id, "INBOX", "Inbox", SystemRole::Inbox),
                (spam_id, "Junk", "Junk", SystemRole::Spam),
            ] {
                store
                    .upsert_collection(&Collection {
                        id,
                        account_id,
                        remote_id: remote_id.to_string(),
                        display_name: name.to_string(),
                        kind: CollectionKind::ImapFolder,
                        system_role: Some(role),
                        unread_threads: 0,
                        total_threads: 0,
                        imap_uid_validity: Some(1),
                        imap_uid_next: None,
                        imap_highest_modseq: None,
                        imap_min_synced_uid: None,
                        path: Default::default(),
                    })
                    .expect("upsert collection");
            }

            let (inbox_subj, spam_subj, mut inbox_msg, mut spam_msg) = if spam_is_older {
                let mut root_spam = make_ingest_message(
                    account_id,
                    ThreadId::new_v7(),
                    "imap:root",
                    "Plan",
                    "Older spam root",
                    base_ms,
                    vec![],
                );
                root_spam.remote_thread_id = None;
                root_spam.collection_ids = vec![(spam_id, Some(10))];
                root_spam.message.rfc_message_id = Some("<root@example.test>".to_string());

                let mut reply_inbox = make_ingest_message(
                    account_id,
                    ThreadId::new_v7(),
                    "imap:reply",
                    "Re: Plan",
                    "Newer inbox reply",
                    base_ms + 5_000,
                    vec![],
                );
                reply_inbox.remote_thread_id = None;
                reply_inbox.collection_ids = vec![(inbox_id, Some(11))];
                reply_inbox.message.rfc_message_id = Some("<reply@example.test>".to_string());
                reply_inbox.message.in_reply_to = Some("<root@example.test>".to_string());
                reply_inbox.message.references = vec!["<root@example.test>".to_string()];
                ("Re: Plan", "Plan", reply_inbox, root_spam)
            } else {
                let mut root_inbox = make_ingest_message(
                    account_id,
                    ThreadId::new_v7(),
                    "imap:root",
                    "Plan",
                    "Older inbox root",
                    base_ms,
                    vec![],
                );
                root_inbox.remote_thread_id = None;
                root_inbox.collection_ids = vec![(inbox_id, Some(10))];
                root_inbox.message.rfc_message_id = Some("<root@example.test>".to_string());

                let mut reply_spam = make_ingest_message(
                    account_id,
                    ThreadId::new_v7(),
                    "imap:reply",
                    "Re: Plan",
                    "Newer spam reply",
                    base_ms + 5_000,
                    vec![],
                );
                reply_spam.remote_thread_id = None;
                reply_spam.collection_ids = vec![(spam_id, Some(11))];
                reply_spam.message.rfc_message_id = Some("<reply@example.test>".to_string());
                reply_spam.message.in_reply_to = Some("<root@example.test>".to_string());
                reply_spam.message.references = vec!["<root@example.test>".to_string()];
                ("Plan", "Re: Plan", root_inbox, reply_spam)
            };

            let spam_mid = spam_msg.message.id;
            let spam_uid = spam_msg.collection_ids[0].1.expect("spam uid");
            inbox_msg.message.header_fingerprint = "fp-inbox-msg".to_string();
            spam_msg.message.header_fingerprint = "fp-spam-msg".to_string();

            store
                .apply_mail_sync_batch(
                    account_id,
                    MailSyncBatch {
                        upserted_messages: vec![inbox_msg, spam_msg],
                        ..Default::default()
                    },
                )
                .expect("seed pair");

            let spam_before = store
                .list_folder_threads(
                    FolderScope::Role(SystemRole::Spam),
                    Some(account_id),
                    20,
                    None,
                )
                .expect("spam before");
            assert_eq!(spam_before.items.len(), 1);
            let spam_tid = spam_before.items[0].id;

            let outcome = store
                .set_thread_spam(account_id, spam_tid, false)
                .expect("not spam");
            assert_eq!(outcome.affected_message_ids, vec![spam_mid]);

            let inbox_merged = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(account_id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 20,
                    cursor: None,
                })
                .expect("merged inbox");
            assert_eq!(inbox_merged.items.len(), 1);
            assert_eq!(inbox_merged.items[0].message_count, 2);

            if !wait_for_send {
                let cancelled = store
                    .cancel_waiting_mutation(outcome.mutation_id)
                    .expect("cancel offline not-spam");
                assert!(cancelled);
            } else {
                let claimed = store
                    .claim_next_mail_mutation(account_id, Utc::now())
                    .expect("claim")
                    .expect("not-spam op");
                assert_eq!(claimed.id, outcome.mutation_id);
                let receipt = pigeon_core::model::MutationReceipt {
                    moves: vec![pigeon_core::model::FolderMove {
                        source_remote_id: "Junk".to_string(),
                        target_remote_id: "INBOX".to_string(),
                        target_uid_validity: Some(1),
                        uids: vec![pigeon_core::model::MovedUid {
                            source: spam_uid,
                            target: Some(42),
                        }],
                    }],
                    ..pigeon_core::model::MutationReceipt::default()
                };
                store
                    .complete_mail_mutation_with_receipt(claimed.id, receipt)
                    .expect("complete not-spam");

                let undo_outcomes = store
                    .move_messages(
                        account_id,
                        outcome.affected_message_ids.clone(),
                        spam_id,
                        Some(inbox_id),
                    )
                    .expect("post-send undo move_messages");
                assert_eq!(undo_outcomes.len(), 1);
                let undo_copies = store
                    .copies_for_mutation(undo_outcomes[0].mutation_id)
                    .expect("undo copies");
                assert_eq!(undo_copies.len(), 1);
                assert_eq!(undo_copies[0].collection_remote_id, "INBOX");
                let undo_uids: Vec<u32> = undo_copies[0].copies.iter().map(|c| c.uid).collect();
                assert_eq!(
                    undo_uids,
                    vec![42],
                    "post-send undo must target only the unspammed UID (spam_is_older={spam_is_older})"
                );
            }

            let inbox_after = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(account_id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 20,
                    cursor: None,
                })
                .expect("inbox after undo");
            let spam_after = store
                .list_folder_threads(
                    FolderScope::Role(SystemRole::Spam),
                    Some(account_id),
                    20,
                    None,
                )
                .expect("spam after undo");

            assert_eq!(
                inbox_after.items.len(),
                1,
                "inbox must have 1 thread (spam_is_older={spam_is_older}, sent={wait_for_send})"
            );
            assert_eq!(inbox_after.items[0].message_count, 1);
            assert_eq!(inbox_after.items[0].subject, inbox_subj);

            assert_eq!(
                spam_after.items.len(),
                1,
                "spam must have 1 isolated thread (spam_is_older={spam_is_older}, sent={wait_for_send})"
            );
            assert_eq!(spam_after.items[0].message_count, 1);
            assert_eq!(spam_after.items[0].subject, spam_subj);
            assert_ne!(inbox_after.items[0].id, spam_after.items[0].id);
        }
    }
}

#[test]
fn remote_sync_moving_one_message_into_spam_splits_it_into_an_isolated_spam_thread() {
    let (_dir, store) = make_store();
    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::GoogleApi,
            primary_email: "alice@example.test".to_string(),
            display_name: "Alice".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::google_api_default(),
            cal_capabilities: CalendarCapabilities::google_api_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");

    let inbox_id = CollectionId::new_v7();
    let spam_id = CollectionId::new_v7();
    for (id, remote_id, name, role) in [
        (inbox_id, "INBOX", "Inbox", SystemRole::Inbox),
        (spam_id, "SPAM", "Spam", SystemRole::Spam),
    ] {
        store
            .upsert_collection(&Collection {
                id,
                account_id,
                remote_id: remote_id.to_string(),
                display_name: name.to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: Some(role),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert collection");
    }

    let base_ms = 1_766_200_000_000i64;
    let mut parent = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-parent",
        "Design Spec",
        "Parent message",
        base_ms,
        vec![inbox_id],
    );
    parent.remote_thread_id = Some("gt-spec".to_string());
    parent.message.rfc_message_id = Some("<spec-root@example.test>".to_string());

    let mut reply = make_ingest_message(
        account_id,
        ThreadId::new_v7(),
        "gm-reply",
        "Re: Design Spec",
        "Reply marked spam remotely",
        base_ms + 5_000,
        vec![inbox_id],
    );
    reply.remote_thread_id = Some("gt-spec".to_string());
    reply.message.rfc_message_id = Some("<spec-reply@example.test>".to_string());
    reply.message.in_reply_to = Some("<spec-root@example.test>".to_string());

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![parent, reply],
                ..Default::default()
            },
        )
        .expect("seed merged inbox thread");

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                collection_updates: vec![MessageCollectionDelta {
                    remote_id: "gm-reply".to_string(),
                    add_collection_ids: vec![spam_id],
                    remove_collection_ids: vec![inbox_id],
                }],
                ..Default::default()
            },
        )
        .expect("remote spam label delta");

    let inbox_after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox after remote spam");
    let spam_after = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Spam),
            Some(account_id),
            20,
            None,
        )
        .expect("spam after remote spam");

    assert_eq!(inbox_after.items.len(), 1);
    assert_eq!(inbox_after.items[0].message_count, 1);
    assert_eq!(inbox_after.items[0].subject, "Design Spec");
    assert_eq!(spam_after.items.len(), 1);
    assert_eq!(spam_after.items[0].message_count, 1);
    assert_eq!(spam_after.items[0].subject, "Re: Design Spec");
    assert_ne!(inbox_after.items[0].id, spam_after.items[0].id);
}

#[test]
fn full_resync_reupsert_of_stored_message_into_spam_isolates_unless_overlaid() {
    let base_ms = 1_766_300_000_000i64;

    let seed_google_thread = |parent_role: SystemRole| {
        let (dir, store) = make_store();
        let account_id = AccountId::new_v7();
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::GoogleApi,
                primary_email: "alice@example.test".to_string(),
                display_name: "Alice".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::google_api_default(),
                cal_capabilities: CalendarCapabilities::google_api_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("upsert account");

        let inbox_id = CollectionId::new_v7();
        let sent_id = CollectionId::new_v7();
        let spam_id = CollectionId::new_v7();
        for (id, remote_id, name, role) in [
            (inbox_id, "INBOX", "Inbox", SystemRole::Inbox),
            (sent_id, "SENT", "Sent", SystemRole::Sent),
            (spam_id, "SPAM", "Spam", SystemRole::Spam),
        ] {
            store
                .upsert_collection(&Collection {
                    id,
                    account_id,
                    remote_id: remote_id.to_string(),
                    display_name: name.to_string(),
                    kind: CollectionKind::GmailLabel,
                    system_role: Some(role),
                    unread_threads: 0,
                    total_threads: 0,
                    imap_uid_validity: None,
                    imap_uid_next: None,
                    imap_highest_modseq: None,
                    imap_min_synced_uid: None,
                    path: Default::default(),
                })
                .expect("upsert collection");
        }

        let parent_col = if parent_role == SystemRole::Sent {
            sent_id
        } else {
            inbox_id
        };
        let mut parent = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "gm-resync-parent",
            "Quarterly Review",
            "Parent body",
            base_ms,
            vec![parent_col],
        );
        parent.remote_thread_id = Some("gt-resync".to_string());
        parent.message.rfc_message_id = Some("<resync-root@example.test>".to_string());

        let mut reply = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "gm-resync-reply",
            "Re: Quarterly Review",
            "Reply moved to spam before full resync",
            base_ms + 5_000,
            vec![inbox_id],
        );
        reply.remote_thread_id = Some("gt-resync".to_string());
        reply.message.rfc_message_id = Some("<resync-reply@example.test>".to_string());
        reply.message.in_reply_to = Some("<resync-root@example.test>".to_string());

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![parent, reply],
                    ..Default::default()
                },
            )
            .expect("seed two stored BodyCached messages");

        (dir, store, account_id, inbox_id, spam_id)
    };

    {
        let (_dir, store, account_id, _inbox_id, spam_id) = seed_google_thread(SystemRole::Inbox);

        let mut resynced_reply = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "gm-resync-reply",
            "Re: Quarterly Review",
            "Reply moved to spam before full resync",
            base_ms + 5_000,
            vec![spam_id],
        );
        resynced_reply.remote_thread_id = Some("gt-resync".to_string());
        resynced_reply.message.rfc_message_id = Some("<resync-reply@example.test>".to_string());
        resynced_reply.message.in_reply_to = Some("<resync-root@example.test>".to_string());
        resynced_reply.message.body_cache_state = BodyCacheState::MetadataHydrated;

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![resynced_reply],
                    ..Default::default()
                },
            )
            .expect("full resync re-upsert into spam");

        let inbox_after = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 20,
                cursor: None,
            })
            .expect("inbox after full resync");
        let spam_after = store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Spam),
                Some(account_id),
                20,
                None,
            )
            .expect("spam after full resync");

        assert_eq!(inbox_after.items.len(), 1);
        assert_eq!(inbox_after.items[0].message_count, 1);
        assert_eq!(inbox_after.items[0].subject, "Quarterly Review");
        assert_eq!(spam_after.items.len(), 1);
        assert_eq!(spam_after.items[0].message_count, 1);
        assert_eq!(spam_after.items[0].subject, "Re: Quarterly Review");
        assert_ne!(inbox_after.items[0].id, spam_after.items[0].id);
    }

    {
        let (_dir, store, account_id, _inbox_id, spam_id) = seed_google_thread(SystemRole::Sent);
        let inbox_before = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 20,
                cursor: None,
            })
            .expect("inbox before pending op");
        assert_eq!(inbox_before.items.len(), 1);
        let thread_id = inbox_before.items[0].id;

        store
            .set_thread_spam(account_id, thread_id, true)
            .expect("queue pending mark as spam");

        let mut resynced_reply = make_ingest_message(
            account_id,
            ThreadId::new_v7(),
            "gm-resync-reply",
            "Re: Quarterly Review",
            "Reply moved to spam before full resync",
            base_ms + 5_000,
            vec![spam_id],
        );
        resynced_reply.remote_thread_id = Some("gt-resync".to_string());
        resynced_reply.message.rfc_message_id = Some("<resync-reply@example.test>".to_string());
        resynced_reply.message.in_reply_to = Some("<resync-root@example.test>".to_string());
        resynced_reply.message.body_cache_state = BodyCacheState::MetadataHydrated;

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![resynced_reply],
                    ..Default::default()
                },
            )
            .expect("full resync while pending folder op overlays message");

        let detail = store
            .get_thread_detail(thread_id)
            .expect("thread detail")
            .expect("thread stays intact");
        assert_eq!(
            detail.messages.len(),
            2,
            "pending folder op must prevent splitting an overlaid message out of its thread"
        );
    }
}

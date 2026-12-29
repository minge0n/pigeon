use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState, Calendar,
    CalendarCapabilities, CalendarEvent, CalendarId, CalendarOccurrence, Collection, CollectionId,
    CollectionKind, EmailAddress, EventAttendee, EventId, EventStatus, InboxFilterMode, InviteLink,
    ItipMethod, Message, MessageId, ProviderCapabilities, ProviderKind, RsvpStatus,
    SenderPreference, SystemRole, ThreadId,
};
use pigeon_store::cal_queries::{CalendarRangeQuery, ConflictQuery, explain_calendar_range_plan};
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::mail_queries::{ThreadListQuery, explain_thread_list_plan};
use pigeon_store::parse_search_query;
use pigeon_store::writer::{
    CalendarSyncBatch, IngestCalendarEvent, IngestMessage, MailSyncBatch, PimStore, StoreConfig,
};
use tempfile::tempdir;

fn make_store() -> (tempfile::TempDir, PimStore) {
    let dir = tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("pim.sqlite"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");
    (dir, store)
}

fn seed_account(store: &PimStore, email: &str) -> (AccountId, CollectionId, CollectionId) {
    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let archive_id = CollectionId::new_v7();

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

#[allow(clippy::too_many_arguments)]
fn make_msg(
    account_id: AccountId,
    thread_id: ThreadId,
    remote_id: &str,
    from: EmailAddress,
    to: Vec<EmailAddress>,
    subject: &str,
    body: &str,
    sent_ms: i64,
    is_unread: bool,
    is_starred: bool,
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
            from: vec![from],
            to,
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: subject.to_string(),
            novel_snippet: body.to_string(),
            plain_search_text: body.to_string(),
            sent_at: ts,
            received_at: ts,
            is_unread,
            is_starred,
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
fn all_six_active_done_inline_queries_hit_partial_indexes_without_temp_btree() {
    let (_dir, store) = make_store();
    let (acc1, inbox1, archive1) = seed_account(&store, "a1@example.com");
    let (acc2, inbox2, archive2) = seed_account(&store, "a2@example.com");

    let mut batch1 = Vec::new();
    let mut active_tids = Vec::new();
    for i in 0..5 {
        let tid = ThreadId::new_v7();
        active_tids.push(tid);
        batch1.push(make_msg(
            acc1,
            tid,
            &format!("a1-act-{i}"),
            EmailAddress::new(Some("Alice"), "alice@example.com"),
            vec![EmailAddress::new(None::<&str>, "a1@example.com")],
            &format!("Active {i}"),
            "Active body",
            1_700_000_000_000 + i * 1000,
            true,
            false,
            vec![inbox1],
        ));
    }
    let done_tid = ThreadId::new_v7();
    batch1.push(make_msg(
        acc1,
        done_tid,
        "a1-done-0",
        EmailAddress::new(Some("Alice"), "alice@example.com"),
        vec![EmailAddress::new(None::<&str>, "a1@example.com")],
        "Archived 0",
        "Done body",
        1_700_000_002_500,
        false,
        false,
        vec![archive1],
    ));
    store
        .apply_mail_sync_batch(
            acc1,
            MailSyncBatch {
                upserted_messages: batch1,
                ..Default::default()
            },
        )
        .expect("ingest acc1");

    let acc2_active = ThreadId::new_v7();
    let acc2_done = ThreadId::new_v7();
    store
        .apply_mail_sync_batch(
            acc2,
            MailSyncBatch {
                upserted_messages: vec![
                    make_msg(
                        acc2,
                        acc2_active,
                        "a2-act-0",
                        EmailAddress::new(Some("Bob"), "bob@example.com"),
                        vec![EmailAddress::new(None::<&str>, "a2@example.com")],
                        "Acc2 Active",
                        "Body",
                        1_700_000_009_000,
                        true,
                        false,
                        vec![inbox2],
                    ),
                    make_msg(
                        acc2,
                        acc2_done,
                        "a2-done-0",
                        EmailAddress::new(Some("Bob"), "bob@example.com"),
                        vec![EmailAddress::new(None::<&str>, "a2@example.com")],
                        "Acc2 Done",
                        "Body",
                        1_700_000_008_000,
                        false,
                        false,
                        vec![archive2],
                    ),
                ],
                ..Default::default()
            },
        )
        .expect("ingest acc2");

    // Pin the oldest acc1 active thread so it sorts first.
    store.pin_thread(acc1, active_tids[0], true).expect("pin");

    // Verify EXPLAIN QUERY PLAN for all 6 Unified + Per-Account modes (both initial & keyset cursor).
    let modes = [
        (
            None,
            InboxFilterMode::ActiveOnly,
            "idx_threads_active_inbox",
        ),
        (
            Some(acc1),
            InboxFilterMode::ActiveOnly,
            "idx_threads_account_active_inbox",
        ),
        (None, InboxFilterMode::DoneOnly, "idx_threads_done_archived"),
        (
            Some(acc1),
            InboxFilterMode::DoneOnly,
            "idx_threads_account_done_archived",
        ),
        (
            None,
            InboxFilterMode::ActiveAndDoneInline,
            "idx_threads_active_or_done_inline",
        ),
        (
            Some(acc1),
            InboxFilterMode::ActiveAndDoneInline,
            "idx_threads_account_active_or_done_inline",
        ),
    ];

    for (account_id, filter_mode, expected_idx) in modes {
        let query = ThreadListQuery {
            account_id,
            filter_mode,
            limit: 3,
            cursor: None,
        };
        let plan = store
            .read_pool()
            .with_conn(|c| explain_thread_list_plan(c, &query))
            .expect("explain");
        let joined = plan.join("\n");
        assert!(
            joined.contains(expected_idx),
            "expected {expected_idx} in plan:\n{joined}"
        );
        assert!(
            !joined.contains("TEMP B-TREE"),
            "unexpected TEMP B-TREE in plan:\n{joined}"
        );

        let page1 = store.list_threads(&query).expect("page 1");
        if let Some(next_cursor) = page1.next_cursor {
            let page2_query = ThreadListQuery {
                cursor: Some(next_cursor),
                ..query
            };
            let plan2 = store
                .read_pool()
                .with_conn(|c| explain_thread_list_plan(c, &page2_query))
                .expect("explain page2");
            let joined2 = plan2.join("\n");
            assert!(
                joined2.contains(expected_idx),
                "expected {expected_idx} in keyset page2 plan:\n{joined2}"
            );
            assert!(
                !joined2.contains("TEMP B-TREE"),
                "unexpected TEMP B-TREE in keyset page2 plan:\n{joined2}"
            );
        }
    }

    // Verify full keyset pagination returns every Unified Active thread in exact pinned/time order with zero duplicates.
    let mut collected = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .list_threads(&ThreadListQuery {
                account_id: None,
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 2,
                cursor,
            })
            .expect("paginate active");
        collected.extend(page.items.into_iter().map(|t| t.id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(collected.len(), 6);
    assert_eq!(collected[0], active_tids[0], "pinned thread must be first");
    assert_eq!(
        collected[1], acc2_active,
        "newest unpinned active thread second"
    );
}

#[test]
fn unread_count_covers_the_active_inbox_only() {
    let (_dir, store) = make_store();
    let (account_id, inbox, archive) = seed_account(&store, "min@example.com");
    let message = |remote_id: &str, is_unread: bool, collection: CollectionId| {
        make_msg(
            account_id,
            ThreadId::new_v7(),
            remote_id,
            EmailAddress::new(Some("Bob"), "bob@example.com"),
            vec![EmailAddress::new(None::<&str>, "min@example.com")],
            remote_id,
            "Body",
            1_700_000_000_000,
            is_unread,
            false,
            vec![collection],
        )
    };
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![
                    message("unread", true, inbox),
                    message("read", false, inbox),
                    message("archived-unread", true, archive),
                ],
                ..Default::default()
            },
        )
        .expect("ingest");
    assert_eq!(store.count_unread_inbox_threads().expect("count"), 1);
}

#[test]
fn structured_search_parser_and_fts5_executor_handle_chips_and_hangul() {
    let parsed = parse_search_query(
        r#"from:alice@example.com to:bob@example.com has:attachment has:invite is:unread is:done is:starred "분기 보고" budget!"#,
    );
    assert_eq!(parsed.from, vec!["alice@example.com"]);
    assert_eq!(parsed.to, vec!["bob@example.com"]);
    assert_eq!(parsed.has_attachment, Some(true));
    assert_eq!(parsed.has_invite, Some(true));
    assert_eq!(parsed.is_unread, Some(true));
    assert_eq!(parsed.is_done, Some(true));
    assert_eq!(parsed.is_starred, Some(true));
    assert_eq!(parsed.free_text_terms, vec!["분기 보고", "budget!"]);

    let (_dir, store) = make_store();
    let (acc, inbox, archive) = seed_account(&store, "me@example.com");

    let tid_match = ThreadId::new_v7();
    let mut m1 = make_msg(
        acc,
        tid_match,
        "srch-1",
        EmailAddress::new(Some("김민건"), "min@example.com"),
        vec![EmailAddress::new(Some("Me"), "me@example.com")],
        "분기 예산 검토",
        "예산안 초안을 첨부합니다. Quarterly budget approved.",
        1_700_000_100_000,
        true,
        true,
        vec![inbox],
    );
    m1.attachments.push(AttachmentMeta {
        id: AttachmentId::new_v7(),
        message_id: m1.message.id,
        thread_id: tid_match,
        remote_part_id: "1".to_string(),
        filename: "예산안.pdf".to_string(),
        mime_type: "application/pdf".to_string(),
        byte_size: 4096,
        content_id: None,
        is_inline: false,
        is_calendar_invite: false,
        sha256_hex: None,
        local_cache_relpath: None,
    });
    m1.invite_links.push(InviteLink {
        message_id: m1.message.id,
        thread_id: tid_match,
        account_id: acc,
        itip_method: ItipMethod::Request,
        ical_uid: "invite-1@example.com".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        snapshot_start: Utc.timestamp_millis_opt(1_700_005_000_000).unwrap(),
        snapshot_end: Utc.timestamp_millis_opt(1_700_008_600_000).unwrap(),
        snapshot_summary: "Budget Kickoff".to_string(),
        organizer_email: Some("min@example.com".to_string()),
        raw_invite_ics_relpath: "acc/ics/00/a.ics".to_string(),
    });

    let tid_other = ThreadId::new_v7();
    let m2 = make_msg(
        acc,
        tid_other,
        "srch-2",
        EmailAddress::new(Some("Other"), "other@example.com"),
        vec![EmailAddress::new(Some("Min"), "min@example.com")],
        "Unrelated Archived",
        "Nothing to see here",
        1_700_000_200_000,
        false,
        false,
        vec![archive],
    );

    store
        .apply_mail_sync_batch(
            acc,
            MailSyncBatch {
                upserted_messages: vec![m1, m2],
                ..Default::default()
            },
        )
        .expect("ingest");

    let hits = store
        .search_threads(
            &parse_search_query(
                "from:min@example.com has:attachment has:invite is:active is:starred 예산안",
            ),
            20,
        )
        .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, tid_match);

    let done_hits = store
        .search_threads(&parse_search_query("is:done"), 20)
        .expect("search done");
    assert_eq!(done_hits.len(), 1);
    assert_eq!(done_hits[0].id, tid_other);

    // Thread detail includes chronological messages, attachment strip, and invite links.
    let detail = store
        .get_thread_detail(tid_match)
        .expect("detail")
        .expect("exists");
    assert_eq!(detail.messages.len(), 1);
    assert_eq!(detail.attachments.len(), 1);
    assert_eq!(detail.attachments[0].filename, "예산안.pdf");
    assert_eq!(detail.invite_links.len(), 1);
    assert_eq!(detail.invite_links[0].ical_uid, "invite-1@example.com");
}

#[test]
fn sender_preferences_and_contacts_frecency_rank_accurately() {
    let (_dir, store) = make_store();
    let now = Utc.timestamp_millis_opt(1_700_000_500_000).unwrap();

    store
        .upsert_sender_preference(&SenderPreference {
            sender_email_or_domain: "newsletter.example.com".to_string(),
            prefer_original_html: true,
            allow_remote_images: true,
            updated_at: now,
        })
        .expect("upsert domain pref");
    store
        .upsert_sender_preference(&SenderPreference {
            sender_email_or_domain: "vip@newsletter.example.com".to_string(),
            prefer_original_html: false,
            allow_remote_images: true,
            updated_at: now,
        })
        .expect("upsert exact pref");

    let exact = store
        .resolve_sender_preference("VIP@newsletter.example.com")
        .expect("resolve exact")
        .expect("found");
    assert!(!exact.prefer_original_html);
    assert!(exact.allow_remote_images);

    let domain_fallback = store
        .resolve_sender_preference("weekly@newsletter.example.com")
        .expect("resolve domain")
        .expect("found");
    assert!(domain_fallback.prefer_original_html);

    store
        .record_contact_interaction("alice@example.com", "Alice Kim", true, now)
        .expect("alice 1");
    store
        .record_contact_interaction(
            "alice@example.com",
            "Alice Kim",
            true,
            now + Duration::seconds(10),
        )
        .expect("alice 2");
    store
        .record_contact_interaction(
            "alicia@example.com",
            "Alicia Park",
            true,
            now + Duration::seconds(20),
        )
        .expect("alicia 1");
    store
        .record_contact_interaction(
            "bob@example.com",
            "Bob Lee",
            false,
            now + Duration::seconds(30),
        )
        .expect("bob 1");

    let results = store
        .search_contacts_frecency("ali", 10)
        .expect("frecency search");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].email, "alice@example.com");
    assert_eq!(results[0].sent_count, 2);
    assert_eq!(results[1].email, "alicia@example.com");
}

#[test]
fn calendar_bounded_short_span_union_long_span_uses_indexes_and_finds_conflicts() {
    let (_dir, store) = make_store();
    let (acc, _inbox, _archive) = seed_account(&store, "cal@example.com");
    let cal_id = CalendarId::new_v7();
    let base = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();

    let cal = Calendar {
        id: cal_id,
        account_id: acc,
        remote_id_or_href: "primary".to_string(),
        display_name: "Primary".to_string(),
        color_hex: 0x0078D4,
        timezone_iana: "Asia/Seoul".to_string(),
        is_primary: true,
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: None,
    };

    // 1. A 5-day conference (long-span > 24h) starting 2 days before the query window.
    let long_ev_id = EventId::new_v7();
    let long_start = base + Duration::days(300);
    let long_end = long_start + Duration::days(5);

    // 2. A 1-hour meeting right inside the query window at day 302.
    let short_ev_id = EventId::new_v7();
    let short_start = base + Duration::days(302) + Duration::hours(10);
    let short_end = short_start + Duration::hours(1);

    // 3. A declined 1-hour meeting at the same time (excluded from conflicts when exclude_declined = true).
    let declined_ev_id = EventId::new_v7();

    let mk_ev =
        |id: EventId, uid: &str, summary: &str, s, e, rsvp: RsvpStatus| IngestCalendarEvent {
            event: CalendarEvent {
                id,
                calendar_id: cal_id,
                account_id: acc,
                remote_id_or_href: uid.to_string(),
                remote_etag: None,
                ical_uid: uid.to_string(),
                recurrence_id_utc: None,
                sequence: 0,
                summary: summary.to_string(),
                description: String::new(),
                location: None,
                conference_url: None,
                start_utc: s,
                end_utc: e,
                timezone_iana: "Asia/Seoul".to_string(),
                is_all_day: false,
                all_day_start_date: None,
                all_day_end_date: None,
                rrule: None,
                rdates_utc: Vec::new(),
                exdates_utc: Vec::new(),
                status: EventStatus::Confirmed,
                organizer: None,
                organizer_dtstamp_utc: None,
                self_rsvp: Some(rsvp),
                raw_ics_relpath: None,
            },
            attendees: vec![EventAttendee {
                event_id: id,
                email: "cal@example.com".to_string(),
                display_name: None,
                is_organizer: false,
                is_self: true,
                partstat: rsvp,
                rsvp_requested: false,
                attendee_dtstamp_utc: None,
                comment: None,
            }],
            occurrences: vec![CalendarOccurrence {
                event_id: id,
                calendar_id: cal_id,
                account_id: acc,
                ical_uid: uid.to_string(),
                occurrence_start: s,
                occurrence_end: e,
                is_all_day: false,
                self_rsvp_status: Some(rsvp),
            }],
        };

    store
        .apply_calendar_sync_batch(
            acc,
            CalendarSyncBatch {
                calendars: vec![cal],
                upserted_events: vec![
                    mk_ev(
                        long_ev_id,
                        "uid-long",
                        "5-Day Summit",
                        long_start,
                        long_end,
                        RsvpStatus::Accepted,
                    ),
                    mk_ev(
                        short_ev_id,
                        "uid-short",
                        "1:1 Sync",
                        short_start,
                        short_end,
                        RsvpStatus::Accepted,
                    ),
                    mk_ev(
                        declined_ev_id,
                        "uid-declined",
                        "Declined Call",
                        short_start,
                        short_end,
                        RsvpStatus::Declined,
                    ),
                ],
                ..Default::default()
            },
        )
        .expect("ingest calendar");

    let window_start = base + Duration::days(302) + Duration::hours(9);
    let window_end = base + Duration::days(302) + Duration::hours(12);

    let plan = store
        .read_pool()
        .with_conn(|c| explain_calendar_range_plan(c, window_start, window_end))
        .expect("explain cal range");
    let joined = plan.join("\n");
    assert!(
        joined.contains("idx_occurrences_time_window"),
        "expected idx_occurrences_time_window in plan:\n{joined}"
    );
    assert!(
        joined.contains("idx_occurrences_long_span"),
        "expected idx_occurrences_long_span in plan:\n{joined}"
    );
    assert!(
        !joined.contains("TEMP B-TREE"),
        "unexpected TEMP B-TREE in calendar range plan:\n{joined}"
    );

    let range = store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start,
            window_end,
            visible_only: true,
        })
        .expect("range query");
    assert_eq!(range.len(), 3);

    let conflicts = store
        .find_calendar_conflicts(&ConflictQuery {
            window_start: short_start,
            window_end: short_end,
            exclude_ical_uid: None,
            exclude_declined: true,
            visible_only: true,
        })
        .expect("conflict query");
    assert_eq!(conflicts.len(), 2);
    let uids: Vec<&str> = conflicts
        .iter()
        .map(|c| c.occurrence.ical_uid.as_str())
        .collect();
    assert!(uids.contains(&"uid-long"));
    assert!(uids.contains(&"uid-short"));
}

#[test]
fn inbox_filter_all_includes_non_trash_non_spam_non_draft_and_paginates() {
    let (_dir, store) = make_store();
    let (acc1, inbox1, archive1) = seed_account(&store, "me@acme.example");
    let (acc2, inbox2, _) = seed_account(&store, "other@acme.example");

    let mk_col = |remote: &str, name: &str, role: Option<SystemRole>| {
        let id = CollectionId::new_v7();
        store
            .upsert_collection(&Collection {
                id,
                account_id: acc1,
                remote_id: remote.to_string(),
                display_name: name.to_string(),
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
            .expect("upsert col");
        id
    };

    let sent1 = mk_col("Sent", "Sent", Some(SystemRole::Sent));
    let drafts1 = mk_col("Drafts", "Drafts", Some(SystemRole::Drafts));
    let spam1 = mk_col("Spam", "Spam", Some(SystemRole::Spam));
    let trash1 = mk_col("Trash", "Trash", Some(SystemRole::Trash));
    let custom1 = mk_col("Receipts", "Receipts", None);

    let sender = EmailAddress::new(Some("Alice"), "alice@acme.example");
    let me = vec![EmailAddress::new(Some("Me"), "me@acme.example")];

    let tid_active = ThreadId::new_v7();
    let tid_done = ThreadId::new_v7();
    let tid_snoozed = ThreadId::new_v7();
    let tid_sent = ThreadId::new_v7();
    let tid_custom = ThreadId::new_v7();
    let tid_pinned_custom = ThreadId::new_v7();
    let tid_trash = ThreadId::new_v7();
    let tid_spam = ThreadId::new_v7();
    let tid_draft = ThreadId::new_v7();
    let tid_acc2 = ThreadId::new_v7();

    let mut draft_msg = make_msg(
        acc1,
        tid_draft,
        "draft-1",
        sender.clone(),
        me.clone(),
        "Draft only",
        "draft body",
        1_700_000_009_000,
        false,
        false,
        vec![drafts1],
    );
    draft_msg.message.is_draft = true;

    store
        .apply_mail_sync_batch(
            acc1,
            MailSyncBatch {
                upserted_messages: vec![
                    make_msg(
                        acc1,
                        tid_active,
                        "active-1",
                        sender.clone(),
                        me.clone(),
                        "Active thread",
                        "body",
                        1_700_000_006_000,
                        true,
                        false,
                        vec![inbox1],
                    ),
                    make_msg(
                        acc1,
                        tid_done,
                        "done-1",
                        sender.clone(),
                        me.clone(),
                        "Done thread",
                        "body",
                        1_700_000_005_000,
                        false,
                        false,
                        vec![archive1],
                    ),
                    make_msg(
                        acc1,
                        tid_snoozed,
                        "snoozed-1",
                        sender.clone(),
                        me.clone(),
                        "Snoozed thread",
                        "body",
                        1_700_000_004_000,
                        false,
                        false,
                        vec![inbox1],
                    ),
                    make_msg(
                        acc1,
                        tid_sent,
                        "sent-1",
                        sender.clone(),
                        me.clone(),
                        "Sent thread",
                        "body",
                        1_700_000_003_000,
                        false,
                        false,
                        vec![sent1],
                    ),
                    make_msg(
                        acc1,
                        tid_custom,
                        "custom-1",
                        sender.clone(),
                        me.clone(),
                        "Custom folder thread",
                        "body",
                        1_700_000_002_000,
                        false,
                        false,
                        vec![custom1],
                    ),
                    make_msg(
                        acc1,
                        tid_pinned_custom,
                        "pinned-1",
                        sender.clone(),
                        me.clone(),
                        "Pinned custom thread",
                        "body",
                        1_700_000_001_000,
                        false,
                        false,
                        vec![custom1],
                    ),
                    make_msg(
                        acc1,
                        tid_trash,
                        "trash-1",
                        sender.clone(),
                        me.clone(),
                        "Trash only",
                        "body",
                        1_700_000_007_000,
                        false,
                        false,
                        vec![trash1],
                    ),
                    make_msg(
                        acc1,
                        tid_spam,
                        "spam-1",
                        sender.clone(),
                        me.clone(),
                        "Spam only",
                        "body",
                        1_700_000_008_000,
                        false,
                        false,
                        vec![spam1],
                    ),
                    draft_msg,
                ],
                ..Default::default()
            },
        )
        .expect("ingest acc1");

    store
        .apply_mail_sync_batch(
            acc2,
            MailSyncBatch {
                upserted_messages: vec![make_msg(
                    acc2,
                    tid_acc2,
                    "acc2-1",
                    sender,
                    me,
                    "Other account thread",
                    "body",
                    1_700_000_010_000,
                    false,
                    false,
                    vec![inbox2],
                )],
                ..Default::default()
            },
        )
        .expect("ingest acc2");

    store
        .pin_thread(acc1, tid_pinned_custom, true)
        .expect("pin thread");
    let now = Utc.timestamp_millis_opt(1_700_000_020_000).unwrap();
    let wake_at = Utc.timestamp_millis_opt(1_800_000_000_000).unwrap();
    store
        .snooze_thread(acc1, tid_snoozed, wake_at, vec![inbox1], now)
        .expect("snooze thread");

    let expected_order = vec![
        tid_pinned_custom,
        tid_active,
        tid_done,
        tid_snoozed,
        tid_sent,
        tid_custom,
    ];

    let full = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc1),
            filter_mode: InboxFilterMode::All,
            limit: 20,
            cursor: None,
        })
        .expect("list all");
    let actual_ids: Vec<ThreadId> = full.items.iter().map(|t| t.id).collect();
    assert_eq!(actual_ids, expected_order);
    assert!(full.next_cursor.is_none());

    // Paginate 2 at a time to verify cursor ordering.
    let mut paged_ids = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .list_threads(&ThreadListQuery {
                account_id: Some(acc1),
                filter_mode: InboxFilterMode::All,
                limit: 2,
                cursor,
            })
            .expect("list all page");
        paged_ids.extend(page.items.iter().map(|t| t.id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(paged_ids, expected_order);

    // Unified All includes acc2 as well.
    let unified = store
        .list_threads(&ThreadListQuery {
            account_id: None,
            filter_mode: InboxFilterMode::All,
            limit: 20,
            cursor: None,
        })
        .expect("list unified all");
    assert_eq!(unified.items.len(), 7);
    assert!(unified.items.iter().any(|t| t.id == tid_acc2));
}

#[test]
fn mail_disabled_account_is_excluded_from_counts_lists_and_search() {
    use pigeon_core::model::{AccountSettings, Calendar, CalendarId, ImapFolderCursor, SyncCursor};
    use pigeon_store::mail_queries::{FolderScope, MailboxFolderCounts};
    use std::collections::BTreeMap;

    let (_dir, store) = make_store();
    let (acc1, inbox1, archive1) = seed_account(&store, "disabled-mail@gmail.com");
    let (acc2, inbox2, _archive2) = seed_account(&store, "active-mail@gmail.com");

    let mk_col = |account_id: AccountId, remote: &str, role: SystemRole| {
        let col = Collection {
            id: CollectionId::new_v7(),
            account_id,
            remote_id: remote.to_string(),
            display_name: remote.to_string(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(role),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: Some(1),
            imap_uid_next: Some(10),
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        };
        store.upsert_collection(&col).expect("collection");
        col.id
    };
    let sent1 = mk_col(acc1, "Sent", SystemRole::Sent);
    let drafts1 = mk_col(acc1, "Drafts", SystemRole::Drafts);
    let spam1 = mk_col(acc1, "Spam", SystemRole::Spam);
    let trash1 = mk_col(acc1, "Trash", SystemRole::Trash);

    let msg = |account_id, remote_id: &str, subject: &str, unread: bool, col: CollectionId| {
        make_msg(
            account_id,
            ThreadId::new_v7(),
            remote_id,
            EmailAddress::new(Some("Sender"), "sender@example.com"),
            vec![EmailAddress::new(None::<&str>, "me@example.com")],
            subject,
            "unique-disconnect-needle",
            1_700_000_010_000,
            unread,
            false,
            vec![col],
        )
    };
    let mut folders = BTreeMap::new();
    folders.insert(
        "INBOX".to_string(),
        ImapFolderCursor {
            uid_validity: 7,
            uid_next: 42,
            highest_modseq: Some(9),
            min_synced_uid: Some(1),
        },
    );
    store
        .apply_mail_sync_batch(
            acc1,
            MailSyncBatch {
                upserted_messages: vec![
                    msg(acc1, "a1-inbox", "Acc1 Unread", true, inbox1),
                    msg(acc1, "a1-done", "Acc1 Done", false, archive1),
                    msg(acc1, "a1-sent", "Acc1 Sent", false, sent1),
                    msg(acc1, "a1-draft", "Acc1 Draft", false, drafts1),
                    msg(acc1, "a1-spam", "Acc1 Spam", false, spam1),
                    msg(acc1, "a1-trash", "Acc1 Trash", false, trash1),
                ],
                updated_cursor: Some(SyncCursor::Imap { folders }),
                ..Default::default()
            },
        )
        .expect("seed acc1 mail");
    store
        .apply_mail_sync_batch(
            acc2,
            MailSyncBatch {
                upserted_messages: vec![msg(acc2, "a2-inbox", "Acc2 Unread", true, inbox2)],
                ..Default::default()
            },
        )
        .expect("seed acc2 mail");

    let cal = Calendar {
        id: CalendarId::new_v7(),
        account_id: acc1,
        remote_id_or_href:
            "https://apidata.googleusercontent.com/caldav/v2/disabled-mail@gmail.com/events/"
                .to_string(),
        display_name: "Primary".to_string(),
        color_hex: 0x0A84FF,
        timezone_iana: "UTC".to_string(),
        is_primary: true,
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: Some("ctag-1".to_string()),
    };
    store
        .apply_calendar_sync_batch(
            acc1,
            CalendarSyncBatch {
                calendars: vec![cal],
                ..Default::default()
            },
        )
        .expect("upsert calendar");

    assert_eq!(store.count_unread_inbox_threads().expect("unread"), 2);
    assert_eq!(
        store.count_mailbox_folders().expect("counts"),
        MailboxFolderCounts {
            active_inbox: 2,
            done_archived: 1,
            snoozed: 0,
            sent: 1,
            drafts: 1,
            spam: 1,
            trash: 1,
        }
    );

    store
        .set_account_settings(
            acc1,
            &AccountSettings {
                mail_enabled: false,
                ..AccountSettings::default()
            },
        )
        .expect("disable mail on acc1");

    assert_eq!(store.count_unread_inbox_threads().expect("unread"), 1);
    assert_eq!(
        store.count_mailbox_folders().expect("counts"),
        MailboxFolderCounts {
            active_inbox: 1,
            done_archived: 0,
            snoozed: 0,
            sent: 0,
            drafts: 0,
            spam: 0,
            trash: 0,
        }
    );
    for mode in [
        InboxFilterMode::ActiveOnly,
        InboxFilterMode::DoneOnly,
        InboxFilterMode::ActiveAndDoneInline,
        InboxFilterMode::All,
    ] {
        let listed = store
            .list_threads(&ThreadListQuery {
                account_id: None,
                filter_mode: mode,
                limit: 20,
                cursor: None,
            })
            .expect("list threads");
        assert!(listed.items.iter().all(|t| t.account_id == acc2));
    }
    assert!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Sent), None, 20, None)
            .expect("sent")
            .items
            .is_empty()
    );
    let hits = store
        .search_threads(&parse_search_query("unique-disconnect-needle"), 20)
        .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].account_id, acc2);

    store.delete_account_mail(acc1).expect("purge acc1 mail");
    assert!(
        store
            .list_collections(acc1)
            .expect("collections")
            .is_empty()
    );
    let acc1_row = store.get_account(acc1).expect("get").expect("exists");
    assert_eq!(acc1_row.mail_sync_cursor, SyncCursor::None);
    assert_eq!(store.list_calendars(Some(acc1)).expect("cals").len(), 1);
}

#[test]
fn delete_account_and_delete_account_mail_remove_account_blobs_on_disk() {
    let (_dir, store) = make_store();
    let (acc_mixed, _, _) = seed_account(&store, "mixed@example.com");
    let (acc_mail_only, _, _) = seed_account(&store, "mailonly@example.com");

    store
        .blobs()
        .write_raw_eml(acc_mixed, b"From: a@example.com\r\n\r\nhi")
        .expect("write mixed eml");
    store
        .blobs()
        .write_attachment(acc_mixed, "file.txt", b"data")
        .expect("write mixed attachment");
    let ics = store
        .blobs()
        .write_ics(acc_mixed, "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n")
        .expect("write mixed ics");
    store
        .blobs()
        .write_raw_eml(acc_mail_only, b"From: b@example.com\r\n\r\nhi")
        .expect("write mail-only eml");

    let mixed_dir = store.blobs().root().join(acc_mixed.to_string());
    let mail_only_dir = store.blobs().root().join(acc_mail_only.to_string());
    assert!(mixed_dir.join("eml").exists());
    assert!(mixed_dir.join("ics").exists());
    assert!(mail_only_dir.exists());

    store
        .delete_account_mail(acc_mail_only)
        .expect("delete mail-only blobs");
    assert!(
        !mail_only_dir.exists(),
        "blobs/<account_id> removed when account has no calendar ics blobs"
    );

    store
        .delete_account_mail(acc_mixed)
        .expect("delete mixed mail blobs");
    assert!(!mixed_dir.join("eml").exists());
    assert!(!mixed_dir.join("attachments").exists());
    assert!(
        store.blobs().read_ics(&ics.relpath, None).is_ok(),
        "calendar ics blobs survive mail-only disconnect"
    );

    store
        .delete_account(acc_mixed)
        .expect("delete entire account");
    assert!(
        !mixed_dir.exists(),
        "delete_account removes entire blobs/<account_id> directory"
    );
}

#[test]
fn google_api_migration_reconciles_imap_messages_without_unique_id_collision() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, archive_id) = seed_account(&store, "migrated@example.com");

    let imap_header_only_id = MessageId::new_v7();
    let imap_thread_a = ThreadId::new_v7();
    let mut imap_msg_a = make_msg(
        account_id,
        imap_thread_a,
        "unused-initial",
        EmailAddress::new(Some("Sender".to_string()), "sender@example.com"),
        vec![EmailAddress::new(None::<String>, "migrated@example.com")],
        "Migrated Header Only",
        "",
        1_700_000_001_000,
        true,
        false,
        vec![inbox_id],
    );
    imap_msg_a.message.id = imap_header_only_id;
    imap_msg_a.message.rfc_message_id = Some("<mig-a@example.com>".to_string());
    imap_msg_a.message.header_fingerprint = "fp-mig-a".to_string();
    imap_msg_a.message.body_cache_state = BodyCacheState::HeadersOnly;
    imap_msg_a.message.plain_search_text.clear();
    imap_msg_a.collection_ids = vec![(inbox_id, Some(101))];

    let imap_cached_id = MessageId::new_v7();
    let imap_thread_b = ThreadId::new_v7();
    let mut imap_msg_b = make_msg(
        account_id,
        imap_thread_b,
        "unused-initial-b",
        EmailAddress::new(Some("Sender".to_string()), "sender@example.com"),
        vec![EmailAddress::new(None::<String>, "migrated@example.com")],
        "Migrated Header Only",
        "already cached body",
        1_700_000_002_000,
        false,
        true,
        vec![archive_id],
    );
    imap_msg_b.message.id = imap_cached_id;
    imap_msg_b.message.rfc_message_id = Some("<mig-b@example.com>".to_string());
    imap_msg_b.message.header_fingerprint = "fp-mig-b".to_string();
    imap_msg_b.message.body_cache_state = BodyCacheState::BodyCached;
    imap_msg_b.collection_ids = vec![(archive_id, Some(102))];

    let imap_draft_id = MessageId::new_v7();
    let imap_draft_thread = ThreadId::new_v7();
    let mut imap_draft = make_msg(
        account_id,
        imap_draft_thread,
        "unused-draft",
        EmailAddress::new(None::<String>, "migrated@example.com"),
        vec![EmailAddress::new(None::<String>, "recipient@example.com")],
        "Draft Before Migration",
        "old draft text",
        1_700_000_003_000,
        false,
        false,
        vec![inbox_id],
    );
    imap_draft.message.id = imap_draft_id;
    imap_draft.message.rfc_message_id = Some("<mig-draft@example.com>".to_string());
    imap_draft.message.header_fingerprint = "fp-mig-draft".to_string();
    imap_draft.message.is_draft = true;
    imap_draft.message.body_cache_state = BodyCacheState::BodyCached;
    imap_draft.collection_ids = vec![(inbox_id, Some(103))];

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![imap_msg_a, imap_msg_b, imap_draft],
                ..Default::default()
            },
        )
        .expect("seed imap messages");

    store
        .migrate_account_to_google_api(account_id)
        .expect("migrate account to google_api");

    let mut gmail_msg_a = make_msg(
        account_id,
        ThreadId::new_v7(),
        "19b36e0458abcdef",
        EmailAddress::new(Some("Sender".to_string()), "sender@example.com"),
        vec![EmailAddress::new(None::<String>, "migrated@example.com")],
        "Migrated Header Only",
        "hydrated gmail body text",
        1_700_000_001_000,
        false,
        true,
        vec![inbox_id],
    );
    gmail_msg_a.remote_thread_id = Some("19b36e0458thread".to_string());
    gmail_msg_a.message.rfc_message_id = Some("<mig-a@example.com>".to_string());
    gmail_msg_a.message.header_fingerprint = "fp-mig-a".to_string();
    gmail_msg_a.message.body_cache_state = BodyCacheState::BodyCached;
    gmail_msg_a.attachments = vec![AttachmentMeta {
        id: AttachmentId::new_v7(),
        message_id: gmail_msg_a.message.id,
        thread_id: gmail_msg_a.message.thread_id,
        remote_part_id: "att-1".to_string(),
        filename: "report.pdf".to_string(),
        mime_type: "application/pdf".to_string(),
        byte_size: 2048,
        content_id: None,
        is_inline: false,
        is_calendar_invite: false,
        sha256_hex: None,
        local_cache_relpath: None,
    }];

    let mut gmail_msg_b = make_msg(
        account_id,
        ThreadId::new_v7(),
        "19b36e0458abcdf0",
        EmailAddress::new(Some("Sender".to_string()), "sender@example.com"),
        vec![EmailAddress::new(None::<String>, "migrated@example.com")],
        "Migrated Header Only",
        "",
        1_700_000_002_000,
        true,
        false,
        vec![inbox_id],
    );
    gmail_msg_b.remote_thread_id = Some("19b36e0458thread".to_string());
    gmail_msg_b.message.rfc_message_id = Some("<mig-b@example.com>".to_string());
    gmail_msg_b.message.header_fingerprint = "fp-mig-b".to_string();
    gmail_msg_b.message.body_cache_state = BodyCacheState::HeadersOnly;
    gmail_msg_b.message.plain_search_text.clear();

    let mut gmail_draft = make_msg(
        account_id,
        ThreadId::new_v7(),
        "19b36e0458draft1",
        EmailAddress::new(None::<String>, "migrated@example.com"),
        vec![EmailAddress::new(None::<String>, "recipient@example.com")],
        "Draft After Migration",
        "updated draft body",
        1_700_000_004_000,
        false,
        false,
        vec![inbox_id],
    );
    gmail_draft.remote_thread_id = Some("19b36e0458dthread".to_string());
    gmail_draft.message.rfc_message_id = Some("<mig-draft@example.com>".to_string());
    gmail_draft.message.header_fingerprint = "fp-mig-draft".to_string();
    gmail_draft.message.is_draft = true;
    gmail_draft.message.body_cache_state = BodyCacheState::BodyCached;

    let touched = store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![
                    gmail_msg_a.clone(),
                    gmail_msg_b.clone(),
                    gmail_draft.clone(),
                ],
                ..Default::default()
            },
        )
        .expect("gmail sync batch reconciles migrated imap rows without unique id error");
    assert_eq!(touched.len(), 2);

    let canonical_thread_id = store
        .get_message_thread_id(imap_header_only_id)
        .expect("get msg a thread")
        .expect("msg a keeps id");
    let detail = store
        .get_thread_detail(canonical_thread_id)
        .expect("thread detail")
        .expect("canonical thread exists");
    assert_eq!(detail.messages.len(), 2);
    let persisted_a = detail
        .messages
        .iter()
        .find(|m| m.id == imap_header_only_id)
        .expect("msg a preserved");
    assert_eq!(persisted_a.remote_id, "19b36e0458abcdef");
    assert_eq!(persisted_a.body_cache_state, BodyCacheState::BodyCached);
    assert_eq!(persisted_a.plain_search_text, "hydrated gmail body text");
    assert!(!persisted_a.is_unread);
    assert!(persisted_a.is_starred);
    assert_eq!(detail.attachments.len(), 1);
    assert_eq!(detail.attachments[0].filename, "report.pdf");
    assert_eq!(detail.attachments[0].message_id, imap_header_only_id);

    let persisted_b = detail
        .messages
        .iter()
        .find(|m| m.id == imap_cached_id)
        .expect("msg b merged into canonical thread");
    assert_eq!(persisted_b.remote_id, "19b36e0458abcdf0");
    assert_eq!(persisted_b.body_cache_state, BodyCacheState::BodyCached);
    assert_eq!(persisted_b.plain_search_text, "already cached body");

    let draft_thread_id = store
        .get_message_thread_id(imap_draft_id)
        .expect("get draft thread")
        .expect("draft preserved");
    let draft_detail = store
        .get_thread_detail(draft_thread_id)
        .expect("draft detail")
        .expect("draft thread exists");
    let persisted_draft = draft_detail
        .messages
        .iter()
        .find(|m| m.id == imap_draft_id)
        .expect("draft message preserved");
    assert_eq!(persisted_draft.remote_id, "19b36e0458draft1");
    assert_eq!(persisted_draft.subject, "Draft After Migration");
    assert_eq!(persisted_draft.plain_search_text, "updated draft body");

    let hits = store
        .search_threads(&parse_search_query("hydrated gmail body"), 10)
        .expect("search hydrated body");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, canonical_thread_id);

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![gmail_msg_a, gmail_msg_b, gmail_draft],
                ..Default::default()
            },
        )
        .expect("re-applying the same gmail batch is idempotent");
    let detail_after = store
        .get_thread_detail(canonical_thread_id)
        .expect("detail after")
        .expect("thread still exists");
    assert_eq!(detail_after.messages.len(), 2);
}

#[test]
fn migrated_imap_row_with_reused_message_id_and_same_subject_requires_sent_date_proximity() {
    let (_dir, store) = make_store();
    let (account_id, inbox_id, _archive_id) = seed_account(&store, "migrated@example.com");

    let build = |remote: &str, fp: &str, body: &str, at: i64| {
        let mut m = make_msg(
            account_id,
            ThreadId::new_v7(),
            remote,
            EmailAddress::new(None::<String>, "billing@crosscert.example"),
            vec![EmailAddress::new(None::<String>, "migrated@example.com")],
            "Tax invoice",
            body,
            at,
            false,
            false,
            vec![inbox_id],
        );
        m.message.rfc_message_id = Some("<static@crosscert.example>".to_string());
        m.message.header_fingerprint = fp.to_string();
        m.message.body_cache_state = BodyCacheState::BodyCached;
        m
    };

    let mut old_nov = build(
        "unused",
        "fp-imap-nov",
        "November invoice",
        1_700_000_000_000,
    );
    let old_nov_id = old_nov.message.id;
    old_nov.collection_ids = vec![(inbox_id, Some(7))];
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![old_nov],
                ..Default::default()
            },
        )
        .expect("seed imap november invoice");
    store
        .migrate_account_to_google_api(account_id)
        .expect("migrate account");

    let mut dec = build(
        "gm-dec",
        "fp-gmail-dec",
        "December invoice",
        1_702_600_000_000,
    );
    dec.remote_thread_id = Some("gt-dec".to_string());
    let mut nov = build(
        "gm-nov",
        "fp-gmail-nov",
        "November invoice",
        1_700_000_002_000,
    );
    nov.remote_thread_id = Some("gt-nov".to_string());

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![dec],
                ..Default::default()
            },
        )
        .expect("sync december invoice first");
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![nov],
                ..Default::default()
            },
        )
        .expect("sync november invoice second");

    let rows: Vec<(String, String, String)> = store
        .read_pool()
        .with_conn(|c| {
            Ok(c.prepare(
                "SELECT id, remote_id, plain_search_text
                 FROM messages
                 WHERE orphaned_at_ms IS NULL
                 ORDER BY remote_id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?)
        })
        .expect("read synced rows");

    assert_eq!(rows.len(), 2, "must keep both monthly invoices: {rows:?}");
    assert_eq!(rows[0].1, "gm-dec");
    assert_eq!(rows[0].2, "December invoice");
    assert_ne!(rows[0].0, old_nov_id.to_string());
    assert_eq!(rows[1].1, "gm-nov");
    assert_eq!(rows[1].2, "November invoice");
    assert_eq!(rows[1].0, old_nov_id.to_string());
}

#[test]
fn stored_extreme_calendar_timestamps_are_clamped_safely_for_all_timezones() {
    let (_dir, store) = make_store();
    let (account_id, _, _) = seed_account(&store, "cal-bounds@example.com");
    let calendar_id = CalendarId::new_v7();
    let event_id = EventId::new_v7();

    store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: vec![Calendar {
                    id: calendar_id,
                    account_id,
                    remote_id_or_href: "/cal/primary/".to_string(),
                    display_name: "Primary".to_string(),
                    color_hex: 0x3b82f6,
                    timezone_iana: "Asia/Seoul".to_string(),
                    is_primary: true,
                    is_writable: true,
                    is_visible: true,
                    sync_token_or_ctag: None,
                }],
                ..Default::default()
            },
        )
        .expect("seed calendar");

    let extreme_end_ms: i64 = chrono::DateTime::<Utc>::MAX_UTC.timestamp_millis() - 1_000;
    let start_ms: i64 = Utc
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .unwrap()
        .timestamp_millis();
    let event_id_2 = EventId::new_v7();

    store
        .writer()
        .transact(move |tx| {
            tx.execute(
                "INSERT INTO calendar_events (
                    id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
                    recurrence_id_ms, sequence, summary, description, location, conference_url,
                    start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
                    all_day_end_date, rrule_text, rdates_json, exdates_json, status,
                    organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
                    raw_ics_relpath
                ) VALUES (
                    ?1, ?2, ?3, '', NULL, 'extreme-stored@evil.test',
                    NULL, 0, 'Poisoned', '', NULL, NULL,
                    ?4, ?5, 'UTC', 0, NULL, NULL, NULL, '[]', '[]', 'confirmed',
                    NULL, NULL, NULL, NULL, NULL
                )",
                rusqlite::params![
                    event_id.to_string(),
                    calendar_id.to_string(),
                    account_id.to_string(),
                    start_ms,
                    extreme_end_ms,
                ],
            )?;
            tx.execute(
                "INSERT INTO calendar_events (
                    id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
                    recurrence_id_ms, sequence, summary, description, location, conference_url,
                    start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
                    all_day_end_date, rrule_text, rdates_json, exdates_json, status,
                    organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
                    raw_ics_relpath
                ) VALUES (
                    ?1, ?2, ?3, '', NULL, 'underflow-stored@evil.test',
                    NULL, 0, 'Underflow', '', NULL, NULL,
                    ?4, ?5, 'UTC', 0, NULL, NULL, NULL, '[]', '[]', 'confirmed',
                    NULL, NULL, NULL, NULL, NULL
                )",
                rusqlite::params![
                    event_id_2.to_string(),
                    calendar_id.to_string(),
                    account_id.to_string(),
                    i64::MIN,
                    i64::MIN,
                ],
            )?;
            tx.execute(
                "INSERT INTO calendar_occurrences (
                    event_id, calendar_id, account_id, ical_uid,
                    occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
                ) VALUES (?1, ?2, ?3, 'extreme-stored@evil.test', ?4, ?5, 0, NULL)",
                rusqlite::params![
                    event_id.to_string(),
                    calendar_id.to_string(),
                    account_id.to_string(),
                    start_ms,
                    extreme_end_ms,
                ],
            )?;
            Ok(((), Vec::new()))
        })
        .expect("insert poisoned rows");

    let events = store
        .list_calendar_events(calendar_id)
        .expect("load events without error");
    assert_eq!(events.len(), 2);
    let seoul = pigeon_core::ical::Tz::Asia__Seoul;
    let kiritimati = pigeon_core::ical::Tz::Pacific__Kiritimati;
    let baker = pigeon_core::ical::Tz::Etc__GMTPlus12;
    for ev in &events {
        assert!(ev.end_utc >= ev.start_utc);
        assert!(pigeon_core::ical::is_safe_calendar_timestamp(ev.start_utc));
        assert!(pigeon_core::ical::is_safe_calendar_timestamp(ev.end_utc));
        let _ = ev.start_utc.with_timezone(&seoul);
        let _ = ev.end_utc.with_timezone(&seoul);
        let _ = ev.end_utc.with_timezone(&kiritimati);
        let _ = ev.start_utc.with_timezone(&baker);
    }

    let occurrences = store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start: Utc.with_ymd_and_hms(2025, 12, 31, 0, 0, 0).unwrap(),
            window_end: Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap(),
            visible_only: true,
        })
        .expect("load occurrences without error");
    assert_eq!(occurrences.len(), 1);
    assert!(occurrences[0].occurrence_end >= occurrences[0].occurrence_start);
    let _ = occurrences[0].occurrence_end.with_timezone(&seoul);
    let _ = occurrences[0].occurrence_end.with_timezone(&kiritimati);
}

#[test]
fn writer_thread_recovers_from_panicking_transaction_and_rolls_back() {
    let (_dir, store) = make_store();
    store.set_meta("before_panic", "ok").expect("seed meta");

    let err = store
        .writer()
        .transact::<(), _>(|tx| {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('should_rollback', 'dirty')",
                [],
            )?;
            panic!("simulated writer task panic");
        })
        .expect_err("panicking writer task must return an error");

    assert!(
        matches!(err, pigeon_store::StoreError::InvalidState(_)),
        "expected InvalidState error from caught panic, got {err:?}"
    );
    assert_eq!(
        store.get_meta("should_rollback").expect("read meta"),
        None,
        "uncommitted write before panic must be rolled back"
    );

    store
        .set_meta("after_panic", "alive")
        .expect("writer thread must remain alive after panic");
    assert_eq!(
        store.get_meta("after_panic").expect("read after_panic"),
        Some("alive".to_string())
    );
}

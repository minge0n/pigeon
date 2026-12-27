use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{TimeZone, Utc};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, CalendarCapabilities, Collection,
    CollectionId, CollectionKind, DirtyEvent, EmailAddress, InboxFilterMode, Message, MessageId,
    ProviderCapabilities, ProviderKind, SystemRole, ThreadId,
};
use pigeon_store::cal_queries::{CalendarRangeQuery, explain_calendar_range_plan};
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::mail_queries::{ThreadListQuery, explain_thread_list_plan};
use pigeon_store::search::{SearchOrder, parse_search_query};
use pigeon_store::writer::{IngestMessage, MailSyncBatch, PimStore, StoreConfig};
use rusqlite::params;
use tempfile::tempdir;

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

#[test]
fn multithreaded_wal_concurrency_stress_has_zero_sqlite_busy_errors() {
    let dir = tempdir().expect("tempdir");
    let mut config = StoreConfig::new(dir.path().join("stress.sqlite"), dir.path().join("blobs"));
    config.read_pool_size = 4;
    config.idle_checkpoint_interval = Duration::from_millis(50);

    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open");
    let (acc, inbox, _archive) = seed_account(&store, "stress@example.com");

    // Seed initial threads to toggle concurrently.
    let mut initial_threads = Vec::new();
    let mut init_batch = Vec::new();
    for i in 0..20 {
        let tid = ThreadId::new_v7();
        initial_threads.push(tid);
        let ts = Utc
            .timestamp_millis_opt(1_700_000_000_000 + i * 1000)
            .unwrap();
        init_batch.push(IngestMessage {
            message: Message {
                id: MessageId::new_v7(),
                thread_id: tid,
                account_id: acc,
                remote_id: format!("init-{i}"),
                rfc_message_id: Some(format!("<init-{i}@example.com>")),
                header_fingerprint: format!("fp-init-{i}"),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: vec![EmailAddress::new(Some("Sender"), "sender@example.com")],
                to: vec![EmailAddress::new(None::<&str>, "stress@example.com")],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: format!("Stress Thread {i}"),
                novel_snippet: format!("Concurrent WAL test snippet {i}"),
                plain_search_text: format!("Concurrent WAL test body {i}"),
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
            remote_thread_id: Some(format!("rt-init-{i}")),
            collection_ids: vec![(inbox, None)],
            attachments: Vec::new(),
            invite_links: Vec::new(),
        });
    }
    store
        .apply_mail_sync_batch(
            acc,
            MailSyncBatch {
                upserted_messages: init_batch,
                ..Default::default()
            },
        )
        .expect("initial batch");

    let stop = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicUsize::new(0));
    let mut reader_handles = Vec::new();

    for worker in 0..6 {
        let store_clone = store.clone();
        let stop_clone = Arc::clone(&stop);
        let reads_clone = Arc::clone(&total_reads);
        reader_handles.push(thread::spawn(move || {
            let modes = [
                InboxFilterMode::ActiveOnly,
                InboxFilterMode::DoneOnly,
                InboxFilterMode::ActiveAndDoneInline,
            ];
            let mut iter = 0usize;
            while !stop_clone.load(Ordering::Relaxed) || iter < 40 {
                let mode = modes[(worker + iter) % modes.len()];
                let page = store_clone
                    .list_threads(&ThreadListQuery {
                        account_id: if iter.is_multiple_of(2) {
                            None
                        } else {
                            Some(acc)
                        },
                        filter_mode: mode,
                        limit: 25,
                        cursor: None,
                    })
                    .expect("concurrent reader must never hit SQLITE_BUSY");
                assert!(page.items.len() <= 25);

                if iter.is_multiple_of(10) {
                    let _ = store_clone
                        .search_threads(&parse_search_query("Concurrent"), 10)
                        .expect("concurrent FTS5 read must never hit SQLITE_BUSY");
                }
                reads_clone.fetch_add(1, Ordering::Relaxed);
                iter += 1;
            }
        }));
    }

    // Concurrent writer workload: ingest batches + rapid Active <-> Done toggles + PASSIVE checkpoint.
    for batch_idx in 0..15 {
        let mut msgs = Vec::new();
        for j in 0..4 {
            let tid = ThreadId::new_v7();
            let seq = (batch_idx * 4 + j) as i64;
            let ts = Utc
                .timestamp_millis_opt(1_700_010_000_000 + seq * 1000)
                .unwrap();
            msgs.push(IngestMessage {
                message: Message {
                    id: MessageId::new_v7(),
                    thread_id: tid,
                    account_id: acc,
                    remote_id: format!("batch-{batch_idx}-{j}"),
                    rfc_message_id: Some(format!("<batch-{batch_idx}-{j}@example.com>")),
                    header_fingerprint: format!("fp-b-{batch_idx}-{j}"),
                    orphaned_at: None,
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![EmailAddress::new(Some("Sync"), "sync@example.com")],
                    to: vec![EmailAddress::new(None::<&str>, "stress@example.com")],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: format!("Batch {batch_idx} Msg {j}"),
                    novel_snippet: "Concurrent batch body".to_string(),
                    plain_search_text: "Concurrent batch body".to_string(),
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
                remote_thread_id: Some(format!("rt-b-{batch_idx}-{j}")),
                collection_ids: vec![(inbox, None)],
                attachments: Vec::new(),
                invite_links: Vec::new(),
            });
        }
        store
            .apply_mail_sync_batch(
                acc,
                MailSyncBatch {
                    upserted_messages: msgs,
                    ..Default::default()
                },
            )
            .expect("concurrent batch ingest");

        let target = initial_threads[batch_idx % initial_threads.len()];
        store
            .mark_done_archive(acc, target)
            .expect("concurrent mark done");
        store
            .reopen_to_inbox(acc, target)
            .expect("concurrent reopen");

        if batch_idx.is_multiple_of(5) {
            let _ = store.checkpoint_passive().expect("passive checkpoint");
        }
    }

    stop.store(true, Ordering::Relaxed);
    for handle in reader_handles {
        handle.join().expect("reader thread panicked");
    }

    assert!(
        total_reads.load(Ordering::Relaxed) >= 240,
        "expected substantial concurrent reads"
    );

    // Wait briefly so idle PASSIVE checkpoint path is also exercised, then shut down cleanly with TRUNCATE.
    thread::sleep(Duration::from_millis(70));
    let stats = store.shutdown().expect("shutdown truncate checkpoint");
    assert_eq!(stats.busy, 0);
}

#[test]
fn fifty_thousand_threads_and_thirty_thousand_occurrences_stay_sub_millisecond_indexed() {
    let dir = tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("bench.sqlite"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open");
    let (acc1, _, _) = seed_account(&store, "b1@example.com");
    let (acc2, _, _) = seed_account(&store, "b2@example.com");
    let cal_id = pigeon_core::model::CalendarId::new_v7();

    // Seed 50,000 synthetic threads + 30,000 calendar occurrences inside a single writer transaction.
    let base_ms: i64 = 1_700_000_000_000;
    store
        .writer()
        .transact(move |tx| {
            let acc1_s = acc1.to_string();
            let acc2_s = acc2.to_string();
            let cal_s = cal_id.to_string();

            {
                let mut stmt = tx.prepare(
                    "INSERT INTO threads (
                        id, account_id, remote_thread_id, subject, normalized_subject, snippet,
                        participants_json, message_count, unread_count, in_inbox, is_done_archived,
                        in_trash_only, is_pinned, is_starred, is_muted, has_attachments,
                        has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms
                     ) VALUES (
                        ?1, ?2, NULL, 'Synthetic Thread', 'synthetic thread', 'Short snippet',
                        '[]', 1, 0, ?3, ?4,
                        0, ?5, 0, 0, 0,
                        0, NULL, ?6, ?7
                     )",
                )?;

                for i in 0..50_000i64 {
                    let id = ThreadId::new_v7().to_string();
                    let acc_ref = if i % 2 == 0 { &acc1_s } else { &acc2_s };
                    let (in_inbox, is_done, is_pinned, snoozed): (i64, i64, i64, Option<i64>) =
                        match i % 10 {
                            0..=3 => (1, 0, i64::from(i < 50), None),
                            4..=8 => (0, 1, 0, None),
                            _ => (0, 0, 0, Some(base_ms + 86_400_000)),
                        };
                    stmt.execute(params![
                        id,
                        acc_ref,
                        in_inbox,
                        is_done,
                        is_pinned,
                        snoozed,
                        base_ms + i * 1000,
                    ])?;
                }
            }

            tx.execute(
                "INSERT INTO calendars (id, account_id, remote_id_or_href, display_name, color_hex, timezone_iana, is_primary, is_writable, is_visible)
                 VALUES (?1, ?2, 'primary', 'Primary', 1, 'Asia/Seoul', 1, 1, 1)",
                params![cal_s, acc1_s],
            )?;

            let ev_short = pigeon_core::model::EventId::new_v7().to_string();
            let ev_long = pigeon_core::model::EventId::new_v7().to_string();
            tx.execute(
                "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, summary, start_ms, end_ms, timezone_iana)
                 VALUES (?1, ?2, ?3, 'r-short', 'uid-short-series', 'Recurring Sync', ?4, ?5, 'Asia/Seoul')",
                params![ev_short, cal_s, acc1_s, base_ms, base_ms + 3_600_000],
            )?;
            tx.execute(
                "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, summary, start_ms, end_ms, timezone_iana)
                 VALUES (?1, ?2, ?3, 'r-long', 'uid-long-series', 'Multi-Day Offsite', ?4, ?5, 'Asia/Seoul')",
                params![ev_long, cal_s, acc1_s, base_ms, base_ms + 3 * 86_400_000],
            )?;

            {
                let mut stmt = tx.prepare(
                    "INSERT INTO calendar_occurrences (
                        event_id, calendar_id, account_id, ical_uid,
                        occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 'accepted')",
                )?;

                // 29,950 short-span occurrences spanning 455 days (15 min spacing).
                for i in 0..29_950i64 {
                    let s = base_ms + i * 1_300_000;
                    let e = s + 1_800_000;
                    stmt.execute(params![ev_short, cal_s, acc1_s, "uid-short-series", s, e])?;
                }
                // 50 long-span (>24h) occurrences scattered across the 455-day window.
                for i in 0..50i64 {
                    let s = base_ms + i * 9 * 86_400_000;
                    let e = s + 4 * 86_400_000;
                    stmt.execute(params![ev_long, cal_s, acc1_s, "uid-long-series", s, e])?;
                }
            }

            tx.execute_batch("ANALYZE;")?;
            Ok(((), Vec::new()))
        })
        .expect("seed 50k threads + 30k occurrences");

    // 1. Verify all 6 thread list queries use partial indexes with 0 TEMP B-TREE and execute rapidly.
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
            limit: 50,
            cursor: None,
        };
        let plan = store
            .read_pool()
            .with_conn(|c| explain_thread_list_plan(c, &query))
            .expect("explain");
        let plan_str = plan.join("\n");
        assert!(
            plan_str.contains(expected_idx),
            "50k plan must use {expected_idx}:\n{plan_str}"
        );
        assert!(
            !plan_str.contains("TEMP B-TREE"),
            "50k plan must have 0 TEMP B-TREE:\n{plan_str}"
        );

        let _ = store.list_threads(&query).expect("warmup");
        let start = Instant::now();
        for _ in 0..50 {
            let page = store.list_threads(&query).expect("query");
            assert_eq!(page.items.len(), 50);
        }
        let avg_us = start.elapsed().as_micros() / 50;
        let max_us = if cfg!(debug_assertions) { 5_000 } else { 500 };
        assert!(
            avg_us < max_us,
            "50k thread query ({expected_idx}) took {avg_us}us/op (limit {max_us}us)"
        );
    }

    // 2. Verify calendar_occurrences near +365d matches brute-force overlap count exactly and uses both indexes.
    let window_start = Utc
        .timestamp_millis_opt(base_ms + 365 * 86_400_000)
        .unwrap();
    let window_end = Utc
        .timestamp_millis_opt(base_ms + 366 * 86_400_000)
        .unwrap();

    let cal_plan = store
        .read_pool()
        .with_conn(|c| explain_calendar_range_plan(c, window_start, window_end))
        .expect("explain cal");
    let cal_plan_str = cal_plan.join("\n");
    assert!(cal_plan_str.contains("idx_occurrences_time_window"));
    assert!(cal_plan_str.contains("idx_occurrences_long_span"));
    assert!(!cal_plan_str.contains("TEMP B-TREE"));

    let indexed_results = store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start,
            window_end,
            visible_only: true,
        })
        .expect("indexed cal query");

    let brute_force_count: i64 = store
        .read_pool()
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM calendar_occurrences
                 WHERE occurrence_start_ms < ?2 AND occurrence_end_ms > ?1",
                params![
                    window_start.timestamp_millis(),
                    window_end.timestamp_millis()
                ],
                |r| r.get(0),
            )?)
        })
        .expect("brute force count");
    assert_eq!(
        indexed_results.len() as i64,
        brute_force_count,
        "UNION ALL bounded query must match exact overlap set"
    );

    let cal_start = Instant::now();
    for _ in 0..50 {
        let rows = store
            .list_calendar_occurrences(&CalendarRangeQuery {
                window_start,
                window_end,
                visible_only: true,
            })
            .expect("cal bench");
        assert_eq!(rows.len() as i64, brute_force_count);
    }
    let cal_avg_us = cal_start.elapsed().as_micros() / 50;
    let cal_max_us = if cfg!(debug_assertions) { 5_000 } else { 300 };
    assert!(
        cal_avg_us < cal_max_us,
        "30k calendar +365d query took {cal_avg_us}us/op (limit {cal_max_us}us)"
    );
}

const ENGLISH_WORDS: [&str; 24] = [
    "meeting",
    "budget",
    "project",
    "review",
    "schedule",
    "invoice",
    "contract",
    "release",
    "customer",
    "quarterly",
    "report",
    "deadline",
    "design",
    "feedback",
    "launch",
    "planning",
    "please",
    "attached",
    "update",
    "team",
    "tomorrow",
    "confirm",
    "question",
    "thanks",
];
const KOREAN_STEMS: [&str; 16] = [
    "프로젝트",
    "일정",
    "보고서",
    "계약",
    "고객",
    "검토",
    "배포",
    "예산",
    "회의",
    "자료",
    "출장",
    "디자인",
    "피드백",
    "분기",
    "승인",
    "문의",
];
const PARTICLES: [&str; 8] = ["을", "를", "이", "가", "에서", "으로", "는", ""];

/// About 700 bytes of mixed Korean and English, the same for the same index.
fn mail_body(index: u64) -> String {
    let mut state = index.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut pick = |len: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % len as u64).expect("fits")
    };
    let mut body = String::new();
    for _ in 0..40 {
        body.push_str(ENGLISH_WORDS[pick(ENGLISH_WORDS.len())]);
        body.push(' ');
        body.push_str(KOREAN_STEMS[pick(KOREAN_STEMS.len())]);
        body.push_str(PARTICLES[pick(PARTICLES.len())]);
        body.push(' ');
    }
    for _ in 0..3 {
        let word: String = (0..6).map(|_| char::from(b'a' + pick(26) as u8)).collect();
        body.push_str(&word);
        body.push(' ');
    }
    if index.is_multiple_of(2_500) {
        body.push_str("architecture 주간회의록을 ");
    }
    body
}

#[test]
fn search_over_fifty_thousand_threads_of_mail_stays_interactive() {
    let dir = tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("bench.sqlite"), dir.path().join("blobs"));
    let vault = Arc::new(MemoryCredentialVault::new());
    let store = PimStore::open(config.clone(), vault.clone()).expect("open");
    let (account_id, inbox, _) = seed_account(&store, "bench@example.com");
    store
        .writer()
        .transact(move |tx| {
            let account_id = account_id.to_string();
            let inbox = inbox.to_string();
            let mut thread = tx.prepare(
                "INSERT INTO threads (id, account_id, subject, normalized_subject, snippet,
                     participants_json, message_count, in_inbox, last_message_at_ms)
                 VALUES (?1, ?2, ?3, ?3, '', '[]', 1, 1, ?4)",
            )?;
            let mut message = tx.prepare(
                "INSERT INTO messages (id, thread_id, account_id, remote_id, header_fingerprint,
                     from_addr_json, to_addrs_json, cc_addrs_json, subject, novel_snippet,
                     plain_search_text, sent_at_ms, received_at_ms)
                 VALUES (?1, ?2, ?3, ?1, ?1, '[{\"name\":\"Bob\",\"email\":\"bob@example.com\"}]',
                     '[]', '[]', ?4, '', ?5, ?6, ?6)",
            )?;
            let mut member = tx.prepare(
                "INSERT INTO message_collections (message_id, collection_id) VALUES (?1, ?2)",
            )?;
            for i in 0..50_000u64 {
                let thread_id = ThreadId::new_v7().to_string();
                let message_id = MessageId::new_v7().to_string();
                let subject = format!(
                    "{} {}",
                    ENGLISH_WORDS[i as usize % ENGLISH_WORDS.len()],
                    KOREAN_STEMS[i as usize % KOREAN_STEMS.len()]
                );
                let sent_ms = 1_700_000_000_000 + i as i64 * 60_000;
                thread.execute(params![thread_id, account_id, subject, sent_ms])?;
                message.execute(params![
                    message_id,
                    thread_id,
                    account_id,
                    subject,
                    mail_body(i),
                    sent_ms
                ])?;
                member.execute(params![message_id, inbox])?;
            }
            Ok(((), Vec::new()))
        })
        .expect("seed mail");
    store.shutdown().expect("shut down");
    let store = PimStore::open(config, vault).expect("open again");

    // The writer indexes stored mail in the background after the store opens.
    let deadline = Instant::now() + Duration::from_secs(300);
    let is_indexed = || {
        store.read_pool().with_conn(|conn| {
            let sql = "SELECT (SELECT COUNT(*) FROM message_words_fts) = 50000";
            Ok(conn.query_row(sql, [], |r| r.get::<_, bool>(0))?)
        })
    };
    while !is_indexed().expect("index size") {
        assert!(Instant::now() < deadline, "stored mail was not indexed");
        thread::sleep(Duration::from_millis(50));
    }

    // The fastest of several runs, so that other work on the machine does not count.
    let fastest_us = |input: &str, order: SearchOrder, expected_results: usize| {
        let mut query = parse_search_query(input);
        query.order = order;
        (0..20)
            .map(|_| {
                let start = Instant::now();
                let found = store.search_threads(&query, 50).expect("search");
                let elapsed = start.elapsed().as_micros();
                assert_eq!(found.len(), expected_results, "results for {input:?}");
                elapsed
            })
            .min()
            .expect("at least one run")
    };

    // Terms that single out some mail stay within the budget of the thread lists above.
    let list_budget_us = if cfg!(debug_assertions) { 5_000 } else { 500 };
    for input in ["archit", "회의록", "회의록 architecture in:inbox"] {
        for order in [SearchOrder::Newest, SearchOrder::Relevance] {
            let elapsed_us = fastest_us(input, order, 20);
            println!("{input:?} by {order:?}: {elapsed_us}us");
            assert!(
                elapsed_us < list_budget_us,
                "{input:?} by {order:?} took {elapsed_us}us (limit {list_budget_us}us)"
            );
        }
    }
    // The first letters of a word match most of the mail.
    let first_letters_budget_us = if cfg!(debug_assertions) {
        100_000
    } else {
        30_000
    };
    for input in ["m", "프", "meeting", "프로젝트"] {
        let elapsed_us = fastest_us(input, SearchOrder::Newest, 50);
        println!("{input:?} by Newest: {elapsed_us}us");
        assert!(
            elapsed_us < first_letters_budget_us,
            "{input:?} took {elapsed_us}us (limit {first_letters_budget_us}us)"
        );
    }
}

#[test]
fn transact_publishes_dirty_events_before_replying_to_caller() {
    let dir = tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("dirty.sqlite"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open");
    let rx = store.subscribe_dirty();
    let account_id = AccountId::new_v7();

    for i in 0..200 {
        let tid = ThreadId::new_v7();
        store
            .writer()
            .transact(move |_tx| {
                Ok((
                    i,
                    vec![DirtyEvent::ThreadsChanged {
                        account_id,
                        thread_ids: vec![tid],
                    }],
                ))
            })
            .expect("transact");

        let event = rx.try_recv().unwrap_or_else(|err| {
            panic!("iteration {i}: dirty event must be published before transact returns ({err})")
        });
        assert_eq!(
            event,
            DirtyEvent::ThreadsChanged {
                account_id,
                thread_ids: vec![tid],
            }
        );
    }
}

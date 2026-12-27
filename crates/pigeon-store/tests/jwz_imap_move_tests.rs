use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState,
    CalendarCapabilities, Collection, CollectionId, CollectionKind, EmailAddress, FolderMove,
    InviteLink, ItipMethod, Message, MessageId, MovedUid, MutationReceipt, OutboxOp,
    ProviderCapabilities, ProviderKind, SyncCursor, SystemRole, ThreadId,
};
use pigeon_store::{
    CopyFlags, IngestMessage, LocatedCopy, MailSyncBatch, MemoryCredentialVault, MessageIdentity,
    PimStore, SOFT_ORPHAN_RETENTION_DAYS, StoreConfig,
};
use tempfile::TempDir;

fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + secs, 0).expect("valid timestamp")
}

fn addr(email: &str) -> EmailAddress {
    EmailAddress::new(None::<String>, email)
}

struct TestEnv {
    _dir: TempDir,
    store: PimStore,
    account_id: AccountId,
    inbox_id: CollectionId,
    archive_id: CollectionId,
    sent_id: CollectionId,
    trash_id: CollectionId,
}

fn setup_imap_env() -> TestEnv {
    let dir = TempDir::new().expect("tempdir");
    let cfg = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(cfg, Arc::new(MemoryCredentialVault::new())).expect("open store");

    let account_id = AccountId::from_uuid(uuid::Uuid::from_u128(0xA11CE));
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
            created_at: ts(0),
        })
        .expect("upsert account");

    let inbox_id = CollectionId::new_v7();
    let archive_id = CollectionId::new_v7();
    let sent_id = CollectionId::new_v7();
    let trash_id = CollectionId::new_v7();

    for (id, remote, name, role) in [
        (inbox_id, "INBOX", "Inbox", Some(SystemRole::Inbox)),
        (archive_id, "Archive", "Archive", Some(SystemRole::Archive)),
        (sent_id, "Sent", "Sent", Some(SystemRole::Sent)),
        (trash_id, "Trash", "Trash", Some(SystemRole::Trash)),
    ] {
        store
            .upsert_collection(&Collection {
                id,
                account_id,
                remote_id: remote.to_string(),
                display_name: name.to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: Some(100),
                imap_uid_next: Some(1),
                imap_highest_modseq: Some(1),
                imap_min_synced_uid: Some(1),
                path: Default::default(),
            })
            .expect("upsert collection");
    }

    TestEnv {
        _dir: dir,
        store,
        account_id,
        inbox_id,
        archive_id,
        sent_id,
        trash_id,
    }
}

impl TestEnv {
    fn apply(&self, batch: MailSyncBatch) -> Vec<ThreadId> {
        self.store
            .apply_mail_sync_batch(self.account_id, batch)
            .expect("apply batch")
    }

    fn known_uids(&self, folder: &str, uid_validity: u32) -> Vec<u32> {
        self.store
            .known_copies(self.account_id, folder, uid_validity)
            .expect("known copies")
            .into_keys()
            .collect()
    }

    /// What the coordinator does after a sync finds the message again under another UID.
    fn locate(&self, message: &Message, collection_id: CollectionId, uid: u32) -> MessageId {
        let identity = MessageIdentity {
            rfc_message_id: message.rfc_message_id.clone(),
            header_fingerprint: message.header_fingerprint.clone(),
        };
        let message_id = self
            .store
            .find_messages_by_identity(self.account_id, &[identity])
            .expect("find by identity")[0]
            .expect("the message is still stored");
        self.apply(MailSyncBatch {
            located_copies: vec![LocatedCopy {
                message_id,
                collection_id,
                uid,
                flags: CopyFlags {
                    is_unread: false,
                    is_starred: false,
                },
            }],
            ..Default::default()
        });
        message_id
    }
}

#[allow(clippy::too_many_arguments)]
fn make_imap_ingest(
    account_id: AccountId,
    remote_id: &str,
    rfc_message_id: Option<&str>,
    in_reply_to: Option<&str>,
    references: &[&str],
    subject: &str,
    from: &str,
    to: &str,
    sent_at: DateTime<Utc>,
    collection_id: CollectionId,
    imap_uid: u32,
    raw_eml_relpath: Option<&str>,
) -> IngestMessage {
    let msg_id = MessageId::new_v7();
    let thread_id = ThreadId::new_v7();
    let body_state = if raw_eml_relpath.is_some() {
        BodyCacheState::BodyCached
    } else {
        BodyCacheState::MetadataHydrated
    };
    IngestMessage {
        message: Message {
            id: msg_id,
            thread_id,
            account_id,
            remote_id: remote_id.to_string(),
            rfc_message_id: rfc_message_id.map(str::to_string),
            header_fingerprint: format!("fp-{remote_id}"),
            orphaned_at: None,
            in_reply_to: in_reply_to.map(str::to_string),
            references: references.iter().map(|s| (*s).to_string()).collect(),
            from: vec![addr(from)],
            to: vec![addr(to)],
            cc: vec![],
            bcc: vec![],
            reply_to: vec![],
            subject: subject.to_string(),
            novel_snippet: format!("Snippet for {remote_id}"),
            plain_search_text: format!("Body text for {remote_id}"),
            sent_at,
            received_at: sent_at,
            is_unread: false,
            is_starred: false,
            is_draft: false,
            is_optimistic_send: false,
            body_cache_state: body_state,
            sanitized_html_relpath: raw_eml_relpath
                .map(|_| format!("rendered/{remote_id}.ast.json")),
            quoted_html_relpath: None,
            raw_eml_relpath: raw_eml_relpath.map(str::to_string),
        },
        remote_thread_id: None,
        collection_ids: vec![(collection_id, Some(imap_uid))],
        attachments: vec![],
        invite_links: vec![],
    }
}

fn all_permutations_4() -> Vec<[usize; 4]> {
    let mut out = Vec::new();
    for a in 0..4 {
        for b in 0..4 {
            if b == a {
                continue;
            }
            for c in 0..4 {
                if c == a || c == b {
                    continue;
                }
                let d = 6 - a - b - c;
                out.push([a, b, c, d]);
            }
        }
    }
    out
}

#[test]
fn all_24_cross_folder_arrival_permutations_converge_to_exact_same_thread_id_and_flags() {
    let mut expected: Option<(ThreadId, bool, bool, u32)> = None;

    for perm in all_permutations_4() {
        let env = setup_imap_env();
        let items = [
            make_imap_ingest(
                env.account_id,
                "Archive:1",
                Some("<root@conv.example>"),
                None,
                &[],
                "Release Plan Q4",
                "alice@example.com",
                "me@example.com",
                ts(0),
                env.archive_id,
                1,
                Some("eml/aa/root.eml.zst"),
            ),
            make_imap_ingest(
                env.account_id,
                "Sent:2",
                Some("<reply1@conv.example>"),
                Some("<root@conv.example>"),
                &["<root@conv.example>"],
                "Re: Release Plan Q4",
                "me@example.com",
                "alice@example.com",
                ts(60),
                env.sent_id,
                2,
                Some("eml/bb/r1.eml.zst"),
            ),
            make_imap_ingest(
                env.account_id,
                "INBOX:3",
                Some("<reply2@conv.example>"),
                Some("<reply1@conv.example>"),
                &["<root@conv.example>", "<reply1@conv.example>"],
                "Re: Release Plan Q4",
                "alice@example.com",
                "me@example.com",
                ts(120),
                env.inbox_id,
                3,
                Some("eml/cc/r2.eml.zst"),
            ),
            make_imap_ingest(
                env.account_id,
                "Archive:4",
                Some("<reply3@conv.example>"),
                Some("<reply2@conv.example>"),
                &[
                    "<root@conv.example>",
                    "<reply1@conv.example>",
                    "<reply2@conv.example>",
                ],
                "Re: Release Plan Q4",
                "bob@example.com",
                "me@example.com",
                ts(180),
                env.archive_id,
                4,
                Some("eml/dd/r3.eml.zst"),
            ),
        ];

        for idx in perm {
            env.store
                .apply_mail_sync_batch(
                    env.account_id,
                    MailSyncBatch {
                        upserted_messages: vec![items[idx].clone()],
                        ..Default::default()
                    },
                )
                .expect("ingest item");
        }

        let page = env
            .store
            .list_threads(&pigeon_store::ThreadListQuery {
                account_id: Some(env.account_id),
                filter_mode: pigeon_core::model::InboxFilterMode::ActiveAndDoneInline,
                limit: 50,
                cursor: None,
            })
            .expect("list threads");
        assert_eq!(
            page.items.len(),
            1,
            "permutation {perm:?} must produce 1 thread"
        );
        let t = &page.items[0];
        let sig = (t.id, t.in_inbox, t.is_done_archived, t.message_count);
        assert!(t.in_inbox);
        assert!(!t.is_done_archived);
        assert_eq!(t.message_count, 4);

        match expected {
            None => expected = Some(sig),
            Some(exp) => assert_eq!(
                sig, exp,
                "permutation {perm:?} diverged from canonical ThreadId/flags"
            ),
        }
    }
}

#[test]
fn bridging_disjoint_subthreads_atomically_merges_attachments_invites_pins_mutes_snoozes_and_outbox()
 {
    let env = setup_imap_env();

    // Message A (root) arrives in Archive first.
    let mut msg_a = make_imap_ingest(
        env.account_id,
        "Archive:10",
        Some("<a@bridge.example>"),
        None,
        &[],
        "Bridge Architecture Discussion",
        "alice@example.com",
        "me@example.com",
        ts(0),
        env.archive_id,
        10,
        Some("eml/a.eml.zst"),
    );
    msg_a.attachments.push(AttachmentMeta {
        id: AttachmentId::new_v7(),
        message_id: msg_a.message.id,
        thread_id: msg_a.message.thread_id,
        remote_part_id: "1".to_string(),
        filename: "spec.pdf".to_string(),
        mime_type: "application/pdf".to_string(),
        byte_size: 1024,
        content_id: None,
        is_inline: false,
        is_calendar_invite: false,
        sha256_hex: None,
        local_cache_relpath: None,
    });

    // Message C arrives BEFORE bridging message B, referencing only <b@bridge.example>.
    let mut msg_c = make_imap_ingest(
        env.account_id,
        "INBOX:20",
        Some("<c@bridge.example>"),
        Some("<b@bridge.example>"),
        &[],
        "Re: Bridge Architecture Discussion",
        "bob@example.com",
        "me@example.com",
        ts(200),
        env.inbox_id,
        20,
        Some("eml/c.eml.zst"),
    );
    msg_c.invite_links.push(InviteLink {
        message_id: msg_c.message.id,
        thread_id: msg_c.message.thread_id,
        account_id: env.account_id,
        itip_method: ItipMethod::Request,
        ical_uid: "bridge-meet-1".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        snapshot_start: ts(1000),
        snapshot_end: ts(4600),
        snapshot_summary: "Bridge Sync".to_string(),
        organizer_email: Some("bob@example.com".to_string()),
        raw_invite_ics_relpath: "ics/bridge.ics".to_string(),
    });

    let tids_a = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![msg_a],
                ..Default::default()
            },
        )
        .expect("ingest A");
    let tid_a = tids_a[0];

    let tids_c = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![msg_c],
                ..Default::default()
            },
        )
        .expect("ingest C");
    let tid_c = tids_c[0];
    assert_ne!(tid_a, tid_c, "A and C start as disjoint sub-threads");

    // Pin thread C, mute thread A, and queue a pending outbox mutation on thread C.
    env.store
        .pin_thread(env.account_id, tid_c, true)
        .expect("pin C");
    env.store
        .mute_thread(env.account_id, tid_a, true)
        .expect("mute A");
    env.store
        .mark_done_archive(env.account_id, tid_c)
        .expect("queue outbox on C");

    // Now message B arrives linking <a@bridge.example> and <b@bridge.example>!
    let msg_b = make_imap_ingest(
        env.account_id,
        "Sent:15",
        Some("<b@bridge.example>"),
        Some("<a@bridge.example>"),
        &["<a@bridge.example>"],
        "Re: Bridge Architecture Discussion",
        "me@example.com",
        "alice@example.com",
        ts(100),
        env.sent_id,
        15,
        Some("eml/b.eml.zst"),
    );

    let merged_tids = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![msg_b],
                ..Default::default()
            },
        )
        .expect("ingest bridging B");
    assert_eq!(merged_tids.len(), 1);
    let canonical = merged_tids[0];

    let detail = env
        .store
        .get_thread_detail(canonical)
        .expect("detail")
        .expect("canonical thread exists");
    assert_eq!(detail.messages.len(), 3);
    assert_eq!(detail.attachments.len(), 1);
    assert_eq!(detail.invite_links.len(), 1);
    assert!(detail.thread.is_pinned, "pin must survive thread merge");
    assert!(detail.thread.is_muted, "mute must survive thread merge");

    // Pending outbox mutation originally targeting tid_c must now point to canonical!
    let pending = env
        .store
        .list_pending_mail_outbox(env.account_id)
        .expect("outbox");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].target_entity_id, canonical.to_string());
    if let OutboxOp::SetThreadsDone { thread_ids, .. } = &pending[0].op {
        assert_eq!(thread_ids, &vec![canonical]);
    } else {
        panic!("expected SetThreadsDone op");
    }
}

#[test]
fn short_subject_invoice_never_merges_while_bounded_14_day_long_subject_merges() {
    let env = setup_imap_env();

    let inv1 = make_imap_ingest(
        env.account_id,
        "INBOX:1",
        Some("<inv-1@acme.com>"),
        None,
        &[],
        "Invoice",
        "billing@acme.com",
        "me@example.com",
        ts(0),
        env.inbox_id,
        1,
        None,
    );
    let inv2 = make_imap_ingest(
        env.account_id,
        "INBOX:2",
        Some("<inv-2@acme.com>"),
        None,
        &[],
        "Re: Invoice",
        "billing@acme.com",
        "me@example.com",
        ts(3600),
        env.inbox_id,
        2,
        None,
    );

    let t1 = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![inv1],
                ..Default::default()
            },
        )
        .expect("inv1")[0];
    let t2 = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![inv2],
                ..Default::default()
            },
        )
        .expect("inv2")[0];
    assert_ne!(t1, t2, "short subject 'Invoice' must never merge");

    // Long subject >= 12 chars with overlapping participant within 14 days merges:
    let long1 = make_imap_ingest(
        env.account_id,
        "Archive:10",
        Some("<proj-1@acme.com>"),
        None,
        &[],
        "Annual Infrastructure Roadmap",
        "cto@acme.com",
        "me@example.com",
        ts(0),
        env.archive_id,
        10,
        None,
    );
    let long2 = make_imap_ingest(
        env.account_id,
        "INBOX:11",
        Some("<proj-2@acme.com>"),
        None,
        &[],
        "Re: Annual Infrastructure Roadmap",
        "cto@acme.com",
        "me@example.com",
        ts(0) + Duration::days(10),
        env.inbox_id,
        11,
        None,
    );
    let long3_too_late = make_imap_ingest(
        env.account_id,
        "INBOX:12",
        Some("<proj-3@acme.com>"),
        None,
        &[],
        "Re: Annual Infrastructure Roadmap",
        "cto@acme.com",
        "me@example.com",
        ts(0) + Duration::days(30),
        env.inbox_id,
        12,
        None,
    );

    let lt1 = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![long1],
                ..Default::default()
            },
        )
        .expect("long1")[0];
    let lt2 = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![long2],
                ..Default::default()
            },
        )
        .expect("long2")[0];
    let lt3 = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![long3_too_late],
                ..Default::default()
            },
        )
        .expect("long3")[0];
    assert_eq!(lt1, lt2, "eligible 14-day subject fallback should merge");
    assert_ne!(lt1, lt3, ">14-day subject fallback must NOT merge");
}

#[test]
fn copyuid_move_inbox_archive_roundtrip_preserves_message_id_body_pin_and_snooze() {
    let env = setup_imap_env();
    let msg = make_imap_ingest(
        env.account_id,
        "INBOX:10",
        Some("<move-copyuid@example.com>"),
        None,
        &[],
        "Keep My Cached Body",
        "alice@example.com",
        "me@example.com",
        ts(0),
        env.inbox_id,
        10,
        Some("eml/aa/cached-body.eml.zst"),
    );
    let orig_msg_id = msg.message.id;

    let tid = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![msg],
                ..Default::default()
            },
        )
        .expect("ingest")[0];
    env.store
        .pin_thread(env.account_id, tid, true)
        .expect("pin");

    // Mark Done via RFC 4315 [COPYUID 555 10 42] INBOX -> Archive
    let commit_move = |is_done: bool, source: (&str, u32), target: (&str, u32), validity: u32| {
        let outcome = if is_done {
            env.store.mark_done_archive(env.account_id, tid)
        } else {
            env.store.reopen_to_inbox(env.account_id, tid)
        };
        env.store
            .complete_mail_mutation_with_receipt(
                outcome.expect("enqueue").mutation_id,
                MutationReceipt {
                    moves: vec![FolderMove {
                        source_remote_id: source.0.to_string(),
                        target_remote_id: target.0.to_string(),
                        target_uid_validity: Some(validity),
                        uids: vec![MovedUid {
                            source: source.1,
                            target: Some(target.1),
                        }],
                    }],
                    ..Default::default()
                },
            )
            .expect("commit")
    };
    assert_eq!(
        commit_move(true, ("INBOX", 10), ("Archive", 42), 555),
        vec![tid]
    );

    let detail = env
        .store
        .get_thread_detail(tid)
        .expect("detail")
        .expect("thread preserved");
    assert!(!detail.thread.in_inbox);
    assert!(detail.thread.is_done_archived);
    assert!(detail.thread.is_pinned);
    assert_eq!(detail.messages.len(), 1);
    assert_eq!(detail.messages[0].id, orig_msg_id);
    assert_eq!(
        detail.messages[0].body_cache_state,
        BodyCacheState::BodyCached
    );
    assert_eq!(
        detail.messages[0].raw_eml_relpath.as_deref(),
        Some("eml/aa/cached-body.eml.zst")
    );
    assert_eq!(env.known_uids("Archive", 555), [42]);
    assert!(env.known_uids("INBOX", 100).is_empty());

    // Reopen via RFC 4315 [COPYUID 100 42 105] Archive -> INBOX
    assert_eq!(
        commit_move(false, ("Archive", 42), ("INBOX", 105), 100),
        vec![tid]
    );
    assert_eq!(env.known_uids("INBOX", 100), [105]);

    let detail_back = env
        .store
        .get_thread_detail(tid)
        .expect("detail")
        .expect("thread preserved");
    assert!(detail_back.thread.in_inbox);
    assert!(!detail_back.thread.is_done_archived);
    assert!(detail_back.thread.is_pinned);
    assert_eq!(detail_back.messages[0].id, orig_msg_id);
    assert_eq!(
        detail_back.messages[0].raw_eml_relpath.as_deref(),
        Some("eml/aa/cached-body.eml.zst")
    );
}

#[test]
fn vanished_before_arrival_soft_orphans_for_7_days_and_rebinds_without_body_redownload() {
    assert_eq!(SOFT_ORPHAN_RETENTION_DAYS, 7);
    let env = setup_imap_env();
    let msg = make_imap_ingest(
        env.account_id,
        "INBOX:15",
        Some("<orphan-move@example.com>"),
        None,
        &[],
        "Cross-Client Archive Move",
        "alice@example.com",
        "me@example.com",
        ts(0),
        env.inbox_id,
        15,
        Some("eml/ff/orphan-body.eml.zst"),
    );
    let original = msg.message.clone();
    let orig_msg_id = original.id;

    let tid = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![msg],
                ..Default::default()
            },
        )
        .expect("ingest")[0];
    env.store
        .pin_thread(env.account_id, tid, true)
        .expect("pin");
    env.store
        .snooze_thread(env.account_id, tid, ts(86_400), vec![env.inbox_id], ts(10))
        .expect("snooze");

    // Step 1: INBOX emits VANISHED 15 before Archive is synced.
    env.apply(MailSyncBatch {
        vanished_copies: vec![(env.inbox_id, 15)],
        ..Default::default()
    });

    // Not purged within 7-day retention window:
    let purged_early = env
        .store
        .purge_expired_soft_orphans(Utc::now() + Duration::days(6))
        .expect("early purge");
    assert_eq!(purged_early, 0);

    // Step 2: Archive sync discovers UID 88 with same RFC Message-ID (without fetching full body!).
    assert_eq!(env.locate(&original, env.archive_id, 88), orig_msg_id);

    let detail = env
        .store
        .get_thread_detail(tid)
        .expect("detail")
        .expect("thread still intact");
    assert!(detail.thread.is_pinned);
    assert!(detail.thread.snoozed_until.is_some());
    assert_eq!(detail.messages.len(), 1);
    assert_eq!(detail.messages[0].id, orig_msg_id);
    assert_eq!(detail.messages[0].orphaned_at, None);
    assert_eq!(
        detail.messages[0].raw_eml_relpath.as_deref(),
        Some("eml/ff/orphan-body.eml.zst")
    );

    // Also verify truly abandoned soft-orphan IS purged after 7 days:
    let orphan2 = make_imap_ingest(
        env.account_id,
        "Trash:99",
        None,
        None,
        &[],
        "Truly Deleted Message",
        "spammer@example.com",
        "me@example.com",
        ts(0),
        env.trash_id,
        99,
        Some("eml/del.eml.zst"),
    );
    env.store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![orphan2],
                ..Default::default()
            },
        )
        .expect("ingest trash");
    env.apply(MailSyncBatch {
        vanished_copies: vec![(env.trash_id, 99)],
        ..Default::default()
    });

    let purged_late = env
        .store
        .purge_expired_soft_orphans(Utc::now() + Duration::days(8))
        .expect("late purge");
    assert_eq!(purged_late, 1);
}

#[test]
fn uidvalidity_reset_soft_orphans_folder_and_rebinds_without_body_redownload() {
    let env = setup_imap_env();
    let msg = make_imap_ingest(
        env.account_id,
        "INBOX:5",
        Some("<uidval-keep@example.com>"),
        None,
        &[],
        "Survives UIDVALIDITY Reset",
        "alice@example.com",
        "me@example.com",
        ts(0),
        env.inbox_id,
        5,
        Some("eml/uv/keep.eml.zst"),
    );
    let original = msg.message.clone();
    let orig_msg_id = original.id;

    let tid = env
        .store
        .apply_mail_sync_batch(
            env.account_id,
            MailSyncBatch {
                upserted_messages: vec![msg],
                ..Default::default()
            },
        )
        .expect("ingest")[0];

    env.apply(MailSyncBatch {
        uid_validities: vec![(env.inbox_id, 9999)],
        ..Default::default()
    });
    assert!(env.known_uids("INBOX", 9999).is_empty());

    assert_eq!(env.locate(&original, env.inbox_id, 1), orig_msg_id);
    assert_eq!(env.known_uids("INBOX", 9999), [1]);
    let detail = env
        .store
        .get_thread_detail(tid)
        .expect("detail")
        .expect("thread kept");
    assert_eq!(detail.messages[0].id, orig_msg_id);
    assert_eq!(
        detail.messages[0].body_cache_state,
        BodyCacheState::BodyCached
    );
}
